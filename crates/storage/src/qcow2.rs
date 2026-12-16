//! QEMU QCOW2 v2/v3 virtual disk backend (`Qcow2Disk`) with in-memory L1/L2
//! and refcount block caching (PLAN.md §2).
//!
//! Layout follows QEMU's `docs/interop/qcow2.txt` specification:
//! - Big-endian 104-byte v3 header at offset 0 (`magic = "QFI\xfb"`).
//! - Default 64 KiB clusters (`cluster_bits = 16`), 16-bit refcounts
//!   (`refcount_order = 4`).
//! - Unallocated clusters read as zeroes without allocating host space.
//! - Every allocated cluster (header, refcount table, refcount blocks, L1, L2,
//!   and data clusters) maintains refcount `1` so `qemu-img check` sees a clean
//!   image.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::raw::{file_read_exact_at, file_write_all_at};
use crate::{BlockBackend, DISK_SECTOR_SIZE};

/// QCOW2 magic bytes (`"QFI\xfb"`).
pub const QCOW2_MAGIC: [u8; 4] = *b"QFI\xfb";
const QCOW2_VERSION_2: u32 = 2;
const QCOW2_VERSION_3: u32 = 3;
const HEADER_LEN_V3: u32 = 104;
const DEFAULT_CLUSTER_BITS: u32 = 16; // 64 KiB
const DEFAULT_REFCOUNT_ORDER: u32 = 4; // 16-bit refcounts

const OFLAG_COPIED: u64 = 1 << 63;
const OFLAG_COMPRESSED: u64 = 1 << 62;
const OFLAG_ZERO: u64 = 1 << 0;
const OFFSET_MASK: u64 = 0x00FF_FFFF_FFFF_FE00;

/// In-memory mutable metadata state for an open QCOW2 image.
struct Qcow2State {
    virtual_size: u64,
    l1_size: u32,
    l1_table_offset: u64,
    l1_table: Vec<u64>,
    refcount_table_offset: u64,
    refcount_table: Vec<u64>,
    /// Cached L2 tables keyed by host byte offset of the L2 cluster.
    l2_cache: HashMap<u64, Vec<u64>>,
    /// Cached 16-bit refcount blocks keyed by host byte offset of the refblock cluster.
    refblock_cache: HashMap<u64, Vec<u16>>,
    /// Next cluster index available for host allocation.
    next_alloc_cluster: u64,
    /// Current host file length in bytes.
    host_len: u64,
}

/// QEMU-compatible QCOW2 v2/v3 disk backend with cached L1/L2 and refcount metadata.
pub struct Qcow2Disk {
    file: File,
    read_only: bool,
    version: u32,
    cluster_bits: u32,
    cluster_size: u64,
    l2_bits: u32,
    l2_entries: u64,
    refcount_order: u32,
    state: Mutex<Qcow2State>,
}

impl Qcow2Disk {
    /// Create a new sparse QCOW2 v3 disk image with 64 KiB clusters.
    pub fn create(path: impl AsRef<Path>, size_bytes: u64) -> io::Result<Self> {
        if size_bytes < u64::from(DISK_SECTOR_SIZE) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "disk size must be at least 512 bytes",
            ));
        }
        let virtual_size = size_bytes.next_multiple_of(u64::from(DISK_SECTOR_SIZE));
        let cluster_bits = DEFAULT_CLUSTER_BITS;
        let cluster_size = 1u64 << cluster_bits;
        let l2_bits = cluster_bits - 3;
        let l2_entries = 1u64 << l2_bits;

        let l1_size_u64 = virtual_size.div_ceil(cluster_size * l2_entries).max(1);
        let l1_size = u32::try_from(l1_size_u64)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "virtual size exceeds QCOW2 L1 limit"))?;
        let l1_clusters = (u64::from(l1_size) * 8).div_ceil(cluster_size).max(1);

        // Cluster layout:
        //   0: header
        //   1: refcount table (1 cluster = 8192 refblocks = 16 TiB host space at 64 KiB clusters)
        //   2: refcount block 0 (32768 clusters = 2 GiB host space)
        //   3..3+l1_clusters: L1 table
        let refcount_table_offset = cluster_size;
        let refcount_table_clusters = 1u32;
        let refblock0_offset = 2 * cluster_size;
        let l1_table_offset = 3 * cluster_size;
        let total_init_clusters = 3 + l1_clusters;
        let host_len = total_init_clusters * cluster_size;

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path.as_ref())?;
        file.set_len(host_len)?;

        // Write v3 header at offset 0.
        let header = encode_v3_header(
            cluster_bits,
            virtual_size,
            l1_size,
            l1_table_offset,
            refcount_table_offset,
            refcount_table_clusters,
        );
        file_write_all_at(&file, 0, &header)?;

        // Write refcount table entry 0 -> refblock0_offset.
        let reftable_entries = (cluster_size / 8) as usize;
        let mut refcount_table = vec![0u64; reftable_entries];
        refcount_table[0] = refblock0_offset;
        file_write_all_at(&file, refcount_table_offset, &refblock0_offset.to_be_bytes())?;

        // Write refcount block 0 with refcount = 1 for every metadata cluster.
        let refblock_entries = (cluster_size / 2) as usize;
        let mut refblock0 = vec![0u16; refblock_entries];
        for slot in refblock0.iter_mut().take(total_init_clusters as usize) {
            *slot = 1;
        }
        let mut rb_bytes = vec![0u8; (total_init_clusters as usize) * 2];
        for (i, chunk) in rb_bytes.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *chunk = refblock0[i].to_be_bytes();
        }
        file_write_all_at(&file, refblock0_offset, &rb_bytes)?;
        file.sync_data()?;

        let mut refblock_cache = HashMap::new();
        refblock_cache.insert(refblock0_offset, refblock0);

        Ok(Self {
            file,
            read_only: false,
            version: QCOW2_VERSION_3,
            cluster_bits,
            cluster_size,
            l2_bits,
            l2_entries,
            refcount_order: DEFAULT_REFCOUNT_ORDER,
            state: Mutex::new(Qcow2State {
                virtual_size,
                l1_size,
                l1_table_offset,
                l1_table: vec![0u64; l1_size as usize],
                refcount_table_offset,
                refcount_table,
                l2_cache: HashMap::new(),
                refblock_cache,
                next_alloc_cluster: total_init_clusters,
                host_len,
            }),
        })
    }

    /// Open an existing QCOW2 v2 or v3 disk image.
    pub fn open(path: impl AsRef<Path>, read_only: bool) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(path.as_ref())?;
        let host_len = file.metadata()?.len();
        if host_len < 72 {
            return Err(invalid_data("QCOW2 file shorter than 72-byte header"));
        }

        let mut hdr = [0u8; HEADER_LEN_V3 as usize];
        let read_len = (host_len as usize).min(hdr.len());
        file_read_exact_at(&file, 0, &mut hdr[..read_len])?;

        if hdr[0..4] != QCOW2_MAGIC {
            return Err(invalid_data("invalid QCOW2 magic"));
        }
        let version = be_u32(&hdr, 4);
        if version != QCOW2_VERSION_2 && version != QCOW2_VERSION_3 {
            return Err(invalid_data(format!("unsupported QCOW2 version {version}")));
        }
        let backing_file_offset = be_u64(&hdr, 8);
        let backing_file_size = be_u32(&hdr, 16);
        if backing_file_offset != 0 || backing_file_size != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "QCOW2 images with external backing files are not supported yet",
            ));
        }
        let cluster_bits = be_u32(&hdr, 20);
        if !(9..=21).contains(&cluster_bits) {
            return Err(invalid_data(format!("invalid QCOW2 cluster_bits {cluster_bits}")));
        }
        let cluster_size = 1u64 << cluster_bits;
        let virtual_size = be_u64(&hdr, 24);
        let crypt_method = be_u32(&hdr, 32);
        if crypt_method != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("encrypted QCOW2 (crypt_method={crypt_method}) is not supported"),
            ));
        }
        let l1_size = be_u32(&hdr, 36);
        let l1_table_offset = be_u64(&hdr, 40);
        let refcount_table_offset = be_u64(&hdr, 48);
        let refcount_table_clusters = be_u32(&hdr, 56);

        let refcount_order = if version == QCOW2_VERSION_3 {
            if read_len < HEADER_LEN_V3 as usize {
                return Err(invalid_data("truncated QCOW2 v3 header"));
            }
            let incompat = be_u64(&hdr, 72);
            // Bit 0 is dirty bit; reject all other unknown incompatible features
            // (such as extended L2 entries or external data files).
            if incompat & !0x1 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("unsupported QCOW2 incompatible features {incompat:#x}"),
                ));
            }
            let order = be_u32(&hdr, 96);
            if order != DEFAULT_REFCOUNT_ORDER && !read_only {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("writing QCOW2 with refcount_order={order} is not supported (expected 4)"),
                ));
            }
            // Per QCOW2 spec: clear autoclear_features when opening read-write.
            if !read_only && be_u64(&hdr, 88) != 0 {
                file_write_all_at(&file, 88, &0u64.to_be_bytes())?;
            }
            order
        } else {
            DEFAULT_REFCOUNT_ORDER
        };

        // Load L1 table into memory.
        let mut l1_raw = vec![0u8; (l1_size as usize) * 8];
        if !l1_raw.is_empty() {
            file_read_exact_at(&file, l1_table_offset, &mut l1_raw)?;
        }
        let l1_table: Vec<u64> = l1_raw
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_be_bytes(*c))
            .collect();

        // Load refcount table into memory.
        let rt_bytes_len = (refcount_table_clusters as usize) * (cluster_size as usize);
        let mut rt_raw = vec![0u8; rt_bytes_len];
        if !rt_raw.is_empty() && refcount_table_offset + (rt_bytes_len as u64) <= host_len {
            file_read_exact_at(&file, refcount_table_offset, &mut rt_raw)?;
        }
        let refcount_table: Vec<u64> = rt_raw
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_be_bytes(*c))
            .collect();

        let next_alloc_cluster = host_len.div_ceil(cluster_size);
        let l2_bits = cluster_bits - 3;
        let l2_entries = 1u64 << l2_bits;

        Ok(Self {
            file,
            read_only,
            version,
            cluster_bits,
            cluster_size,
            l2_bits,
            l2_entries,
            refcount_order,
            state: Mutex::new(Qcow2State {
                virtual_size,
                l1_size,
                l1_table_offset,
                l1_table,
                refcount_table_offset,
                refcount_table,
                l2_cache: HashMap::new(),
                refblock_cache: HashMap::new(),
                next_alloc_cluster,
                host_len,
            }),
        })
    }

    /// QCOW2 format version (`2` or `3`).
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Cluster size in bytes (typically 65536).
    pub fn cluster_size(&self) -> u64 {
        self.cluster_size
    }

    /// Current host file size in bytes.
    pub fn host_size_bytes(&self) -> u64 {
        self.lock().host_len
    }

    /// Grow the virtual disk size to `new_size_bytes` (rounded up to 512 bytes).
    /// Shrinking is rejected to prevent data loss.
    pub fn resize(&self, new_size_bytes: u64) -> io::Result<()> {
        if self.read_only {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "disk image is read-only"));
        }
        let aligned = new_size_bytes.next_multiple_of(u64::from(DISK_SECTOR_SIZE));
        let mut st = self.lock();
        if aligned < st.virtual_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("shrinking QCOW2 from {} to {} bytes is not supported", st.virtual_size, aligned),
            ));
        }
        if aligned == st.virtual_size {
            return Ok(());
        }

        let new_l1_size_u64 = aligned.div_ceil(self.cluster_size * self.l2_entries).max(1);
        let new_l1_size = u32::try_from(new_l1_size_u64)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "resized disk exceeds QCOW2 L1 limit"))?;

        if new_l1_size > st.l1_size {
            let new_l1_clusters = (u64::from(new_l1_size) * 8).div_ceil(self.cluster_size);
            let new_l1_off = self.alloc_contiguous_clusters(&mut st, new_l1_clusters)?;
            let mut new_l1 = vec![0u64; new_l1_size as usize];
            new_l1[..st.l1_table.len()].copy_from_slice(&st.l1_table);
            let mut raw = Vec::with_capacity(new_l1.len() * 8);
            for &entry in &new_l1 {
                raw.extend_from_slice(&entry.to_be_bytes());
            }
            file_write_all_at(&self.file, new_l1_off, &raw)?;
            // Persist updated L1 size and offset to header.
            file_write_all_at(&self.file, 36, &new_l1_size.to_be_bytes())?;
            file_write_all_at(&self.file, 40, &new_l1_off.to_be_bytes())?;
            st.l1_size = new_l1_size;
            st.l1_table_offset = new_l1_off;
            st.l1_table = new_l1;
        }

        file_write_all_at(&self.file, 24, &aligned.to_be_bytes())?;
        st.virtual_size = aligned;
        self.file.sync_data()
    }

    fn lock(&self) -> MutexGuard<'_, Qcow2State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn load_l2<'a>(&self, st: &'a mut Qcow2State, l2_offset: u64) -> io::Result<&'a mut Vec<u64>> {
        if let std::collections::hash_map::Entry::Vacant(e) = st.l2_cache.entry(l2_offset) {
            let mut raw = vec![0u8; self.cluster_size as usize];
            file_read_exact_at(&self.file, l2_offset, &mut raw)?;
            let entries: Vec<u64> = raw
                .as_chunks::<8>()
                .0
                .iter()
                .map(|c| u64::from_be_bytes(*c))
                .collect();
            e.insert(entries);
        }
        Ok(st.l2_cache.get_mut(&l2_offset).expect("just inserted"))
    }

    fn alloc_cluster_raw(&self, st: &mut Qcow2State) -> io::Result<(u64, u64)> {
        let cluster_idx = st.next_alloc_cluster;
        st.next_alloc_cluster += 1;
        let offset = cluster_idx * self.cluster_size;
        let new_end = offset + self.cluster_size;
        if new_end > st.host_len {
            self.file.set_len(new_end)?;
            st.host_len = new_end;
        }
        Ok((cluster_idx, offset))
    }

    fn set_refcount_one(&self, st: &mut Qcow2State, cluster_idx: u64) -> io::Result<()> {
        debug_assert_eq!(self.refcount_order, DEFAULT_REFCOUNT_ORDER);
        let entries_per_block = self.cluster_size / 2;
        let rt_idx = (cluster_idx / entries_per_block) as usize;
        let rb_idx = (cluster_idx % entries_per_block) as usize;

        if rt_idx >= st.refcount_table.len() {
            return Err(io::Error::new(
                io::ErrorKind::OutOfMemory,
                "QCOW2 refcount table capacity exhausted",
            ));
        }

        let mut rb_off = st.refcount_table[rt_idx] & OFFSET_MASK;
        if rb_off == 0 {
            let (rb_cluster, new_rb_off) = self.alloc_cluster_raw(st)?;
            st.refcount_table[rt_idx] = new_rb_off;
            file_write_all_at(
                &self.file,
                st.refcount_table_offset + (rt_idx as u64) * 8,
                &new_rb_off.to_be_bytes(),
            )?;
            st.refblock_cache
                .insert(new_rb_off, vec![0u16; entries_per_block as usize]);
            rb_off = new_rb_off;
            // Record refcount=1 for the newly allocated refcount block itself.
            if (rb_cluster / entries_per_block) as usize == rt_idx {
                let self_idx = (rb_cluster % entries_per_block) as usize;
                st.refblock_cache.get_mut(&rb_off).unwrap()[self_idx] = 1;
                file_write_all_at(&self.file, rb_off + (self_idx as u64) * 2, &1u16.to_be_bytes())?;
            } else {
                self.set_refcount_one(st, rb_cluster)?;
            }
        } else if let std::collections::hash_map::Entry::Vacant(e) = st.refblock_cache.entry(rb_off) {
            let mut raw = vec![0u8; self.cluster_size as usize];
            file_read_exact_at(&self.file, rb_off, &mut raw)?;
            let entries: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            e.insert(entries);
        }

        let block = st.refblock_cache.get_mut(&rb_off).expect("refblock loaded");
        if block[rb_idx] == 0 {
            block[rb_idx] = 1;
            file_write_all_at(&self.file, rb_off + (rb_idx as u64) * 2, &1u16.to_be_bytes())?;
        }
        Ok(())
    }

    fn alloc_cluster(&self, st: &mut Qcow2State) -> io::Result<u64> {
        let (cluster_idx, offset) = self.alloc_cluster_raw(st)?;
        self.set_refcount_one(st, cluster_idx)?;
        Ok(offset)
    }

    fn alloc_contiguous_clusters(&self, st: &mut Qcow2State, count: u64) -> io::Result<u64> {
        let first_idx = st.next_alloc_cluster;
        st.next_alloc_cluster += count;
        let offset = first_idx * self.cluster_size;
        let new_end = offset + count * self.cluster_size;
        if new_end > st.host_len {
            self.file.set_len(new_end)?;
            st.host_len = new_end;
        }
        for i in 0..count {
            self.set_refcount_one(st, first_idx + i)?;
        }
        Ok(offset)
    }

    fn ensure_l2_offset(&self, st: &mut Qcow2State, l1_idx: usize) -> io::Result<u64> {
        let cur = st.l1_table[l1_idx] & OFFSET_MASK;
        if cur != 0 {
            return Ok(cur);
        }
        let new_l2_off = self.alloc_cluster(st)?;
        let entry = OFLAG_COPIED | new_l2_off;
        st.l1_table[l1_idx] = entry;
        st.l2_cache
            .insert(new_l2_off, vec![0u64; self.l2_entries as usize]);
        file_write_all_at(
            &self.file,
            st.l1_table_offset + (l1_idx as u64) * 8,
            &entry.to_be_bytes(),
        )?;
        Ok(new_l2_off)
    }
}

impl BlockBackend for Qcow2Disk {
    fn size_bytes(&self) -> u64 {
        self.lock().virtual_size
    }

    fn sector_size(&self) -> u32 {
        DISK_SECTOR_SIZE
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut st = self.lock();
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
        if end > st.virtual_size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("read {offset:#x}..{end:#x} past QCOW2 size {:#x}", st.virtual_size),
            ));
        }

        let mut pos = 0usize;
        while pos < buf.len() {
            let cur = offset + pos as u64;
            let cluster_idx = cur >> self.cluster_bits;
            let l1_idx = (cluster_idx >> self.l2_bits) as usize;
            let l2_idx = (cluster_idx & (self.l2_entries - 1)) as usize;
            let in_cluster = (cur & (self.cluster_size - 1)) as usize;
            let take = ((self.cluster_size as usize) - in_cluster).min(buf.len() - pos);

            let l2_off = st.l1_table.get(l1_idx).copied().unwrap_or(0) & OFFSET_MASK;
            if l2_off == 0 {
                buf[pos..pos + take].fill(0);
            } else {
                let l2 = self.load_l2(&mut st, l2_off)?;
                let l2_entry = l2[l2_idx];
                if l2_entry & OFLAG_COMPRESSED != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "compressed QCOW2 clusters are not supported",
                    ));
                }
                let host_off = l2_entry & OFFSET_MASK;
                if host_off == 0 || l2_entry & OFLAG_ZERO != 0 {
                    buf[pos..pos + take].fill(0);
                } else {
                    file_read_exact_at(&self.file, host_off + in_cluster as u64, &mut buf[pos..pos + take])?;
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
                format!("write {offset:#x}..{end:#x} past QCOW2 size {:#x}", st.virtual_size),
            ));
        }

        let mut pos = 0usize;
        while pos < buf.len() {
            let cur = offset + pos as u64;
            let cluster_idx = cur >> self.cluster_bits;
            let l1_idx = (cluster_idx >> self.l2_bits) as usize;
            let l2_idx = (cluster_idx & (self.l2_entries - 1)) as usize;
            let in_cluster = (cur & (self.cluster_size - 1)) as usize;
            let take = ((self.cluster_size as usize) - in_cluster).min(buf.len() - pos);
            let slice = &buf[pos..pos + take];

            // Sparse optimization: writing all-zero bytes into an unallocated cluster
            // does not need to allocate host disk space.
            let existing_l2_off = st.l1_table[l1_idx] & OFFSET_MASK;
            if existing_l2_off == 0 && slice.iter().all(|&b| b == 0) {
                pos += take;
                continue;
            }
            if existing_l2_off != 0 {
                let l2_entry = self.load_l2(&mut st, existing_l2_off)?[l2_idx];
                if (l2_entry & OFFSET_MASK == 0 || l2_entry & OFLAG_ZERO != 0) && slice.iter().all(|&b| b == 0) {
                    pos += take;
                    continue;
                }
            }

            let l2_off = self.ensure_l2_offset(&mut st, l1_idx)?;
            let l2_entry = self.load_l2(&mut st, l2_off)?[l2_idx];
            if l2_entry & OFLAG_COMPRESSED != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "overwriting compressed QCOW2 clusters is not supported",
                ));
            }
            let host_off = l2_entry & OFFSET_MASK;
            let was_zero_flag = l2_entry & OFLAG_ZERO != 0;

            let target_off = if host_off == 0 || was_zero_flag {
                let new_off = if host_off != 0 {
                    // Existing cluster marked ZERO: zero it before partial overwrite.
                    if take < self.cluster_size as usize {
                        let zeros = vec![0u8; self.cluster_size as usize];
                        file_write_all_at(&self.file, host_off, &zeros)?;
                    }
                    host_off
                } else {
                    self.alloc_cluster(&mut st)?
                };
                file_write_all_at(&self.file, new_off + in_cluster as u64, slice)?;
                let new_entry = OFLAG_COPIED | new_off;
                st.l2_cache.get_mut(&l2_off).unwrap()[l2_idx] = new_entry;
                file_write_all_at(&self.file, l2_off + (l2_idx as u64) * 8, &new_entry.to_be_bytes())?;
                new_off
            } else {
                file_write_all_at(&self.file, host_off + in_cluster as u64, slice)?;
                host_off
            };
            let _ = target_off;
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

fn encode_v3_header(
    cluster_bits: u32,
    virtual_size: u64,
    l1_size: u32,
    l1_table_offset: u64,
    refcount_table_offset: u64,
    refcount_table_clusters: u32,
) -> [u8; HEADER_LEN_V3 as usize] {
    let mut h = [0u8; HEADER_LEN_V3 as usize];
    h[0..4].copy_from_slice(&QCOW2_MAGIC);
    h[4..8].copy_from_slice(&QCOW2_VERSION_3.to_be_bytes());
    h[20..24].copy_from_slice(&cluster_bits.to_be_bytes());
    h[24..32].copy_from_slice(&virtual_size.to_be_bytes());
    h[36..40].copy_from_slice(&l1_size.to_be_bytes());
    h[40..48].copy_from_slice(&l1_table_offset.to_be_bytes());
    h[48..56].copy_from_slice(&refcount_table_offset.to_be_bytes());
    h[56..60].copy_from_slice(&refcount_table_clusters.to_be_bytes());
    h[96..100].copy_from_slice(&DEFAULT_REFCOUNT_ORDER.to_be_bytes());
    h[100..104].copy_from_slice(&HEADER_LEN_V3.to_be_bytes());
    h
}

fn be_u32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(b[off..off + 4].try_into().unwrap())
}

fn be_u64(b: &[u8], off: usize) -> u64 {
    u64::from_be_bytes(b[off..off + 8].try_into().unwrap())
}

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("myvm_qcow2_{name}_{}.qcow2", std::process::id()))
    }

    #[test]
    fn qcow2_create_sparse_read_write_reopen_and_resize() {
        let path = temp_path("rw_resize");
        let _ = std::fs::remove_file(&path);

        // 1. Create a 1 GiB sparse QCOW2 image -> host file is tiny (4 clusters = 256 KiB).
        {
            let disk = Qcow2Disk::create(&path, 1 << 30).unwrap();
            assert_eq!(disk.version(), 3);
            assert_eq!(disk.cluster_size(), 65536);
            assert_eq!(disk.size_bytes(), 1 << 30);
            assert_eq!(disk.host_size_bytes(), 4 * 65536);

            // Unallocated region reads as zeroes without growing host file.
            let mut buf = vec![0xAAu8; 4096];
            disk.read_at(100 * 1024 * 1024, &mut buf).unwrap();
            assert!(buf.iter().all(|&b| b == 0));
            assert_eq!(disk.host_size_bytes(), 4 * 65536);

            // Writing all zeroes to an unallocated cluster stays sparse.
            disk.write_at(65536, &vec![0u8; 65536]).unwrap();
            assert_eq!(disk.host_size_bytes(), 4 * 65536);

            // Cross-cluster write spanning two clusters (and crossing an L1 boundary at 512 MiB!).
            let boundary = 512 * 1024 * 1024 - 1024;
            let pattern: Vec<u8> = (0..4096).map(|i| (i * 37 + 11) as u8).collect();
            disk.write_at(boundary, &pattern).unwrap();
            disk.flush().unwrap();

            let mut back = vec![0u8; 4096];
            disk.read_at(boundary, &mut back).unwrap();
            assert_eq!(back, pattern);
        }

        // 2. Reopen read-only and verify persisted data + write rejection.
        {
            let ro = Qcow2Disk::open(&path, true).unwrap();
            assert_eq!(ro.size_bytes(), 1 << 30);
            let boundary = 512 * 1024 * 1024 - 1024;
            let expected: Vec<u8> = (0..4096).map(|i| (i * 37 + 11) as u8).collect();
            let mut back = vec![0u8; 4096];
            ro.read_at(boundary, &mut back).unwrap();
            assert_eq!(back, expected);
            assert!(ro.write_at(0, &[1u8; 512]).is_err());
        }

        // 3. Reopen read-write, resize from 1 GiB to 2 GiB (grows L1 table), write near 1.5 GiB.
        {
            let rw = Qcow2Disk::open(&path, false).unwrap();
            assert!(rw.resize(512 << 20).is_err(), "shrinking rejected");
            rw.resize(2 << 30).unwrap();
            assert_eq!(rw.size_bytes(), 2 << 30);
            let high_off = (1536u64 << 20) + 512;
            rw.write_at(high_off, &[0x5Cu8; 1024]).unwrap();
            rw.flush().unwrap();
        }

        // 4. Reopen and confirm both old and post-resize data survive intact.
        {
            let ro = Qcow2Disk::open(&path, true).unwrap();
            assert_eq!(ro.size_bytes(), 2 << 30);
            let boundary = 512 * 1024 * 1024 - 1024;
            let expected: Vec<u8> = (0..4096).map(|i| (i * 37 + 11) as u8).collect();
            let mut back = vec![0u8; 4096];
            ro.read_at(boundary, &mut back).unwrap();
            assert_eq!(back, expected);

            let high_off = (1536u64 << 20) + 512;
            let mut high = [0u8; 1024];
            ro.read_at(high_off, &mut high).unwrap();
            assert_eq!(high, [0x5Cu8; 1024]);
        }

        let _ = std::fs::remove_file(&path);
    }
}
