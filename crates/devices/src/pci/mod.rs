//! PCI: configuration space devices, the root bus and the Q35 chipset.
//!
//! Layout: [`PciRoot`] is bus 0 (config ports 0xCF8/0xCFC and the function
//! table) and [`PciEcam`] is its ECAM window. [`ConfigSpace`] holds a type-0
//! header's registers; [`Type0Function`] adds BAR mapping on the bus. [`Q35Mch`]
//! (00:00.0) and [`Ich9Lpc`] (00:1F.0) are the chipset functions.

mod config;
mod ecam;
mod ich9;
mod q35;
mod region;
mod root;
mod type0;

pub use config::{
    BAR_COUNT, BarKind, BarSpec, COMMAND_IO, COMMAND_MEMORY, ConfigError, ConfigSpace, Header, MsiConfig,
};
pub use ecam::PciEcam;
pub use ich9::Ich9Lpc;
pub use q35::Q35Mch;
pub use region::{Region, Span, retarget};
pub use root::{CONFIG_ADDRESS_PORT, CONFIG_DATA_PORT, PciError, PciRoot};
pub use type0::Type0Function;

/// A PCI (or PCIe) function as seen through configuration space.
///
/// `offset` is the byte offset into the function's config space: 0..256 for
/// conventional config, 0..4096 for PCIe extended config (via ECAM). Accesses
/// are 1, 2 or 4 bytes and naturally aligned. Unimplemented registers read 0
/// and ignore writes; reading a non-existent function is handled by the root
/// bus (all ones), never by a device.
///
/// When a BAR, the command register (I/O / memory decode enable) or a
/// chipset-specific base register (e.g. ICH9 PMBASE, Q35 PCIEXBAR) changes,
/// the device itself updates the port/MMIO [`crate::Bus`] mappings.
pub trait PciDevice: Send + Sync {
    fn config_read(&self, offset: u16, data: &mut [u8]);
    fn config_write(&self, offset: u16, data: &[u8]);
}

/// Callback that delivers a PCI MSI interrupt directly to the hypervisor's
/// local APICs.
pub type MsiSink = std::sync::Arc<dyn Fn(&hv::InterruptRequest) + Send + Sync>;

/// Combined PCI interrupt router: uses 64-bit MSI when enabled by the guest,
/// falling back to the legacy INTx [`crate::irq::IrqLine`] otherwise.
pub struct PciInterrupt {
    intx: std::sync::Arc<dyn crate::irq::IrqLine>,
    msi_sink: Option<MsiSink>,
    msi_source: std::sync::OnceLock<(std::sync::Weak<Type0Function>, usize)>,
    last_asserted: std::sync::atomic::AtomicBool,
}

impl PciInterrupt {
    pub fn new(intx: std::sync::Arc<dyn crate::irq::IrqLine>, msi_sink: Option<MsiSink>) -> Self {
        Self {
            intx,
            msi_sink,
            msi_source: std::sync::OnceLock::new(),
            last_asserted: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Bind the [`Type0Function`] and MSI capability offset after construction.
    pub fn bind_msi(&self, func: &std::sync::Arc<Type0Function>, cap_offset: usize) {
        let _ = self
            .msi_source
            .set((std::sync::Arc::downgrade(func), cap_offset));
    }

    fn current_msi(&self) -> Option<hv::InterruptRequest> {
        let (weak, off) = self.msi_source.get()?;
        let func = weak.upgrade()?;
        func.msi_config(*off).to_interrupt_request()
    }

    /// Whether the guest has enabled MSI on this PCI function.
    pub fn msi_enabled(&self) -> bool {
        self.current_msi().is_some()
    }

    /// Update the interrupt level. When MSI is enabled, fires an MSI edge on a
    /// `false -> true` transition (or when `pulse` is requested) and keeps INTx
    /// deasserted.
    pub fn set_level(&self, asserted: bool) {
        let prev = self
            .last_asserted
            .swap(asserted, std::sync::atomic::Ordering::AcqRel);
        if let Some(req) = self.current_msi() {
            self.intx.set_level(false);
            if asserted
                && !prev
                && let Some(sink) = &self.msi_sink
            {
                sink(&req);
            }
            return;
        }
        self.intx.set_level(asserted);
    }

    /// Always fire an MSI message when MSI is enabled (used for new completion
    /// events like NVMe CQEs), or assert legacy INTx otherwise.
    pub fn trigger(&self) {
        self.last_asserted
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(req) = self.current_msi() {
            self.intx.set_level(false);
            if let Some(sink) = &self.msi_sink {
                sink(&req);
            }
            return;
        }
        self.intx.set_level(true);
    }
}

/// Bus/device/function address. Segment 0 only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PciAddress {
    pub bus: u8,
    /// 0..32
    pub device: u8,
    /// 0..8
    pub function: u8,
}
