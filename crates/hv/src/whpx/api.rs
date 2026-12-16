//! Runtime loading of the WHPX DLLs.
//!
//! `WinHvPlatform.dll` and `WinHvEmulation.dll` are not present when the "Windows
//! Hypervisor Platform" optional feature is off, so they must not be linked
//! statically. They are loaded once, with `LOAD_LIBRARY_SEARCH_SYSTEM32`, and every
//! export we use is looked up by name and stored in [`Api`]. The modules are never
//! unloaded, so the stored function pointers stay valid for the whole process.
//!
//! The `windows` crate supplies the types only; its own function bindings are never
//! called, so nothing from these DLLs is imported at process start.

use std::ffi::c_void;
use std::sync::OnceLock;

use log::debug;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::Hypervisor::{
    WHV_CAPABILITY, WHV_CAPABILITY_CODE, WHV_EMULATOR_CALLBACKS, WHV_EMULATOR_STATUS,
    WHV_INTERRUPT_CONTROL, WHV_MAP_GPA_RANGE_FLAGS, WHV_PARTITION_HANDLE,
    WHV_PARTITION_PROPERTY_CODE, WHV_REGISTER_NAME, WHV_REGISTER_VALUE, WHV_TRANSLATE_GVA_FLAGS,
    WHV_TRANSLATE_GVA_RESULT, WHV_VP_EXIT_CONTEXT, WHV_X64_IO_PORT_ACCESS_CONTEXT,
    WHV_MEMORY_ACCESS_CONTEXT, WHvCapabilityCodeHypervisorPresent,
    WHvCapabilityCodeProcessorClockFrequency,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{HRESULT, PCSTR, PCWSTR, w};

use crate::{Error, Result};

// Prototypes of the WHPX exports we call. They must match the documented C
// signatures exactly; the windows crate's bindings were used as the reference.

pub(super) type GetCapabilityFn =
    unsafe extern "system" fn(WHV_CAPABILITY_CODE, *mut c_void, u32, *mut u32) -> HRESULT;
pub(super) type CreatePartitionFn = unsafe extern "system" fn(*mut WHV_PARTITION_HANDLE) -> HRESULT;
/// Shared prototype of `WHvDeletePartition` and `WHvSetupPartition`.
pub(super) type PartitionFn = unsafe extern "system" fn(WHV_PARTITION_HANDLE) -> HRESULT;
pub(super) type SetPartitionPropertyFn = unsafe extern "system" fn(
    WHV_PARTITION_HANDLE,
    WHV_PARTITION_PROPERTY_CODE,
    *const c_void,
    u32,
) -> HRESULT;
pub(super) type GetPartitionPropertyFn = unsafe extern "system" fn(
    WHV_PARTITION_HANDLE,
    WHV_PARTITION_PROPERTY_CODE,
    *mut c_void,
    u32,
    *mut u32,
) -> HRESULT;
pub(super) type MapGpaRangeFn = unsafe extern "system" fn(
    WHV_PARTITION_HANDLE,
    *const c_void,
    u64,
    u64,
    WHV_MAP_GPA_RANGE_FLAGS,
) -> HRESULT;
pub(super) type UnmapGpaRangeFn = unsafe extern "system" fn(WHV_PARTITION_HANDLE, u64, u64) -> HRESULT;
pub(super) type QueryDirtyBitmapFn =
    unsafe extern "system" fn(WHV_PARTITION_HANDLE, u64, u64, *mut u64, u32) -> HRESULT;
/// `WHvCreateVirtualProcessor(partition, index, flags)`.
pub(super) type CreateVirtualProcessorFn =
    unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32, u32) -> HRESULT;
/// `WHvDeleteVirtualProcessor(partition, index)`.
pub(super) type DeleteVirtualProcessorFn =
    unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32) -> HRESULT;
pub(super) type RunVirtualProcessorFn =
    unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32, *mut c_void, u32) -> HRESULT;
/// `WHvCancelRunVirtualProcessor(partition, index, flags)`.
pub(super) type CancelRunVirtualProcessorFn =
    unsafe extern "system" fn(WHV_PARTITION_HANDLE, u32, u32) -> HRESULT;
pub(super) type GetRegistersFn = unsafe extern "system" fn(
    WHV_PARTITION_HANDLE,
    u32,
    *const WHV_REGISTER_NAME,
    u32,
    *mut WHV_REGISTER_VALUE,
) -> HRESULT;
pub(super) type SetRegistersFn = unsafe extern "system" fn(
    WHV_PARTITION_HANDLE,
    u32,
    *const WHV_REGISTER_NAME,
    u32,
    *const WHV_REGISTER_VALUE,
) -> HRESULT;
pub(super) type TranslateGvaFn = unsafe extern "system" fn(
    WHV_PARTITION_HANDLE,
    u32,
    u64,
    WHV_TRANSLATE_GVA_FLAGS,
    *mut WHV_TRANSLATE_GVA_RESULT,
    *mut u64,
) -> HRESULT;
pub(super) type EmulatorCreateFn =
    unsafe extern "system" fn(*const WHV_EMULATOR_CALLBACKS, *mut *mut c_void) -> HRESULT;
pub(super) type EmulatorDestroyFn = unsafe extern "system" fn(*const c_void) -> HRESULT;
pub(super) type EmulatorTryIoFn = unsafe extern "system" fn(
    *const c_void,
    *const c_void,
    *const WHV_VP_EXIT_CONTEXT,
    *const WHV_X64_IO_PORT_ACCESS_CONTEXT,
    *mut WHV_EMULATOR_STATUS,
) -> HRESULT;
pub(super) type EmulatorTryMmioFn = unsafe extern "system" fn(
    *const c_void,
    *const c_void,
    *const WHV_VP_EXIT_CONTEXT,
    *const WHV_MEMORY_ACCESS_CONTEXT,
    *mut WHV_EMULATOR_STATUS,
) -> HRESULT;
/// `WHvRequestInterrupt(partition, control, control_size)`.
pub(super) type RequestInterruptFn =
    unsafe extern "system" fn(WHV_PARTITION_HANDLE, *const WHV_INTERRUPT_CONTROL, u32) -> HRESULT;
/// `WHvGetVirtualProcessorState(partition, vp, state_type, buffer, size, written)`. The
/// state type is a `WHV_VIRTUAL_PROCESSOR_STATE_TYPE`, passed as its i32 value.
pub(super) type GetVirtualProcessorStateFn = unsafe extern "system" fn(
    WHV_PARTITION_HANDLE,
    u32,
    i32,
    *mut c_void,
    u32,
    *mut u32,
) -> HRESULT;

/// Looks up an export and reinterprets it as the given function pointer type.
/// Defined before use: `macro_rules!` is textually scoped.
macro_rules! proc_as {
    ($module:expr, $name:literal, $ty:ty) => {{
        let raw = get_proc($module, concat!($name, "\0"))?;
        // SAFETY: `$name` is an export of the module with the prototype `$ty`, declared
        // above. Both are thin function pointers of the same size, and the module is
        // never unloaded, so the pointer stays valid.
        unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(raw) }
    }};
}

/// Like [`proc_as`], but evaluates to `None` when the export is missing. Used for
/// functions that newer Windows builds added, so their absence is not fatal.
macro_rules! proc_as_optional {
    ($module:expr, $name:literal, $ty:ty) => {
        get_proc($module, concat!($name, "\0")).ok().map(|raw| {
            // SAFETY: as in `proc_as`: the export has the prototype `$ty` and the module is
            // never unloaded.
            unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(raw) }
        })
    };
}

/// The loaded WHPX entry points.
pub(super) struct Api {
    pub(super) get_capability: GetCapabilityFn,
    pub(super) create_partition: CreatePartitionFn,
    pub(super) delete_partition: PartitionFn,
    pub(super) setup_partition: PartitionFn,
    pub(super) set_partition_property: SetPartitionPropertyFn,
    pub(super) get_partition_property: Option<GetPartitionPropertyFn>,
    pub(super) map_gpa_range: MapGpaRangeFn,
    pub(super) unmap_gpa_range: UnmapGpaRangeFn,
    pub(super) query_gpa_range_dirty_bitmap: QueryDirtyBitmapFn,
    pub(super) create_virtual_processor: CreateVirtualProcessorFn,
    pub(super) delete_virtual_processor: DeleteVirtualProcessorFn,
    pub(super) run_virtual_processor: RunVirtualProcessorFn,
    pub(super) cancel_run_virtual_processor: CancelRunVirtualProcessorFn,
    pub(super) get_virtual_processor_registers: GetRegistersFn,
    pub(super) set_virtual_processor_registers: SetRegistersFn,
    pub(super) translate_gva: TranslateGvaFn,
    pub(super) emulator_create: EmulatorCreateFn,
    pub(super) emulator_destroy: EmulatorDestroyFn,
    pub(super) emulator_try_io: EmulatorTryIoFn,
    pub(super) emulator_try_mmio: EmulatorTryMmioFn,
    /// `None` on Windows builds that predate `WHvRequestInterrupt`; the backend then
    /// reports interrupt requests as unavailable instead of failing to load.
    pub(super) request_interrupt: Option<RequestInterruptFn>,
    /// `None` on Windows builds without `WHvGetVirtualProcessorState`. The emulated APIC's
    /// registers can only be read through it (the register API refuses them).
    pub(super) get_virtual_processor_state: Option<GetVirtualProcessorStateFn>,
}

/// Loaded once per process. A failed load is remembered too, so later calls do not
/// retry the DLL search.
static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();

impl Api {
    /// The process-wide WHPX entry points, or `Unavailable` if the DLLs or an export
    /// are missing.
    pub(super) fn get() -> Result<&'static Api> {
        API.get_or_init(Api::load)
            .as_ref()
            .map_err(|msg| Error::Unavailable(msg.clone()))
    }

    fn load() -> std::result::Result<Api, String> {
        let platform = load_library(w!("WinHvPlatform.dll"), "WinHvPlatform.dll")?;
        let emulation = load_library(w!("WinHvEmulation.dll"), "WinHvEmulation.dll")?;

        Ok(Api {
            get_capability: proc_as!(platform, "WHvGetCapability", GetCapabilityFn),
            create_partition: proc_as!(platform, "WHvCreatePartition", CreatePartitionFn),
            delete_partition: proc_as!(platform, "WHvDeletePartition", PartitionFn),
            setup_partition: proc_as!(platform, "WHvSetupPartition", PartitionFn),
            set_partition_property: proc_as!(
                platform,
                "WHvSetPartitionProperty",
                SetPartitionPropertyFn
            ),
            get_partition_property: proc_as_optional!(
                platform,
                "WHvGetPartitionProperty",
                GetPartitionPropertyFn
            ),
            map_gpa_range: proc_as!(platform, "WHvMapGpaRange", MapGpaRangeFn),
            unmap_gpa_range: proc_as!(platform, "WHvUnmapGpaRange", UnmapGpaRangeFn),
            query_gpa_range_dirty_bitmap: proc_as!(
                platform,
                "WHvQueryGpaRangeDirtyBitmap",
                QueryDirtyBitmapFn
            ),
            create_virtual_processor: proc_as!(
                platform,
                "WHvCreateVirtualProcessor",
                CreateVirtualProcessorFn
            ),
            delete_virtual_processor: proc_as!(
                platform,
                "WHvDeleteVirtualProcessor",
                DeleteVirtualProcessorFn
            ),
            run_virtual_processor: proc_as!(
                platform,
                "WHvRunVirtualProcessor",
                RunVirtualProcessorFn
            ),
            cancel_run_virtual_processor: proc_as!(
                platform,
                "WHvCancelRunVirtualProcessor",
                CancelRunVirtualProcessorFn
            ),
            get_virtual_processor_registers: proc_as!(
                platform,
                "WHvGetVirtualProcessorRegisters",
                GetRegistersFn
            ),
            set_virtual_processor_registers: proc_as!(
                platform,
                "WHvSetVirtualProcessorRegisters",
                SetRegistersFn
            ),
            translate_gva: proc_as!(platform, "WHvTranslateGva", TranslateGvaFn),
            emulator_create: proc_as!(emulation, "WHvEmulatorCreateEmulator", EmulatorCreateFn),
            emulator_destroy: proc_as!(emulation, "WHvEmulatorDestroyEmulator", EmulatorDestroyFn),
            emulator_try_io: proc_as!(emulation, "WHvEmulatorTryIoEmulation", EmulatorTryIoFn),
            emulator_try_mmio: proc_as!(
                emulation,
                "WHvEmulatorTryMmioEmulation",
                EmulatorTryMmioFn
            ),
            request_interrupt: proc_as_optional!(platform, "WHvRequestInterrupt", RequestInterruptFn),
            get_virtual_processor_state: proc_as_optional!(
                platform,
                "WHvGetVirtualProcessorState",
                GetVirtualProcessorStateFn
            ),
        })
    }

    /// `WHvGetCapability(WHvCapabilityCodeHypervisorPresent)`. Any failure counts as
    /// "not present".
    pub(super) fn hypervisor_present(&self) -> bool {
        // SAFETY: WHV_CAPABILITY is a union of plain integers, so all-zero is valid.
        let mut capability: WHV_CAPABILITY = unsafe { std::mem::zeroed() };
        let mut written = 0u32;
        // SAFETY: the buffer is a WHV_CAPABILITY and its exact size is passed; `written`
        // is a valid out-pointer.
        let hr = unsafe {
            (self.get_capability)(
                WHvCapabilityCodeHypervisorPresent,
                (&raw mut capability).cast(),
                std::mem::size_of::<WHV_CAPABILITY>() as u32,
                &raw mut written,
            )
        };
        if let Err(e) = check("WHvGetCapability", hr) {
            debug!("hypervisor presence check failed: {e}");
            return false;
        }
        // SAFETY: WHvGetCapability filled the member selected by the capability code.
        unsafe { capability.HypervisorPresent.0 != 0 }
    }

    /// `WHvGetCapability(WHvCapabilityCodeProcessorClockFrequency)`: host/guest
    /// processor clock (TSC) frequency in Hz, or `None` if unsupported.
    pub(super) fn processor_clock_frequency_hz(&self) -> Option<u64> {
        let mut freq = 0u64;
        let mut written = 0u32;
        // SAFETY: `freq` is a valid u64 out-buffer and `written` is a valid out-pointer.
        let hr = unsafe {
            (self.get_capability)(
                WHvCapabilityCodeProcessorClockFrequency,
                (&raw mut freq).cast(),
                std::mem::size_of::<u64>() as u32,
                &raw mut written,
            )
        };
        if hr.is_ok() && freq > 0 { Some(freq) } else { None }
    }
}

/// Converts a failed HRESULT into `Error::Api`. The code is shown as unsigned, so
/// `E_FAIL` prints as `0x80004005`.
pub(super) fn check(call: &'static str, hr: HRESULT) -> Result<()> {
    if hr.is_err() {
        Err(Error::Api { call, code: hr_code(hr) })
    } else {
        Ok(())
    }
}

/// The HRESULT as an unsigned 32-bit value widened to `i64`.
pub(super) fn hr_code(hr: HRESULT) -> i64 {
    i64::from(hr.0 as u32)
}

fn load_library(name: PCWSTR, display: &str) -> std::result::Result<HMODULE, String> {
    // SAFETY: `name` is a NUL-terminated wide string literal, and LOAD_LIBRARY_SEARCH_SYSTEM32
    // limits the search to the System32 directory.
    unsafe { LoadLibraryExW(name, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .map_err(|e| format!("cannot load {display}: {e}"))
}

/// Looks up an export. `name_nul` must be a NUL-terminated string literal.
fn get_proc(
    module: HMODULE,
    name_nul: &'static str,
) -> std::result::Result<unsafe extern "system" fn() -> isize, String> {
    // SAFETY: `module` is a live module handle from LoadLibraryExW and the name is
    // NUL-terminated.
    let proc = unsafe { GetProcAddress(module, PCSTR(name_nul.as_ptr())) };
    proc.ok_or_else(|| format!("{} is missing", name_nul.trim_end_matches('\0')))
}
