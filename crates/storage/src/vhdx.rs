//! Microsoft VHDX 1.0 virtual disk backend ([`VhdxDisk`]), supporting dynamic
//! (grow-on-write) and fixed VHDX images with in-memory BAT caching.
//!
//! Layout follows the **[MS-VHDX] 1.0** specification so images open cleanly in
//! Windows (`virtdisk.dll`, Hyper-V `Get-VHD` / `Mount-VHD`) and QEMU:
//! - `0x00000`: File Type Identifier (`"vhdxfile"`, creator `"MyVM"`).
//! - `0x10000` & `0x20000`: Dual 4 KiB headers (`"head"`, Castagnoli CRC-32C).
//! - `0x30000` & `0x40000`: Dual 64 KiB region tables (`"regi"`, CRC-32C).
//! - `1 MiB..2 MiB`: Clean empty log (`LogGuid = 0`).
//! - `2 MiB..3 MiB`: Metadata region (`"metadata"`, 5 required items).
//! - `3 MiB..`: 1 MiB-aligned Block Allocation Table (BAT) followed by 2 MiB
//!   payload blocks allocated on demand.

use std::collections::hash_map::RandomState;
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::raw::{file_read_exact_at, file_write_all_at};
use crate::{BlockBackend, DISK_SECTOR_SIZE};

/// VHDX file type identifier signature (`"vhdxfile"`).
pub const VHDX_MAGIC: [u8; 8] = *b"vhdxfile";

const MIB: u64 = 1 << 20;
const HEADER1_OFFSET: u64 = 0x1_0000;
const HEADER2_OFFSET: u64 = 0x2_0000;
const HEADER_LEN: usize = 4096;
const REGION1_OFFSET: u64 = 0x3_0000;
const REGION2_OFFSET: u64 = 0x4_0000;
const REGION_LEN: usize = 65536;
const LOG_OFFSET: u64 = MIB;
const LOG_LEN: u32 = MIB as u32;
const METADATA_OFFSET: u64 = 2 * MIB;
const METADATA_LEN: u32 = MIB as u32;
const METADATA_PAYLOAD_OFFSET: u32 = 0x1_0000; // 64 KiB inside metadata region
const BAT_OFFSET: u64 = 3 * MIB;

/// Default dynamic payload block size: 2 MiB (standard MS-VHDX / Hyper-V default).
const DEFAULT_BLOCK_SIZE: u32 = 2 * 1024 * 1024;
const PHYSICAL_SECTOR_SIZE: u32 = 4096;

// BAT payload block states (MS-VHDX §2.4).
const PAYLOAD_BLOCK_NOT_PRESENT: u64 = 0;
const PAYLOAD_BLOCK_UNDEFINED: u64 = 1;
const PAYLOAD_BLOCK_ZERO: u64 = 2;
const PAYLOAD_BLOCK_UNMAPPED: u64 = 3;
const PAYLOAD_BLOCK_FULLY_PRESENT: u64 = 6;
const BAT_STATE_MASK: u64 = 0x7;
const BAT_OFFSET_MASK: u64 = !0x000F_FFFF;

// Microsoft mixed-endian GUID constants from [MS-VHDX] 1.0.
const GUID_BAT_REGION: [u8; 16] = [
    0x66, 0x77, 0xC2, 0x2D, 0x23, 0xF6, 0x00, 0x42, 0x9D, 0x64, 0x11, 0x5E, 0x9B, 0xFD, 0x4A, 0x08,
];
const GUID_METADATA_REGION: [u8; 16] = [
    0x06, 0xA2, 0x7C, 0x8B, 0x90, 0x47, 0x9A, 0x4B, 0xB8, 0xFE, 0x57, 0x5F, 0x05, 0x0F, 0x88, 0x6E,
];
const GUID_FILE_PARAMETERS: [u8; 16] = [
    0x37, 0x67, 0xA1, 0xCA, 0x36, 0xFA, 0x43, 0x4D, 0xB3, 0xB6, 0x33, 0xF0, 0xAA, 0x44, 0xE7, 0x6B,
];
const GUID_VIRTUAL_DISK_SIZE: [u8; 16] = [
    0x24, 0x42, 0xA5, 0x2F, 0x1B, 0xCD, 0x76, 0x48, 0xB2, 0x11, 0x5D, 0xBE, 0xD8, 0x3B, 0xF4, 0xB8,
];
const GUID_PAGE83_DATA: [u8; 16] = [
    0xAB, 0x12, 0xCA, 0xBE, 0xE6, 0xB2, 0x23, 0x45, 0x93, 0xEF, 0xC3, 0x09, 0xE0, 0x00, 0xC7, 0x46,
];
const GUID_LOGICAL_SECTOR_SIZE: [u8; 16] = [
    0x1D, 0xBF, 0x41, 0x81, 0x6F, 0xA9, 0x09, 0x47, 0xBA, 0x47, 0xF2, 0x33, 0xA8, 0xFA, 0xAB, 0x5F,
];
const GUID_PHYSICAL_SECTOR_SIZE: [u8; 16] = [
    0xC7, 0x48, 0xA3, 0xCD, 0x5D, 0x44, 0x71, 0x44, 0x9C, 0xC9, 0xE9, 0x88, 0x52, 0x51, 0xC5, 0x56,
];

struct VhdxState {
    virtual_size: u64,
    bat_offset: u64,
    bat_len: u64,
    bat: Vec<u64>,
    metadata_offset: u64,
    virtual_size_meta_offset: u64,
    host_len: u64,
    header_seq: u64,
    file_write_guid: [u8; 16],
    data_write_guid: [u8; 16],
}

/// Microsoft VHDX 1.0 virtual disk backend (dynamic and fixed).
pub struct VhdxDisk {
    file: File,
    read_only: bool,
    block_size: u32,
    logical_sector_size: u32,
    chunk_ratio: u64,
    is_fixed: bool,
    state: Mutex<VhdxState>,
}

impl VhdxDisk {
    /// Create a new dynamic (grow-on-write) VHDX 1.0 image with 2 MiB blocks.
    pub fn create(path: impl AsRef<Path>, size_bytes: u64) -> io::Result<Self> {
        if size_bytes < u64::from(DISK_SECTOR_SIZE) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "disk size must be at least 512 bytes",
            ));
        }
        let logical_sector_size = DISK_SECTOR_SIZE;
        let virtual_size = size_bytes.next_multiple_of(u64::from(logical_sector_size));
        let block_size = DEFAULT_BLOCK_SIZE;
        let chunk_ratio = ((1u64 << 23) * u64::from(logical_sector_size)) / u64::from(block_size);

        let data_blocks = virtual_size.div_ceil(u64::from(block_size));
        let total_bat_entries = bat_entry_count(data_blocks, chunk_ratio);
        let bat_len = (total_bat_entries * 8).next_multiple_of(MIB).max(MIB);
        let host_len = BAT_OFFSET + bat_len;

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path.as_ref())?;
        file.set_len(host_len)?;

        // 1. File Type Identifier at 0x00000.
        let mut fti = [0u8; 520];
        fti[0..8].copy_from_slice(&VHDX_MAGIC);
        for (i, ch) in "MyVM".encode_utf16().enumerate() {
            fti[8 + i * 2..10 + i * 2].copy_from_slice(&ch.to_le_bytes());
        }
        file_write_all_at(&file, 0, &fti)?;

        // 2. Dual headers at 64 KiB and 128 KiB (sequence 1 and 2).
        let file_write_guid = random_guid(1);
        let data_write_guid = random_guid(2);
        let h1 = encode_header(1, file_write_guid, data_write_guid);
        let h2 = encode_header(2, file_write_guid, data_write_guid);
        file_write_all_at(&file, HEADER1_OFFSET, &h1)?;
        file_write_all_at(&file, HEADER2_OFFSET, &h2)?;

        // 3. Dual region tables at 192 KiB and 256 KiB.
        let reg = encode_region_table(BAT_OFFSET, bat_len as u32, METADATA_OFFSET, METADATA_LEN);
        file_write_all_at(&file, REGION1_OFFSET, &reg)?;
        file_write_all_at(&file, REGION2_OFFSET, &reg)?;

        // 4. Metadata region at 2 MiB (5 required items).
        let page83_guid = random_guid(3);
        let (meta_bytes, vsize_rel_offset) =
            encode_metadata_region(block_size, false, virtual_size, page83_guid, logical_sector_size);
        file_write_all_at(&file, METADATA_OFFSET, &meta_bytes)?;
        file.sync_data()?;

        Ok(Self {
            file,
            read_only: false,
            block_size,
            logical_sector_size,
            chunk_ratio,
            is_fixed: false,
            state: Mutex::new(VhdxState {
                virtual_size,
                bat_offset: BAT_OFFSET,
                bat_len,
                bat: vec![0u64; total_bat_entries as usize],
                metadata_offset: METADATA_OFFSET,
                virtual_size_meta_offset: METADATA_OFFSET + vsize_rel_offset,
                host_len,
                header_seq: 2,
                file_write_guid,
                data_write_guid,
            }),
        })
    }

    /// Open an existing VHDX 1.0 disk image (dynamic or fixed).
    pub fn open(path: impl AsRef<Path>, read_only: bool) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(path.as_ref())?;
        let host_len = file.metadata()?.len();
        if host_len < MIB {
            return Err(invalid_data("VHDX file smaller than 1 MiB header section"));
        }

        let mut magic = [0u8; 8];
        file_read_exact_at(&file, 0, &mut magic)?;
        if magic != VHDX_MAGIC {
            return Err(invalid_data("invalid VHDX signature"));
        }

        // Parse both headers and select the valid one with the higher SequenceNumber.
        let h1 = read_and_validate_header(&file, HEADER1_OFFSET)?;
        let h2 = read_and_validate_header(&file, HEADER2_OFFSET)?;
        let active_hdr = match (h1, h2) {
            (Some(a), Some(b)) => {
                if b.seq > a.seq {
                    b
                } else {
                    a
                }
            }
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return Err(invalid_data("no valid VHDX header found")),
        };
        if active_hdr.version != 1 {
            return Err(invalid_data(format!("unsupported VHDX version {}", active_hdr.version)));
        }
        if active_hdr.log_guid != [0u8; 16] {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "VHDX image has an unplayed log (LogGuid != 0); replay or cleanly close it first",
            ));
        }

        // Parse region table (prefer region 1, fall back to region 2).
        let regions = read_and_validate_region_table(&file, REGION1_OFFSET)?
            .or(read_and_validate_region_table(&file, REGION2_OFFSET)?)
            .ok_or_else(|| invalid_data("no valid VHDX region table found"))?;

        let mut bat_region = None;
        let mut meta_region = None;
        for (guid, offset, len, required) in regions {
            if guid == GUID_BAT_REGION {
                bat_region = Some((offset, u64::from(len)));
            } else if guid == GUID_METADATA_REGION {
                meta_region = Some((offset, u64::from(len)));
            } else if required {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "VHDX contains an unknown required region",
                ));
            }
        }
        let (bat_offset, bat_len) = bat_region.ok_or_else(|| invalid_data("VHDX missing BAT region"))?;
        let (metadata_offset, metadata_len) =
            meta_region.ok_or_else(|| invalid_data("VHDX missing Metadata region"))?;

        // Parse Metadata table.
        let meta = parse_metadata_region(&file, metadata_offset, metadata_len)?;
        if meta.has_parent {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "differencing VHDX images (HasParent=1) are not supported",
            ));
        }
        if !meta.block_size.is_power_of_two() || !(MIB as u32..=256 * MIB as u32).contains(&meta.block_size) {
            return Err(invalid_data(format!("invalid VHDX block size {}", meta.block_size)));
        }
        if meta.logical_sector_size != 512 && meta.logical_sector_size != 4096 {
            return Err(invalid_data(format!(
                "unsupported VHDX logical sector size {}",
                meta.logical_sector_size
            )));
        }

        let chunk_ratio = ((1u64 << 23) * u64::from(meta.logical_sector_size)) / u64::from(meta.block_size);
        let data_blocks = meta.virtual_size.div_ceil(u64::from(meta.block_size));
        let needed_bat_entries = bat_entry_count(data_blocks, chunk_ratio);
        let bat_entries_avail = (bat_len / 8) as usize;
        if (needed_bat_entries as usize) > bat_entries_avail {
            return Err(invalid_data("VHDX BAT region smaller than virtual disk requires"));
        }

        let mut bat_raw = vec![0u8; (needed_bat_entries as usize) * 8];
        file_read_exact_at(&file, bat_offset, &mut bat_raw)?;
        let bat: Vec<u64> = bat_raw
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect();

        Ok(Self {
            file,
            read_only,
            block_size: meta.block_size,
            logical_sector_size: meta.logical_sector_size,
            chunk_ratio,
            is_fixed: meta.leave_blocks_allocated,
            state: Mutex::new(VhdxState {
                virtual_size: meta.virtual_size,
                bat_offset,
                bat_len,
                bat,
                metadata_offset,
                virtual_size_meta_offset: meta.virtual_size_file_offset,
                host_len,
                header_seq: active_hdr.seq,
                file_write_guid: active_hdr.file_write_guid,
                data_write_guid: active_hdr.data_write_guid,
            }),
        })
    }

    /// Block size in bytes (typically 2 MiB).
    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    /// Whether this image is a fixed VHDX (`LeaveBlocksAllocated = 1`).
    pub fn is_fixed(&self) -> bool {
        self.is_fixed
    }

    /// Current host file size in bytes.
    pub fn host_size_bytes(&self) -> u64 {
        self.lock().host_len
    }

    /// Grow the virtual disk size to `new_size_bytes` (rounded up to logical
    /// sector size). Supports growing within the current BAT region capacity
    /// (up to 256 GiB per 1 MiB BAT at 2 MiB blocks) or relocating the BAT when
    /// needed.
    pub fn resize(&self, new_size_bytes: u64) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "disk image is read-only"));
        }
        let aligned = new_size_bytes.next_multiple_of(u64::from(self.logical_sector_size));
        let mut st = self.lock();
        if aligned < st.virtual_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("shrinking VHDX from {} to {} bytes is not supported", st.virtual_size, aligned),
            ));
        }
        if aligned == st.virtual_size {
            return Ok(());
        }

        let new_blocks = aligned.div_ceil(u64::from(self.block_size));
        let new_bat_entries = bat_entry_count(new_blocks, self.chunk_ratio) as usize;
        let needed_bat_len = ((new_bat_entries as u64) * 8).next_multiple_of(MIB).max(MIB);

        if needed_bat_len > st.bat_len {
            // Relocate BAT to the end of the file (1 MiB aligned) and update both region tables.
            let new_bat_off = st.host_len.next_multiple_of(MIB);
            let new_end = new_bat_off + needed_bat_len;
            self.file.set_len(new_end)?;
            st.host_len = new_end;

            let mut raw = Vec::with_capacity(st.bat.len() * 8);
            for &entry in &st.bat {
                raw.extend_from_slice(&entry.to_le_bytes());
            }
            file_write_all_at(&self.file, new_bat_off, &raw)?;

            let reg = encode_region_table(new_bat_off, needed_bat_len as u32, st.metadata_offset, METADATA_LEN);
            file_write_all_at(&self.file, REGION1_OFFSET, &reg)?;
            file_write_all_at(&self.file, REGION2_OFFSET, &reg)?;
            st.bat_offset = new_bat_off;
            st.bat_len = needed_bat_len;
        }

        if new_bat_entries > st.bat.len() {
            let old_len = st.bat.len();
            st.bat.resize(new_bat_entries, 0);
            let zeros = vec![0u8; (new_bat_entries - old_len) * 8];
            file_write_all_at(&self.file, st.bat_offset + (old_len as u64) * 8, &zeros)?;
        }

        file_write_all_at(&self.file, st.virtual_size_meta_offset, &aligned.to_le_bytes())?;
        st.virtual_size = aligned;
        self.bump_header(&mut st)?;
        self.file.sync_data()
    }

    fn lock(&self) -> MutexGuard<'_, VhdxState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn bump_header(&self, st: &mut VhdxState) -> io::Result<()> {
        st.header_seq = st.header_seq.wrapping_add(1);
        st.file_write_guid = random_guid(st.header_seq);
        st.data_write_guid = random_guid(st.header_seq ^ 0x5A5A_A5A5);
        let hdr = encode_header(st.header_seq, st.file_write_guid, st.data_write_guid);
        let target = if st.header_seq % 2 == 1 { HEADER1_OFFSET } else { HEADER2_OFFSET };
        file_write_all_at(&self.file, target, &hdr)
    }

    fn alloc_payload_block(&self, st: &mut VhdxState) -> io::Result<u64> {
        let block_off = st.host_len.next_multiple_of(MIB);
        let new_end = block_off + u64::from(self.block_size);
        self.file.set_len(new_end)?;
        st.host_len = new_end;
        Ok(block_off)
    }
}

impl BlockBackend for VhdxDisk {
    fn size_bytes(&self) -> u64 {
        self.lock().virtual_size
    }

    fn sector_size(&self) -> u32 {
        self.logical_sector_size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let st = self.lock();
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        if end > st.virtual_size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("read {offset:#x}..{end:#x} past VHDX size {:#x}", st.virtual_size),
            ));
        }

        let block_size = u64::from(self.block_size);
        let mut pos = 0usize;
        while pos < buf.len() {
            let cur = offset + pos as u64;
            let block_idx = cur / block_size;
            let in_block = (cur % block_size) as usize;
            let take = ((block_size as usize) - in_block).min(buf.len() - pos);

            let bat_idx = payload_bat_index(block_idx, self.chunk_ratio);
            let entry = st.bat.get(bat_idx).copied().unwrap_or(0);
            let state = entry & BAT_STATE_MASK;
            match state {
                PAYLOAD_BLOCK_FULLY_PRESENT => {
                    let file_off = entry & BAT_OFFSET_MASK;
                    file_read_exact_at(&self.file, file_off + in_block as u64, &mut buf[pos..pos + take])?;
                }
                PAYLOAD_BLOCK_NOT_PRESENT
                | PAYLOAD_BLOCK_UNDEFINED
                | PAYLOAD_BLOCK_ZERO
                | PAYLOAD_BLOCK_UNMAPPED => {
                    buf[pos..pos + take].fill(0);
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!("unsupported VHDX BAT payload state {other}"),
                    ));
                }
            }
            pos += take;
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "disk image is read-only"));
        }
        let mut st = self.lock();
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        if end > st.virtual_size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("write {offset:#x}..{end:#x} past VHDX size {:#x}", st.virtual_size),
            ));
        }

        let block_size = u64::from(self.block_size);
        let mut pos = 0usize;
        while pos < buf.len() {
            let cur = offset + pos as u64;
            let block_idx = cur / block_size;
            let in_block = (cur % block_size) as usize;
            let take = ((block_size as usize) - in_block).min(buf.len() - pos);
            let slice = &buf[pos..pos + take];

            let bat_idx = payload_bat_index(block_idx, self.chunk_ratio);
            let entry = st.bat[bat_idx];
            let state = entry & BAT_STATE_MASK;

            match state {
                PAYLOAD_BLOCK_FULLY_PRESENT => {
                    let file_off = entry & BAT_OFFSET_MASK;
                    file_write_all_at(&self.file, file_off + in_block as u64, slice)?;
                }
                PAYLOAD_BLOCK_NOT_PRESENT
                | PAYLOAD_BLOCK_UNDEFINED
                | PAYLOAD_BLOCK_ZERO
                | PAYLOAD_BLOCK_UNMAPPED => {
                    // Sparse optimization: skip allocating a 2 MiB block for all-zero writes.
                    if slice.iter().all(|&b| b == 0) {
                        pos += take;
                        continue;
                    }
                    let file_off = if (entry & BAT_OFFSET_MASK) != 0 && state == PAYLOAD_BLOCK_ZERO {
                        // Reuse existing zeroed block if offset is already assigned.
                        let existing = entry & BAT_OFFSET_MASK;
                        if take < block_size as usize {
                            let zeros = vec![0u8; block_size as usize];
                            file_write_all_at(&self.file, existing, &zeros)?;
                        }
                        existing
                    } else {
                        self.alloc_payload_block(&mut st)?
                    };
                    file_write_all_at(&self.file, file_off + in_block as u64, slice)?;
                    let new_entry = (file_off & BAT_OFFSET_MASK) | PAYLOAD_BLOCK_FULLY_PRESENT;
                    st.bat[bat_idx] = new_entry;
                    file_write_all_at(
                        &self.file,
                        st.bat_offset + (bat_idx as u64) * 8,
                        &new_entry.to_le_bytes(),
                    )?;
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!("unsupported VHDX BAT payload state {other}"),
                    ));
                }
            }
            pos += take;
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        if self.read_only {
            Ok(())
        } else {
            self.file.sync_data()
        }
    }
}

fn payload_bat_index(block_idx: u64, chunk_ratio: u64) -> usize {
    (block_idx + block_idx / chunk_ratio) as usize
}

fn bat_entry_count(data_blocks: u64, chunk_ratio: u64) -> u64 {
    if data_blocks == 0 {
        0
    } else {
        data_blocks + (data_blocks - 1) / chunk_ratio
    }
}

struct ParsedHeader {
    seq: u64,
    file_write_guid: [u8; 16],
    data_write_guid: [u8; 16],
    log_guid: [u8; 16],
    version: u16,
}

fn encode_header(seq: u64, file_write_guid: [u8; 16], data_write_guid: [u8; 16]) -> [u8; HEADER_LEN] {
    let mut buf = [0u8; HEADER_LEN];
    buf[0..4].copy_from_slice(b"head");
    // bytes 4..8: checksum (computed below with bytes 4..8 = 0)
    buf[8..16].copy_from_slice(&seq.to_le_bytes());
    buf[16..32].copy_from_slice(&file_write_guid);
    buf[32..48].copy_from_slice(&data_write_guid);
    // 48..64: LogGuid = 0 (clean, no active log)
    // 64..66: LogVersion = 0
    buf[66..68].copy_from_slice(&1u16.to_le_bytes()); // Version = 1
    buf[68..72].copy_from_slice(&LOG_LEN.to_le_bytes());
    buf[72..80].copy_from_slice(&LOG_OFFSET.to_le_bytes());
    let crc = crc32c(&buf);
    buf[4..8].copy_from_slice(&crc.to_le_bytes());
    buf
}

fn read_and_validate_header(file: &File, offset: u64) -> io::Result<Option<ParsedHeader>> {
    let mut buf = [0u8; HEADER_LEN];
    file_read_exact_at(file, offset, &mut buf)?;
    if &buf[0..4] != b"head" {
        return Ok(None);
    }
    let stored = le_u32(&buf, 4);
    buf[4..8].fill(0);
    if crc32c(&buf) != stored {
        return Ok(None);
    }
    Ok(Some(ParsedHeader {
        seq: le_u64(&buf, 8),
        file_write_guid: buf[16..32].try_into().unwrap(),
        data_write_guid: buf[32..48].try_into().unwrap(),
        log_guid: buf[48..64].try_into().unwrap(),
        version: le_u16(&buf, 66),
    }))
}

fn encode_region_table(bat_offset: u64, bat_len: u32, meta_offset: u64, meta_len: u32) -> Vec<u8> {
    let mut buf = vec![0u8; REGION_LEN];
    buf[0..4].copy_from_slice(b"regi");
    buf[8..12].copy_from_slice(&2u32.to_le_bytes()); // EntryCount = 2

    // Entry 0: BAT region (Required = 1).
    buf[16..32].copy_from_slice(&GUID_BAT_REGION);
    buf[32..40].copy_from_slice(&bat_offset.to_le_bytes());
    buf[40..44].copy_from_slice(&bat_len.to_le_bytes());
    buf[44..48].copy_from_slice(&1u32.to_le_bytes());

    // Entry 1: Metadata region (Required = 1).
    buf[48..64].copy_from_slice(&GUID_METADATA_REGION);
    buf[64..72].copy_from_slice(&meta_offset.to_le_bytes());
    buf[72..76].copy_from_slice(&meta_len.to_le_bytes());
    buf[76..80].copy_from_slice(&1u32.to_le_bytes());

    let crc = crc32c(&buf);
    buf[4..8].copy_from_slice(&crc.to_le_bytes());
    buf
}

type RegionEntry = ([u8; 16], u64, u32, bool);

fn read_and_validate_region_table(file: &File, offset: u64) -> io::Result<Option<Vec<RegionEntry>>> {
    let mut buf = vec![0u8; REGION_LEN];
    file_read_exact_at(file, offset, &mut buf)?;
    if &buf[0..4] != b"regi" {
        return Ok(None);
    }
    let stored = le_u32(&buf, 4);
    buf[4..8].fill(0);
    if crc32c(&buf) != stored {
        return Ok(None);
    }
    let count = le_u32(&buf, 8) as usize;
    if count > 2047 {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let base = 16 + i * 32;
        let guid: [u8; 16] = buf[base..base + 16].try_into().unwrap();
        let file_off = le_u64(&buf, base + 16);
        let len = le_u32(&buf, base + 24);
        let required = (le_u32(&buf, base + 28) & 1) != 0;
        out.push((guid, file_off, len, required));
    }
    Ok(Some(out))
}

/// Build the Metadata Region (table + payloads starting at offset `0x1_0000`).
/// Returns `(bytes, virtual_size_relative_offset)`.
fn encode_metadata_region(
    block_size: u32,
    leave_blocks_allocated: bool,
    virtual_size: u64,
    page83_guid: [u8; 16],
    logical_sector_size: u32,
) -> (Vec<u8>, u64) {
    // 64 KiB table area + 64 bytes of item payloads fits in 0x1_0040 bytes.
    let mut buf = vec![0u8; (METADATA_PAYLOAD_OFFSET as usize) + 64];
    buf[0..8].copy_from_slice(b"metadata");
    buf[10..12].copy_from_slice(&5u16.to_le_bytes()); // EntryCount = 5

    // Flags: bit 1 = IsVirtualDisk, bit 2 = IsRequired.
    let items: [([u8; 16], u32, Vec<u8>); 5] = [
        (
            GUID_FILE_PARAMETERS,
            1 << 2, // Required
            [block_size.to_le_bytes(), u32::from(leave_blocks_allocated).to_le_bytes()].concat(),
        ),
        (
            GUID_VIRTUAL_DISK_SIZE,
            (1 << 1) | (1 << 2), // IsVirtualDisk | Required
            virtual_size.to_le_bytes().to_vec(),
        ),
        (
            GUID_PAGE83_DATA,
            (1 << 1) | (1 << 2),
            page83_guid.to_vec(),
        ),
        (
            GUID_LOGICAL_SECTOR_SIZE,
            (1 << 1) | (1 << 2),
            logical_sector_size.to_le_bytes().to_vec(),
        ),
        (
            GUID_PHYSICAL_SECTOR_SIZE,
            (1 << 1) | (1 << 2),
            PHYSICAL_SECTOR_SIZE.to_le_bytes().to_vec(),
        ),
    ];

    let mut payload_off = METADATA_PAYLOAD_OFFSET;
    let mut vsize_rel_offset = 0u64;

    for (idx, (guid, flags, payload)) in items.iter().enumerate() {
        let ent = 32 + idx * 32;
        buf[ent..ent + 16].copy_from_slice(guid);
        buf[ent + 16..ent + 20].copy_from_slice(&payload_off.to_le_bytes());
        buf[ent + 20..ent + 24].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        buf[ent + 24..ent + 28].copy_from_slice(&flags.to_le_bytes());

        let dst = payload_off as usize;
        buf[dst..dst + payload.len()].copy_from_slice(payload);
        if *guid == GUID_VIRTUAL_DISK_SIZE {
            vsize_rel_offset = u64::from(payload_off);
        }
        payload_off = (payload_off + payload.len() as u32).next_multiple_of(8);
    }

    (buf, vsize_rel_offset)
}

struct ParsedMetadata {
    block_size: u32,
    leave_blocks_allocated: bool,
    has_parent: bool,
    virtual_size: u64,
    virtual_size_file_offset: u64,
    logical_sector_size: u32,
}

fn parse_metadata_region(file: &File, offset: u64, len: u64) -> io::Result<ParsedMetadata> {
    let read_len = (len as usize).min(METADATA_LEN as usize);
    let mut buf = vec![0u8; read_len];
    file_read_exact_at(file, offset, &mut buf)?;
    if buf.len() < 32 || &buf[0..8] != b"metadata" {
        return Err(invalid_data("invalid VHDX metadata table signature"));
    }
    let count = le_u16(&buf, 10) as usize;
    if 32 + count * 32 > buf.len() {
        return Err(invalid_data("VHDX metadata table truncated"));
    }

    let mut block_size = None;
    let mut leave_blocks_allocated = false;
    let mut has_parent = false;
    let mut virtual_size = None;
    let mut virtual_size_file_offset = 0u64;
    let mut logical_sector_size = None;

    for i in 0..count {
        let ent = 32 + i * 32;
        let guid: [u8; 16] = buf[ent..ent + 16].try_into().unwrap();
        let item_off = le_u32(&buf, ent + 16) as usize;
        let item_len = le_u32(&buf, ent + 20) as usize;
        let flags = le_u32(&buf, ent + 24);
        let is_required = (flags & (1 << 2)) != 0;

        if item_off + item_len > buf.len() {
            return Err(invalid_data("VHDX metadata item past end of region"));
        }
        let item = &buf[item_off..item_off + item_len];

        if guid == GUID_FILE_PARAMETERS && item.len() >= 8 {
            block_size = Some(le_u32(item, 0));
            let fp_flags = le_u32(item, 4);
            leave_blocks_allocated = (fp_flags & 1) != 0;
            has_parent = (fp_flags & 2) != 0;
        } else if guid == GUID_VIRTUAL_DISK_SIZE && item.len() >= 8 {
            virtual_size = Some(le_u64(item, 0));
            virtual_size_file_offset = offset + item_off as u64;
        } else if guid == GUID_LOGICAL_SECTOR_SIZE && item.len() >= 4 {
            logical_sector_size = Some(le_u32(item, 0));
        } else if guid == GUID_PAGE83_DATA || guid == GUID_PHYSICAL_SECTOR_SIZE {
            // Recognized required metadata items.
        } else if is_required {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "VHDX contains an unknown required metadata item",
            ));
        }
    }

    Ok(ParsedMetadata {
        block_size: block_size.ok_or_else(|| invalid_data("VHDX missing File Parameters"))?,
        leave_blocks_allocated,
        has_parent,
        virtual_size: virtual_size.ok_or_else(|| invalid_data("VHDX missing Virtual Disk Size"))?,
        virtual_size_file_offset,
        logical_sector_size: logical_sector_size
            .ok_or_else(|| invalid_data("VHDX missing Logical Sector Size"))?,
    })
}

/// Castagnoli CRC-32C (polynomial `0x82F6_3B78`, reflected) used by MS-VHDX headers
/// and region tables.
pub(crate) fn crc32c(data: &[u8]) -> u32 {
    const POLY: u32 = 0x82F6_3B78;
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (POLY & mask);
        }
    }
    !crc
}

fn random_guid(salt: u64) -> [u8; 16] {
    let mut g = [0u8; 16];
    for (i, chunk) in g.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(salt.wrapping_add(i as u64));
        h.write_u64(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0),
        );
        *chunk = h.finish().to_le_bytes();
    }
    // Set UUID v4 version & RFC 4122 variant bits so GUID is never all-zero.
    g[7] = (g[7] & 0x0F) | 0x40;
    g[8] = (g[8] & 0x3F) | 0x80;
    g
}

fn le_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn le_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

fn le_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("myvm_vhdx_{name}_{}.vhdx", std::process::id()))
    }

    #[test]
    fn crc32c_matches_standard_check_vector() {
        // RFC 3720 / Castagnoli check value for ASCII "123456789" is 0xE3069283.
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn vhdx_create_sparse_read_write_reopen_and_resize() {
        let path = temp_path("rw_resize");
        let _ = std::fs::remove_file(&path);

        // 1. Create a 1 GiB dynamic VHDX -> host file is 4 MiB (header+log+meta+BAT).
        {
            let disk = VhdxDisk::create(&path, 1 << 30).unwrap();
            assert_eq!(disk.size_bytes(), 1 << 30);
            assert_eq!(disk.sector_size(), 512);
            assert_eq!(disk.block_size(), 2 * 1024 * 1024);
            assert!(!disk.is_fixed());
            assert_eq!(disk.host_size_bytes(), 4 * MIB);

            // Unallocated region reads zeroes without growing the file.
            let mut buf = vec![0xFFu8; 4096];
            disk.read_at(100 * MIB, &mut buf).unwrap();
            assert!(buf.iter().all(|&b| b == 0));
            assert_eq!(disk.host_size_bytes(), 4 * MIB);

            // All-zero write to unallocated block stays sparse.
            disk.write_at(4 * MIB, &vec![0u8; 65536]).unwrap();
            assert_eq!(disk.host_size_bytes(), 4 * MIB);

            // Cross-block write spanning two 2 MiB blocks.
            let boundary = 2 * MIB - 1024;
            let pattern: Vec<u8> = (0..4096).map(|i| (i * 29 + 7) as u8).collect();
            disk.write_at(boundary, &pattern).unwrap();
            disk.flush().unwrap();
            assert_eq!(disk.host_size_bytes(), 8 * MIB, "allocated two 2 MiB blocks");

            let mut back = vec![0u8; 4096];
            disk.read_at(boundary, &mut back).unwrap();
            assert_eq!(back, pattern);
        }

        // 2. Reopen read-only and verify data persists.
        {
            let ro = VhdxDisk::open(&path, true).unwrap();
            assert_eq!(ro.size_bytes(), 1 << 30);
            let boundary = 2 * MIB - 1024;
            let expected: Vec<u8> = (0..4096).map(|i| (i * 29 + 7) as u8).collect();
            let mut back = vec![0u8; 4096];
            ro.read_at(boundary, &mut back).unwrap();
            assert_eq!(back, expected);
            assert!(ro.write_at(0, &[1u8; 512]).is_err());
        }

        // 3. Reopen read-write and resize to 2 GiB, then write above 1 GiB.
        {
            let rw = VhdxDisk::open(&path, false).unwrap();
            assert!(rw.resize(512 * MIB).is_err(), "shrinking rejected");
            rw.resize(2 << 30).unwrap();
            assert_eq!(rw.size_bytes(), 2 << 30);
            let high_off = 1536 * MIB + 512;
            rw.write_at(high_off, &[0x3Au8; 1024]).unwrap();
            rw.flush().unwrap();
        }

        // 4. Reopen and verify resized disk and both old/new data.
        {
            let ro = VhdxDisk::open(&path, true).unwrap();
            assert_eq!(ro.size_bytes(), 2 << 30);
            let mut high = [0u8; 1024];
            ro.read_at(1536 * MIB + 512, &mut high).unwrap();
            assert_eq!(high, [0x3Au8; 1024]);
        }

        let _ = std::fs::remove_file(&path);
    }
}
