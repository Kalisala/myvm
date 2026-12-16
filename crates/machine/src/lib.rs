//! The virtual machine: guest RAM, the device bus, the vCPU run loop and exit
//! statistics. Only talks to the [`hv`] traits, never to a backend directly.

mod guest_ram_impl;
mod machine;
mod memory;
mod stats;

pub mod acpi;
pub mod layout;
pub mod pc;
pub mod selftest;
pub mod vm_config;

pub use acpi::{AcpiConfig, AcpiError, AcpiTables};
pub use layout::{LayoutError, MemoryLayout};
pub use machine::{Machine, MachineConfig, RunOutcome, VcpuOf};
pub use memory::{AllocOptions, GuestMemory, PAGE_SIZE, RegionInfo};
pub use stats::{ExitStats, REASON_COUNT, REASON_NAMES, StatsSnapshot};

/// Errors from building or running a machine.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Hv(#[from] hv::Error),
    #[error(transparent)]
    Bus(#[from] devices::BusError),
    #[error("allocating guest memory failed: {0}")]
    Alloc(#[from] std::io::Error),
    #[error("guest memory access out of range: {len:#x} bytes at GPA {gpa:#x} (RAM is {ram:#x} bytes)")]
    OutOfRange { gpa: hv::Gpa, len: u64, ram: u64 },
    #[error("invalid machine configuration: {0}")]
    InvalidConfig(String),
    #[error("the vCPU thread panicked")]
    VcpuThreadPanicked,
    #[error(transparent)]
    Layout(#[from] LayoutError),
    #[error(transparent)]
    Acpi(#[from] AcpiError),
    #[error(transparent)]
    FwCfg(#[from] devices::FwCfgError),
    #[error(transparent)]
    Pci(#[from] devices::pci::PciError),
    #[error("I/O error: {0}")]
    Io(std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
