//! The PC platform of `docs/platform.md`: a QEMU-Q35-compatible machine that stock
//! OVMF boots on.
//!
//! [`PcMachine::new`] lays out guest memory, creates the VM with an emulated
//! local APIC, and wires the devices of the `devices` crate exactly as the platform
//! document says. [`PcMachine::run`] starts every vCPU on its own thread and runs
//! until something asks the machine to stop: a reset, a power-off request, the
//! timeout, or a failure. Nothing blocks on the main thread except the stop
//! events: device callbacks only send a [`StopHandle`] message or cancel a vCPU.
//!
//! Interrupts: the 8259 pair drives vCPU 0 through ExtINT (the PIC's notify cancels
//! vCPU 0, and the vCPU loop acknowledges and injects). The IOAPIC delivers to the
//! in-hypervisor local APICs through [`hv::Vm::request_interrupt`] and is told about
//! level-triggered EOIs through [`hv::VcpuExit::ApicEoi`].

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use devices::irq::{ChipLine, IrqChip, IrqLine, NullLine, SplitLine};
use devices::pci::{Ich9Lpc, MsiSink, PciRoot, Q35Mch};
use devices::pit::{PIT_BASE, PIT_LEN, Pit};
use devices::rtc::{RTC_BASE, RTC_LEN, Rtc, RtcZone};
use devices::time::{Clock, TimerQueue};
use devices::{
    AHCI_PCI_ADDRESS, AcpiPm, Ahci, BOCHS_DEFAULT_VRAM_SIZE, BOCHS_PCI_ADDRESS, BochsDisplay, Bus, COM1_BASE,
    COM1_LEN, COM2_BASE, COM2_IRQ, DEBUGCON_PORT, DebugCon, E1000E_PCI_ADDRESS, E1000e, FW_CFG_BASE,
    FW_CFG_LEN, FwCfgBuilder, GuestMemoryMapper, GuestRam, HDA_PCI_ADDRESS, HPET_BASE, HPET_LEN, HostClock,
    Hpet, HpetIrqs, HyperV, I8042, I8042_CMD_PORT, I8042_DATA_PORT, INT_ROUTE_PINS, IOAPIC_BASE,
    IOAPIC_MMIO_LEN, IntelHda, IoApic, NVME_PCI_ADDRESS, NetControl, Nvme, Pic, PicPort, PioDevice, ResetControl,
    SYSTEM_CONTROL_A_PORT, Serial16550, SerialBridge, SerialSpec, SleepState, TPM_CRB_BASE, TPM_CRB_LEN,
    TimerThread, TpmCrb, XHCI_PCI_ADDRESS, Xhci,
};
use hv::{
    Hypervisor, InterruptRequest, MemFlags, SpecialRegs, StandardRegs, Vcpu, VcpuExit, Vm, VmConfig,
};
use storage::BlockBackend;
use usb::UsbTablet;

use crate::acpi::{AcpiConfig, AcpiTables};
use crate::layout::MemoryLayout;
use crate::machine::Timed;
use crate::memory::{AllocOptions, GuestMemory};
use crate::stats::ExitStats;
use crate::{Error, Result};

/// fw_cfg keys for the CPU counts (QEMU's `FW_CFG_NB_CPUS` and `FW_CFG_MAX_CPUS`).
const FW_KEY_NB_CPUS: u16 = 0x0005;
const FW_KEY_MAX_CPUS: u16 = 0x000F;

/// How often the run loop re-checks the clock and repeats a cancel while stopping.
const RUN_POLL: Duration = Duration::from_millis(10);

/// File names of the firmware images in the firmware directory.
pub const CODE_FILE: &str = "code.fd";
pub const VARS_FILE: &str = "vars.fd";

/// The two OVMF images. `code` is mapped read+execute at the top of 4 GiB, and
/// `vars` is writable RAM directly below it.
pub struct Firmware {
    pub code: Vec<u8>,
    pub vars: Vec<u8>,
}

impl Firmware {
    /// Read `code.fd` and `vars.fd` from `dir`. The files are not modified.
    pub fn load(dir: &Path) -> io::Result<Self> {
        let read = |name: &str| -> io::Result<Vec<u8>> {
            let path: PathBuf = dir.join(name);
            std::fs::read(&path).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
        };
        Ok(Self { code: read(CODE_FILE)?, vars: read(VARS_FILE)? })
    }
}

/// Shape of the PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcConfig {
    /// Total RAM, rounded up to a page. Below 2 GiB it is all at GPA 0.
    pub ram_bytes: u64,
    /// 1 to 255.
    pub vcpus: u32,
    /// Try large pages for guest RAM (falls back silently).
    pub large_pages: bool,
    /// Expose Hyper-V enlightenments (CPUID `0x4000_0000..=0x4000_0005`, Reference
    /// TSC page, SynIC/STIMERs, Relaxed Timing, Guest Crash MSRs).
    pub hyperv: bool,
    /// Expose the TPM 2.0 CRB device (`0xFED4_0000`), ACPI `TPM2` table, and
    /// DSDT `\_SB_.TPM_` (`MSFT0101`).
    pub tpm: bool,
}

/// Where the guest's byte-stream devices write.
pub struct PcIo {
    /// COM1 transmit data.
    pub serial: Box<dyn Write + Send>,
    /// Port 0x402 (OVMF's debug log in DEBUG builds).
    pub debugcon: Box<dyn Write + Send>,
}

/// Optional virtual storage, USB, serial, network, and audio devices attached
/// to the PC.
#[derive(Clone, Default)]
pub struct PcStorage {
    /// Virtual hard disk attached to the PCIe NVMe controller (`00:03.0`, NSID 1).
    pub disk: Option<Arc<dyn BlockBackend>>,
    /// Optical disc / ISO image attached to the ICH9 AHCI ATAPI CD-ROM (`00:1F.2`, Port 0).
    pub cdrom: Option<Arc<dyn BlockBackend>>,
    /// Attach the ICH9 AHCI ATAPI controller even when `cdrom` is `None`, so
    /// an ISO can be hot-inserted later via [`PcMachine::swap_iso`].
    pub attach_ahci: bool,
    /// Extra USB devices (host passthrough or virtual USB mass storage) attached to
    /// free xHCI root hub ports according to their speed.
    pub usb_devices: Vec<Arc<dyn usb::UsbDevice>>,
    /// Optional COM2 (`0x2F8`, IRQ 3) host serial passthrough, loopback, or TCP bridge.
    pub com2: Option<SerialSpec>,
    /// Attach the Intel 82574L (`e1000e`, `00:04.0`) NIC backed by user-mode NAT.
    pub net: bool,
    /// Host-to-guest TCP port forwards for the NAT NIC (ignored when `net` is false).
    pub forwards: Vec<devices::PortForward>,
    /// Attach the Intel ICH9 HDA (`00:05.0`) audio controller backed by `cpal`.
    pub audio: bool,
}

/// Why a [`PcMachine::run`] ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// Reset port (0xCF9 or 0x92), or a triple fault. The caller may rebuild the
    /// machine and boot again.
    Reset,
    /// The guest asked for S5 (soft off).
    PowerOff,
    /// [`StopHandle::request`] was called with this reason by someone else, e.g. the
    /// serial output matched the text the caller waits for.
    Requested,
    /// The run timeout elapsed.
    Timeout,
    /// A vCPU or device failed; the message says what.
    Failed(String),
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StopReason::Reset => write!(f, "reset"),
            StopReason::PowerOff => write!(f, "power off"),
            StopReason::Requested => write!(f, "stop requested"),
            StopReason::Timeout => write!(f, "timeout"),
            StopReason::Failed(msg) => write!(f, "failed: {msg}"),
        }
    }
}

/// The last state of one vCPU, reported when the run ends.
#[derive(Clone, Debug)]
pub struct VcpuReport {
    pub index: u32,
    /// The last exit the run loop saw, if any.
    pub last_exit: Option<VcpuExit>,
    /// Set when the vCPU stopped because of an error.
    pub error: Option<String>,
    pub regs: StandardRegs,
    pub sregs: SpecialRegs,
}

/// What [`PcMachine::run`] returns.
#[derive(Clone, Debug)]
pub struct PcOutcome {
    pub reason: StopReason,
    /// Wall time from the start of `run` to the last vCPU finishing.
    pub elapsed: Duration,
    /// One report per vCPU, in index order.
    pub vcpus: Vec<VcpuReport>,
}

enum Event {
    Stop(StopReason),
    VcpuDone(Box<VcpuReport>),
}

/// Asks a running [`PcMachine`] to stop. Cloneable, `Send` and `Sync`; a device or
/// another thread may call [`StopHandle::request`] at any time. Only the first
/// reason is kept.
#[derive(Clone)]
pub struct StopHandle(mpsc::Sender<Event>);

impl StopHandle {
    pub fn request(&self, reason: StopReason) {
        // The receiver is owned by the machine, which outlives any device callback.
        let _ = self.0.send(Event::Stop(reason));
    }

    fn send(&self, event: Event) {
        let _ = self.0.send(event);
    }
}

/// The receiving end of a stop channel, held by the machine.
pub struct StopEvents(mpsc::Receiver<Event>);

/// Create a stop channel. Pass the [`StopHandle`] to devices and the caller, and
/// the [`StopEvents`] to [`PcMachine::new`].
pub fn stop_channel() -> (StopHandle, StopEvents) {
    let (tx, rx) = mpsc::channel();
    (StopHandle(tx), StopEvents(rx))
}

/// Bridges a weak handle to [`hv::Vm`] into [`GuestMemoryMapper`] so PCI
/// devices (like [`BochsDisplay`]) can map RAM-backed BARs directly into the
/// hypervisor without creating an ownership cycle.
struct VmMapper<V: Vm>(Weak<V>);

impl<V: Vm + 'static> GuestMemoryMapper for VmMapper<V> {
    unsafe fn map_ram(&self, gpa: u64, host: *mut u8, len: u64, track_dirty: bool) -> std::result::Result<(), String> {
        let Some(vm) = self.0.upgrade() else {
            return Err("VM already dropped".into());
        };
        let flags = MemFlags { read: true, write: true, exec: false, track_dirty };
        // SAFETY: Caller upholds the `GuestMemoryMapper::map_ram` contract,
        // and `PcMachine` drops `vm` before `display` (and any `Arc<BochsDisplay>`
        // clones outlive the partition), so mappings never outlive host VRAM.
        unsafe { vm.map_memory(gpa, host, len, flags) }.map_err(|e| e.to_string())
    }

    fn unmap_ram(&self, gpa: u64, len: u64) -> std::result::Result<(), String> {
        match self.0.upgrade() {
            Some(vm) => vm.unmap_memory(gpa, len).map_err(|e| e.to_string()),
            None => Ok(()),
        }
    }

    fn query_dirty(&self, gpa: u64, len: u64, bitmap: &mut [u64]) -> std::result::Result<(), String> {
        match self.0.upgrade() {
            Some(vm) => vm.query_dirty(gpa, len, bitmap).map_err(|e| e.to_string()),
            None => {
                bitmap.fill(0);
                Ok(())
            }
        }
    }
}

/// The PC: VM, guest RAM, device bus, interrupt controllers and timers.
///
/// Field order matters:
/// 1. Storage controllers (`_nvme`, `ahci`) and `xhci` drop first so async I/O
///    and USB passthrough workers drain and join cleanly while `vm` and `memory`
///    are still alive.
/// 2. `vm` drops before `memory` and `display` so all hypervisor GPA mappings
///    are removed before host RAM or VRAM buffers are released.
pub struct PcMachine<H: Hypervisor> {
    _nvme: Option<Arc<Nvme>>,
    ahci: Option<Arc<Ahci>>,
    xhci: Arc<Xhci>,
    _e1000e: Option<Arc<E1000e>>,
    _hda: Option<Arc<IntelHda>>,
    _com2_bridge: Option<SerialBridge>,
    vm: Arc<H::Vm>,
    memory: Arc<GuestMemory>,
    bus: Arc<Bus>,
    pic: Pic,
    ioapic: IoApic,
    mch: Arc<Q35Mch>,
    uart: Arc<Serial16550>,
    display: Arc<BochsDisplay>,
    ps2: Arc<I8042>,
    tablet: Arc<UsbTablet>,
    hyperv: Option<Arc<HyperV>>,
    /// ACPI PM block (PM1, GPE0, timer), kept typed so the power button can be pressed.
    acpi_pm: Arc<AcpiPm>,
    /// Keeps the timer thread alive for as long as the devices use it.
    _timers: Arc<TimerThread>,
    stats: Arc<ExitStats>,
    layout: MemoryLayout,
    stop: StopHandle,
    events: StopEvents,
    /// Set once `run` has created the vCPUs; a machine runs once.
    started: bool,
}

impl<H: Hypervisor> Drop for PcMachine<H> {
    fn drop(&mut self) {
        // The devices hold `Arc<Bus>` (the chipset maps itself on the bus), so the bus
        // would keep them, and the RAM they share, alive after this machine is gone.
        self.bus.clear();
    }
}

impl<H: Hypervisor> PcMachine<H>
where
    H::Vm: 'static,
{
    /// Build the platform with no storage media attached. Nothing runs until [`PcMachine::run`].
    pub fn new(
        hv: &H,
        cfg: PcConfig,
        firmware: &Firmware,
        io: PcIo,
        stop: StopHandle,
        events: StopEvents,
    ) -> Result<Self> {
        Self::new_with_storage(hv, cfg, firmware, io, PcStorage::default(), stop, events)
    }

    /// Build the platform with optional virtual storage media (`disk` on NVMe,
    /// `cdrom` on ICH9 AHCI ATAPI). Nothing runs until [`PcMachine::run`].
    pub fn new_with_storage(
        hv: &H,
        cfg: PcConfig,
        firmware: &Firmware,
        io: PcIo,
        storage: PcStorage,
        stop: StopHandle,
        events: StopEvents,
    ) -> Result<Self> {
        let layout = MemoryLayout::new(
            cfg.ram_bytes,
            cfg.vcpus,
            firmware.code.len() as u64,
            firmware.vars.len() as u64,
        )?;
        let ioapic_id = u8::try_from(cfg.vcpus)
            .map_err(|_| Error::InvalidConfig(format!("{} vCPUs: the IOAPIC ID is 8 bits", cfg.vcpus)))?;

        let vm_cfg = VmConfig {
            vcpu_count: cfg.vcpus,
            local_apic: true,
            cpuid_exits: if cfg.hyperv { devices::hyperv::CPUID_LEAVES.to_vec() } else { Vec::new() },
            msr_exits: cfg.hyperv,
        };
        let vm = Arc::new(hv.create_vm(&vm_cfg)?);

        // Guest RAM: low RAM at 0, the firmware variables and code just below 4 GiB,
        // and RAM above 4 GiB if there is any.
        let mut regions = vec![
            (layout.low_ram.base, layout.low_ram.len),
            (layout.firmware_vars.base, layout.firmware_vars.len),
            (layout.firmware_code.base, layout.firmware_code.len),
        ];
        if layout.high_ram.len > 0 {
            regions.push((layout.high_ram.base, layout.high_ram.len));
        }
        let mut memory = GuestMemory::allocate(&regions, AllocOptions { large_pages: cfg.large_pages })?;
        memory.load(layout.firmware_vars.base, &firmware.vars)?;
        memory.load(layout.firmware_code.base, &firmware.code)?;
        for (gpa, len, host) in memory.host_regions().collect::<Vec<_>>() {
            let flags = if gpa == layout.firmware_code.base { MemFlags::RX } else { MemFlags::RWX };
            log::debug!("map guest RAM {gpa:#x}+{len:#x} ({flags:?})");
            // SAFETY: `memory` is moved into the returned machine, which drops `vm` first
            // (field order), so the mapping never outlives the host allocation. Allocations
            // do not move when `memory` does.
            unsafe { vm.map_memory(gpa, host, len, flags)? };
        }
        let memory = Arc::new(memory);

        let bus = Arc::new(Bus::new());
        let clock: Arc<dyn Clock> = Arc::new(HostClock::new());
        let timers = Arc::new(TimerThread::new(Arc::clone(&clock)).map_err(Error::Io)?);
        let queue: Arc<dyn TimerQueue> = timers.clone();

        // Interrupt controllers. The callbacks hold the VM only weakly and never block.
        let vm_weak = Arc::downgrade(&vm);
        let pic = Pic::new(Box::new({
            let vm_weak = vm_weak.clone();
            move || kick_vcpu0(&vm_weak)
        }));
        let ioapic = IoApic::new(
            ioapic_id,
            Arc::new(move |req: &InterruptRequest| deliver(&vm_weak, req)),
        );
        bus.add_mmio(IOAPIC_BASE, IOAPIC_MMIO_LEN, Arc::new(ioapic.clone()))?;
        let pic_chip: Arc<dyn IrqChip> = Arc::new(pic.clone());
        let ioapic_chip: Arc<dyn IrqChip> = Arc::new(ioapic.clone());
        let isa = |irq: u8| isa_line(&pic_chip, &ioapic_chip, irq);

        // Port devices that are not on PCI.
        for port in [PicPort::Master, PicPort::Slave, PicPort::Elcr] {
            bus.add_pio(port.base(), PicPort::LEN, Arc::new(pic.pio(port)))?;
        }

        let pit = Pit::new(Arc::clone(&clock), Arc::clone(&queue), isa(0));
        bus.add_pio(devices::pit::SYSTEM_CONTROL_PORT, 1, Arc::new(pit.system_control()))?;
        bus.add_pio(PIT_BASE, PIT_LEN, Arc::new(pit))?;

        let rtc = Rtc::new(Arc::clone(&clock), Arc::clone(&queue), isa(8), RtcZone::Utc);
        for (index, value) in layout.cmos_bytes() {
            rtc.set_cmos_byte(index, value);
        }
        bus.add_pio(RTC_BASE, RTC_LEN, Arc::new(rtc))?;

        let stop_poweroff = stop.clone();
        let pm = Arc::new(AcpiPm::new(
            Arc::clone(&clock),
            Arc::clone(&queue),
            isa(9),
            Box::new(move |state| match state {
                SleepState::S5 => stop_poweroff.request(StopReason::PowerOff),
                SleepState::S3 => log::warn!("ACPI S3 (suspend) is not supported; ignored"),
            }),
        ));

        let hpet_irqs = HpetIrqs {
            legacy_timer0: isa(0),
            legacy_timer1: isa(8),
            routed: INT_ROUTE_PINS
                .iter()
                .map(|&pin| (pin, Arc::new(ChipLine::new(Arc::clone(&ioapic_chip), pin)) as Arc<dyn IrqLine>))
                .collect(),
        };
        bus.add_mmio(HPET_BASE, HPET_LEN, Arc::new(Hpet::new(Arc::clone(&clock), Arc::clone(&queue), hpet_irqs)))?;

        let stop_reset = stop.clone();
        let reset = ResetControl::new(Box::new(move || stop_reset.request(StopReason::Reset)));
        bus.add_pio(SYSTEM_CONTROL_A_PORT, 1, Arc::new(reset.system_control_a_port()))?;

        let uart = Arc::new(Serial16550::new_with_irq(io.serial, isa(4)));
        bus.add_pio(COM1_BASE, COM1_LEN, Arc::clone(&uart) as Arc<dyn PioDevice>)?;
        let com2_bridge = match &storage.com2 {
            Some(spec) => {
                let (com2_uart, bridge) = SerialBridge::open(spec, isa(COM2_IRQ)).map_err(Error::Io)?;
                bus.add_pio(COM2_BASE, COM1_LEN, com2_uart as Arc<dyn PioDevice>)?;
                Some(bridge)
            }
            None => None,
        };
        bus.add_pio(DEBUGCON_PORT, 1, Arc::new(DebugCon::new(io.debugcon)))?;

        // Intel 8042 PS/2 keyboard (IRQ 1) and aux mouse (IRQ 12) controller.
        let stop_ps2_reset = stop.clone();
        let ps2 = I8042::new(
            isa(1),
            isa(12),
            Box::new(move || stop_ps2_reset.request(StopReason::Reset)),
        );
        bus.add_pio(I8042_DATA_PORT, 1, ps2.data_port())?;
        bus.add_pio(I8042_CMD_PORT, 1, ps2.command_port())?;

        // PCI: configuration mechanism #1, the Q35 host bridge, Bochs display,
        // xHCI controller (with USB HID tablet), optional NVMe + ICH9 AHCI, and
        // the ICH9 LPC bridge.
        let root = PciRoot::new();
        root.map_config_ports_with_reset(&bus, Arc::new(reset.rst_cnt_port()))?;
        let mch = Q35Mch::new(Arc::clone(&bus), &root, layout.low_ram.len)?;
        let mapper: Arc<dyn GuestMemoryMapper> = Arc::new(VmMapper(Arc::downgrade(&vm)));
        let display = BochsDisplay::new(
            Arc::clone(&bus),
            &root,
            BOCHS_PCI_ADDRESS,
            mapper,
            BOCHS_DEFAULT_VRAM_SIZE,
            1280,
            800,
        )?;
        let ram: Arc<dyn GuestRam> = memory.clone();
        let msi_sink: MsiSink = Arc::new({
            let vm_weak = Arc::downgrade(&vm);
            move |req: &InterruptRequest| deliver(&vm_weak, req)
        });
        // PCI slot 2 INTA -> GSI 16 + ((2 + 0) % 8) = 18 (matches DSDT _PRT), plus 64-bit MSI.
        let xhci_irq: Arc<dyn IrqLine> = Arc::new(ChipLine::new(Arc::clone(&ioapic_chip), 18));
        let xhci = Xhci::new(
            Arc::clone(&bus),
            &root,
            XHCI_PCI_ADDRESS,
            Arc::clone(&ram),
            xhci_irq,
            Some(Arc::clone(&msi_sink)),
        )?;
        let tablet = UsbTablet::new();
        xhci.attach_device(1, Arc::clone(&tablet) as Arc<dyn usb::UsbDevice>);
        for dev in storage.usb_devices {
            let speed = dev.speed();
            if xhci.attach_auto(dev).is_none() {
                return Err(Error::InvalidConfig(format!(
                    "no free xHCI root hub port available for {speed:?}-speed USB device"
                )));
            }
        }

        // Optional TPM 2.0 CRB device at 0xFED4_0000..0xFED4_5000.
        if cfg.tpm {
            bus.add_mmio(TPM_CRB_BASE, TPM_CRB_LEN, Arc::new(TpmCrb::with_soft_tpm()))?;
        }

        // Optional Hyper-V enlightenments (Reference TSC page, SynIC/STIMERs, Crash MSRs).
        let hyperv = if cfg.hyperv {
            let tsc_freq_hz = vm.tsc_frequency_hz().unwrap_or(2_500_000_000);
            let vm_for_tsc = Arc::downgrade(&vm);
            let read_tsc: devices::hyperv::TscReadFn =
                Arc::new(move |vcpu: u32| vm_for_tsc.upgrade().and_then(|v| v.vcpu_tsc(vcpu)));
            Some(HyperV::new(
                cfg.vcpus,
                tsc_freq_hz,
                devices::hyperv::DEFAULT_APIC_FREQ_HZ,
                Arc::clone(&ram),
                Arc::clone(&clock),
                Arc::clone(&queue),
                Arc::clone(&msi_sink),
                Some(read_tsc),
            ))
        } else {
            None
        };

        // Optional NVMe controller at 00:03.0 (INTA -> GSI 16 + ((3 + 0) % 8) = 19, plus 64-bit MSI).
        let nvme = match storage.disk {
            Some(disk) => {
                let nvme_irq: Arc<dyn IrqLine> = Arc::new(ChipLine::new(Arc::clone(&ioapic_chip), 19));
                Some(Nvme::new(
                    Arc::clone(&bus),
                    &root,
                    NVME_PCI_ADDRESS,
                    Arc::clone(&ram),
                    nvme_irq,
                    Some(Arc::clone(&msi_sink)),
                    disk,
                )?)
            }
            None => None,
        };

        // Optional Intel 82574L e1000e NIC at 00:04.0 (INTA -> GSI 16 + ((4 + 0) % 8) = 20, plus 64-bit MSI).
        let e1000e = if storage.net {
            let nic_irq: Arc<dyn IrqLine> = Arc::new(ChipLine::new(Arc::clone(&ioapic_chip), 20));
            Some(
                E1000e::new_nat(
                    Arc::clone(&bus),
                    &root,
                    E1000E_PCI_ADDRESS,
                    Arc::clone(&ram),
                    nic_irq,
                    Some(Arc::clone(&msi_sink)),
                    storage.forwards.clone(),
                )
                .map_err(Error::Io)?,
            )
        } else {
            None
        };

        // Optional Intel ICH9 HDA audio controller at 00:05.0 (INTA -> GSI 16 + ((5 + 0) % 8) = 21, plus 64-bit MSI).
        let hda = if storage.audio {
            let hda_irq: Arc<dyn IrqLine> = Arc::new(ChipLine::new(Arc::clone(&ioapic_chip), 21));
            Some(IntelHda::new(
                Arc::clone(&bus),
                &root,
                HDA_PCI_ADDRESS,
                Arc::clone(&ram),
                Arc::clone(&clock),
                hda_irq,
                Some(Arc::clone(&msi_sink)),
            )?)
        } else {
            None
        };

        // Optional ICH9 AHCI SATA controller at 00:1F.2 (INTA -> GSI 16 + ((31 + 0) % 8) = 23, plus 64-bit MSI).
        let ahci = if storage.cdrom.is_some() || storage.attach_ahci {
            let ahci_irq: Arc<dyn IrqLine> = Arc::new(ChipLine::new(Arc::clone(&ioapic_chip), 23));
            Some(Ahci::new(
                Arc::clone(&bus),
                &root,
                AHCI_PCI_ADDRESS,
                Arc::clone(&ram),
                ahci_irq,
                Some(Arc::clone(&msi_sink)),
                storage.cdrom,
            )?)
        } else {
            None
        };

        Ich9Lpc::new(Arc::clone(&bus), &root, Arc::clone(&pm) as Arc<dyn PioDevice>)?;

        // fw_cfg: memory map, ACPI tables and CPU counts.
        let mut fw = FwCfgBuilder::new();
        fw.add_file("etc/e820", layout.e820())?;
        AcpiTables::build(&AcpiConfig {
            vcpus: cfg.vcpus,
            layout,
            tpm: cfg.tpm,
            com2: storage.com2.is_some(),
        })?
        .add_to_fw_cfg(&mut fw)?;
        fw.add_bytes(FW_KEY_NB_CPUS, (cfg.vcpus as u16).to_le_bytes().to_vec())?;
        fw.add_bytes(FW_KEY_MAX_CPUS, (cfg.vcpus as u16).to_le_bytes().to_vec())?;
        fw.add_file("bootorder", Vec::new())?;
        fw.add_file("etc/boot-fail-wait", 0u32.to_le_bytes().to_vec())?;
        bus.add_pio(FW_CFG_BASE, FW_CFG_LEN, Arc::new(fw.build(ram)))?;

        Ok(Self {
            _nvme: nvme,
            ahci,
            xhci,
            _e1000e: e1000e,
            _hda: hda,
            _com2_bridge: com2_bridge,
            vm,
            memory,
            bus,
            pic,
            ioapic,
            mch,
            uart,
            display,
            ps2,
            tablet,
            hyperv,
            acpi_pm: pm,
            _timers: timers,
            stats: Arc::new(ExitStats::new(cfg.vcpus as usize)),
            layout,
            stop,
            events,
            started: false,
        })
    }

    /// The memory map this machine was built from.
    pub fn layout(&self) -> &MemoryLayout {
        &self.layout
    }

    /// Guest RAM, read-only view for inspection between runs.
    pub fn memory(&self) -> &GuestMemory {
        &self.memory
    }

    /// The device bus.
    pub fn bus(&self) -> &Bus {
        &self.bus
    }

    /// Exit statistics, per vCPU and in total. Shareable with UI threads while
    /// the machine runs and valid after `run` as well.
    pub fn stats(&self) -> &Arc<ExitStats> {
        &self.stats
    }

    /// The Bochs linear framebuffer display adapter (`00:01.0`).
    pub fn display(&self) -> &Arc<BochsDisplay> {
        &self.display
    }

    /// The Intel 8042 PS/2 keyboard and mouse controller (`0x60`/`0x64`).
    pub fn ps2(&self) -> &Arc<I8042> {
        &self.ps2
    }

    /// The USB HID absolute pointer tablet attached to xHCI port 1.
    pub fn tablet(&self) -> &Arc<UsbTablet> {
        &self.tablet
    }

    /// The xHCI USB 3.0 host controller (`00:02.0`).
    pub fn xhci(&self) -> &Arc<Xhci> {
        &self.xhci
    }

    /// Hot-plug a USB device onto the first free xHCI root hub port matching its
    /// speed. Returns the 1-based port number on success, or `None` if all matching
    /// ports are occupied.
    pub fn attach_usb(&self, device: Arc<dyn usb::UsbDevice>) -> Option<u8> {
        self.xhci.attach_auto(device)
    }

    /// Hot-unplug a USB device from the given 1-based xHCI root hub port.
    /// Returns `true` if a device was detached.
    pub fn detach_usb(&self, port_1based: u8) -> bool {
        self.xhci.detach_device(port_1based)
    }

    /// The COM1 UART, for pushing host input bytes into the guest's receive queue.
    pub fn serial(&self) -> &Arc<Serial16550> {
        &self.uart
    }

    /// The ICH9 AHCI ATAPI controller (`00:1F.2`), if attached.
    pub fn ahci(&self) -> Option<&Arc<Ahci>> {
        self.ahci.as_ref()
    }

    /// Press the guest's ACPI power button. An ACPI-aware guest treats this as a clean
    /// shutdown request; the guest decides whether to act on it.
    pub fn press_power_button(&self) {
        self.acpi_pm.press_power_button();
    }

    /// Shared handle to the ACPI PM block, so another thread (the IPC server) can press the
    /// power button while this machine runs.
    pub fn power_button(&self) -> Arc<AcpiPm> {
        Arc::clone(&self.acpi_pm)
    }

    /// Runtime control of the NIC's port forwards, or `None` if the machine has no NAT NIC.
    pub fn net_control(&self) -> Option<NetControl> {
        self._e1000e.as_ref().and_then(|nic| nic.net_control())
    }

    /// Hot-swap the ISO/CD-ROM medium in the AHCI ATAPI drive (`None` ejects).
    /// Returns `false` if this machine was started without an AHCI drive.
    pub fn swap_iso(&self, cdrom: Option<Arc<dyn BlockBackend>>) -> bool {
        match &self.ahci {
            Some(ahci) => {
                ahci.swap_cdrom(cdrom);
                true
            }
            None => false,
        }
    }

    /// The PCIe ECAM window currently mapped by the Q35 host bridge, if `PCIEXBAR`
    /// is enabled.
    pub fn ecam_span(&self) -> Option<devices::pci::Span> {
        self.mch.ecam_span()
    }

    /// Snapshot the current contents of the OVMF variable store (NVRAM) so a
    /// caller can persist UEFI boot entries across reboots.
    pub fn firmware_vars(&self) -> Vec<u8> {
        let len = self.layout.firmware_vars.len as usize;
        let mut buf = vec![0u8; len];
        let _ = GuestMemory::read(&self.memory, self.layout.firmware_vars.base, &mut buf);
        buf
    }

    /// Run until a stop is requested or `timeout` elapses (`None` waits
    /// indefinitely until a stop event arrives). Every vCPU starts at once:
    /// vCPU 0 at the architectural reset state, the others waiting for SIPI.
    ///
    /// Stops are processed here: on the first stop event every vCPU is cancelled and
    /// the cancel is repeated until each one has exited. Returns once all vCPU
    /// threads have finished.
    pub fn run(&mut self, timeout: Option<Duration>) -> Result<PcOutcome> {
        if self.started {
            return Err(Error::InvalidConfig("a PC machine runs only once; build a new one to boot again".into()));
        }
        self.started = true;
        let started = Instant::now();
        let count = self.layout.vcpus;
        let mut vcpus = Vec::with_capacity(count as usize);
        for index in 0..count {
            vcpus.push(self.vm.create_vcpu(index)?);
        }

        let stop_flag = AtomicBool::new(false);
        let ctx = RunCtx {
            memory: &self.memory,
            rom: self.layout.firmware_code.base..self.layout.firmware_code.end(),
            bus: &self.bus,
            pic: &self.pic,
            ioapic: &self.ioapic,
            hyperv: self.hyperv.as_ref(),
            stats: &self.stats,
            stop: &stop_flag,
            handle: self.stop.clone(),
        };
        let vm: &H::Vm = &self.vm;
        let events = &self.events.0;

        let mut reason: Option<StopReason> = None;
        let mut reports: Vec<Option<VcpuReport>> = vec![None; count as usize];
        let mut finished = 0usize;
        let deadline = timeout.and_then(|t| started.checked_add(t));

        thread::scope(|scope| {
            for (index, vcpu) in vcpus.into_iter().enumerate() {
                let ctx = &ctx;
                scope.spawn(move || vcpu_thread(index as u32, vcpu, ctx));
            }
            while finished < reports.len() {
                let event = match (reason.as_ref(), deadline) {
                    (None, None) => events.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                    (Some(_), _) => events.recv_timeout(RUN_POLL),
                    (None, Some(dl)) => {
                        events.recv_timeout(dl.saturating_duration_since(Instant::now()).min(RUN_POLL))
                    }
                };
                match event {
                    Ok(Event::Stop(r)) => {
                        reason.get_or_insert(r);
                    }
                    Ok(Event::VcpuDone(report)) => {
                        let slot = report.index as usize;
                        reports[slot] = Some(*report);
                        finished += 1;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    // `self.stop` keeps a sender alive, so the channel cannot disconnect.
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                if reason.is_none()
                    && let Some(dl) = deadline
                    && Instant::now() >= dl
                {
                    reason = Some(StopReason::Timeout);
                }
                if reason.is_some() {
                    stop_flag.store(true, Ordering::Release);
                    for (index, report) in reports.iter().enumerate() {
                        if report.is_none()
                            && let Err(e) = vm.cancel_vcpu(index as u32)
                        {
                            log::warn!("cancel_vcpu({index}) while stopping: {e}");
                        }
                    }
                }
            }
        });

        let reason = reason.unwrap_or_else(|| StopReason::Failed("vCPUs stopped without a reason".into()));
        Ok(PcOutcome {
            reason,
            elapsed: started.elapsed(),
            vcpus: reports.into_iter().flatten().collect(),
        })
    }
}

/// Everything a vCPU thread shares with the others. All parts are `Sync`.
struct RunCtx<'a> {
    memory: &'a GuestMemory,
    /// Firmware image range, read-only.
    rom: std::ops::Range<u64>,
    bus: &'a Bus,
    pic: &'a Pic,
    ioapic: &'a IoApic,
    hyperv: Option<&'a Arc<HyperV>>,
    stats: &'a ExitStats,
    stop: &'a AtomicBool,
    handle: StopHandle,
}

/// One vCPU's thread: set the reset state (vCPU 0 only), run the exit loop, then
/// report the final state. A triple fault asks for a reset; an error stops the machine.
fn vcpu_thread<V: Vcpu>(index: u32, mut vcpu: V, ctx: &RunCtx<'_>) {
    let result = run_vcpu(index, &mut vcpu, ctx);
    let regs = vcpu.get_regs().unwrap_or_default();
    let sregs = vcpu.get_sregs().unwrap_or_default();
    let (last_exit, error) = match result {
        Ok(exit) => (Some(exit), None),
        Err(msg) => (None, Some(msg)),
    };
    match (&error, last_exit) {
        (Some(msg), _) => ctx.handle.request(StopReason::Failed(msg.clone())),
        (None, Some(VcpuExit::Shutdown)) => {
            log::info!("vCPU {index} shut down (triple fault); resetting");
            ctx.handle.request(StopReason::Reset);
        }
        _ => {}
    }
    ctx.handle.send(Event::VcpuDone(Box::new(VcpuReport { index, last_exit, error, regs, sregs })));
}

/// Reset state for the BSP, then the exit loop. Returns the last exit.
fn run_vcpu<V: Vcpu>(index: u32, vcpu: &mut V, ctx: &RunCtx<'_>) -> std::result::Result<VcpuExit, String> {
    if index == 0 {
        let (regs, sregs) = hv::x86_reset_state(host_cpu_signature());
        vcpu.set_sregs(&sregs).map_err(|e| format!("vCPU 0 reset state: {e}"))?;
        vcpu.set_regs(&regs).map_err(|e| format!("vCPU 0 reset state: {e}"))?;
    }
    exit_loop(index, vcpu, ctx)
}

/// The vCPU loop. Completes port I/O, MMIO, CPUID and MSR exits in the backend;
/// routes EOIs to the IOAPIC; and, on vCPU 0, moves a pending 8259 interrupt in
/// with ExtINT. Returns when the stop flag is set (after the exit that observed it),
/// or on a shutdown or error.
fn exit_loop<V: Vcpu>(index: u32, vcpu: &mut V, ctx: &RunCtx<'_>) -> std::result::Result<VcpuExit, String> {
    let counters = ctx.stats.vcpu(index as usize);
    let io = Timed { bus: ctx.bus, memory: ctx.memory, rom: ctx.rom.clone(), hyperv: ctx.hyperv, counters };
    let mut prev_end = Instant::now();
    loop {
        let start = Instant::now();
        counters.add_outside(start.saturating_duration_since(prev_end));
        let exit = vcpu.run(&io).map_err(|e| format!("vCPU {index}: {e}"))?;
        let end = Instant::now();
        counters.add_run(end.saturating_duration_since(start));
        counters.record_exit(&exit);
        prev_end = end;

        match exit {
            VcpuExit::ApicEoi(vector) => ctx.ioapic.end_of_interrupt(vector),
            VcpuExit::Shutdown => return Ok(exit),
            // With the emulated local APIC, HLT does not exit. A Halt exit means
            // the backend is not doing that, so the machine cannot make progress.
            VcpuExit::Halt | VcpuExit::Other(_) => {
                return Err(format!("vCPU {index}: unexpected exit {exit}"));
            }
            VcpuExit::PortIo
            | VcpuExit::Mmio
            | VcpuExit::MsrAccess(_)
            | VcpuExit::Cpuid(_)
            | VcpuExit::InterruptWindow
            | VcpuExit::Canceled => {}
        }

        if ctx.stop.load(Ordering::Acquire) {
            return Ok(exit);
        }
        if index == 0 && ctx.pic.output() && vcpu.ready_for_extint().map_err(|e| format!("ExtINT: {e}"))? {
            let vector = ctx.pic.acknowledge();
            vcpu.inject_extint(vector).map_err(|e| format!("ExtINT {vector:#x}: {e}"))?;
        }
    }
}

/// The 8259 output went high: cancel vCPU 0 so its loop can inject. Never blocks.
fn kick_vcpu0<V: Vm>(vm: &Weak<V>) {
    if let Some(vm) = vm.upgrade()
        && let Err(e) = vm.cancel_vcpu(0)
    {
        log::warn!("cancel_vcpu(0) on PIC interrupt: {e}");
    }
}

/// Deliver an IOAPIC interrupt message to the local APICs.
fn deliver<V: Vm>(vm: &Weak<V>, req: &InterruptRequest) {
    if let Some(vm) = vm.upgrade()
        && let Err(e) = vm.request_interrupt(req)
    {
        log::warn!("IOAPIC delivery of vector {:#x}: {e}", req.vector);
    }
}

/// An ISA interrupt line: PIC pin `irq` and IOAPIC pin `irq`, except IRQ0 which goes
/// to IOAPIC pin 2 (QEMU's Q35 wiring). IRQ2 is the cascade and is not wired.
fn isa_line(pic: &Arc<dyn IrqChip>, ioapic: &Arc<dyn IrqChip>, irq: u8) -> Arc<dyn IrqLine> {
    if irq == 2 {
        return Arc::new(NullLine);
    }
    let gsi = if irq == 0 { 2 } else { u32::from(irq) };
    Arc::new(SplitLine(vec![
        Arc::new(ChipLine::new(Arc::clone(pic), u32::from(irq))),
        Arc::new(ChipLine::new(Arc::clone(ioapic), gsi)),
    ]))
}

/// The host's CPUID.1:EAX, which the BSP's reset state uses as its signature.
#[cfg(target_arch = "x86_64")]
fn host_cpu_signature() -> u32 {
    std::arch::x86_64::__cpuid(1).eax
}

#[cfg(not(target_arch = "x86_64"))]
fn host_cpu_signature() -> u32 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_requests_from_clones_arrive_in_order() {
        let (handle, events) = stop_channel();
        handle.request(StopReason::Reset);
        handle.clone().request(StopReason::Requested);
        let mut seen = Vec::new();
        while let Ok(Event::Stop(r)) = events.0.try_recv() {
            seen.push(r);
        }
        // `run` keeps only the first of these (`Option::get_or_insert`).
        assert_eq!(seen, [StopReason::Reset, StopReason::Requested]);
    }

    #[test]
    fn isa_irq0_goes_to_ioapic_pin_2_and_irq2_is_not_wired() {
        struct Chip(std::sync::Mutex<Vec<(u32, bool)>>);
        impl IrqChip for Chip {
            fn set_irq(&self, pin: u32, asserted: bool) {
                self.0.lock().unwrap().push((pin, asserted));
            }
        }
        let pic = Arc::new(Chip(Default::default()));
        let ioapic = Arc::new(Chip(Default::default()));
        let pic_dyn: Arc<dyn IrqChip> = pic.clone();
        let ioapic_dyn: Arc<dyn IrqChip> = ioapic.clone();

        isa_line(&pic_dyn, &ioapic_dyn, 0).set_level(true);
        isa_line(&pic_dyn, &ioapic_dyn, 9).set_level(true);
        isa_line(&pic_dyn, &ioapic_dyn, 2).set_level(true);
        assert_eq!(*pic.0.lock().unwrap(), [(0, true), (9, true)]);
        assert_eq!(*ioapic.0.lock().unwrap(), [(2, true), (9, true)]);
    }

    struct FakeHv;
    struct FakeVm {
        canceled: Arc<AtomicBool>,
    }
    struct FakeVcpu {
        canceled: Arc<AtomicBool>,
    }

    impl Hypervisor for FakeHv {
        type Vm = FakeVm;
        fn is_available() -> bool {
            true
        }
        fn create_vm(&self, _cfg: &VmConfig) -> hv::Result<FakeVm> {
            Ok(FakeVm { canceled: Arc::new(AtomicBool::new(false)) })
        }
    }

    impl Vm for FakeVm {
        type Vcpu = FakeVcpu;
        unsafe fn map_memory(&self, _: hv::Gpa, _: *mut u8, _: u64, _: MemFlags) -> hv::Result<()> {
            Ok(())
        }
        fn unmap_memory(&self, _: hv::Gpa, _: u64) -> hv::Result<()> {
            Ok(())
        }
        fn create_vcpu(&self, _: u32) -> hv::Result<FakeVcpu> {
            Ok(FakeVcpu { canceled: Arc::clone(&self.canceled) })
        }
        fn cancel_vcpu(&self, _: u32) -> hv::Result<()> {
            self.canceled.store(true, Ordering::Release);
            Ok(())
        }
        fn query_dirty(&self, _: hv::Gpa, _: u64, _: &mut [u64]) -> hv::Result<()> {
            Ok(())
        }
    }

    impl Vcpu for FakeVcpu {
        fn index(&self) -> u32 {
            0
        }
        fn run(&mut self, _: &dyn hv::IoHandler) -> hv::Result<VcpuExit> {
            while !self.canceled.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(2));
            }
            Ok(VcpuExit::Canceled)
        }
        fn get_regs(&self) -> hv::Result<StandardRegs> {
            Ok(StandardRegs::default())
        }
        fn set_regs(&mut self, _: &StandardRegs) -> hv::Result<()> {
            Ok(())
        }
        fn get_sregs(&self) -> hv::Result<SpecialRegs> {
            Ok(SpecialRegs::default())
        }
        fn set_sregs(&mut self, _: &SpecialRegs) -> hv::Result<()> {
            Ok(())
        }
    }

    fn fake_pc() -> (PcMachine<FakeHv>, StopHandle) {
        let fw = Firmware { code: vec![0; 4096], vars: vec![0; 4096] };
        let cfg = PcConfig { ram_bytes: 16 << 20, vcpus: 1, large_pages: false, hyperv: true, tpm: true };
        let io = PcIo { serial: Box::new(io::sink()), debugcon: Box::new(io::sink()) };
        let (stop, events) = stop_channel();
        let pc = PcMachine::new(&FakeHv, cfg, &fw, io, stop.clone(), events).unwrap();
        (pc, stop)
    }

    #[test]
    fn ioapic_is_mapped_on_mmio_bus() {
        use hv::IoHandler;
        let (pc, _stop) = fake_pc();

        // Select IOAPIC VER register (index 1) at +0x00 and read it from +0x10.
        pc.bus().mmio_write(IOAPIC_BASE, &1u32.to_le_bytes());
        let mut ver = [0u8; 4];
        pc.bus().mmio_read(IOAPIC_BASE + 0x10, &mut ver);
        assert_eq!(u32::from_le_bytes(ver), 0x0017_0020);
    }

    #[test]
    fn ecam_span_reflects_q35_pciexbar() {
        use hv::IoHandler;
        let (pc, _stop) = fake_pc();
        assert_eq!(pc.ecam_span(), None);

        // Select 00:00.0 offset 0x60 (PCIEXBAR) via 0xCF8 and enable 256 MiB ECAM at 0xE000_0000.
        let addr = 0x8000_0000u32 | 0x60;
        pc.bus().pio_write(0xCF8, &addr.to_le_bytes());
        pc.bus().pio_write(0xCFC, &0xE000_0001u32.to_le_bytes());
        assert_eq!(
            pc.ecam_span(),
            Some(devices::pci::Span { base: 0xE000_0000, len: 0x1000_0000 })
        );
    }

    #[test]
    fn run_without_timeout_stops_cleanly_on_request() {
        let (mut pc, stop) = fake_pc();
        let requester = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            stop.request(StopReason::Requested);
        });
        let outcome = pc.run(None).unwrap();
        requester.join().unwrap();
        assert_eq!(outcome.reason, StopReason::Requested);
        assert_eq!(outcome.vcpus.len(), 1);
    }
}
