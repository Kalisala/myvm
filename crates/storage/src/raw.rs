//! Raw file-backed virtual disk ([`RawDisk`]).

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

use crate::{BlockBackend, DISK_SECTOR_SIZE};

/// Positional read/write raw disk image backed by a host file.
pub struct RawDisk {
    file: File,
    size: u64,
    read_only: bool,
}

impl RawDisk {
    /// Open an existing raw disk image.
    pub fn open(path: impl AsRef<Path>, read_only: bool) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(path.as_ref())?;
        let size = file.metadata()?.len();
        Ok(Self { file, size, read_only })
    }

    /// Create (or overwrite) a raw disk image of `size_bytes` bytes (rounded up
    /// to a 512-byte sector if non-zero).
    pub fn create(path: impl AsRef<Path>, size_bytes: u64) -> io::Result<Self> {
        if size_bytes < u64::from(DISK_SECTOR_SIZE) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "disk size must be at least 512 bytes",
            ));
        }
        let aligned = size_bytes.next_multiple_of(u64::from(DISK_SECTOR_SIZE));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path.as_ref())?;
        file.set_len(aligned)?;
        Ok(Self {
            file,
            size: aligned,
            read_only: false,
        })
    }

    /// Grow a raw disk file to `new_size_bytes` (rounded up to 512 bytes).
    /// Shrinking is rejected to prevent data loss.
    pub fn resize(path: impl AsRef<Path>, new_size_bytes: u64) -> io::Result<u64> {
        let aligned = new_size_bytes.next_multiple_of(u64::from(DISK_SECTOR_SIZE));
        let file = OpenOptions::new().read(true).write(true).open(path.as_ref())?;
        let cur = file.metadata()?.len();
        if aligned < cur {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("shrinking raw disk from {cur} to {aligned} bytes is not supported"),
            ));
        }
        if aligned > cur {
            file.set_len(aligned)?;
            file.sync_data()?;
        }
        Ok(aligned)
    }
}

pub(crate) fn file_read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = platform_read_at(file, buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("unexpected EOF reading block file at offset {offset:#x}"),
            ));
        }
        offset = offset.saturating_add(n as u64);
        buf = &mut buf[n..];
    }
    Ok(())
}

pub(crate) fn file_write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = platform_write_at(file, buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("zero-byte write to block file at offset {offset:#x}"),
            ));
        }
        offset = offset.saturating_add(n as u64);
        buf = &buf[n..];
    }
    Ok(())
}

#[cfg(windows)]
fn platform_read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

#[cfg(windows)]
fn platform_write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_write(buf, offset)
}

#[cfg(unix)]
fn platform_read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(unix)]
fn platform_write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.write_at(buf, offset)
}

impl BlockBackend for RawDisk {
    fn size_bytes(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        DISK_SECTOR_SIZE
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        if end > self.size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("read {offset:#x}..{end:#x} past disk size {:#x}", self.size),
            ));
        }
        file_read_exact_at(&self.file, offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "disk image is read-only",
            ));
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        if end > self.size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("write {offset:#x}..{end:#x} past disk size {:#x}", self.size),
            ));
        }
        file_write_all_at(&self.file, offset, buf)
    }

    fn flush(&self) -> io::Result<()> {
        if self.read_only {
            Ok(())
        } else {
            self.file.sync_data()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_disk_create_write_read_flush_and_ro_open() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("myvm_raw_test_{}.img", std::process::id()));

        {
            let disk = RawDisk::create(&path, 8192).unwrap();
            assert_eq!(disk.size_bytes(), 8192);
            assert_eq!(disk.sector_size(), 512);
            assert_eq!(disk.sector_count(), 16);
            assert!(!disk.read_only());

            let payload = [0xA5u8; 1024];
            disk.write_at(512, &payload).unwrap();
            disk.flush().unwrap();

            let mut back = [0u8; 1024];
            disk.read_at(512, &mut back).unwrap();
            assert_eq!(back, payload);

            // Out-of-bounds read/write fails cleanly.
            assert!(disk.read_at(8192, &mut back[..512]).is_err());
            assert!(disk.write_at(8192, &payload[..512]).is_err());
        }

        {
            let ro = RawDisk::open(&path, true).unwrap();
            assert!(ro.read_only());
            let mut back = [0u8; 512];
            ro.read_at(512, &mut back).unwrap();
            assert_eq!(back, [0xA5u8; 512]);
            assert!(ro.write_at(0, &back).is_err());
        }

        let _ = std::fs::remove_file(&path);
    }
}
