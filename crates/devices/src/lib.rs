//! Device models: the port-I/O and MMIO [`Bus`], and the first devices
//! (16550 UART on COM1, QEMU-style debug console).
//!
//! Devices are shared by every vCPU thread, so they take `&self` and use
//! interior mutability. The bus is built on the main thread before vCPUs start
//! and is then shared read-only with them as an [`hv::IoHandler`].

mod acpi_pm;
mod ahci;
mod bochs_display;
mod bus;
mod debugcon;
mod e1000e;
pub mod edid;
mod ioapic;
mod hpet;
pub mod hyperv;
mod fw_cfg;
mod guest_ram;
mod hda;
mod i8042;
pub mod input;
pub mod irq;
mod manual_time;
mod net_nat;
mod nvme;
mod pic;
pub mod pci;
pub mod pit;
mod reset;
pub mod rtc;
mod serial_host;
mod sink;
mod timer_agenda;
mod timer_thread;
pub mod time;
mod tpm_crb;
mod uart;
mod xhci;

pub use acpi_pm::{
    AcpiPm, GPE0_EVENTS, GPE0_LEN, GPE0_OFFSET, PM_LEN, PM_TMR_LEN, PM_TMR_OFFSET,
    PM1A_CNT_LEN, PM1A_CNT_OFFSET, PM1A_EVT_LEN, PM1A_EVT_OFFSET, SLP_TYP_S3, SLP_TYP_S5,
    SLP_TYP_TABLE, SMI_EN_OFFSET, SMI_STS_OFFSET, SleepState,
};
pub use ahci::{ABAR_SIZE as AHCI_ABAR_SIZE, Ahci, DEFAULT_ADDRESS as AHCI_PCI_ADDRESS};
pub use bochs_display::{
    BAR2_SIZE as BOCHS_BAR2_SIZE, BochsDisplay, DEFAULT_ADDRESS as BOCHS_PCI_ADDRESS,
    DEFAULT_VRAM_SIZE as BOCHS_DEFAULT_VRAM_SIZE, DirtyUpdate, DisplayMode,
};
pub use bus::{Bus, BusError};
pub use debugcon::{DEBUGCON_PORT, DebugCon};
pub use e1000e::{BAR0_SIZE as E1000E_BAR0_SIZE, DEFAULT_ADDRESS as E1000E_PCI_ADDRESS, E1000e};
pub use ioapic::{IOAPIC_BASE, IOAPIC_MMIO_LEN, IOAPIC_PINS, IoApic};
pub use pic::{Pic, PicPio, PicPort};
pub use hpet::{HPET_BASE, HPET_LEN, HPET_NUM_TIMERS, Hpet, HpetIrqs, INT_ROUTE_PINS};
pub use hyperv::HyperV;
pub use reset::{
    FADT_RESET_REG_ADDRESS, FADT_RESET_VALUE, RST_CNT_PORT, ResetControl, RstCntPort,
    SYSTEM_CONTROL_A_PORT, SystemControlAPort,
};
pub use manual_time::{ManualClock, ManualTimers};
pub use net_nat::{
    DEFAULT_GUEST_MAC, DNS_IP, FrameRxCallback, GATEWAY_IP, GATEWAY_MAC, GUEST_IP, NetControl, PortForward,
    SUBNET_MASK, UserNet,
};
pub use nvme::{BAR0_SIZE as NVME_BAR0_SIZE, DEFAULT_ADDRESS as NVME_PCI_ADDRESS, Nvme};
pub use fw_cfg::{FILE_FIRST_KEY, FW_CFG_BASE, FW_CFG_LEN, FwCfg, FwCfgBuilder, FwCfgError, KEY_FILE_DIR};
pub use guest_ram::{GuestMemoryMapper, GuestRam};
pub use hda::{
    AudioSink, BAR0_SIZE as HDA_BAR0_SIZE, CpalAudioSink, DEFAULT_ADDRESS as HDA_PCI_ADDRESS, IntelHda,
    NullAudioSink,
};
pub use i8042::{I8042, I8042_CMD_PORT, I8042_DATA_PORT, I8042_KBD_IRQ, I8042_MOUSE_IRQ};
pub use serial_host::{HostSerialInfo, SerialBridge, SerialSpec, list_host_serial_ports};
pub use sink::SharedBuffer;
pub use timer_thread::{HostClock, TimerThread};
pub use tpm_crb::{
    CRB_DATA_BUFFER_SIZE, SoftTpm2, TPM_CRB_BASE, TPM_CRB_CTRL_AREA, TPM_CRB_LEN, TpmBackend, TpmCrb,
};
pub use uart::{COM1_BASE, COM1_IRQ, COM1_LEN, COM2_BASE, COM2_IRQ, Serial16550, SerialLineConfig, SerialParity};
pub use xhci::{BAR0_SIZE as XHCI_BAR0_SIZE, DEFAULT_ADDRESS as XHCI_PCI_ADDRESS, Xhci};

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
