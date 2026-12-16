//! In-memory [`BlockBackend`] for unit tests and synthetic boot media.

use std::io;
use std::sync::{PoisonError, RwLock};

use crate::{BlockBackend, DISK_SECTOR_SIZE};

/// Thread-safe in-memory block device.
pub struct MemDisk {
    data: RwLock<Vec<u8>>,
    sector_size: u32,
    read_only: bool,
}

impl MemDisk {
    /// Allocate a zero-filled writable 512-byte-sector memory disk.
    pub fn new(size_bytes: usize) -> Self {
        Self::from_bytes(vec![0u8; size_bytes], DISK_SECTOR_SIZE, false)
    }

    /// Wrap an existing byte vector with the given sector size and read-only mode.
    pub fn from_bytes(mut data: Vec<u8>, sector_size: u32, read_only: bool) -> Self {
        let ss = sector_size.max(1) as usize;
        let aligned = data.len().next_multiple_of(ss);
        data.resize(aligned, 0);
        Self {
            data: RwLock::new(data),
            sector_size: sector_size.max(1),
            read_only,
        }
    }

    /// Snapshot the full contents (handy for verifying guest writes in tests).
    pub fn snapshot(&self) -> Vec<u8> {
        self.data.read().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl BlockBackend for MemDisk {
    fn size_bytes(&self) -> u64 {
        self.data.read().unwrap_or_else(PoisonError::into_inner).len() as u64
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let guard = self.data.read().unwrap_or_else(PoisonError::into_inner);
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "length overflow"))?;
        if end > guard.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("read {start:#x}..{end:#x} past memdisk size {:#x}", guard.len()),
            ));
        }
        buf.copy_from_slice(&guard[start..end]);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "memory disk is read-only",
            ));
        }
        let mut guard = self.data.write().unwrap_or_else(PoisonError::into_inner);
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        let end = start
            .checked_add(buf.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "length overflow"))?;
        if end > guard.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("write {start:#x}..{end:#x} past memdisk size {:#x}", guard.len()),
            ));
        }
        guard[start..end].copy_from_slice(buf);
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}
