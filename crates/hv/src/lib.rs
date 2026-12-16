//! Hypervisor abstraction.
//!
//! Every backend (WHPX on Windows now, KVM on Linux later) implements
//! [`Hypervisor`], [`Vm`] and [`Vcpu`]. The rest of the VMM only talks to these
//! traits.
//!
//! Design rules (see PLAN.md §2 "Responsiveness"):
//! - Port I/O and MMIO are completed *inside* [`Vcpu::run`] by calling the
//!   [`IoHandler`] synchronously; `run` then returns the exit kind so the caller
//!   can count it. Handlers must be fast and must never block on slow I/O.
//! - Guest RAM is host memory mapped into the guest ([`Vm::map_memory`]); it is
//!   never trapped.
//! - Any thread can kick a running vCPU out with [`Vm::cancel_vcpu`].

use std::fmt;

#[cfg(windows)]
pub mod whpx;
pub mod kvm;

/// Guest physical address.
pub type Gpa = u64;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("hypervisor not available: {0}")]
    Unavailable(String),
    /// A platform API call failed. `code` is the raw OS/HRESULT code.
    #[error("{call} failed with code {code:#x}")]
    Api { call: &'static str, code: i64 },
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Access permissions for a guest memory mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemFlags {
    pub read: bool,
    pub write: bool,
    pub exec: bool,
    /// Ask the hypervisor to track writes to this range so dirty pages can be
    /// queried (used for the display framebuffer).
    pub track_dirty: bool,
}

impl MemFlags {
    pub const RWX: MemFlags = MemFlags { read: true, write: true, exec: true, track_dirty: false };
    pub const RX: MemFlags = MemFlags { read: true, write: false, exec: true, track_dirty: false };
}

/// Partition-wide settings.
#[derive(Clone, Debug, Default)]
pub struct VmConfig {
    pub vcpu_count: u32,
    /// Emulate each vCPU's local APIC (xAPIC, MMIO at 0xFEE0_0000) inside the
    /// hypervisor. Required for [`Vm::request_interrupt`]. Keeps APIC timer,
    /// EOI and IPI traffic off the VMM (PLAN.md §2).
    pub local_apic: bool,
    /// CPUID leaves to intercept and route to [`IoHandler::cpuid`]. Leaves not
    /// listed here execute natively in the hypervisor with zero VM exits.
    pub cpuid_exits: Vec<u32>,
    /// Intercept unhandled/synthetic MSR accesses (such as Hyper-V MSRs
    /// `0x4000_0000..=0x4000_00FF`) and route them to [`IoHandler::msr_read`] /
    /// [`IoHandler::msr_write`]. Architectural MSRs handled by the hypervisor
    /// (`APIC_BASE`, `TSC`, `EFER`, etc.) do not exit.
    pub msr_exits: bool,
}

/// APIC interrupt delivery mode (Intel SDM vol. 3 §10.6 / IOAPIC redirection
/// entry / MSI data register).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeliveryMode {
    Fixed,
    LowestPriority,
    Smi,
    Nmi,
    Init,
    StartupIpi,
    /// Legacy 8259 interrupt; use [`Vcpu::inject_extint`] instead.
    ExtInt,
}

/// An interrupt message for the in-hypervisor local APIC(s), as produced by an
/// IOAPIC redirection entry or a PCI MSI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InterruptRequest {
    pub vector: u8,
    pub delivery: DeliveryMode,
    /// Destination APIC ID (physical mode) or logical destination mask.
    pub destination: u32,
    pub logical_destination: bool,
    /// Level-triggered interrupts produce a [`VcpuExit::ApicEoi`] when the
    /// guest EOIs them, so the source (IOAPIC) can re-check the line.
    pub level_triggered: bool,
}

/// A segment register in the form the hardware caches it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Segment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    /// Access-rights bits in VMX/WHPX layout:
    /// bits 0-3 type, 4 S, 5-6 DPL, 7 P, 12 AVL, 13 L, 14 D/B, 15 G.
    pub attributes: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DescriptorTable {
    pub base: u64,
    pub limit: u16,
}

/// General-purpose registers, RIP and RFLAGS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StandardRegs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}

/// Segment, descriptor-table and control registers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpecialRegs {
    pub cs: Segment,
    pub ds: Segment,
    pub es: Segment,
    pub fs: Segment,
    pub gs: Segment,
    pub ss: Segment,
    pub tr: Segment,
    pub ldt: Segment,
    pub gdt: DescriptorTable,
    pub idt: DescriptorTable,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub efer: u64,
}

/// Device callbacks used by [`Vcpu::run`] to complete guest port I/O and MMIO.
///
/// Shared by all vCPU threads, hence `&self` + `Sync`: devices use interior
/// mutability. `data.len()` is the access size: normally 1, 2, 4 or 8 bytes,
/// but implementations must accept any length >= 1.
///
/// Handlers must not panic: they are called from inside the backend's C
/// callbacks (WHPX emulator), and unwinding through those aborts the process.
pub trait IoHandler: Sync {
    fn pio_read(&self, port: u16, data: &mut [u8]);
    fn pio_write(&self, port: u16, data: &[u8]);
    fn mmio_read(&self, gpa: Gpa, data: &mut [u8]);
    fn mmio_write(&self, gpa: Gpa, data: &[u8]);

    /// Handle an intercepted `CPUID` instruction on `vcpu`. `regs` enters with
    /// the hypervisor's default `[eax, ebx, ecx, edx]` and may be patched or
    /// replaced in place.
    fn cpuid(&self, _vcpu: u32, _leaf: u32, _subleaf: u32, _regs: &mut [u32; 4]) {}

    /// Handle an intercepted `RDMSR` on `vcpu`. Returning `None` yields `0`.
    fn msr_read(&self, _vcpu: u32, _msr: u32) -> Option<u64> {
        None
    }

    /// Handle an intercepted `WRMSR` on `vcpu`. Returns `true` if recognized.
    fn msr_write(&self, _vcpu: u32, _msr: u32, _val: u64) -> bool {
        false
    }
}

/// Why [`Vcpu::run`] returned. Port I/O and MMIO have already been completed
/// by the time they are reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VcpuExit {
    PortIo,
    Mmio,
    /// The guest executed HLT. Only reported when the local APIC is *not*
    /// emulated by the hypervisor; re-entering `run` then returns `Halt`
    /// again immediately, so the VMM must wait for an interrupt source itself.
    /// With [`VmConfig::local_apic`], HLT never exits: the vCPU blocks inside
    /// `run` until an interrupt arrives or it is cancelled.
    Halt,
    /// Triple fault / shutdown / unrecoverable guest state.
    Shutdown,
    /// [`Vm::cancel_vcpu`] was called.
    Canceled,
    /// The guest is ready to take an interrupt (interrupt window).
    InterruptWindow,
    /// MSR access the backend did not handle; raw MSR index.
    MsrAccess(u32),
    /// CPUID the backend did not handle; raw leaf.
    Cpuid(u32),
    /// The guest EOI'd a level-triggered vector in its local APIC. The IOAPIC
    /// must clear Remote-IRR for redirection entries with this vector.
    ApicEoi(u8),
    /// Anything else; raw backend-specific exit reason.
    Other(u32),
}

impl VcpuExit {
    /// Stable short name, used as a key for exit statistics.
    pub fn name(&self) -> &'static str {
        match self {
            VcpuExit::PortIo => "port_io",
            VcpuExit::Mmio => "mmio",
            VcpuExit::Halt => "halt",
            VcpuExit::Shutdown => "shutdown",
            VcpuExit::Canceled => "canceled",
            VcpuExit::InterruptWindow => "interrupt_window",
            VcpuExit::MsrAccess(_) => "msr",
            VcpuExit::Cpuid(_) => "cpuid",
            VcpuExit::ApicEoi(_) => "apic_eoi",
            VcpuExit::Other(_) => "other",
        }
    }
}

impl fmt::Display for VcpuExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name())
    }
}

/// Entry point to a hypervisor backend.
pub trait Hypervisor {
    type Vm: Vm;

    /// Cheap check that the backend can run on this host (API present and
    /// hypervisor enabled). Never panics.
    fn is_available() -> bool
    where
        Self: Sized;

    fn create_vm(&self, config: &VmConfig) -> Result<Self::Vm>;
}

/// One guest partition. Shared between vCPU threads.
pub trait Vm: Send + Sync {
    type Vcpu: Vcpu;

    /// Map `size` bytes of host memory at `host` into the guest at `gpa`.
    ///
    /// # Safety
    /// `host..host+size` must stay valid and must not be freed until it is
    /// unmapped or the VM is dropped. `gpa`, `host` and `size` must be
    /// page-aligned (4 KiB).
    unsafe fn map_memory(&self, gpa: Gpa, host: *mut u8, size: u64, flags: MemFlags) -> Result<()>;

    fn unmap_memory(&self, gpa: Gpa, size: u64) -> Result<()>;

    /// Create vCPU `index` (0-based, `< VmConfig::vcpu_count`). The returned
    /// vCPU must only be run on one thread at a time.
    fn create_vcpu(&self, index: u32) -> Result<Self::Vcpu>;

    /// Force vCPU `index` out of [`Vcpu::run`] (it returns
    /// [`VcpuExit::Canceled`]). Callable from any thread.
    fn cancel_vcpu(&self, index: u32) -> Result<()>;

    /// For ranges mapped with `track_dirty`: fill `bitmap` (one bit per 4 KiB
    /// page, LSB first) with pages written since the last query and reset them.
    fn query_dirty(&self, gpa: Gpa, size: u64, bitmap: &mut [u64]) -> Result<()>;

    /// Deliver an interrupt message to the in-hypervisor local APIC(s).
    /// Callable from any thread (device threads, timers). Requires
    /// [`VmConfig::local_apic`]. A halted target vCPU is woken by the
    /// hypervisor; the VMM does not need to kick it.
    fn request_interrupt(&self, _req: &InterruptRequest) -> Result<()> {
        Err(Error::Other("request_interrupt not supported by this backend".into()))
    }

    /// Guest TSC frequency in Hz reported by the hypervisor, if known.
    fn tsc_frequency_hz(&self) -> Option<u64> {
        None
    }

    /// Read vCPU `index`'s current guest TSC counter, if supported.
    fn vcpu_tsc(&self, _index: u32) -> Option<u64> {
        None
    }
}

/// One virtual processor.
pub trait Vcpu: Send {
    fn index(&self) -> u32;

    /// Run the guest until the next exit. Port I/O and MMIO are completed via
    /// `io` before returning.
    fn run(&mut self, io: &dyn IoHandler) -> Result<VcpuExit>;

    fn get_regs(&self) -> Result<StandardRegs>;
    fn set_regs(&mut self, regs: &StandardRegs) -> Result<()>;
    fn get_sregs(&self) -> Result<SpecialRegs>;
    fn set_sregs(&mut self, sregs: &SpecialRegs) -> Result<()>;

    /// Legacy 8259 path, step 1. Returns true if an external interrupt can be
    /// injected right now (RFLAGS.IF=1, no interrupt shadow, no event already
    /// pending, and the local APIC — if emulated — accepts ExtINT on LINT0).
    /// If it returns false because of RFLAGS.IF / interrupt shadow / a pending
    /// event, the backend arms an interrupt-window notification so a later
    /// `run` returns [`VcpuExit::InterruptWindow`] as soon as injection becomes
    /// possible. If it returns false because the emulated LAPIC's LINT0 is
    /// masked or not in ExtINT mode, no window is armed (the guest is not
    /// accepting 8259 interrupts at all).
    ///
    /// Only acknowledge the PIC (INTA) after this returns true.
    fn ready_for_extint(&mut self) -> Result<bool> {
        Err(Error::Other("ExtINT not supported by this backend".into()))
    }

    /// Legacy 8259 path, step 2: inject `vector` (from the PIC's INTA) as an
    /// external interrupt, delivered on the next `run`. Only valid right after
    /// [`Vcpu::ready_for_extint`] returned true. Must be called on the vCPU's
    /// own thread between runs: a vCPU blocked in `run` (e.g. halted with an
    /// emulated APIC) must first be kicked out with [`Vm::cancel_vcpu`].
    fn inject_extint(&mut self, _vector: u8) -> Result<()> {
        Err(Error::Other("ExtINT not supported by this backend".into()))
    }
}

/// Architectural x86 power-on/reset register state (Intel SDM vol. 3 §9.1.1)
/// for the bootstrap processor: CS selector 0xF000 with base 0xFFFF_0000,
/// RIP 0xFFF0, CR0 0x6000_0010, RFLAGS 0x2, RDX = CPU signature
/// (`cpu_signature`, usually CPUID.1:EAX), other segments base 0 / limit
/// 0xFFFF, GDTR/IDTR limit 0xFFFF.
pub fn x86_reset_state(cpu_signature: u32) -> (StandardRegs, SpecialRegs) {
    let data = Segment { base: 0, limit: 0xffff, selector: 0, attributes: 0x93 };
    let cs = Segment { base: 0xffff_0000, limit: 0xffff, selector: 0xf000, attributes: 0x9b };
    let regs = StandardRegs { rip: 0xfff0, rflags: 0x2, rdx: u64::from(cpu_signature), ..Default::default() };
    let sregs = SpecialRegs {
        cs,
        ds: data,
        es: data,
        fs: data,
        gs: data,
        ss: data,
        // 32-bit busy TSS / LDT, present (attributes per VMX layout).
        tr: Segment { base: 0, limit: 0xffff, selector: 0, attributes: 0x8b },
        ldt: Segment { base: 0, limit: 0xffff, selector: 0, attributes: 0x82 },
        gdt: DescriptorTable { base: 0, limit: 0xffff },
        idt: DescriptorTable { base: 0, limit: 0xffff },
        cr0: 0x6000_0010,
        ..Default::default()
    };
    (regs, sregs)
}

/// Real-mode segment helper: `selector << 4` base, 64 KiB limit, present
/// read/write data (or execute/read code when `code` is true).
pub fn real_mode_segment(selector: u16, code: bool) -> Segment {
    Segment {
        base: (selector as u64) << 4,
        limit: 0xffff,
        selector,
        // P=1, S=1, type = 0xB (code, exec/read, accessed) or 0x3 (data, r/w, accessed)
        attributes: if code { 0x9b } else { 0x93 },
    }
}
