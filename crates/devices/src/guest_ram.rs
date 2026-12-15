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
