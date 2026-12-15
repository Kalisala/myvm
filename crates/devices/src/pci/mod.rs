//! PCI: configuration space devices, the root bus and the Q35 chipset.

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
