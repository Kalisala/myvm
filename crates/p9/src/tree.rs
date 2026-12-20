//! Confined access to the host tree.
//!
//! A fid is stored as a list of validated components below the canonical root.
//! Every operation rebuilds the host path from those components and checks each
//! one with `symlink_metadata`, so a symlink or junction anywhere on the path
//! (including one created after the fid was walked) is refused rather than
//! followed. On Windows a reparse point of any kind is refused.

use std::fs::{self, File, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::errno::{EACCES, EINVAL, ENOTDIR};
use crate::names::validate_name;
use crate::wire::{Fail, Qid};

/// Directory-entry type codes (`DT_DIR`, `DT_REG`) sent in `Rreaddir`.
pub(crate) const DT_DIR: u8 = 4;
pub(crate) const DT_REG: u8 = 8;

/// QID type bit for directories.
const QTDIR: u8 = 0x80;

/// `FILE_ATTRIBUTE_REPARSE_POINT`.
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// One entry of a directory snapshot kept by an open directory fid.
#[derive(Debug, Clone)]
pub(crate) struct DirEntry {
    pub name: String,
    pub qid: Qid,
    pub typ: u8,
}

/// True for symlinks and, on Windows, any reparse point (junctions included).
pub(crate) fn is_link(md: &Metadata) -> bool {
    md.file_type().is_symlink() || has_reparse_attribute(md)
}

#[cfg(windows)]
fn has_reparse_attribute(md: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn has_reparse_attribute(_md: &Metadata) -> bool {
    false
}

/// Resolves `comps` below `root` without following links.
///
/// Returns the host path and its metadata (`lstat` semantics). A missing
/// component surfaces as the `NotFound` error from the filesystem; a link at
/// any depth yields `EACCES`.
pub(crate) fn confined(root: &Path, comps: &[String]) -> Result<(PathBuf, Metadata), Fail> {
    let mut path = root.to_path_buf();
    let mut md = fs::symlink_metadata(&path)?;
    if is_link(&md) {
        return Err(Fail::Errno(EACCES));
    }
    for comp in comps {
        path.push(comp);
        md = fs::symlink_metadata(&path)?;
        if is_link(&md) {
            return Err(Fail::Errno(EACCES));
        }
    }
    if !comps.is_empty() {
        // Defence in depth: the canonical location must still be under the root.
        if let Ok(real) = fs::canonicalize(&path)
            && !real.starts_with(root)
        {
            return Err(Fail::Errno(EACCES));
        }
    }
    Ok((path, md))
}

/// Like [`confined`], but also requires the target to be a directory.
pub(crate) fn confined_dir(root: &Path, comps: &[String]) -> Result<(PathBuf, Metadata), Fail> {
    let (path, md) = confined(root, comps)?;
    if !md.is_dir() {
        return Err(Fail::Errno(ENOTDIR));
    }
    Ok((path, md))
}

/// FNV-1a over the components joined with `/`. Stable for a given path, so a
/// walked fid and a later walk to the same file report the same qid.
pub(crate) fn path_hash(comps: &[String]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    for comp in comps {
        for b in comp.bytes().chain(std::iter::once(b'/')) {
            h ^= u64::from(b);
            h = h.wrapping_mul(PRIME);
        }
    }
    h
}

/// Builds the QID for a path. The version folds in size and mtime so clients
/// that cache by version see changes.
pub(crate) fn qid_for(comps: &[String], md: &Metadata) -> Qid {
    let typ = if md.is_dir() { QTDIR } else { 0 };
    let (mtime_sec, mtime_nsec) = time_parts(md.modified());
    let version = (md.len() as u32) ^ (mtime_sec as u32) ^ (mtime_nsec as u32);
    Qid {
        typ,
        version,
        path: path_hash(comps),
    }
}

/// Converts a filesystem time to `(seconds, nanoseconds)` since the Unix epoch.
pub(crate) fn time_parts(t: io::Result<SystemTime>) -> (i64, u64) {
    let Ok(t) = t else {
        return (0, 0);
    };
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, u64::from(d.subsec_nanos())),
        Err(e) => {
            let d = e.duration();
            if d.subsec_nanos() == 0 {
                (-(d.as_secs() as i64), 0)
            } else {
                (
                    -(d.as_secs() as i64) - 1,
                    u64::from(1_000_000_000 - d.subsec_nanos()),
                )
            }
        }
    }
}

/// Change time: `ctime` on Unix, the modification time on Windows (which has no
/// separate change time).
#[cfg(unix)]
pub(crate) fn ctime_parts(md: &Metadata) -> (i64, u64) {
    use std::os::unix::fs::MetadataExt;
    (md.ctime(), md.ctime_nsec().max(0) as u64)
}

#[cfg(not(unix))]
pub(crate) fn ctime_parts(md: &Metadata) -> (i64, u64) {
    time_parts(md.modified())
}

/// Inverse of [`time_parts`], for times the client sets.
pub(crate) fn system_time(sec: i64, nsec: u64) -> Result<SystemTime, Fail> {
    if nsec >= 1_000_000_000 {
        return Err(Fail::Errno(EINVAL));
    }
    let base = if sec >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(sec as u64))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(sec.unsigned_abs()))
    };
    base.and_then(|t| t.checked_add(Duration::from_nanos(nsec)))
        .ok_or(Fail::Errno(EINVAL))
}

/// Snapshot of a directory: `.`, `..`, then the children sorted by name.
/// Offsets are indices into this list (entry `i` has cookie `i + 1`), so they
/// stay valid for as long as the fid keeps the snapshot.
pub(crate) fn list_dir(root: &Path, comps: &[String]) -> Result<Vec<DirEntry>, Fail> {
    let (dir_path, dir_md) = confined_dir(root, comps)?;
    let parent_comps = &comps[..comps.len().saturating_sub(1)];
    let (_, parent_md) = confined(root, parent_comps)?;

    let mut out = vec![
        DirEntry {
            name: ".".to_string(),
            qid: qid_for(comps, &dir_md),
            typ: DT_DIR,
        },
        DirEntry {
            name: "..".to_string(),
            qid: qid_for(parent_comps, &parent_md),
            typ: DT_DIR,
        },
    ];

    let mut children = Vec::new();
    for ent in fs::read_dir(&dir_path)?.flatten() {
        let Ok(name) = ent.file_name().into_string() else {
            continue;
        };
        if validate_name(&name).is_err() {
            continue;
        }
        let Ok(md) = ent.metadata() else {
            continue;
        };
        if is_link(&md) {
            continue;
        }
        let mut child = comps.to_vec();
        child.push(name.clone());
        children.push(DirEntry {
            qid: qid_for(&child, &md),
            typ: if md.is_dir() { DT_DIR } else { DT_REG },
            name,
        });
    }
    children.sort_by(|a, b| a.name.cmp(&b.name));
    out.extend(children);
    Ok(out)
}

/// Positional read that retries on `EINTR`.
pub(crate) fn pread(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    loop {
        match read_at(file, buf, offset) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

/// Positional write that retries on `EINTR`.
pub(crate) fn pwrite(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    loop {
        match write_at(file, buf, offset) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, offset)
}

#[cfg(unix)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, buf, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
}

#[cfg(windows)]
fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, buf, offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_hash_distinguishes_paths_and_is_stable() {
        let a = vec!["a".to_string(), "b".to_string()];
        let b = vec!["ab".to_string()];
        assert_eq!(path_hash(&a), path_hash(&a.clone()));
        assert_ne!(path_hash(&a), path_hash(&b));
        assert_ne!(path_hash(&[]), path_hash(&["a".to_string()]));
    }

    #[test]
    fn system_time_round_trips_through_time_parts() {
        // Windows stores times at 100 ns resolution, so use multiples of 100.
        for (sec, nsec) in [(0i64, 0u64), (1_700_000_000, 123_456_700), (-5, 250_000_000)] {
            let t = system_time(sec, nsec).unwrap();
            assert_eq!(time_parts(Ok(t)), (sec, nsec), "sec={sec} nsec={nsec}");
        }
        assert!(system_time(0, 1_000_000_000).is_err());
    }

    #[test]
    fn confined_walks_plain_files_and_rejects_missing_names() {
        let dir = std::env::temp_dir().join(format!("p9-tree-unit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("f.txt"), b"x").unwrap();
        let root = fs::canonicalize(&dir).unwrap();

        let comps = vec!["sub".to_string(), "f.txt".to_string()];
        let (_, md) = confined(&root, &comps).unwrap();
        assert!(md.is_file());
        assert_eq!(confined(&root, &["nope".to_string()]).unwrap_err(), Fail::Errno(2));

        let _ = fs::remove_dir_all(&dir);
    }
}
