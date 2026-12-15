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
#[derive(Clone, Debug)]
pub struct VmConfig {
    pub vcpu_count: u32,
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
}

/// Why [`Vcpu::run`] returned. Port I/O and MMIO have already been completed
/// by the time they are reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VcpuExit {
    PortIo,
    Mmio,
    /// The guest executed HLT with interrupts disabled or nothing pending.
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
