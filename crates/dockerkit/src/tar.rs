//! Tar archives: a USTAR writer for build contexts and single-file copies, and a reader for what the
//! engine's archive endpoint returns. Docker writes Go-style tar, so the reader also takes pax records
//! (`x`, `g`) and GNU long names (`L`, `K`).
//!
//! The reader is strict. A header's checksum must match, an entry's data must be whole, and an entry path
//! that could leave the directory it is unpacked into is refused: absolute, containing `..`, a backslash, a
//! drive letter or a NUL. Hard links, devices and FIFOs are skipped. Symlink targets are returned as text and
//! never resolved, and nothing here writes to disk: a caller that extracts symlinks must check their targets.

use std::fmt;

const BLOCK: usize = 512;
/// Width of the USTAR name field. A longer name is split at a `/` into the prefix field and this field.
const NAME_MAX: usize = 100;
/// Width of the USTAR prefix field.
const PREFIX_MAX: usize = 155;
/// Largest pax or GNU extension record the reader accepts.
const EXTENSION_MAX: u64 = 1 << 20;

/// Builds a USTAR archive one entry at a time. [`TarBuilder::finish`] returns the bytes.
#[derive(Debug, Default)]
pub struct TarBuilder {
    out: Vec<u8>,
    mtime: u64,
}

impl TarBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the modification time (seconds since 1970) of the entries added from now on. Zero by default.
    pub fn set_mtime(&mut self, seconds: u64) {
        self.mtime = seconds;
    }

    /// Append a regular file called `name` (relative, `/`-separated) with Unix permission bits `mode`.
    /// A name longer than 100 bytes is split at a `/` into the USTAR prefix; it fails only when no split fits.
    pub fn add_file(&mut self, name: &str, mode: u32, data: &[u8]) -> Result<(), String> {
        self.push(name, b'0', mode, "", data)
    }

    /// Append a directory. A trailing `/` is added to `name` when it has none.
    pub fn add_dir(&mut self, name: &str, mode: u32) -> Result<(), String> {
        let trimmed = name.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(format!("tar directory name '{name}' is empty"));
        }
        self.push(&format!("{trimmed}/"), b'5', mode, "", &[])
    }

    /// Append a symbolic link called `name` that holds `target`. The target is written as given, never resolved.
    pub fn add_symlink(&mut self, name: &str, target: &str) -> Result<(), String> {
        if target.len() > NAME_MAX {
            return Err(format!("symlink target '{target}' is longer than {NAME_MAX} bytes"));
        }
        self.push(name, b'2', 0o777, target, &[])
    }

    fn push(&mut self, name: &str, kind: u8, mode: u32, link: &str, data: &[u8]) -> Result<(), String> {
        let (name_field, prefix) = split_name(name)?;
        let mut header = [0u8; BLOCK];
        header[..name_field.len()].copy_from_slice(name_field.as_bytes());
        write_octal(&mut header[100..108], u64::from(mode), 7);
        write_octal(&mut header[108..116], 0, 7); // uid
        write_octal(&mut header[116..124], 0, 7); // gid
        write_octal(&mut header[124..136], data.len() as u64, 11);
        write_octal(&mut header[136..148], self.mtime, 11);
        header[156] = kind;
        header[157..157 + link.len()].copy_from_slice(link.as_bytes());
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        write_checksum(&mut header);

        self.out.extend_from_slice(&header);
        self.out.extend_from_slice(data);
        let padding = (BLOCK - data.len() % BLOCK) % BLOCK;
        self.out.resize(self.out.len() + padding, 0);
        Ok(())
    }

    /// The finished archive: every entry, then two zero blocks.
    pub fn finish(mut self) -> Vec<u8> {
        self.out.resize(self.out.len() + 2 * BLOCK, 0);
        self.out
    }
}

/// Split `name` into the (name, prefix) pair of a USTAR header. A name that fits the name field stays whole.
/// Otherwise it is split at the rightmost `/` that leaves a non-empty name of at most 100 bytes and a prefix of
/// at most 155 bytes.
fn split_name(name: &str) -> Result<(&str, &str), String> {
    if name.is_empty() {
        return Err("tar entry name must not be empty".to_owned());
    }
    if name.len() <= NAME_MAX {
        return Ok((name, ""));
    }
    for (index, _) in name.rmatch_indices('/') {
        let (prefix, rest) = (&name[..index], &name[index + 1..]);
        if !rest.is_empty() && rest.len() <= NAME_MAX && prefix.len() <= PREFIX_MAX {
            return Ok((rest, prefix));
        }
    }
    Err(format!("tar entry name '{name}' cannot be split into a 155-byte prefix and a 100-byte name"))
}

/// Write the checksum field: the sum of every header byte, with the field itself read as spaces.
fn write_checksum(header: &mut [u8; BLOCK]) {
    header[148..156].fill(b' ');
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    write_octal(&mut header[148..155], u64::from(sum), 6);
    header[155] = b' ';
}

/// Write `value` as zero-padded octal digits of width `digits`, followed by a NUL.
fn write_octal(field: &mut [u8], value: u64, digits: usize) {
    let text = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(text.as_bytes());
    field[digits] = 0;
}

/// Read every entry of an archive back by hand: `(name, mode, data)`. Checks each header's checksum
/// and that the archive ends with exactly the two zero blocks. Used by tests only (the app's tests too, through the `test-support` feature).
#[cfg(any(test, feature = "test-support"))]
pub fn read_back(archive: &[u8]) -> Vec<(String, u32, Vec<u8>)> {
    assert_eq!(archive.len() % BLOCK, 0, "archives are whole blocks");
    let mut entries = Vec::new();
    let mut at = 0;
    loop {
        let header = &archive[at..at + BLOCK];
        if header.iter().all(|&b| b == 0) {
            assert_eq!(archive.len(), at + 2 * BLOCK, "exactly two zero blocks end the archive");
            return entries;
        }
        let mut check = [0u8; BLOCK];
        check.copy_from_slice(header);
        check[148..156].fill(b' ');
        let sum: u32 = check.iter().map(|&b| u32::from(b)).sum();
        assert_eq!(u64::from(sum), parse_octal_for_tests(&header[148..155]), "checksum of an entry");
        // Regular files ('0') and directories ('5', written by add_dir; their size is 0, so no data follows).
        assert!(header[156] == b'0' || header[156] == b'5', "typeflag {}", char::from(header[156]));
        assert_eq!(&header[257..263], b"ustar\0");

        let name_end = header[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = String::from_utf8(header[..name_end].to_vec()).unwrap();
        let mode = parse_octal_for_tests(&header[100..107]) as u32;
        let size = parse_octal_for_tests(&header[124..135]) as usize;
        let data = archive[at + BLOCK..at + BLOCK + size].to_vec();
        entries.push((name, mode, data));
        at += BLOCK + size.div_ceil(BLOCK) * BLOCK;
    }
}

#[cfg(any(test, feature = "test-support"))]
fn parse_octal_for_tests(field: &[u8]) -> u64 {
    let text: String = field.iter().take_while(|&&b| b != 0 && b != b' ').map(|&b| char::from(b)).collect();
    u64::from_str_radix(&text, 8).expect("octal field")
}

// ---------------------------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------------------------

/// What an archive entry is. Hard links, devices and FIFOs are skipped and never returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    /// A symbolic link. `target` is the text the link holds. It is never followed.
    Symlink { target: String },
}

/// One entry of an archive, with a safe relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TarEntry {
    /// Relative and `/`-separated, with no `.`, `..`, empty or trailing components.
    pub path: String,
    pub kind: EntryKind,
    /// Permission bits (`mode & 0o7777`), as the archive gives them.
    pub mode: u32,
    /// The contents of a regular file. Empty for directories and symlinks.
    pub data: Vec<u8>,
}

/// Bounds on what [`unpack`] reads. An archive over a bound is refused whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnpackLimits {
    /// Most entries of any kind, skipped ones included.
    pub max_entries: usize,
    /// Most bytes of regular-file data in total.
    pub max_total_bytes: u64,
    /// Most bytes in one regular file.
    pub max_file_bytes: u64,
}

impl Default for UnpackLimits {
    fn default() -> Self {
        Self { max_entries: 10_000, max_total_bytes: 16 << 20, max_file_bytes: 16 << 20 }
    }
}

/// Why an archive was refused. A refused archive returns no entries at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TarError {
    /// The archive ends inside a header or inside an entry's data.
    Truncated,
    /// A header's checksum does not match its bytes.
    BadChecksum,
    /// A header or extension record is malformed. The text names the field.
    BadHeader(&'static str),
    /// An entry path that could leave the target directory. Holds the path as the archive wrote it.
    UnsafePath(String),
    TooManyEntries { max: usize },
    TooManyBytes { max: u64 },
    FileTooLarge { max: u64 },
}

impl fmt::Display for TarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => write!(f, "the archive ends inside an entry"),
            Self::BadChecksum => write!(f, "a header checksum does not match"),
            Self::BadHeader(what) => write!(f, "malformed archive header: {what}"),
            Self::UnsafePath(path) => write!(f, "unsafe path in the archive: {path:?}"),
            Self::TooManyEntries { max } => write!(f, "the archive has more than {max} entries"),
            Self::TooManyBytes { max } => write!(f, "the archive holds more than {max} bytes of files"),
            Self::FileTooLarge { max } => write!(f, "a file in the archive is larger than {max} bytes"),
        }
    }
}

impl std::error::Error for TarError {}

/// Read an archive into its entries, in order. Refuses any archive that is malformed, truncated, has a bad
/// checksum, has an unsafe path or goes over a limit. Extension records (pax `x`, `g`; GNU `L`, `K`) are
/// applied and not returned. Hard links, devices and FIFOs are skipped. An entry whose path is just `./` (the
/// root) is skipped too.
pub fn unpack(archive: &[u8], limits: UnpackLimits) -> Result<Vec<TarEntry>, TarError> {
    let mut entries = Vec::new();
    let mut pending = Pending::default();
    let mut count = 0usize;
    let mut total = 0u64;
    let mut at = 0usize;
    while at < archive.len() {
        let rest = &archive[at..];
        if rest.len() < BLOCK {
            // A short tail of zeros is padding; anything else is a header cut short.
            if rest.iter().all(|&b| b == 0) {
                break;
            }
            return Err(TarError::Truncated);
        }
        let header = &rest[..BLOCK];
        if header.iter().all(|&b| b == 0) {
            break;
        }
        verify_checksum(header)?;

        let kind = header[156];
        let is_extension = matches!(kind, b'x' | b'g' | b'L' | b'K');
        let header_size = parse_number(&header[124..136])?;
        // A pax `size` record overrides the header's size for the entry it precedes.
        let size = if is_extension { header_size } else { pending.size.unwrap_or(header_size) };
        if matches!(kind, b'0' | b'7' | 0) && size > limits.max_file_bytes {
            return Err(TarError::FileTooLarge { max: limits.max_file_bytes });
        }
        if is_extension && size > EXTENSION_MAX {
            return Err(TarError::BadHeader("extension record is too large"));
        }
        let data_at = at + BLOCK;
        let available = (archive.len() - data_at) as u64;
        if size > available {
            return Err(TarError::Truncated);
        }
        let size = size as usize;
        let data_end = data_at + size;
        let padded_end = data_end + (BLOCK - size % BLOCK) % BLOCK;
        at = if padded_end <= archive.len() {
            padded_end
        } else if data_end == archive.len() {
            // The archive ends right after the data, without the padding.
            data_end
        } else {
            return Err(TarError::Truncated);
        };
        let body = &archive[data_at..data_end];

        match kind {
            b'x' => pending.apply(parse_pax(body)?),
            b'g' => {}
            b'L' => pending.path = Some(c_string(body)?),
            b'K' => pending.link = Some(c_string(body)?),
            _ => {
                count += 1;
                if count > limits.max_entries {
                    return Err(TarError::TooManyEntries { max: limits.max_entries });
                }
                let name = match pending.path.take() {
                    Some(path) => path,
                    None => ustar_name(header)?,
                };
                let link = match pending.link.take() {
                    Some(target) => target,
                    None => c_string(&header[157..257])?,
                };
                pending.size = None;
                let mode = (parse_number(&header[100..108])? & 0o7777) as u32;
                let dir_by_name = name.ends_with('/');
                // The path is checked even for entries that are then skipped.
                let Some(path) = clean_entry_path(&name)? else { continue };
                let entry_kind = match kind {
                    b'0' | b'7' => EntryKind::File,
                    0 if dir_by_name => EntryKind::Dir,
                    0 => EntryKind::File,
                    b'5' => EntryKind::Dir,
                    b'2' => EntryKind::Symlink { target: link },
                    _ => continue,
                };
                let data = if entry_kind == EntryKind::File {
                    total += size as u64;
                    if total > limits.max_total_bytes {
                        return Err(TarError::TooManyBytes { max: limits.max_total_bytes });
                    }
                    body.to_vec()
                } else {
                    Vec::new()
                };
                entries.push(TarEntry { path, kind: entry_kind, mode, data });
            }
        }
    }
    if pending.is_set() {
        // An extension record with no entry after it: the archive was cut.
        return Err(TarError::Truncated);
    }
    Ok(entries)
}

/// Extension records waiting for the entry they describe.
#[derive(Default)]
struct Pending {
    path: Option<String>,
    link: Option<String>,
    size: Option<u64>,
}

impl Pending {
    fn is_set(&self) -> bool {
        self.path.is_some() || self.link.is_some() || self.size.is_some()
    }

    fn apply(&mut self, record: PaxRecord) {
        if record.path.is_some() {
            self.path = record.path;
        }
        if record.link.is_some() {
            self.link = record.link;
        }
        if record.size.is_some() {
            self.size = record.size;
        }
    }
}

/// The records of a pax extension header that the reader uses. Others are ignored.
#[derive(Default)]
struct PaxRecord {
    path: Option<String>,
    link: Option<String>,
    size: Option<u64>,
}

/// Parse the `length key=value\n` records of a pax extension header.
fn parse_pax(mut data: &[u8]) -> Result<PaxRecord, TarError> {
    let mut record = PaxRecord::default();
    while !data.is_empty() {
        let space = data.iter().position(|&b| b == b' ').ok_or(TarError::BadHeader("pax record has no length"))?;
        let length: usize = std::str::from_utf8(&data[..space])
            .ok()
            .and_then(|text| text.parse().ok())
            .ok_or(TarError::BadHeader("pax record length"))?;
        if length <= space + 1 || length > data.len() {
            return Err(TarError::BadHeader("pax record length"));
        }
        let line = &data[..length];
        if line[length - 1] != b'\n' {
            return Err(TarError::BadHeader("pax record is not newline-terminated"));
        }
        let body = &line[space + 1..length - 1];
        let equals = body.iter().position(|&b| b == b'=').ok_or(TarError::BadHeader("pax record has no '='"))?;
        let (key, value) = (&body[..equals], &body[equals + 1..]);
        match key {
            b"path" => record.path = Some(pax_text(value)?),
            b"linkpath" => record.link = Some(pax_text(value)?),
            b"size" => {
                record.size = Some(
                    std::str::from_utf8(value)
                        .ok()
                        .and_then(|text| text.parse::<u64>().ok())
                        .ok_or(TarError::BadHeader("pax size"))?,
                );
            }
            _ => {}
        }
        data = &data[length..];
    }
    Ok(record)
}

fn pax_text(value: &[u8]) -> Result<String, TarError> {
    String::from_utf8(value.to_vec()).map_err(|_| TarError::BadHeader("pax value is not UTF-8"))
}

/// The text of a NUL-terminated header field (or of a GNU name record).
fn c_string(field: &[u8]) -> Result<String, TarError> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8(field[..end].to_vec()).map_err(|_| TarError::BadHeader("name is not UTF-8"))
}

/// The name of a USTAR header: its prefix (when it uses the POSIX magic) and its name field.
fn ustar_name(header: &[u8]) -> Result<String, TarError> {
    let name = c_string(&header[..100])?;
    if &header[257..263] == b"ustar\0" {
        let prefix = c_string(&header[345..500])?;
        if !prefix.is_empty() {
            return Ok(format!("{prefix}/{name}"));
        }
    }
    Ok(name)
}

/// Reject a path that could leave the target directory, and normalise the rest. `Ok(None)` for the root.
fn clean_entry_path(raw: &str) -> Result<Option<String>, TarError> {
    let unsafe_path = || TarError::UnsafePath(raw.to_owned());
    if raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') || has_drive_prefix(raw) {
        return Err(unsafe_path());
    }
    let mut parts = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(unsafe_path()),
            other => parts.push(other),
        }
    }
    Ok(if parts.is_empty() { None } else { Some(parts.join("/")) })
}

/// `C:` at the start of a path, the way Windows writes a drive.
fn has_drive_prefix(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn verify_checksum(header: &[u8]) -> Result<(), TarError> {
    let stored = parse_octal(&header[148..156])?;
    let mut unsigned: u64 = 0;
    let mut signed: i64 = 0;
    for (index, &byte) in header.iter().enumerate() {
        let byte = if (148..156).contains(&index) { b' ' } else { byte };
        unsigned += u64::from(byte);
        signed += i64::from(byte as i8);
    }
    // Some old writers summed signed bytes; both sums are accepted.
    if stored == unsigned || i64::try_from(stored).is_ok_and(|s| s == signed) {
        Ok(())
    } else {
        Err(TarError::BadChecksum)
    }
}

/// A numeric header field: octal, or base-256 when the high bit of the first byte is set (for huge sizes).
fn parse_number(field: &[u8]) -> Result<u64, TarError> {
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        let mut value = u64::from(field[0] & 0x7f);
        for &byte in &field[1..] {
            if value > (u64::MAX >> 8) {
                return Err(TarError::BadHeader("number is too large"));
            }
            value = (value << 8) | u64::from(byte);
        }
        return Ok(value);
    }
    parse_octal(field)
}

fn parse_octal(field: &[u8]) -> Result<u64, TarError> {
    let mut value: u64 = 0;
    let mut seen_digit = false;
    for &byte in field {
        match byte {
            b' ' if !seen_digit => continue,
            b'0'..=b'7' => {
                seen_digit = true;
                value = value
                    .checked_mul(8)
                    .and_then(|v| v.checked_add(u64::from(byte - b'0')))
                    .ok_or(TarError::BadHeader("number is too large"))?;
            }
            0 | b' ' => break,
            _ => return Err(TarError::BadHeader("number is not octal")),
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A header block for a raw entry: name, size, type byte, link target. The checksum is filled in.
    fn raw_header(name: &[u8], size: u64, kind: u8, link: &[u8]) -> [u8; BLOCK] {
        let mut header = [0u8; BLOCK];
        header[..name.len()].copy_from_slice(name);
        write_octal(&mut header[100..108], 0o644, 7);
        write_octal(&mut header[124..136], size, 11);
        header[156] = kind;
        header[157..157 + link.len()].copy_from_slice(link);
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        write_checksum(&mut header);
        header
    }

    /// A header followed by `data` and its padding.
    fn raw_entry(name: &[u8], kind: u8, link: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = raw_header(name, data.len() as u64, kind, link).to_vec();
        out.extend_from_slice(data);
        out.resize(out.len() + (BLOCK - data.len() % BLOCK) % BLOCK, 0);
        out
    }

    fn file(name: &str, data: &[u8]) -> Vec<u8> {
        raw_entry(name.as_bytes(), b'0', b"", data)
    }

    /// The entries and then the two zero blocks.
    fn archive_of(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut out: Vec<u8> = parts.concat();
        out.extend_from_slice(&[0u8; 2 * BLOCK]);
        out
    }

    /// One pax record: `length key=value\n`, where the length counts its own digits.
    fn pax_record(key: &str, value: &str) -> Vec<u8> {
        let body = format!(" {key}={value}\n");
        let mut digits = 1;
        loop {
            let total = digits + body.len();
            if total.to_string().len() == digits {
                return format!("{total}{body}").into_bytes();
            }
            digits = total.to_string().len();
        }
    }

    fn pax_entry(records: &[Vec<u8>], name: &[u8], kind: u8, data: &[u8]) -> Vec<u8> {
        let body = records.concat();
        let mut out = raw_entry(b"PaxHeaders/x", b'x', b"", &body);
        out.extend(raw_entry(name, kind, b"", data));
        out
    }

    fn only_file(parts: &[Vec<u8>]) -> Result<Vec<TarEntry>, TarError> {
        unpack(&archive_of(parts), UnpackLimits::default())
    }

    fn refused(name: &str) -> TarError {
        only_file(&[file(name, b"x")]).unwrap_err()
    }

    #[test]
    fn files_round_trip_with_names_modes_and_data() {
        let mut tar = TarBuilder::new();
        tar.add_file("Dockerfile", 0o644, b"FROM alpine:3.25\n").unwrap();
        tar.add_file("entry.sh", 0o755, b"#!/bin/sh\nexit 0\n").unwrap();
        let archive = tar.finish();
        assert_eq!(
            read_back(&archive),
            vec![
                ("Dockerfile".to_owned(), 0o644, b"FROM alpine:3.25\n".to_vec()),
                ("entry.sh".to_owned(), 0o755, b"#!/bin/sh\nexit 0\n".to_vec()),
            ]
        );
    }

    #[test]
    fn data_sizes_around_block_boundaries_are_padded_correctly() {
        let sizes = [0usize, 1, 511, 512, 513, 1024, 1500];
        let mut tar = TarBuilder::new();
        for (i, &size) in sizes.iter().enumerate() {
            let data: Vec<u8> = (0..size).map(|b| (b % 251) as u8 + 1).collect();
            tar.add_file(&format!("f{i}"), 0o600, &data).unwrap();
        }
        let archive = tar.finish();
        let entries = read_back(&archive);
        assert_eq!(entries.len(), sizes.len());
        for (i, &size) in sizes.iter().enumerate() {
            assert_eq!(entries[i].0, format!("f{i}"));
            assert_eq!(entries[i].2.len(), size);
            assert!(entries[i].2.iter().enumerate().all(|(b, &v)| v == (b % 251) as u8 + 1));
        }
    }

    #[test]
    fn an_empty_archive_is_just_the_two_end_blocks() {
        let archive = TarBuilder::new().finish();
        assert_eq!(archive.len(), 2 * BLOCK);
        assert!(read_back(&archive).is_empty());
        assert_eq!(unpack(&archive, UnpackLimits::default()).unwrap(), vec![]);
        assert_eq!(unpack(&[], UnpackLimits::default()).unwrap(), vec![]);
    }

    #[test]
    fn names_must_fit_the_header_field_or_split_at_a_slash() {
        let mut tar = TarBuilder::new();
        assert!(tar.add_file("", 0o644, b"").is_err());
        assert!(tar.add_file(&"n".repeat(NAME_MAX), 0o644, b"x").is_ok());
        assert!(tar.add_file(&"n".repeat(NAME_MAX + 1), 0o644, b"x").is_err(), "no slash to split at");
        assert!(tar.add_file(&format!("a/{}", "b".repeat(NAME_MAX + 1)), 0o644, b"x").is_err(), "the name part is too long");
    }

    #[test]
    fn long_names_use_the_ustar_prefix_and_read_back_whole() {
        let name = format!("{}/{}/{}", "a".repeat(60), "b".repeat(60), "c".repeat(50));
        assert!(name.len() > NAME_MAX);
        let mut tar = TarBuilder::new();
        tar.add_file(&name, 0o640, b"long").unwrap();
        let entries = unpack(&tar.finish(), UnpackLimits::default()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, name);
        assert_eq!(entries[0].mode, 0o640);
        assert_eq!(entries[0].data, b"long");
    }

    #[test]
    fn directories_and_symlinks_round_trip_and_keep_their_targets_as_text() {
        let mut tar = TarBuilder::new();
        tar.add_dir("srv/myvm", 0o755).unwrap();
        tar.add_dir("srv/myvm/", 0o700).unwrap();
        tar.add_symlink("srv/latest", "../../etc/hosts").unwrap();
        let entries = unpack(&tar.finish(), UnpackLimits::default()).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0], TarEntry { path: "srv/myvm".into(), kind: EntryKind::Dir, mode: 0o755, data: vec![] });
        assert_eq!(entries[1].path, "srv/myvm");
        assert_eq!(entries[1].mode, 0o700);
        assert_eq!(entries[2].path, "srv/latest");
        assert_eq!(entries[2].kind, EntryKind::Symlink { target: "../../etc/hosts".to_owned() }, "never resolved");
        assert!(entries[2].data.is_empty());
        assert!(TarBuilder::new().add_dir("///", 0o755).is_err(), "a directory needs a name");
        assert!(TarBuilder::new().add_symlink("x", &"t".repeat(NAME_MAX + 1)).is_err());
    }

    #[test]
    fn the_writer_stamps_the_mtime_and_zero_owners() {
        let mut tar = TarBuilder::new();
        tar.set_mtime(1_766_000_000);
        tar.add_file("f", 0o644, b"x").unwrap();
        let archive = tar.finish();
        assert_eq!(parse_octal(&archive[136..148]).unwrap(), 1_766_000_000);
        assert_eq!(parse_octal(&archive[108..116]).unwrap(), 0, "uid");
        assert_eq!(parse_octal(&archive[116..124]).unwrap(), 0, "gid");
        let mut default_tar = TarBuilder::new();
        default_tar.add_file("f", 0o644, b"x").unwrap();
        assert_eq!(parse_octal(&default_tar.finish()[136..148]).unwrap(), 0, "mtime defaults to zero");
    }

    #[test]
    fn traversal_and_unsafe_names_are_refused() {
        for bad in ["../x", "a/../../b", "a/../b", "..", "/etc/passwd", "a\\b", "C:\\x", "C:x", "c:/x"] {
            assert!(matches!(refused(bad), TarError::UnsafePath(_)), "{bad} must be refused");
        }
    }

    #[test]
    fn a_pax_path_with_dot_dot_is_refused_even_if_the_header_name_is_safe() {
        let parts = vec![pax_entry(&[pax_record("path", "../../outside")], b"safe.txt", b'0', b"x")];
        assert!(matches!(only_file(&parts), Err(TarError::UnsafePath(p)) if p == "../../outside"));
    }

    #[test]
    fn unsafe_names_on_skipped_entries_still_refuse_the_archive() {
        let parts = vec![raw_entry(b"../link", b'1', b"", b"")];
        assert!(matches!(only_file(&parts), Err(TarError::UnsafePath(_))));
    }

    #[test]
    fn dot_components_and_repeated_or_trailing_slashes_are_normalised() {
        let entries = only_file(&[file("./a//b/./c/", b"x"), file("./", b"")]).unwrap();
        assert_eq!(entries.len(), 1, "the root entry is skipped");
        assert_eq!(entries[0].path, "a/b/c");
    }

    #[test]
    fn a_pax_long_path_is_used_for_the_next_entry() {
        let long = format!("{}/{}", "d".repeat(150), "file.conf");
        let parts = vec![pax_entry(&[pax_record("path", &long)], b"short", b'0', b"hello")];
        let entries = only_file(&parts).unwrap();
        assert_eq!(entries[0].path, long);
        assert_eq!(entries[0].data, b"hello");
    }

    #[test]
    fn a_pax_size_record_overrides_the_header_size() {
        let mut entry = raw_header(b"f", 0, b'0', b"").to_vec();
        entry.extend_from_slice(b"hello");
        entry.resize(entry.len() + (BLOCK - 5), 0);
        let parts = vec![raw_entry(b"x", b'x', b"", &pax_record("size", "5")), entry];
        let entries = only_file(&parts).unwrap();
        assert_eq!(entries[0].data, b"hello");
    }

    #[test]
    fn global_pax_records_and_unknown_pax_keys_are_ignored() {
        let mut parts = vec![raw_entry(b"pax_global_header", b'g', b"", &pax_record("comment", "hi"))];
        parts.push(pax_entry(&[pax_record("mtime", "1.5"), pax_record("comment", "x")], b"kept", b'0', b"y"));
        let entries = only_file(&parts).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "kept");
    }

    #[test]
    fn a_gnu_long_name_is_used_for_the_next_entry() {
        let long = format!("{}.txt", "g".repeat(200));
        let mut name_record = long.clone().into_bytes();
        name_record.push(0);
        let parts = vec![raw_entry(b"././@LongLink", b'L', b"", &name_record), file("short", b"data")];
        let entries = only_file(&parts).unwrap();
        assert_eq!(entries[0].path, long);
        assert_eq!(entries[0].data, b"data");
    }

    #[test]
    fn a_gnu_long_link_is_the_symlink_target() {
        let target = format!("{}/target", "t".repeat(150));
        let mut link_record = target.clone().into_bytes();
        link_record.push(0);
        let parts = vec![raw_entry(b"././@LongLink", b'K', b"", &link_record), raw_entry(b"l", b'2', b"", b"")];
        let entries = only_file(&parts).unwrap();
        assert_eq!(entries[0].kind, EntryKind::Symlink { target });
    }

    #[test]
    fn a_symlink_entry_from_the_engine_is_returned_with_its_target() {
        let parts = vec![raw_entry(b"latest", b'2', b"/etc/nginx/nginx.conf", b"")];
        let entries = only_file(&parts).unwrap();
        assert_eq!(entries[0].path, "latest");
        assert_eq!(entries[0].kind, EntryKind::Symlink { target: "/etc/nginx/nginx.conf".to_owned() });
    }

    #[test]
    fn hard_links_devices_and_fifos_are_skipped() {
        let parts = vec![
            raw_entry(b"hard", b'1', b"target", b""),
            raw_entry(b"char", b'3', b"", b""),
            raw_entry(b"block", b'4', b"", b""),
            raw_entry(b"fifo", b'6', b"", b""),
            file("kept", b"k"),
        ];
        let entries = only_file(&parts).unwrap();
        assert_eq!(entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), ["kept"]);
    }

    #[test]
    fn directory_entries_are_returned_as_dirs_and_old_style_names_with_slashes_too() {
        let parts = vec![raw_entry(b"dir/", b'5', b"", b""), raw_entry(b"old/", 0, b"", b"")];
        let entries = only_file(&parts).unwrap();
        assert_eq!(entries[0].kind, EntryKind::Dir);
        assert_eq!(entries[1].kind, EntryKind::Dir, "a NUL type with a trailing slash is a directory");
    }

    #[test]
    fn a_truncated_entry_is_refused_and_a_cut_header_is_refused() {
        let whole = archive_of(&[file("a", &[7u8; 100])]);
        let cut_data = &whole[..BLOCK + 50];
        assert_eq!(unpack(cut_data, UnpackLimits::default()).unwrap_err(), TarError::Truncated);
        let cut_header = [file("a", b"x"), vec![b'z'; 100]].concat();
        assert_eq!(unpack(&cut_header, UnpackLimits::default()).unwrap_err(), TarError::Truncated);
    }

    #[test]
    fn a_complete_last_entry_is_accepted_without_the_end_blocks() {
        let entries = unpack(&[file("a", b"one"), file("b", b"two")].concat(), UnpackLimits::default()).unwrap();
        assert_eq!(entries.iter().map(|e| e.data.clone()).collect::<Vec<_>>(), vec![b"one".to_vec(), b"two".to_vec()]);
        let mut one_zero_block = file("a", b"x");
        one_zero_block.extend_from_slice(&[0u8; BLOCK]);
        assert_eq!(unpack(&one_zero_block, UnpackLimits::default()).unwrap().len(), 1);
    }

    #[test]
    fn a_last_entry_missing_only_its_padding_is_accepted_but_missing_data_is_not() {
        let mut no_padding = raw_header(b"a", 3, b'0', b"").to_vec();
        no_padding.extend_from_slice(b"abc");
        assert_eq!(unpack(&no_padding, UnpackLimits::default()).unwrap()[0].data, b"abc");
        let mut short = raw_header(b"a", 3, b'0', b"").to_vec();
        short.extend_from_slice(b"ab");
        assert_eq!(unpack(&short, UnpackLimits::default()).unwrap_err(), TarError::Truncated);
    }

    #[test]
    fn an_extension_record_with_no_entry_after_it_is_a_cut_archive() {
        let parts = vec![raw_entry(b"x", b'x', b"", &pax_record("path", "a"))];
        assert_eq!(only_file(&parts).unwrap_err(), TarError::Truncated);
    }

    #[test]
    fn a_bad_checksum_is_refused() {
        let mut archive = archive_of(&[file("a", b"x")]);
        archive[0] ^= 0x01;
        assert_eq!(unpack(&archive, UnpackLimits::default()).unwrap_err(), TarError::BadChecksum);
    }

    #[test]
    fn a_checksum_from_a_signed_byte_sum_is_accepted() {
        // High bytes in the unused gname field make the signed and unsigned sums differ.
        let mut header = raw_header(b"name", 0, b'0', b"");
        header[320..322].copy_from_slice(&[0xff, 0xfe]);
        // Recompute the checksum with each byte read as signed, as some old writers did.
        header[148..156].fill(b' ');
        let signed: i64 = header.iter().map(|&b| i64::from(b as i8)).sum();
        write_octal(&mut header[148..155], signed as u64, 6);
        header[155] = b' ';
        let mut archive = header.to_vec();
        archive.extend_from_slice(&[0u8; 2 * BLOCK]);
        assert_eq!(unpack(&archive, UnpackLimits::default()).unwrap().len(), 1);
    }

    #[test]
    fn sizes_in_base_256_are_read() {
        let mut header = raw_header(b"f", 0, b'0', b"");
        header[124..136].copy_from_slice(&[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
        write_checksum(&mut header);
        let mut archive = header.to_vec();
        archive.extend_from_slice(b"abc");
        archive.resize(archive.len() + BLOCK - 3, 0);
        archive.extend_from_slice(&[0u8; 2 * BLOCK]);
        assert_eq!(unpack(&archive, UnpackLimits::default()).unwrap()[0].data, b"abc");
    }

    #[test]
    fn a_malformed_number_is_refused() {
        let mut header = raw_header(b"f", 0, b'0', b"");
        header[124..135].copy_from_slice(b"0000000009x");
        write_checksum(&mut header);
        let mut archive = header.to_vec();
        archive.extend_from_slice(&[0u8; 2 * BLOCK]);
        assert_eq!(unpack(&archive, UnpackLimits::default()).unwrap_err(), TarError::BadHeader("number is not octal"));
    }

    #[test]
    fn a_pax_record_with_a_bad_length_or_no_newline_is_refused() {
        let bad_length = raw_entry(b"x", b'x', b"", b"99 path=a\n");
        assert!(matches!(only_file(&[bad_length]), Err(TarError::BadHeader(_))));
        let no_newline = raw_entry(b"x", b'x', b"", b"10 path=ab");
        assert!(matches!(only_file(&[no_newline]), Err(TarError::BadHeader(_))));
    }

    #[test]
    fn limits_refuse_too_many_entries_too_many_bytes_and_a_file_that_is_too_big() {
        let archive = archive_of(&[file("a", b"12345"), file("b", b"12345")]);
        let entries = UnpackLimits { max_entries: 1, ..UnpackLimits::default() };
        assert_eq!(unpack(&archive, entries).unwrap_err(), TarError::TooManyEntries { max: 1 });
        let total = UnpackLimits { max_total_bytes: 9, ..UnpackLimits::default() };
        assert_eq!(unpack(&archive, total).unwrap_err(), TarError::TooManyBytes { max: 9 });
        let single = UnpackLimits { max_file_bytes: 4, ..UnpackLimits::default() };
        assert_eq!(unpack(&archive, single).unwrap_err(), TarError::FileTooLarge { max: 4 });
        let fits = UnpackLimits { max_entries: 2, max_total_bytes: 10, max_file_bytes: 5 };
        assert_eq!(unpack(&archive, fits).unwrap().len(), 2);
    }

    #[test]
    fn the_default_limits_are_ten_thousand_entries_and_sixteen_mebibytes() {
        let limits = UnpackLimits::default();
        assert_eq!(limits.max_entries, 10_000);
        assert_eq!(limits.max_total_bytes, 16 << 20);
        assert_eq!(limits.max_file_bytes, 16 << 20);
    }

    #[test]
    fn skipped_entries_count_toward_the_entry_limit() {
        let archive = archive_of(&[raw_entry(b"hard", b'1', b"t", b""), file("kept", b"x")]);
        let limits = UnpackLimits { max_entries: 1, ..UnpackLimits::default() };
        assert_eq!(unpack(&archive, limits).unwrap_err(), TarError::TooManyEntries { max: 1 });
    }

    #[test]
    fn errors_have_readable_text_for_logs() {
        assert_eq!(TarError::Truncated.to_string(), "the archive ends inside an entry");
        assert!(TarError::UnsafePath("../x".into()).to_string().contains("\"../x\""));
        assert!(TarError::FileTooLarge { max: 3 }.to_string().contains('3'));
    }

    #[test]
    fn a_round_trip_of_builder_output_through_unpack_keeps_every_kind() {
        let mut tar = TarBuilder::new();
        tar.set_mtime(42);
        tar.add_dir("etc", 0o755).unwrap();
        tar.add_file("etc/app.conf", 0o640, b"key=value\n").unwrap();
        tar.add_symlink("etc/current", "app.conf").unwrap();
        let entries = unpack(&tar.finish(), UnpackLimits::default()).unwrap();
        assert_eq!(
            entries,
            vec![
                TarEntry { path: "etc".into(), kind: EntryKind::Dir, mode: 0o755, data: vec![] },
                TarEntry { path: "etc/app.conf".into(), kind: EntryKind::File, mode: 0o640, data: b"key=value\n".to_vec() },
                TarEntry { path: "etc/current".into(), kind: EntryKind::Symlink { target: "app.conf".into() }, mode: 0o777, data: vec![] },
            ]
        );
    }

    #[test]
    fn has_drive_prefix_needs_a_letter_then_a_colon() {
        assert!(has_drive_prefix("C:x"));
        assert!(!has_drive_prefix("1:x"));
        assert!(!has_drive_prefix("C"));
    }
}
