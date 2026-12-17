//! Virtual block storage backends and dedicated async I/O worker threads.
//!
//! All [`BlockBackend`] implementations use positional I/O (`seek_read`/`seek_write`
//! on Windows, `read_at`/`write_at` on Unix) so callers never contend on a shared
//! file cursor. Storage controllers dispatch host I/O to an [`IoWorker`] so guest
//! vCPU threads never block on disk operations.

mod iso;
mod mem;
mod ops;
mod qcow2;
mod raw;
mod seed;
pub mod snapshot;
mod vhdx;
mod worker;

use std::io;

pub use iso::IsoImage;
pub use mem::MemDisk;
pub use ops::{DiskFormat, DiskInfo, convert_disk, create_disk, detect_format, disk_info, open_disk, resize_disk};
pub use qcow2::{QCOW2_MAGIC, Qcow2Disk};
pub use raw::RawDisk;
pub use seed::{SeedFile, build_fat_seed, write_cidata_seed};
pub use snapshot::{
    SnapshotEntry, SnapshotMeta, create_snapshot, delete_snapshot, list_snapshots, restore_snapshot,
    validate_snapshot_name,
};
pub use vhdx::{VHDX_MAGIC, VhdxDisk};
pub use worker::IoWorker;

/// Standard hard-disk logical block size (512 bytes).
pub const DISK_SECTOR_SIZE: u32 = 512;
/// Standard optical disc (ISO-9660 / ATAPI CD-ROM) sector size (2048 bytes).
pub const CDROM_SECTOR_SIZE: u32 = 2048;

/// Thread-safe, positional block storage backend.
pub trait BlockBackend: Send + Sync {
    /// Total capacity in bytes.
    fn size_bytes(&self) -> u64;

    /// Logical sector size in bytes (typically 512 for disks, 2048 for CD-ROMs).
    fn sector_size(&self) -> u32;

    /// Whether writes are rejected (true for ISO images and read-only disks).
    fn read_only(&self) -> bool;

    /// Read exactly `buf.len()` bytes starting at byte `offset`.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;

    /// Write all of `buf` starting at byte `offset`.
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()>;

    /// Flush host OS buffers for this backing store to stable media.
    fn flush(&self) -> io::Result<()>;

    /// Total number of whole logical sectors.
    fn sector_count(&self) -> u64 {
        let ss = u64::from(self.sector_size().max(1));
        self.size_bytes() / ss
    }
}
