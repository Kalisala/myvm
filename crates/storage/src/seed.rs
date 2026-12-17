//! FAT12 seed images for cloud-init style NoCloud provisioning.
//!
//! Cloud images (Alpine tiny-cloud, cloud-init) look for a volume labelled
//! `cidata` holding `meta-data`, `user-data` and optionally `vendor-data` /
//! `network-config`. MyVM attaches the result as a virtual USB mass-storage
//! disk, and Linux mounts it with the `vfat` driver, so the root directory uses
//! VFAT long-file-name (LFN) entries alongside ordinary 8.3 entries.
//!
//! The layout is a 1.44 MB floppy-sized FAT12 volume by default (512-byte
//! sectors, one sector per cluster, one reserved sector, two FAT copies of nine
//! sectors, 224 root entries). It grows when the files need more clusters, up
//! to the FAT12 limit of 4078 data clusters (about 2 MB).

use std::collections::HashSet;
use std::io;
use std::path::Path;

/// One file to place in the root directory of a seed image.
#[derive(Debug, Clone, Copy)]
pub struct SeedFile<'a> {
    /// Long file name, e.g. `user-data`. Case is preserved in the LFN entries.
    pub name: &'a str,
    /// File contents. May be empty.
    pub data: &'a [u8],
}

const SECTOR: usize = 512;
const RESERVED_SECTORS: u32 = 1;
const NUM_FATS: u32 = 2;
const ROOT_ENTRIES: u32 = 224;
const DIR_ENTRY_SIZE: usize = 32;
const ROOT_SECTORS: u32 = ROOT_ENTRIES * DIR_ENTRY_SIZE as u32 / SECTOR as u32;
const DEFAULT_TOTAL_SECTORS: u32 = 2880;
const DEFAULT_FAT_SECTORS: u32 = 9;
const MEDIA_DESCRIPTOR: u8 = 0xF0;
/// FAT12 entry values 0xFF0..=0xFF6 are reserved, so cluster numbers must stay
/// below 0xFF0: clusters 2..=0xFEF, i.e. 4078 data clusters.
const MAX_FAT12_CLUSTERS: u32 = 0xFF0 - 2;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LABEL: u8 = 0x08;
const ATTR_LFN: u8 = 0x0F;
const LFN_LAST_FLAG: u8 = 0x40;
const LFN_CHARS: usize = 13;
const MAX_NAME_UTF16: usize = 255;
/// Byte offsets of the 13 UTF-16 code units inside one LFN directory entry.
const LFN_OFFSETS: [usize; LFN_CHARS] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
/// Characters that VFAT forbids in long names (and in volume labels).
const FORBIDDEN_CHARS: [char; 9] = ['/', '\\', ':', '*', '?', '"', '<', '>', '|'];
/// 2026-01-01 in DOS date format (year since 1980 in bits 9..15).
const DOS_DATE: u16 = ((2026 - 1980) << 9) | (1 << 5) | 1;
/// 00:00:00 in DOS time format.
const DOS_TIME: u16 = 0;
const FNV_OFFSET: u32 = 0x811c_9dc5;
const FNV_PRIME: u32 = 0x0100_0193;

/// Build a FAT12 volume image labelled `label` with `files` in the root directory.
///
/// `label` must be 1 to 11 printable ASCII characters and is upper-cased. File
/// names must be non-empty, at most 255 UTF-16 code units, free of control
/// characters and `/ \ : * ? " < > |`, and unique ignoring case. Empty files are
/// allowed.
///
/// The image is 1.44 MB unless the files need more clusters, in which case the
/// volume grows (still FAT12). Errors if the root directory cannot hold all
/// entries (224 including LFN entries) or the data needs more than 4078 clusters.
pub fn build_fat_seed(label: &str, files: &[SeedFile<'_>]) -> io::Result<Vec<u8>> {
    let label = label_bytes(label)?;

    let mut seen = HashSet::new();
    let mut root_entries_needed = 1usize; // volume label entry
    let mut clusters_needed: u64 = 0;
    for file in files {
        validate_name(file.name)?;
        if !seen.insert(file.name.to_uppercase()) {
            return Err(invalid(format!(
                "duplicate file name {:?} (names are case-insensitive)",
                file.name
            )));
        }
        root_entries_needed += lfn_entry_count(file.name) + 1;
        clusters_needed += file.data.len().div_ceil(SECTOR) as u64;
    }
    if root_entries_needed > ROOT_ENTRIES as usize {
        return Err(invalid(format!(
            "{root_entries_needed} root directory entries needed (including LFN entries); FAT12 seed root holds {ROOT_ENTRIES}"
        )));
    }
    if clusters_needed > u64::from(MAX_FAT12_CLUSTERS) {
        return Err(invalid(format!(
            "files need {clusters_needed} clusters; FAT12 seed images hold at most {MAX_FAT12_CLUSTERS} (about 2 MB)"
        )));
    }

    let layout = Layout::for_clusters(clusters_needed as u32);
    let serial = volume_serial(&label, files);
    let mut image = vec![0u8; layout.total_sectors as usize * SECTOR];
    let data_base = layout.data_start as usize * SECTOR;

    let mut fat = vec![0u16; layout.cluster_count as usize + 2];
    fat[0] = 0xF00 | u16::from(MEDIA_DESCRIPTOR);
    fat[1] = 0xFFF;

    let mut root = Vec::with_capacity(ROOT_ENTRIES as usize * DIR_ENTRY_SIZE);
    root.extend_from_slice(&dir_entry(&label, ATTR_LABEL, 0, 0));

    let mut next_cluster = 2u32;
    for (index, file) in files.iter().enumerate() {
        let len = file.data.len();
        let count = len.div_ceil(SECTOR) as u32;
        let start = if count == 0 { 0 } else { next_cluster };
        for k in 0..count {
            let cluster = next_cluster + k;
            fat[cluster as usize] = if k + 1 == count { 0xFFF } else { (cluster + 1) as u16 };
        }
        if count > 0 {
            let off = data_base + (start as usize - 2) * SECTOR;
            image[off..off + len].copy_from_slice(file.data);
        }
        next_cluster += count;

        let short = short_name(index);
        push_lfn_entries(&mut root, file.name, short_name_checksum(&short));
        root.extend_from_slice(&dir_entry(&short, ATTR_ARCHIVE, start, len as u32));
    }

    write_boot_sector(&mut image[..SECTOR], &layout, &label, serial);

    let fat_bytes = pack_fat12(&fat, layout.fat_sectors as usize * SECTOR);
    for copy in 0..NUM_FATS {
        let off = (RESERVED_SECTORS + copy * layout.fat_sectors) as usize * SECTOR;
        image[off..off + fat_bytes.len()].copy_from_slice(&fat_bytes);
    }

    let root_off = (RESERVED_SECTORS + NUM_FATS * layout.fat_sectors) as usize * SECTOR;
    image[root_off..root_off + root.len()].copy_from_slice(&root);

    Ok(image)
}

/// Build a `CIDATA` FAT12 seed image with [`build_fat_seed`] and write it to `path`,
/// replacing any existing file.
pub fn write_cidata_seed(path: impl AsRef<Path>, files: &[SeedFile<'_>]) -> io::Result<()> {
    let image = build_fat_seed("CIDATA", files)?;
    std::fs::write(path, image)
}

/// Geometry of the volume for a given number of data clusters.
struct Layout {
    total_sectors: u32,
    fat_sectors: u32,
    /// First sector of the data area (after reserved, FATs and root directory).
    data_start: u32,
    /// Number of data clusters, numbered from 2.
    cluster_count: u32,
}

impl Layout {
    /// Smallest layout with at least `needed` data clusters: the default
    /// 1.44 MB geometry when it fits, otherwise a larger volume whose FAT is
    /// big enough to address every cluster.
    fn for_clusters(needed: u32) -> Self {
        let mut fat_sectors = DEFAULT_FAT_SECTORS;
        loop {
            let overhead = RESERVED_SECTORS + NUM_FATS * fat_sectors + ROOT_SECTORS;
            let total = DEFAULT_TOTAL_SECTORS.max(overhead + needed);
            let clusters = total - overhead;
            let fat_bytes = fat_sectors * SECTOR as u32;
            // FAT12 packs two entries into three bytes.
            if clusters + 2 <= fat_bytes * 2 / 3 {
                return Self {
                    total_sectors: total,
                    fat_sectors,
                    data_start: overhead,
                    cluster_count: clusters,
                };
            }
            fat_sectors += 1;
        }
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// Validate a volume label and return it as 11 space-padded upper-case bytes.
fn label_bytes(label: &str) -> io::Result<[u8; 11]> {
    if label.is_empty() || label.len() > 11 || !label.is_ascii() {
        return Err(invalid(format!(
            "volume label {label:?} must be 1 to 11 ASCII characters"
        )));
    }
    let upper = label.to_ascii_uppercase();
    for c in upper.chars() {
        if !(c.is_ascii_graphic() || c == ' ') || FORBIDDEN_CHARS.contains(&c) {
            return Err(invalid(format!(
                "volume label {label:?} contains invalid character {c:?}"
            )));
        }
    }
    let mut out = [b' '; 11];
    out[..upper.len()].copy_from_slice(upper.as_bytes());
    Ok(out)
}

fn validate_name(name: &str) -> io::Result<()> {
    if name.is_empty() {
        return Err(invalid("file name is empty"));
    }
    if name == "." || name == ".." {
        return Err(invalid(format!("file name {name:?} is reserved")));
    }
    if name.encode_utf16().count() > MAX_NAME_UTF16 {
        return Err(invalid(format!(
            "file name {name:?} is longer than {MAX_NAME_UTF16} characters"
        )));
    }
    if let Some(c) = name
        .chars()
        .find(|c| c.is_control() || FORBIDDEN_CHARS.contains(c))
    {
        return Err(invalid(format!(
            "file name {name:?} contains forbidden character {c:?}"
        )));
    }
    Ok(())
}

/// Number of LFN directory entries needed for `name` (the name plus its 0x0000 terminator).
fn lfn_entry_count(name: &str) -> usize {
    (name.encode_utf16().count() + 1).div_ceil(LFN_CHARS)
}

/// Generated 8.3 alias `F<index>`, unique per file. Long names are what guests see.
fn short_name(index: usize) -> [u8; 11] {
    let mut out = [b' '; 11];
    let alias = format!("F{index}");
    out[..alias.len()].copy_from_slice(alias.as_bytes());
    out
}

/// Checksum over the 11-byte 8.3 name, stored in every LFN entry of that name.
fn short_name_checksum(short: &[u8; 11]) -> u8 {
    short
        .iter()
        .fold(0u8, |sum, &b| sum.rotate_right(1).wrapping_add(b))
}

/// Append the LFN entries for `name`, last ordinal first, as they appear on disk.
fn push_lfn_entries(root: &mut Vec<u8>, name: &str, checksum: u8) {
    let mut units: Vec<u16> = name.encode_utf16().collect();
    units.push(0);
    while !units.len().is_multiple_of(LFN_CHARS) {
        units.push(0xFFFF);
    }
    let count = units.len() / LFN_CHARS;
    for seq in (1..=count).rev() {
        let chunk = &units[(seq - 1) * LFN_CHARS..seq * LFN_CHARS];
        let mut entry = [0u8; DIR_ENTRY_SIZE];
        entry[0] = if seq == count {
            seq as u8 | LFN_LAST_FLAG
        } else {
            seq as u8
        };
        for (unit, &off) in chunk.iter().zip(LFN_OFFSETS.iter()) {
            entry[off..off + 2].copy_from_slice(&unit.to_le_bytes());
        }
        entry[11] = ATTR_LFN;
        entry[13] = checksum;
        root.extend_from_slice(&entry);
    }
}

/// A 32-byte 8.3 directory entry with the fixed seed timestamps.
fn dir_entry(name: &[u8; 11], attr: u8, cluster: u32, size: u32) -> [u8; DIR_ENTRY_SIZE] {
    let mut e = [0u8; DIR_ENTRY_SIZE];
    e[0..11].copy_from_slice(name);
    e[11] = attr;
    put_u16(&mut e, 14, DOS_TIME); // creation time
    put_u16(&mut e, 16, DOS_DATE); // creation date
    put_u16(&mut e, 18, DOS_DATE); // last access date
    // 20..22 high cluster word: always zero for FAT12
    put_u16(&mut e, 22, DOS_TIME); // last write time
    put_u16(&mut e, 24, DOS_DATE); // last write date
    put_u16(&mut e, 26, cluster as u16); // first cluster (low word)
    put_u32(&mut e, 28, size);
    e
}

fn write_boot_sector(bs: &mut [u8], layout: &Layout, label: &[u8; 11], serial: u32) {
    bs[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]); // jump over BPB
    bs[3..11].copy_from_slice(b"MYVM    "); // OEM name
    put_u16(bs, 11, SECTOR as u16); // bytes per sector
    bs[13] = 1; // sectors per cluster
    put_u16(bs, 14, RESERVED_SECTORS as u16);
    bs[16] = NUM_FATS as u8;
    put_u16(bs, 17, ROOT_ENTRIES as u16);
    // Total sectors. Always fits in 16 bits: FAT12 caps the volume near 4 K sectors.
    put_u16(bs, 19, layout.total_sectors as u16);
    bs[21] = MEDIA_DESCRIPTOR;
    put_u16(bs, 22, layout.fat_sectors as u16);
    put_u16(bs, 24, 18); // sectors per track (geometry is cosmetic)
    put_u16(bs, 26, 2); // heads
    // 28..36: hidden sectors and 32-bit total sectors stay zero.
    bs[36] = 0x80; // BIOS drive number (fixed disk)
    bs[38] = 0x29; // extended boot signature
    put_u32(bs, 39, serial);
    bs[43..54].copy_from_slice(label);
    bs[54..62].copy_from_slice(b"FAT12   ");
    bs[510] = 0x55;
    bs[511] = 0xAA;
}

/// Pack 12-bit FAT entries into `len` bytes (two entries per three bytes).
fn pack_fat12(entries: &[u16], len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for (i, &value) in entries.iter().enumerate() {
        let v = value & 0x0FFF;
        let o = i + i / 2;
        if i.is_multiple_of(2) {
            out[o] = v as u8;
            out[o + 1] = (out[o + 1] & 0xF0) | (v >> 8) as u8;
        } else {
            out[o] = (out[o] & 0x0F) | (((v & 0x0F) << 4) as u8);
            out[o + 1] = (v >> 4) as u8;
        }
    }
    out
}

/// Deterministic volume serial from the label and file contents (FNV-1a).
fn volume_serial(label: &[u8; 11], files: &[SeedFile<'_>]) -> u32 {
    let mut h = fnv1a(FNV_OFFSET, label);
    for file in files {
        h = fnv1a(h, file.name.as_bytes());
        h = fnv1a(h, file.data);
    }
    h
}

fn fnv1a(mut h: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

fn put_u16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the minimal reader recovers from an image.
    struct Parsed {
        label: String,
        fat_size: usize,
        fat_copies: Vec<Vec<u8>>,
        /// (long name, contents) for each non-label root entry, in directory order.
        files: Vec<(String, Vec<u8>)>,
        /// For each LFN group: whether its stored checksum matched the 8.3 name.
        lfn_checksums_ok: Vec<bool>,
    }

    fn u16_at(buf: &[u8], off: usize) -> u16 {
        u16::from_le_bytes([buf[off], buf[off + 1]])
    }

    fn u32_at(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    }

    /// FAT12 entry `n` from a FAT copy.
    fn fat_entry(fat: &[u8], n: usize) -> u16 {
        let o = n + n / 2;
        let raw = u16_at(fat, o);
        if n.is_multiple_of(2) { raw & 0x0FFF } else { raw >> 4 }
    }

    fn short_display(name: &[u8]) -> String {
        let base = std::str::from_utf8(&name[..8]).unwrap().trim_end();
        let ext = std::str::from_utf8(&name[8..11]).unwrap().trim_end();
        if ext.is_empty() {
            base.to_string()
        } else {
            format!("{base}.{ext}")
        }
    }

    /// Minimal FAT12 reader: BPB, FAT chains, root directory with LFN reassembly.
    fn parse(img: &[u8]) -> Parsed {
        assert_eq!(img.len() % SECTOR, 0);
        assert_eq!(&img[0..3], &[0xEB, 0x3C, 0x90], "jump instruction");
        assert_eq!(&img[510..512], &[0x55, 0xAA], "boot signature");
        assert_eq!(img[38], 0x29, "extended boot signature");
        assert_eq!(&img[54..62], b"FAT12   ", "FS type string");
        assert_eq!(u16_at(img, 11), 512, "bytes per sector");
        let spc = img[13] as usize;
        assert_eq!(spc, 1, "sectors per cluster");
        let reserved = u16_at(img, 14) as usize;
        let num_fats = img[16] as usize;
        let root_entries = u16_at(img, 17) as usize;
        let total_sectors = u16_at(img, 19) as usize;
        assert_eq!(total_sectors * SECTOR, img.len(), "BPB total sectors");
        assert_eq!(img[21], MEDIA_DESCRIPTOR, "media descriptor");
        let fat_size = u16_at(img, 22) as usize;

        let fat_copies: Vec<Vec<u8>> = (0..num_fats)
            .map(|k| {
                let off = (reserved + k * fat_size) * SECTOR;
                img[off..off + fat_size * SECTOR].to_vec()
            })
            .collect();
        let fat = &fat_copies[0];
        assert_eq!(fat_entry(fat, 0), 0xFF0, "FAT[0] = media");
        assert_eq!(fat_entry(fat, 1), 0xFFF, "FAT[1] = end marker");

        let root_off = (reserved + num_fats * fat_size) * SECTOR;
        let data_start = root_off / SECTOR + root_entries * DIR_ENTRY_SIZE / SECTOR;
        let label = std::str::from_utf8(&img[43..54])
            .unwrap()
            .trim_end()
            .to_string();

        let mut files = Vec::new();
        let mut lfn_checksums_ok = Vec::new();
        // seq number -> 13 UTF-16 units, for the LFN group being collected
        let mut lfn: std::collections::BTreeMap<u8, Vec<u16>> = Default::default();
        let mut lfn_checksum_stored = 0u8;

        for i in 0..root_entries {
            let e = &img[root_off + i * DIR_ENTRY_SIZE..root_off + (i + 1) * DIR_ENTRY_SIZE];
            if e[0] == 0x00 {
                break;
            }
            if e[0] == 0xE5 {
                lfn.clear();
                continue;
            }
            if e[11] == ATTR_LFN {
                let ordinal = e[0];
                let seq = ordinal & 0x1F;
                if ordinal & LFN_LAST_FLAG != 0 {
                    assert!(lfn.is_empty(), "stray LFN group before last-entry flag");
                    lfn_checksum_stored = e[13];
                }
                let units: Vec<u16> = LFN_OFFSETS.iter().map(|&o| u16_at(e, o)).collect();
                lfn.insert(seq, units);
                continue;
            }

            let mut name8_3 = [0u8; 11];
            name8_3.copy_from_slice(&e[0..11]);
            if e[11] & ATTR_LABEL != 0 {
                lfn.clear();
                continue;
            }

            let short = short_display(&name8_3);
            let name = if lfn.is_empty() {
                short
            } else {
                let mut sum = 0u8;
                for &b in &name8_3 {
                    sum = sum.rotate_right(1).wrapping_add(b);
                }
                let ok = sum == lfn_checksum_stored;
                lfn_checksums_ok.push(ok);
                let count = lfn.len() as u8;
                let keys: Vec<u8> = lfn.keys().copied().collect();
                assert_eq!(keys, (1..=count).collect::<Vec<u8>>(), "LFN sequence contiguous");
                let units: Vec<u16> = lfn
                    .values()
                    .flatten()
                    .copied()
                    .take_while(|&u| u != 0)
                    .collect();
                lfn.clear();
                if ok {
                    String::from_utf16(&units).expect("valid UTF-16 long name")
                } else {
                    short
                }
            };
            lfn.clear();

            let start = u16_at(e, 26) as usize;
            let size = u32_at(e, 28) as usize;
            assert_eq!(u16_at(e, 20), 0, "FAT12 high cluster word");
            let contents = read_chain(img, fat, data_start, start, size);
            files.push((name, contents));
        }

        Parsed {
            label,
            fat_size,
            fat_copies,
            files,
            lfn_checksums_ok,
        }
    }

    fn read_chain(img: &[u8], fat: &[u8], data_start: usize, start: usize, size: usize) -> Vec<u8> {
        if size == 0 {
            assert_eq!(start, 0, "empty file has no cluster");
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut c = start;
        loop {
            assert!((2..0xFF0).contains(&c), "bad cluster {c}");
            let off = (data_start + c - 2) * SECTOR;
            out.extend_from_slice(&img[off..off + SECTOR]);
            let next = fat_entry(fat, c) as usize;
            if out.len() >= size {
                assert!(next >= 0xFF8, "chain for cluster {start} not terminated");
                break;
            }
            c = next;
        }
        out.truncate(size);
        out
    }

    fn file<'a>(parsed: &'a Parsed, name: &str) -> &'a [u8] {
        parsed
            .files
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("file {name} missing; have {:?}", parsed.files))
            .1
            .as_slice()
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn round_trip_default_layout() {
        let user_data = pattern(5000);
        let files = [
            SeedFile { name: "meta-data", data: b"instance-id: myvm-1\nlocal-hostname: vm\n" },
            SeedFile { name: "user-data", data: &user_data },
            SeedFile { name: "vendor-data", data: b"" },
        ];
        let img = build_fat_seed("cidata", &files).unwrap();

        assert_eq!(img.len(), 2880 * SECTOR, "default 1.44 MB geometry");
        let p = parse(&img);
        assert_eq!(p.label, "CIDATA");
        assert_eq!(p.fat_size, 9);
        assert_eq!(p.fat_copies.len(), 2);
        assert!(p.fat_copies[0] == p.fat_copies[1], "FAT copies differ");

        let names: Vec<&str> = p.files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["meta-data", "user-data", "vendor-data"]);
        assert_eq!(file(&p, "meta-data"), files[0].data);
        assert!(file(&p, "user-data") == user_data.as_slice());
        assert_eq!(file(&p, "vendor-data"), b"");
        assert_eq!(p.lfn_checksums_ok, vec![true, true, true]);
    }

    #[test]
    fn long_names_span_multiple_lfn_entries_and_keep_unicode() {
        let names: Vec<String> = [1usize, 12, 13, 14, 25, 26, 27, 100]
            .iter()
            .map(|&n| "n".repeat(n))
            .chain(["Mixed Case.Txt".to_string(), "Ünïcödé-日本.txt".to_string()])
            .collect();
        let files: Vec<SeedFile<'_>> = names
            .iter()
            .map(|n| SeedFile { name: n, data: b"x" })
            .collect();
        let img = build_fat_seed("CIDATA", &files).unwrap();
        let p = parse(&img);

        let got: Vec<&str> = p.files.iter().map(|(n, _)| n.as_str()).collect();
        let want: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        assert_eq!(got, want);
        assert!(p.lfn_checksums_ok.iter().all(|&ok| ok));
        assert_eq!(p.lfn_checksums_ok.len(), names.len());
    }

    #[test]
    fn grows_past_default_size_and_stays_fat12() {
        let data = pattern(1_900_000);
        let files = [SeedFile { name: "user-data", data: &data }];
        let img = build_fat_seed("CIDATA", &files).unwrap();
        assert!(img.len() > 2880 * SECTOR, "volume should grow");
        let p = parse(&img);
        assert!(p.fat_size > 9, "FAT should grow with the volume");
        assert!(p.files[0].1 == data, "contents round-trip after growth");
    }

    #[test]
    fn accepts_exactly_the_fat12_cluster_limit() {
        let data = vec![0xA5u8; MAX_FAT12_CLUSTERS as usize * SECTOR];
        let files = [SeedFile { name: "big", data: &data }];
        let img = build_fat_seed("CIDATA", &files).unwrap();
        let p = parse(&img);
        assert!(p.files[0].1 == data);
    }

    #[test]
    fn no_files_gives_label_only_volume() {
        let img = build_fat_seed("cidata", &[]).unwrap();
        let p = parse(&img);
        assert_eq!(p.label, "CIDATA");
        assert!(p.files.is_empty());
    }

    #[test]
    fn empty_file_alone_has_no_cluster() {
        let files = [SeedFile { name: "meta-data", data: b"" }];
        let img = build_fat_seed("CIDATA", &files).unwrap();
        let p = parse(&img);
        assert_eq!(p.files, vec![("meta-data".to_string(), Vec::new())]);
    }

    #[test]
    fn rejects_invalid_file_names() {
        let long = "a".repeat(256);
        let mut cases: Vec<String> = ["", ".", "..", "a/b", "a\\b", "a:b", "a*b", "a?b", "a\"b", "a<b", "a>b", "a|b", "a\tb"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        cases.push(long);
        for name in cases {
            let files = [SeedFile { name: &name, data: b"" }];
            assert!(
                build_fat_seed("CIDATA", &files).is_err(),
                "name {name:?} should be rejected"
            );
        }
    }

    #[test]
    fn rejects_duplicate_names_ignoring_case() {
        let files = [
            SeedFile { name: "User-Data", data: b"a" },
            SeedFile { name: "user-data", data: b"b" },
        ];
        let err = build_fat_seed("CIDATA", &files).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn rejects_invalid_labels() {
        for label in ["", "TWELVE_CHARS", "héllo", "BAD/LABEL", "A\u{1}B"] {
            assert!(build_fat_seed(label, &[]).is_err(), "label {label:?} should be rejected");
        }
        assert!(build_fat_seed("ELEVEN_CHAR", &[]).is_ok());
    }

    #[test]
    fn root_directory_capacity_is_enforced() {
        // Each file takes one LFN entry plus one 8.3 entry; the label takes one.
        let names: Vec<String> = (0..112).map(|i| format!("f{i:03}")).collect();
        let files: Vec<SeedFile<'_>> = names[..111]
            .iter()
            .map(|n| SeedFile { name: n, data: b"" })
            .collect();
        let img = build_fat_seed("CIDATA", &files).unwrap();
        assert_eq!(parse(&img).files.len(), 111);

        let too_many: Vec<SeedFile<'_>> = names
            .iter()
            .map(|n| SeedFile { name: n, data: b"" })
            .collect();
        assert!(build_fat_seed("CIDATA", &too_many).is_err());
    }

    #[test]
    fn rejects_data_beyond_fat12_limit() {
        let data = vec![0u8; (MAX_FAT12_CLUSTERS as usize + 1) * SECTOR];
        let files = [SeedFile { name: "big", data: &data }];
        assert!(build_fat_seed("CIDATA", &files).is_err());
    }
}
