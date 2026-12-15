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

pub use config::{BAR_COUNT, BarKind, BarSpec, COMMAND_IO, COMMAND_MEMORY, ConfigError, ConfigSpace, Header};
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

/// Bus/device/function address. Segment 0 only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PciAddress {
    pub bus: u8,
    /// 0..32
    pub device: u8,
    /// 0..8
    pub function: u8,
}
