//! One WHPX virtual processor: the run loop and exit mapping, register access, and
//! the per-vCPU instruction emulator that completes port I/O and MMIO.

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::Arc;

use log::{debug, warn};
use windows::Win32::Foundation::E_INVALIDARG;
use windows::Win32::System::Hypervisor::{
    WHV_EMULATOR_CALLBACKS, WHV_EMULATOR_IO_ACCESS_INFO, WHV_EMULATOR_MEMORY_ACCESS_INFO,
    WHV_EMULATOR_STATUS, WHV_PARTITION_HANDLE, WHV_REGISTER_NAME, WHV_REGISTER_VALUE,
    WHV_RUN_VP_EXIT_CONTEXT, WHV_RUN_VP_EXIT_REASON, WHV_TRANSLATE_GVA_FLAGS,
    WHV_TRANSLATE_GVA_RESULT, WHV_TRANSLATE_GVA_RESULT_CODE, WHV_VP_EXIT_CONTEXT,
    WHvRunVpExitReasonCanceled, WHvRunVpExitReasonInvalidVpRegisterValue,
    WHvRunVpExitReasonMemoryAccess, WHvRunVpExitReasonUnrecoverableException,
    WHvRunVpExitReasonX64Cpuid, WHvRunVpExitReasonX64Halt, WHvRunVpExitReasonX64InterruptWindow,
    WHvRunVpExitReasonX64IoPortAccess, WHvRunVpExitReasonX64MsrAccess, WHvX64RegisterRax,
    WHvX64RegisterRbx, WHvX64RegisterRcx, WHvX64RegisterRdx, WHvX64RegisterRip,
};
use windows::core::HRESULT;

use super::Partition;
use super::api::{Api, check, hr_code};
use super::convert::{self, RegValues};
use crate::{Error, IoHandler, Result, SpecialRegs, StandardRegs, Vcpu, VcpuExit};

// Exit reasons, as upper-case names so they can be used as match patterns.
const EXIT_IO_PORT: WHV_RUN_VP_EXIT_REASON = WHvRunVpExitReasonX64IoPortAccess;
const EXIT_MEMORY: WHV_RUN_VP_EXIT_REASON = WHvRunVpExitReasonMemoryAccess;
const EXIT_HALT: WHV_RUN_VP_EXIT_REASON = WHvRunVpExitReasonX64Halt;
const EXIT_CANCELED: WHV_RUN_VP_EXIT_REASON = WHvRunVpExitReasonCanceled;
const EXIT_INTERRUPT_WINDOW: WHV_RUN_VP_EXIT_REASON = WHvRunVpExitReasonX64InterruptWindow;
const EXIT_UNRECOVERABLE: WHV_RUN_VP_EXIT_REASON = WHvRunVpExitReasonUnrecoverableException;
const EXIT_INVALID_VP_STATE: WHV_RUN_VP_EXIT_REASON = WHvRunVpExitReasonInvalidVpRegisterValue;
const EXIT_CPUID: WHV_RUN_VP_EXIT_REASON = WHvRunVpExitReasonX64Cpuid;
const EXIT_MSR: WHV_RUN_VP_EXIT_REASON = WHvRunVpExitReasonX64MsrAccess;

/// `EmulationSuccessful` is bit 0 of `WHV_EMULATOR_STATUS`.
const EMULATION_SUCCESSFUL: u32 = 1;
/// `IsWrite` is bit 0 of `WHV_X64_MSR_ACCESS_INFO`.
const MSR_ACCESS_IS_WRITE: u32 = 1;
/// Direction values of the emulator's access-info structures: 0 = read, 1 = write.
const DIRECTION_WRITE: u8 = 1;

/// One virtual processor of a [`super::WhpxVm`].
///
/// Holds an `Arc` to the partition, so the partition outlives every vCPU.
pub struct WhpxVcpu {
    partition: Arc<Partition>,
    index: u32,
    /// Per-vCPU instruction emulator, or null if creating it failed.
    emulator: *mut c_void,
    /// Exit context filled in by `WHvRunVirtualProcessor`.
    exit: WHV_RUN_VP_EXIT_CONTEXT,
}

// SAFETY: `emulator` is an opaque WHPX handle that is not bound to a thread. It is only
// used from `&mut self` (run) or `&self` methods, so moving the vCPU to another thread
// is sound. `Vcpu::run` takes `&mut self`, so only one thread runs it at a time.
unsafe impl Send for WhpxVcpu {}

/// The emulator's callback table. It is static so the pointer WHPX receives is always
/// valid.
static EMULATOR_CALLBACKS: WHV_EMULATOR_CALLBACKS = WHV_EMULATOR_CALLBACKS {
    Size: std::mem::size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
    Reserved: 0,
    WHvEmulatorIoPortCallback: Some(emu_io_port),
    WHvEmulatorMemoryCallback: Some(emu_memory),
    WHvEmulatorGetVirtualProcessorRegisters: Some(emu_get_registers),
    WHvEmulatorSetVirtualProcessorRegisters: Some(emu_set_registers),
    WHvEmulatorTranslateGvaPage: Some(emu_translate_gva),
};

/// Per-`run` state, passed to the emulator as its callback context.
///
/// It lives on the stack of `WhpxVcpu::run`. The emulator only hands the pointer back
/// to the callbacks during the `WHvEmulatorTry*` call that received it, so the
/// callbacks never see it after `run` returns.
struct RunCtx<'a> {
    api: &'static Api,
    partition: WHV_PARTITION_HANDLE,
    vp_index: u32,
    io: &'a dyn IoHandler,
    /// The first failing callback in this run: (WHPX call, HRESULT).
    error: Cell<Option<(&'static str, HRESULT)>>,
}

impl RunCtx<'_> {
    /// Records the first callback failure and returns the HRESULT unchanged.
    fn note(&self, call: &'static str, hr: HRESULT) -> HRESULT {
        if hr.is_err() && self.error.get().is_none() {
            self.error.set(Some((call, hr)));
        }
        hr
    }
}

impl WhpxVcpu {
    /// Creates virtual processor `index`. The caller has range-checked `index`.
    pub(super) fn create(partition: Arc<Partition>, index: u32) -> Result<WhpxVcpu> {
        let api = partition.api;
        // SAFETY: the partition is live (we hold an Arc to it) and `index` is in range.
        check("WHvCreateVirtualProcessor", unsafe {
            (api.create_virtual_processor)(partition.handle, index, 0)
        })?;

        // From here on the vcpu's Drop deletes the virtual processor, including when
        // creating the emulator fails below.
        let mut vcpu = WhpxVcpu {
            partition,
            index,
            emulator: null_mut(),
            exit: zeroed_exit(),
        };
        let mut emulator: *mut c_void = null_mut();
        // SAFETY: EMULATOR_CALLBACKS is static and the out-pointer is valid.
        check("WHvEmulatorCreateEmulator", unsafe {
            (api.emulator_create)(&raw const EMULATOR_CALLBACKS, &raw mut emulator)
        })?;
        vcpu.emulator = emulator;
        Ok(vcpu)
    }

    /// Reads registers by name.
    fn get_raw<const N: usize>(&self, names: &[WHV_REGISTER_NAME; N]) -> Result<RegValues<N>> {
        let api = self.partition.api;
        let mut values = RegValues::<N>::zeroed();
        // SAFETY: `names` and `values` each hold N entries, as the count says, and
        // `values` is 16-byte aligned as WHPX requires.
        let hr = unsafe {
            (api.get_virtual_processor_registers)(
                self.partition.handle,
                self.index,
                names.as_ptr(),
                N as u32,
                values.0.as_mut_ptr(),
            )
        };
        check("WHvGetVirtualProcessorRegisters", hr)?;
        Ok(values)
    }

    /// Writes registers by name.
    fn set_raw<const N: usize>(&self, names: &[WHV_REGISTER_NAME; N], values: &RegValues<N>) -> Result<()> {
        let api = self.partition.api;
        // SAFETY: `names` and `values` each hold N entries, as the count says.
        let hr = unsafe {
            (api.set_virtual_processor_registers)(
                self.partition.handle,
                self.index,
                names.as_ptr(),
                N as u32,
                values.0.as_ptr(),
            )
        };
        check("WHvSetVirtualProcessorRegisters", hr)
    }

    /// RIP after the instruction that caused the current exit.
    fn next_rip(&self) -> u64 {
        let ctx = &self.exit.VpContext;
        // The low four bits of `_bitfield` are InstructionLength.
        ctx.Rip.wrapping_add(u64::from(ctx._bitfield & 0x0f))
    }

    /// Completes a port I/O exit through the emulator.
    fn emulate_io(&self, ctx: &RunCtx<'_>) -> Result<()> {
        let vp: *const WHV_VP_EXIT_CONTEXT = &raw const self.exit.VpContext;
        let io = &raw const self.exit.Anonymous.IoPortAccess;
        let mut status = WHV_EMULATOR_STATUS { AsUINT32: 0 };
        // SAFETY: the emulator is live until drop. `vp` and `io` point into self.exit,
        // which is not written during the call. `ctx` outlives the call, and the
        // callbacks reach it only through the pointer passed here. `status` is a valid
        // out-pointer.
        let hr = unsafe {
            (self.partition.api.emulator_try_io)(
                self.emulator,
                (ctx as *const RunCtx<'_>).cast(),
                vp,
                io,
                &raw mut status,
            )
        };
        finish_emulation("WHvEmulatorTryIoEmulation", ctx, hr, status)
    }

    /// Completes an MMIO exit through the emulator.
    fn emulate_mmio(&self, ctx: &RunCtx<'_>) -> Result<()> {
        let vp: *const WHV_VP_EXIT_CONTEXT = &raw const self.exit.VpContext;
        let mmio = &raw const self.exit.Anonymous.MemoryAccess;
        let mut status = WHV_EMULATOR_STATUS { AsUINT32: 0 };
        // SAFETY: same argument as `emulate_io`.
        let hr = unsafe {
            (self.partition.api.emulator_try_mmio)(
                self.emulator,
                (ctx as *const RunCtx<'_>).cast(),
                vp,
                mmio,
                &raw mut status,
            )
        };
        finish_emulation("WHvEmulatorTryMmioEmulation", ctx, hr, status)
    }

    /// CPUID exits are not enabled yet. The default results are returned and RIP is
    /// advanced past the instruction.
    fn handle_cpuid(&self) -> Result<VcpuExit> {
        // SAFETY: CpuidAccess is the active member for an X64Cpuid exit.
        let cpuid = unsafe { &self.exit.Anonymous.CpuidAccess };
        let leaf = cpuid.Rax as u32;
        let (rax, rbx, rcx, rdx) = (
            cpuid.DefaultResultRax,
            cpuid.DefaultResultRbx,
            cpuid.DefaultResultRcx,
            cpuid.DefaultResultRdx,
        );
        let rip = self.next_rip();
        self.set_raw(
            &[
                WHvX64RegisterRax,
                WHvX64RegisterRbx,
                WHvX64RegisterRcx,
                WHvX64RegisterRdx,
                WHvX64RegisterRip,
            ],
            &RegValues([
                convert::reg64(rax),
                convert::reg64(rbx),
                convert::reg64(rcx),
                convert::reg64(rdx),
                convert::reg64(rip),
            ]),
        )?;
        debug!("cpuid leaf {leaf:#x} answered with defaults");
        Ok(VcpuExit::Cpuid(leaf))
    }

    /// MSR exits are not enabled yet. Reads return 0, writes are ignored, and RIP is
    /// advanced past the instruction.
    fn handle_msr(&self) -> Result<VcpuExit> {
        // SAFETY: MsrAccess is the active member for an X64MsrAccess exit.
        let (msr, is_write) = unsafe {
            let m = &self.exit.Anonymous.MsrAccess;
            (m.MsrNumber, m.AccessInfo.AsUINT32 & MSR_ACCESS_IS_WRITE != 0)
        };
        let rip = self.next_rip();
        if is_write {
            // WRMSR reads RAX and RDX but does not change them, so only RIP is written.
            self.set_raw(&[WHvX64RegisterRip], &RegValues([convert::reg64(rip)]))?;
            debug!("ignored WRMSR {msr:#x}");
        } else {
            self.set_raw(
                &[WHvX64RegisterRax, WHvX64RegisterRdx, WHvX64RegisterRip],
                &RegValues([convert::reg64(0), convert::reg64(0), convert::reg64(rip)]),
            )?;
            debug!("RDMSR {msr:#x} returned 0");
        }
        Ok(VcpuExit::MsrAccess(msr))
    }
}

impl Vcpu for WhpxVcpu {
    fn index(&self) -> u32 {
        self.index
    }

    fn run(&mut self, io: &dyn IoHandler) -> Result<VcpuExit> {
        let api = self.partition.api;
        let ctx = RunCtx {
            api,
            partition: self.partition.handle,
            vp_index: self.index,
            io,
            error: Cell::new(None),
        };
        // SAFETY: `self.exit` is the WHV_RUN_VP_EXIT_CONTEXT owned by this vCPU, and its
        // exact size is passed. The `&mut self` borrow means only one thread runs this VP.
        let hr = unsafe {
            (api.run_virtual_processor)(
                self.partition.handle,
                self.index,
                (&raw mut self.exit).cast(),
                std::mem::size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
            )
        };
        check("WHvRunVirtualProcessor", hr)?;

        match self.exit.ExitReason {
            EXIT_IO_PORT => {
                self.emulate_io(&ctx)?;
                Ok(VcpuExit::PortIo)
            }
            EXIT_MEMORY => {
                self.emulate_mmio(&ctx)?;
                Ok(VcpuExit::Mmio)
            }
            EXIT_HALT => Ok(VcpuExit::Halt),
            EXIT_CANCELED => Ok(VcpuExit::Canceled),
            EXIT_INTERRUPT_WINDOW => Ok(VcpuExit::InterruptWindow),
            EXIT_UNRECOVERABLE | EXIT_INVALID_VP_STATE => {
                warn!("vCPU {} unrecoverable exit: {:?}", self.index, self.exit.ExitReason);
                Ok(VcpuExit::Shutdown)
            }
            EXIT_CPUID => self.handle_cpuid(),
            EXIT_MSR => self.handle_msr(),
            other => Ok(VcpuExit::Other(other.0 as u32)),
        }
    }

    fn get_regs(&self) -> Result<StandardRegs> {
        let values = self.get_raw(&convert::STANDARD_REG_NAMES)?;
        Ok(convert::standard_from_values(&values))
    }

    fn set_regs(&mut self, regs: &StandardRegs) -> Result<()> {
        let values = convert::standard_to_values(regs);
        self.set_raw(&convert::STANDARD_REG_NAMES, &values)
    }

    fn get_sregs(&self) -> Result<SpecialRegs> {
        let values = self.get_raw(&convert::SPECIAL_REG_NAMES)?;
        Ok(convert::special_from_values(&values))
    }

    fn set_sregs(&mut self, sregs: &SpecialRegs) -> Result<()> {
        let values = convert::special_to_values(sregs);
        self.set_raw(&convert::SPECIAL_REG_NAMES, &values)
    }
}

impl Drop for WhpxVcpu {
    fn drop(&mut self) {
        let api = self.partition.api;
        if !self.emulator.is_null() {
            // SAFETY: the emulator was created by WHvEmulatorCreateEmulator and is
            // destroyed once, here.
            if let Err(e) = check("WHvEmulatorDestroyEmulator", unsafe {
                (api.emulator_destroy)(self.emulator)
            }) {
                warn!("vCPU {}: {e}", self.index);
            }
        }
        // SAFETY: the partition is still alive (we hold an Arc) and this VP was created
        // in `create`.
        if let Err(e) = check("WHvDeleteVirtualProcessor", unsafe {
            (api.delete_virtual_processor)(self.partition.handle, self.index)
        }) {
            warn!("vCPU {}: {e}", self.index);
        }
    }
}

/// An all-zero exit context. It is plain integer data, and WHPX overwrites it on
/// every run.
fn zeroed_exit() -> WHV_RUN_VP_EXIT_CONTEXT {
    // SAFETY: WHV_RUN_VP_EXIT_CONTEXT is plain integer data and unions of it, so the
    // all-zero bit pattern is valid.
    unsafe { std::mem::zeroed() }
}

/// Checks an emulator call. Fails on an HRESULT error, on a callback failure
/// recorded in `ctx`, or on a status without `EmulationSuccessful`.
fn finish_emulation(
    call: &'static str,
    ctx: &RunCtx<'_>,
    hr: HRESULT,
    status: WHV_EMULATOR_STATUS,
) -> Result<()> {
    check(call, hr)?;
    if let Some((failed_call, failed_hr)) = ctx.error.get() {
        return Err(Error::Api { call: failed_call, code: hr_code(failed_hr) });
    }
    // SAFETY: AsUINT32 and the bitfield member are both plain 32-bit integers, so the
    // bits WHPX wrote are readable through either.
    let bits = unsafe { status.AsUINT32 };
    if bits & EMULATION_SUCCESSFUL == 0 {
        return Err(Error::Other(format!(
            "{call}: instruction emulation did not succeed (status {bits:#x})"
        )));
    }
    Ok(())
}

/// Emulator I/O callback: completes an IN or OUT through `IoHandler`.
///
/// # Safety
/// Called only by WHPX during `WHvEmulatorTryIoEmulation`, with the `RunCtx` pointer
/// that call received and a valid `access` pointer.
unsafe extern "system" fn emu_io_port(
    context: *const c_void,
    access: *mut WHV_EMULATOR_IO_ACCESS_INFO,
) -> HRESULT {
    // SAFETY: `context` is the RunCtx that `emulate_io` passed to this emulator call.
    let ctx = unsafe { &*context.cast::<RunCtx<'_>>() };
    // SAFETY: WHPX passes a valid access-info pointer for the duration of the callback.
    let access = unsafe { &mut *access };
    let size = usize::from(access.AccessSize);
    if !matches!(size, 1 | 2 | 4) {
        return ctx.note("IoPortCallback", E_INVALIDARG);
    }
    if access.Direction == DIRECTION_WRITE {
        let bytes = access.Data.to_le_bytes();
        ctx.io.pio_write(access.Port, &bytes[..size]);
    } else {
        let mut bytes = [0u8; 4];
        ctx.io.pio_read(access.Port, &mut bytes[..size]);
        access.Data = u32::from_le_bytes(bytes);
    }
    HRESULT(0)
}

/// Emulator MMIO callback: completes a guest memory access through `IoHandler`.
///
/// # Safety
/// Same contract as [`emu_io_port`], for `WHvEmulatorTryMmioEmulation`.
unsafe extern "system" fn emu_memory(
    context: *const c_void,
    access: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO,
) -> HRESULT {
    // SAFETY: as in `emu_io_port`.
    let ctx = unsafe { &*context.cast::<RunCtx<'_>>() };
    // SAFETY: as in `emu_io_port`.
    let access = unsafe { &mut *access };
    let size = usize::from(access.AccessSize);
    if !(1..=access.Data.len()).contains(&size) {
        return ctx.note("MemoryCallback", E_INVALIDARG);
    }
    if access.Direction == DIRECTION_WRITE {
        ctx.io.mmio_write(access.GpaAddress, &access.Data[..size]);
    } else {
        ctx.io.mmio_read(access.GpaAddress, &mut access.Data[..size]);
    }
    HRESULT(0)
}

/// Emulator callback: read virtual processor registers.
///
/// # Safety
/// `names` and `values` are valid for `count` entries for the duration of the call.
unsafe extern "system" fn emu_get_registers(
    context: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *mut WHV_REGISTER_VALUE,
) -> HRESULT {
    // SAFETY: `context` is the RunCtx of the emulator call in progress.
    let ctx = unsafe { &*context.cast::<RunCtx<'_>>() };
    // SAFETY: the emulator passes arrays valid for `count` entries.
    let hr = unsafe {
        (ctx.api.get_virtual_processor_registers)(ctx.partition, ctx.vp_index, names, count, values)
    };
    ctx.note("WHvGetVirtualProcessorRegisters", hr)
}

/// Emulator callback: write virtual processor registers.
///
/// # Safety
/// `names` and `values` are valid for `count` entries for the duration of the call.
unsafe extern "system" fn emu_set_registers(
    context: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *const WHV_REGISTER_VALUE,
) -> HRESULT {
    // SAFETY: `context` is the RunCtx of the emulator call in progress.
    let ctx = unsafe { &*context.cast::<RunCtx<'_>>() };
    // SAFETY: the emulator passes arrays valid for `count` entries.
    let hr = unsafe {
        (ctx.api.set_virtual_processor_registers)(ctx.partition, ctx.vp_index, names, count, values)
    };
    ctx.note("WHvSetVirtualProcessorRegisters", hr)
}

/// Emulator callback: translate a guest virtual address to a guest physical address.
///
/// # Safety
/// `result_code` and `gpa` are valid out-pointers for the duration of the call.
unsafe extern "system" fn emu_translate_gva(
    context: *const c_void,
    gva: u64,
    flags: WHV_TRANSLATE_GVA_FLAGS,
    result_code: *mut WHV_TRANSLATE_GVA_RESULT_CODE,
    gpa: *mut u64,
) -> HRESULT {
    // SAFETY: `context` is the RunCtx of the emulator call in progress.
    let ctx = unsafe { &*context.cast::<RunCtx<'_>>() };
    let mut result = WHV_TRANSLATE_GVA_RESULT {
        ResultCode: WHV_TRANSLATE_GVA_RESULT_CODE(0),
        Reserved: 0,
    };
    let mut translated = 0u64;
    // SAFETY: both out-pointers are valid locals.
    let hr = unsafe {
        (ctx.api.translate_gva)(
            ctx.partition,
            ctx.vp_index,
            gva,
            flags,
            &raw mut result,
            &raw mut translated,
        )
    };
    if hr.is_err() {
        return ctx.note("WHvTranslateGva", hr);
    }
    // SAFETY: the emulator passes valid out-pointers for this callback.
    unsafe {
        *result_code = result.ResultCode;
        *gpa = translated;
    }
    hr
}
