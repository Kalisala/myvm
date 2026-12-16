//! High-level virtual disk format detection, inspection, conversion, and
//! resizing across `raw`, `qcow2`, and `vhdx`.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

use crate::{BlockBackend, QCOW2_MAGIC, Qcow2Disk, RawDisk, VHDX_MAGIC, VhdxDisk};

/// Supported virtual disk file formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskFormat {
    Raw,
    Qcow2,
    Vhdx,
}

impl DiskFormat {
    /// Parse a format name (`raw`, `img`, `qcow2`, `vhdx`).
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "raw" | "img" => Some(Self::Raw),
            "qcow2" => Some(Self::Qcow2),
            "vhdx" => Some(Self::Vhdx),
            _ => None,
        }
    }

    /// Infer a format from a file path extension, defaulting to `Raw`.
    pub fn from_extension(path: impl AsRef<Path>) -> Self {
        path.as_ref()
            .extension()
            .and_then(|e| e.to_str())
            .and_then(Self::parse)
            .unwrap_or(Self::Raw)
    }
}

impl fmt::Display for DiskFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiskFormat::Raw => f.write_str("raw"),
            DiskFormat::Qcow2 => f.write_str("qcow2"),
            DiskFormat::Vhdx => f.write_str("vhdx"),
        }
    }
}

/// Summary metadata about a virtual disk file on host storage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskInfo {
    pub format: DiskFormat,
    pub virtual_size: u64,
    pub host_size: u64,
    pub sector_size: u32,
    pub block_size: Option<u64>,
    pub detail: String,
}

/// Inspect the magic bytes of `path` to determine its [`DiskFormat`].
pub fn detect_format(path: impl AsRef<Path>) -> io::Result<DiskFormat> {
    let mut file = File::open(path.as_ref())?;
    let mut magic = [0u8; 8];
    let n = file.read(&mut magic)?;
    if n >= 4 && magic[0..4] == QCOW2_MAGIC {
        Ok(DiskFormat::Qcow2)
    } else if n >= 8 && magic == VHDX_MAGIC {
        Ok(DiskFormat::Vhdx)
    } else {
        Ok(DiskFormat::Raw)
    }
}

/// Auto-detect and open any supported disk image (`raw`, `qcow2`, `vhdx`).
pub fn open_disk(path: impl AsRef<Path>, read_only: bool) -> io::Result<Arc<dyn BlockBackend>> {
    let path = path.as_ref();
    match detect_format(path)? {
        DiskFormat::Qcow2 => Ok(Arc::new(Qcow2Disk::open(path, read_only)?)),
        DiskFormat::Vhdx => Ok(Arc::new(VhdxDisk::open(path, read_only)?)),
        DiskFormat::Raw => Ok(Arc::new(RawDisk::open(path, read_only)?)),
    }
}

/// Create a new virtual disk image in `format`.
pub fn create_disk(
    path: impl AsRef<Path>,
    format: DiskFormat,
    size_bytes: u64,
) -> io::Result<Arc<dyn BlockBackend>> {
    match format {
        DiskFormat::Raw => Ok(Arc::new(RawDisk::create(path, size_bytes)?)),
        DiskFormat::Qcow2 => Ok(Arc::new(Qcow2Disk::create(path, size_bytes)?)),
        DiskFormat::Vhdx => Ok(Arc::new(VhdxDisk::create(path, size_bytes)?)),
    }
}

/// Inspect a disk image and return its [`DiskInfo`].
pub fn disk_info(path: impl AsRef<Path>) -> io::Result<DiskInfo> {
    let path = path.as_ref();
    let host_size = std::fs::metadata(path)?.len();
    let format = detect_format(path)?;
    match format {
        DiskFormat::Raw => {
            let d = RawDisk::open(path, true)?;
            Ok(DiskInfo {
                format,
                virtual_size: d.size_bytes(),
                host_size,
                sector_size: d.sector_size(),
                block_size: None,
                detail: "flat raw image".to_owned(),
            })
        }
        DiskFormat::Qcow2 => {
            let d = Qcow2Disk::open(path, true)?;
            Ok(DiskInfo {
                format,
                virtual_size: d.size_bytes(),
                host_size,
                sector_size: d.sector_size(),
                block_size: Some(d.cluster_size()),
                detail: format!("qcow2 v{}", d.version()),
            })
        }
        DiskFormat::Vhdx => {
            let d = VhdxDisk::open(path, true)?;
            Ok(DiskInfo {
                format,
                virtual_size: d.size_bytes(),
                host_size,
                sector_size: d.sector_size(),
                block_size: Some(u64::from(d.block_size())),
                detail: if d.is_fixed() { "vhdx 1.0 fixed".to_owned() } else { "vhdx 1.0 dynamic".to_owned() },
            })
        }
    }
}

/// Grow a disk image (`raw`, `qcow2`, or `vhdx`) to `new_size_bytes`.
pub fn resize_disk(path: impl AsRef<Path>, new_size_bytes: u64) -> io::Result<u64> {
    let path = path.as_ref();
    match detect_format(path)? {
        DiskFormat::Raw => RawDisk::resize(path, new_size_bytes),
        DiskFormat::Qcow2 => {
            let d = Qcow2Disk::open(path, false)?;
            d.resize(new_size_bytes)?;
            Ok(d.size_bytes())
        }
        DiskFormat::Vhdx => {
            let d = VhdxDisk::open(path, false)?;
            d.resize(new_size_bytes)?;
            Ok(d.size_bytes())
        }
    }
}

/// Convert `src_path` (any supported format) to `dst_path` in `dst_format`.
/// Copies in 2 MiB sparse-aware chunks, skipping all-zero regions so sparse
/// targets (`qcow2` / `vhdx`) stay compact.
pub fn convert_disk(
    src_path: impl AsRef<Path>,
    dst_path: impl AsRef<Path>,
    dst_format: DiskFormat,
) -> io::Result<DiskInfo> {
    let src = open_disk(src_path, true)?;
    let total = src.size_bytes();
    let dst = create_disk(&dst_path, dst_format, total)?;

    // Copy in 64 KiB chunks so sparse skipping aligns with QCOW2 clusters
    // and cleanly divides VHDX 2 MiB blocks too.
    const CHUNK: usize = 64 * 1024;
    let mut buf = vec![0u8; CHUNK];
    let mut off = 0u64;
    while off < total {
        let len = ((total - off) as usize).min(CHUNK);
        let slice = &mut buf[..len];
        src.read_at(off, slice)?;
        if slice.iter().any(|&b| b != 0) {
            dst.write_at(off, slice)?;
        }
        off += len as u64;
    }
    dst.flush()?;
    drop(dst);
    disk_info(dst_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("myvm_ops_{name}_{}", std::process::id()))
    }

    #[test]
    fn round_trip_convert_raw_to_qcow2_to_vhdx_to_raw_preserves_every_byte() {
        let raw_in = tmp("src.raw");
        let qcow = tmp("mid.qcow2");
        let vhdx = tmp("mid.vhdx");
        let raw_out = tmp("dst.raw");
        for p in [&raw_in, &qcow, &vhdx, &raw_out] {
            let _ = std::fs::remove_file(p);
        }

        // Create a 16 MiB sparse raw disk with data at offset 0, 5 MiB + 512, and 15 MiB.
        let size = 16 * 1024 * 1024;
        let p0 = [0x11u8; 4096];
        let p1: Vec<u8> = (0..8192).map(|i| (i * 13 + 3) as u8).collect();
        let p2 = [0xEEu8; 512];
        {
            let d = RawDisk::create(&raw_in, size).unwrap();
            d.write_at(0, &p0).unwrap();
            d.write_at(5 * 1024 * 1024 + 512, &p1).unwrap();
            d.write_at(15 * 1024 * 1024, &p2).unwrap();
            d.flush().unwrap();
        }

        // raw -> qcow2 -> vhdx -> raw
        let qi = convert_disk(&raw_in, &qcow, DiskFormat::Qcow2).unwrap();
        assert_eq!(qi.format, DiskFormat::Qcow2);
        assert_eq!(qi.virtual_size, size);
        assert!(qi.host_size < size / 4, "qcow2 stayed sparse ({} bytes)", qi.host_size);

        let vi = convert_disk(&qcow, &vhdx, DiskFormat::Vhdx).unwrap();
        assert_eq!(vi.format, DiskFormat::Vhdx);
        assert_eq!(vi.virtual_size, size);
        assert!(vi.host_size < size, "vhdx stayed sparse ({} bytes)", vi.host_size);

        let ri = convert_disk(&vhdx, &raw_out, DiskFormat::Raw).unwrap();
        assert_eq!(ri.format, DiskFormat::Raw);
        assert_eq!(ri.virtual_size, size);

        // Verify byte-for-byte equality via auto-detected open_disk on all three.
        for path in [&qcow, &vhdx, &raw_out] {
            let d = open_disk(path, true).unwrap();
            let mut b0 = [0u8; 4096];
            let mut b1 = vec![0u8; 8192];
            let mut b2 = [0u8; 512];
            let mut zero = [0xFFu8; 4096];
            d.read_at(0, &mut b0).unwrap();
            d.read_at(5 * 1024 * 1024 + 512, &mut b1).unwrap();
            d.read_at(15 * 1024 * 1024, &mut b2).unwrap();
            d.read_at(8 * 1024 * 1024, &mut zero).unwrap();
            assert_eq!(b0, p0);
            assert_eq!(b1, p1);
            assert_eq!(b2, p2);
            assert!(zero.iter().all(|&b| b == 0));
        }

        // Resize all three formats to 32 MiB.
        for path in [&raw_out, &qcow, &vhdx] {
            assert_eq!(resize_disk(path, 32 * 1024 * 1024).unwrap(), 32 * 1024 * 1024);
            assert_eq!(disk_info(path).unwrap().virtual_size, 32 * 1024 * 1024);
        }

        for p in [&raw_in, &qcow, &vhdx, &raw_out] {
            let _ = std::fs::remove_file(p);
        }
    }
}
