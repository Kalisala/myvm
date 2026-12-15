//! Device models: the port-I/O and MMIO [`Bus`], and the first devices
//! (16550 UART on COM1, QEMU-style debug console).
//!
//! Devices are shared by every vCPU thread, so they take `&self` and use
//! interior mutability. The bus is built on the main thread before vCPUs start
//! and is then shared read-only with them as an [`hv::IoHandler`].

mod bus;
mod debugcon;
mod ioapic;
pub mod irq;
mod pic;
pub mod pci;
mod sink;
pub mod time;
mod uart;

pub use bus::{Bus, BusError};
pub use debugcon::{DEBUGCON_PORT, DebugCon};
pub use ioapic::{IOAPIC_BASE, IOAPIC_MMIO_LEN, IOAPIC_PINS, IoApic};
pub use pic::{Pic, PicPio, PicPort};
pub use sink::SharedBuffer;
pub use uart::{COM1_BASE, COM1_IRQ, COM1_LEN, Serial16550};

/// A port-I/O device. `offset` is relative to the base port it was registered at.
/// `data.len()` is the access size; the bus never passes an access that
/// extends past the device's registered range.
pub trait PioDevice: Send + Sync {
    fn read(&self, offset: u64, data: &mut [u8]);
    fn write(&self, offset: u64, data: &[u8]);
}

/// A memory-mapped device. `offset` is relative to the base GPA it was
/// registered at. Same access rules as [`PioDevice`].
pub trait MmioDevice: Send + Sync {
    fn read(&self, offset: u64, data: &mut [u8]);
    fn write(&self, offset: u64, data: &[u8]);
}
