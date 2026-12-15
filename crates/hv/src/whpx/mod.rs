//! Windows Hypervisor Platform (WHPX) backend.
//!
//! WHPX is reached through `WinHvPlatform.dll` and `WinHvEmulation.dll`, which are
//! loaded at runtime (see `api.rs`). They are absent when the "Windows Hypervisor
//! Platform" optional feature is off, and the binary must still start then.
//!
//! Ownership: a [`WhpxVm`] and its [`WhpxVcpu`]s share one [`Partition`] through an
//! `Arc`. The WHPX partition is deleted when the last of them is dropped, so vCPUs
//! may outlive the VM handle.

mod api;
mod convert;
mod vcpu;

use std::sync::{Arc, Mutex, MutexGuard};

use log::{debug, warn};
use windows::Win32::System::Hypervisor::{
    WHV_MAP_GPA_RANGE_FLAGS, WHV_PARTITION_HANDLE, WHvMapGpaRangeFlagExecute,
    WHvMapGpaRangeFlagRead, WHvMapGpaRangeFlagTrackDirtyPages, WHvMapGpaRangeFlagWrite,
    WHvPartitionPropertyCodeProcessorCount,
};

pub use vcpu::WhpxVcpu;

use crate::{Error, Gpa, Hypervisor, MemFlags, Result, Vm, VmConfig};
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
        // SAFETY: `handle` is the partition created above.
        check("WHvSetupPartition", unsafe { (api.setup_partition)(handle) })?;

        debug!("WHPX partition created with {count} vCPU(s)");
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
}
