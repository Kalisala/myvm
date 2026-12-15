//! Guest RAM as seen by DMA-capable devices.
//!
//! A device that moves data to or from guest memory (fw_cfg DMA now, storage
//! and display later) holds an `Arc<dyn GuestRam>`. The machine implements the
//! trait for its RAM.

/// Byte access to guest physical RAM, usable from any thread.
///
/// Both methods take `&self`: the vCPUs write RAM while the guest runs, so no
/// exclusive borrow can be handed out. A device write racing a guest write to
/// the same bytes is a data race, as it is on real hardware. Implementations
/// must not panic for any `gpa` or length.
pub trait GuestRam: Send + Sync {
    /// Copy `buf.len()` bytes at `gpa` into `buf`. Returns `false`, and copies
    /// nothing, if the range is not entirely inside RAM.
    fn read(&self, gpa: u64, buf: &mut [u8]) -> bool;

    /// Copy `buf` into RAM at `gpa`. Returns `false`, and writes nothing, if
    /// the range is not entirely inside RAM.
    fn write(&self, gpa: u64, buf: &[u8]) -> bool;
}

/// Maps a device's host-allocated RAM (such as a display framebuffer)
/// directly into guest physical address space and queries dirty pages.
pub trait GuestMemoryMapper: Send + Sync {
    /// Map `size` bytes at `host` into guest physical address `gpa`.
    ///
    /// # Safety
    /// `host..host+size` must stay valid and pinned until [`Self::unmap_ram`]
    /// is called or the underlying VM is dropped. `gpa`, `host`, and `size`
    /// must be 4 KiB page-aligned.
    unsafe fn map_ram(&self, gpa: u64, host: *mut u8, size: u64, track_dirty: bool) -> Result<(), String>;

    /// Unmap a range previously mapped with [`Self::map_ram`].
    fn unmap_ram(&self, gpa: u64, size: u64) -> Result<(), String>;

    /// Query and reset the dirty-page bitmap (1 bit per 4 KiB page, LSB first)
    /// for a range mapped with `track_dirty = true`.
    fn query_dirty(&self, gpa: u64, size: u64, bitmap: &mut [u64]) -> Result<(), String>;
}
