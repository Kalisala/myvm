//! Windows Hypervisor Platform (WHPX) backend.
//!
//! WHPX is reached through `WinHvPlatform.dll` and `WinHvEmulation.dll`, which are
//! loaded at runtime (see `api.rs`). They are absent when the "Windows Hypervisor
//! Platform" optional feature is off, and the binary must still start then.
//!
//! Ownership: a [`WhpxVm`] and its [`WhpxVcpu`]s share one [`Partition`] through an
//! `Arc`. The WHPX partition is deleted when the last of them is dropped, so vCPUs
//! may outlive the VM handle.
//!
//! # Interrupts with the emulated local APIC
//!
//! Measured with the `whpx_interrupts` integration tests on Windows build 26300 with the
//! 10.0.26100 SDK. Behavior the SDK does not document is marked as observed.
//!
//! **(a) HLT.** With `VmConfig::local_apic = true`, HLT does not exit to the VMM. A vCPU
//! that executes HLT stays inside `WHvRunVirtualProcessor` until a `request_interrupt`
//! arrives or [`Vm::cancel_vcpu`] kicks it out (observed: a cancel after 300 ms
//! returned `Canceled`). The VMM should not expect a `Halt` exit here. It should treat a
//! cancel as "re-check state" and re-enter. Without the emulated APIC, HLT exits as
//! `Halt`. Re-entering then returns `Halt` at once rather than blocking, so the VMM must
//! wait on its own event before it re-enters. Pending ExtINT is taken on the next entry.
//! With the APIC on, `inject_extint` clears the vCPU's HLT suspension
//! (`WHvRegisterInternalActivityState.HaltSuspend`) so the event is taken. A vCPU already
//! blocked in `run` still needs a cancel to leave it first (observed).
//!
//! **(b) Application processors.** They do not need special handling. With the emulated
//! APIC, an AP's vCPU stays inside `WHvRunVirtualProcessor` in its wait-for-SIPI state, so
//! the VMM can start every vCPU thread at once. The BSP's INIT and SIPI are ICR writes that
//! WHPX handles. The AP's first exit is its first port write after the SIPI (observed:
//! one `PortIo` exit). `ApicInitSipiTrap` exits are opt-in and are not enabled here.
//!
//! **(c) CPUID and MSRs.** CPUID and MSR accesses do not exit by default, since their
//! exits are opt-in partition properties. The guest sees the hardware values. In xAPIC
//! mode (the only mode this backend sets) CPUID.1:EDX[9] (APIC on chip) is 1 and
//! CPUID.1:ECX[21] (x2APIC) is 0 (observed). The APIC base MSR 0x1B is therefore not
//! emulated by the VMM unless MSR exits are enabled. If they are enabled, the VMM must
//! return the real base (`0xFEE00000` plus enable bits) itself. The value the guest reads
//! for 0x1B was not captured. x2APIC MSR accesses are not supported in this mode, so the
//! guest must use MMIO at the APIC base.
//!
//! Level-triggered EOI exits (`ApicEoi`) need no partition property: a level-triggered
//! `request_interrupt` followed by a guest EOI write produces the exit (observed).

mod api;
mod convert;
mod interrupt;
mod vcpu;

use std::sync::{Arc, Mutex, MutexGuard};

use log::{debug, warn};
use windows::Win32::System::Hypervisor::{
    WHV_INTERRUPT_CONTROL, WHV_MAP_GPA_RANGE_FLAGS, WHV_PARTITION_HANDLE,
    WHvMapGpaRangeFlagExecute, WHvMapGpaRangeFlagRead, WHvMapGpaRangeFlagTrackDirtyPages,
    WHvMapGpaRangeFlagWrite, WHvPartitionPropertyCodeInterruptClockFrequency,
    WHvPartitionPropertyCodeLocalApicEmulationMode, WHvPartitionPropertyCodeProcessorCount,
    WHvX64LocalApicEmulationModeXApic,
};

pub use vcpu::WhpxVcpu;

use crate::{Error, Gpa, Hypervisor, InterruptRequest, MemFlags, Result, Vm, VmConfig};
use api::{Api, check};

/// The WHPX backend. Create one with [`Whpx::new`].
pub struct Whpx {
    api: &'static Api,
}

impl Whpx {
    /// Loads WHPX and checks that the hypervisor is present.
    ///
    /// Returns [`Error::Unavailable`] if the DLLs are missing (the optional feature
    /// is off) or the hypervisor is not running.
    pub fn new() -> Result<Whpx> {
        let api = Api::get()?;
        if api.hypervisor_present() {
            Ok(Whpx { api })
        } else {
            Err(Error::Unavailable("Windows Hypervisor Platform is not enabled".to_owned()))
        }
    }
}

impl Hypervisor for Whpx {
    type Vm = WhpxVm;

    fn is_available() -> bool {
        Whpx::new().is_ok()
    }

    fn create_vm(&self, config: &VmConfig) -> Result<WhpxVm> {
        if config.vcpu_count == 0 {
            return Err(Error::InvalidArgument("vcpu_count must be at least 1".to_owned()));
        }
        let api = self.api;
        let mut handle = WHV_PARTITION_HANDLE::default();
        // SAFETY: `handle` is a valid out-pointer.
        check("WHvCreatePartition", unsafe { (api.create_partition)(&raw mut handle) })?;

        // From here on the Partition's Drop deletes the partition if setup fails.
        let partition = Arc::new(Partition {
            api,
            handle,
            vcpu_count: config.vcpu_count,
            local_apic: config.local_apic,
        });

        let count = config.vcpu_count;
        // SAFETY: the buffer is a u32 and its size is passed.
        check("WHvSetPartitionProperty", unsafe {
            (api.set_partition_property)(
                handle,
                WHvPartitionPropertyCodeProcessorCount,
                (&raw const count).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        })?;
        if config.local_apic {
            // Must be set before WHvSetupPartition. The mode is an i32 enum.
            let mode = WHvX64LocalApicEmulationModeXApic.0;
            // SAFETY: the buffer is an i32 and its size is passed.
            check("WHvSetPartitionProperty", unsafe {
                (api.set_partition_property)(
                    handle,
                    WHvPartitionPropertyCodeLocalApicEmulationMode,
                    (&raw const mode).cast(),
                    std::mem::size_of::<i32>() as u32,
                )
            })?;

            // Match KVM/OVMF's 1 GHz LAPIC timer frequency (OvmfPkg PcdFSBClock = 1 GHz);
            // WHPX defaults to 200 MHz, which makes OVMF's 10 ms timer tick every 50 ms.
            let apic_freq_hz: u64 = 1_000_000_000;
            // SAFETY: the buffer is a u64 and its size is passed.
            if let Err(e) = check("WHvSetPartitionProperty(InterruptClockFrequency)", unsafe {
                (api.set_partition_property)(
                    handle,
                    WHvPartitionPropertyCodeInterruptClockFrequency,
                    (&raw const apic_freq_hz).cast(),
                    std::mem::size_of::<u64>() as u32,
                )
            }) {
                debug!("InterruptClockFrequency=1GHz not accepted by host WHPX: {e}");
            }
        }
        // SAFETY: `handle` is the partition created above.
        check("WHvSetupPartition", unsafe { (api.setup_partition)(handle) })?;

        debug!(
            "WHPX partition created with {count} vCPU(s), local APIC {}",
            if config.local_apic { "emulated (xAPIC)" } else { "off" }
        );
        Ok(WhpxVm {
            partition,
            mappings: Mutex::new(Vec::new()),
        })
    }
}

/// A WHPX partition. Deleted when the last `Arc` to it is dropped.
struct Partition {
    api: &'static Api,
    handle: WHV_PARTITION_HANDLE,
    vcpu_count: u32,
    /// The local APIC is emulated by WHPX (`VmConfig::local_apic`).
    local_apic: bool,
}

impl Drop for Partition {
    fn drop(&mut self) {
        // SAFETY: the handle came from WHvCreatePartition and is deleted only here. The
        // Arc keeps it alive until every vCPU is dropped.
        if let Err(e) = check("WHvDeletePartition", unsafe { (self.api.delete_partition)(self.handle) }) {
            warn!("{e}");
        }
    }
}

/// One guest partition. Shared between vCPU threads.
///
/// Dropping it unmaps the guest memory it mapped. A vCPU that outlives the handle can
/// then no longer reach host memory the caller may have freed.
pub struct WhpxVm {
    partition: Arc<Partition>,
    /// Ranges mapped by `map_memory` and not yet unmapped, as (gpa, size).
    mappings: Mutex<Vec<(Gpa, u64)>>,
}

impl WhpxVm {
    fn lock_mappings(&self) -> MutexGuard<'_, Vec<(Gpa, u64)>> {
        // A panic while the lock is held cannot leave the list inconsistent, so a
        // poisoned lock is still used.
        self.mappings.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn check_vcpu_index(&self, index: u32) -> Result<()> {
        if index < self.partition.vcpu_count {
            Ok(())
        } else {
            Err(Error::InvalidArgument(format!(
                "vCPU index {index} out of range (VM has {})",
                self.partition.vcpu_count
            )))
        }
    }
}

impl Drop for WhpxVm {
    fn drop(&mut self) {
        let ranges = std::mem::take(self.mappings.get_mut().unwrap_or_else(|e| e.into_inner()));
        for (gpa, size) in ranges {
            // Unmapping here keeps vCPUs that outlive this handle away from host memory
            // that the caller may free once the VM is dropped.
            if let Err(e) = unmap(&self.partition, gpa, size) {
                debug!("unmapping {gpa:#x}+{size:#x} on drop: {e}");
            }
        }
    }
}

fn unmap(partition: &Partition, gpa: Gpa, size: u64) -> Result<()> {
    // SAFETY: the handle is live (the caller holds an Arc to it).
    check("WHvUnmapGpaRange", unsafe {
        (partition.api.unmap_gpa_range)(partition.handle, gpa, size)
    })
}

impl Vm for WhpxVm {
    type Vcpu = WhpxVcpu;

    unsafe fn map_memory(&self, gpa: Gpa, host: *mut u8, size: u64, flags: MemFlags) -> Result<()> {
        let host_addr = host as u64;
        convert::check_page_range(gpa, size)?;
        convert::check_host_address(host_addr)?;

        let mut bits: i32 = 0;
        if flags.read {
            bits |= WHvMapGpaRangeFlagRead.0;
        }
        if flags.write {
            bits |= WHvMapGpaRangeFlagWrite.0;
        }
        if flags.exec {
            bits |= WHvMapGpaRangeFlagExecute.0;
        }
        if flags.track_dirty {
            bits |= WHvMapGpaRangeFlagTrackDirtyPages.0;
        }

        let mut mappings = self.lock_mappings();
        // SAFETY: the caller guarantees `host..host+size` stays valid until it is
        // unmapped or this VM is dropped (the `Vm::map_memory` contract). Alignment was
        // checked above.
        let hr = unsafe {
            (self.partition.api.map_gpa_range)(
                self.partition.handle,
                host.cast(),
                gpa,
                size,
                WHV_MAP_GPA_RANGE_FLAGS(bits),
            )
        };
        check("WHvMapGpaRange", hr)?;
        mappings.push((gpa, size));
        Ok(())
    }

    fn unmap_memory(&self, gpa: Gpa, size: u64) -> Result<()> {
        convert::check_page_range(gpa, size)?;
        let mut mappings = self.lock_mappings();
        unmap(&self.partition, gpa, size)?;
        mappings.retain(|&range| range != (gpa, size));
        Ok(())
    }

    fn create_vcpu(&self, index: u32) -> Result<WhpxVcpu> {
        self.check_vcpu_index(index)?;
        WhpxVcpu::create(Arc::clone(&self.partition), index)
    }

    fn cancel_vcpu(&self, index: u32) -> Result<()> {
        self.check_vcpu_index(index)?;
        // SAFETY: the partition is live and `index` is in range.
        check("WHvCancelRunVirtualProcessor", unsafe {
            (self.partition.api.cancel_run_virtual_processor)(self.partition.handle, index, 0)
        })
    }

    fn query_dirty(&self, gpa: Gpa, size: u64, bitmap: &mut [u64]) -> Result<()> {
        convert::check_page_range(gpa, size)?;
        let bytes = convert::dirty_bitmap_bytes(size, bitmap.len())?;
        // WHvQueryGpaRangeDirtyBitmap only overwrites the bits covering `size / 4096`
        // pages, leaving trailing bits in the final word (and any extra words) untouched.
        bitmap.fill(0);
        // SAFETY: `bitmap` holds at least `bytes` bytes, as checked just above.
        check("WHvQueryGpaRangeDirtyBitmap", unsafe {
            (self.partition.api.query_gpa_range_dirty_bitmap)(
                self.partition.handle,
                gpa,
                size,
                bitmap.as_mut_ptr(),
                bytes,
            )
        })
    }

    fn request_interrupt(&self, req: &InterruptRequest) -> Result<()> {
        if !self.partition.local_apic {
            return Err(Error::Other(
                "request_interrupt needs VmConfig::local_apic = true".to_owned(),
            ));
        }
        let Some(request) = self.partition.api.request_interrupt else {
            return Err(Error::Unavailable(
                "WHvRequestInterrupt is not available on this Windows version".to_owned(),
            ));
        };
        let control: WHV_INTERRUPT_CONTROL = interrupt::request_control(req)?;
        // SAFETY: the partition is live (we hold an Arc to it). `control` is a valid
        // WHV_INTERRUPT_CONTROL for the duration of the call, and its exact size is passed.
        check("WHvRequestInterrupt", unsafe {
            request(
                self.partition.handle,
                &raw const control,
                std::mem::size_of::<WHV_INTERRUPT_CONTROL>() as u32,
            )
        })
    }
}
