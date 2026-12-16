//! Read-only ISO-9660 optical disc image ([`IsoImage`]).

use std::fs::File;
use std::io;
use std::path::Path;

use crate::raw::file_read_exact_at;
use crate::{BlockBackend, CDROM_SECTOR_SIZE};

/// Read-only 2048-byte-sector ISO image backed by a host file.
pub struct IsoImage {
    file: File,
    file_len: u64,
    padded_size: u64,
}

impl IsoImage {
    /// Open an ISO file read-only.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = File::open(path.as_ref())?;
        let file_len = file.metadata()?.len();
        let padded_size = file_len.next_multiple_of(u64::from(CDROM_SECTOR_SIZE));
        Ok(Self {
            file,
            file_len,
            padded_size,
        })
    }
}

impl BlockBackend for IsoImage {
    fn size_bytes(&self) -> u64 {
        self.padded_size
    }

    fn sector_size(&self) -> u32 {
        CDROM_SECTOR_SIZE
    }

    fn read_only(&self) -> bool {
        true
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        if end > self.padded_size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("ISO read {offset:#x}..{end:#x} past padded size {:#x}", self.padded_size),
            ));
        }
        if offset >= self.file_len {
            buf.fill(0);
            return Ok(());
        }
        let avail = (self.file_len - offset).min(buf.len() as u64) as usize;
        file_read_exact_at(&self.file, offset, &mut buf[..avail])?;
        if avail < buf.len() {
            buf[avail..].fill(0);
        }
        Ok(())
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "ISO image is read-only",
        ))
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn iso_image_pads_partial_last_sector_and_rejects_writes() {
        let path = std::env::temp_dir().join(format!("myvm_iso_test_{}.iso", std::process::id()));
        {
            let mut f = File::create(&path).unwrap();
            let mut data = vec![0x3Cu8; 2500];
            data[0..5].copy_from_slice(b"CD001");
            f.write_all(&data).unwrap();
        }

        let iso = IsoImage::open(&path).unwrap();
        assert!(iso.read_only());
        assert_eq!(iso.sector_size(), 2048);
        assert_eq!(iso.size_bytes(), 4096);
        assert_eq!(iso.sector_count(), 2);

        let mut sec1 = [0xFFu8; 2048];
        iso.read_at(2048, &mut sec1).unwrap();
        assert!(sec1[..452].iter().all(|&b| b == 0x3C));
        assert!(sec1[452..].iter().all(|&b| b == 0));

        assert!(iso.write_at(0, &[0; 2048]).is_err());

        let _ = std::fs::remove_file(&path);
    }
}
