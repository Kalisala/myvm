//! Portable VM disk + UEFI NVRAM snapshot management.
//!
//! Each snapshot is stored in `<snapshots_dir>/<name>/` containing:
//! - `snapshot.toml`: metadata (`name`, `description`, `created_unix_secs`,
//!   `disk_filename`, `disk_bytes`, `has_vars`)
//! - `<disk_filename>`: copy of the VM's virtual disk image (`.raw`/`.qcow2`/`.vhdx`)
//! - `vars.fd` (optional): copy of the VM's UEFI variable store

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const SNAPSHOT_META_FILE: &str = "snapshot.toml";
const SNAPSHOT_VARS_FILE: &str = "vars.fd";

/// Metadata persisted in `<snapshot_dir>/snapshot.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub created_unix_secs: u64,
    pub disk_filename: String,
    pub disk_bytes: u64,
    pub has_vars: bool,
}

/// One discovered snapshot entry on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotEntry {
    pub dir: PathBuf,
    pub meta: SnapshotMeta,
}

/// Validate a snapshot name so it is safe as a directory name.
pub fn validate_snapshot_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err("snapshot name cannot be empty, '.', or '..'".to_owned());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err("snapshot name may only contain letters, digits, '-', '_', '.'".to_owned());
    }
    Ok(())
}

/// Create a new snapshot capturing `disk_path` and (optionally) `vars_path` into
/// `snapshots_dir/<name>/`.
pub fn create_snapshot(
    snapshots_dir: &Path,
    name: &str,
    description: &str,
    disk_path: &Path,
    vars_path: Option<&Path>,
) -> io::Result<SnapshotEntry> {
    validate_snapshot_name(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    if !disk_path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("disk image not found: {}", disk_path.display()),
        ));
    }
    let snap_dir = snapshots_dir.join(name.trim());
    if snap_dir.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("snapshot '{}' already exists", name.trim()),
        ));
    }
    fs::create_dir_all(&snap_dir)?;

    let disk_filename = disk_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("disk.img")
        .to_owned();
    let dst_disk = snap_dir.join(&disk_filename);
    let disk_bytes = fs::copy(disk_path, &dst_disk)?;

    let has_vars = if let Some(vp) = vars_path
        && vp.is_file()
    {
        fs::copy(vp, snap_dir.join(SNAPSHOT_VARS_FILE))?;
        true
    } else {
        false
    };

    let created_unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let meta = SnapshotMeta {
        name: name.trim().to_owned(),
        description: description.trim().to_owned(),
        created_unix_secs,
        disk_filename,
        disk_bytes,
        has_vars,
    };
    let toml_text = toml::to_string_pretty(&meta)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    fs::write(snap_dir.join(SNAPSHOT_META_FILE), toml_text)?;

    Ok(SnapshotEntry { dir: snap_dir, meta })
}

/// List all valid snapshots in `snapshots_dir`, newest first.
pub fn list_snapshots(snapshots_dir: &Path) -> io::Result<Vec<SnapshotEntry>> {
    if !snapshots_dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for item in fs::read_dir(snapshots_dir)? {
        let item = item?;
        let dir = item.path();
        let meta_path = dir.join(SNAPSHOT_META_FILE);
        if !dir.is_dir() || !meta_path.is_file() {
            continue;
        }
        let text = fs::read_to_string(&meta_path)?;
        if let Ok(meta) = toml::from_str::<SnapshotMeta>(&text) {
            out.push(SnapshotEntry { dir, meta });
        }
    }
    out.sort_by(|a, b| {
        b.meta
            .created_unix_secs
            .cmp(&a.meta.created_unix_secs)
            .then_with(|| a.meta.name.cmp(&b.meta.name))
    });
    Ok(out)
}

/// Restore snapshot `name` back over `disk_path` and (if captured) `vars_path`.
pub fn restore_snapshot(
    snapshots_dir: &Path,
    name: &str,
    disk_path: &Path,
    vars_path: Option<&Path>,
) -> io::Result<SnapshotMeta> {
    let snap_dir = snapshots_dir.join(name.trim());
    let meta_path = snap_dir.join(SNAPSHOT_META_FILE);
    if !meta_path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("snapshot '{}' not found", name.trim()),
        ));
    }
    let meta: SnapshotMeta = toml::from_str(&fs::read_to_string(&meta_path)?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;

    let src_disk = snap_dir.join(&meta.disk_filename);
    if !src_disk.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("snapshot disk payload missing: {}", src_disk.display()),
        ));
    }
    // Stage into a sibling temp file then replace for crash safety.
    let tmp_disk = disk_path.with_extension("restore.tmp");
    fs::copy(&src_disk, &tmp_disk)?;
    if disk_path.exists() {
        fs::remove_file(disk_path)?;
    }
    fs::rename(&tmp_disk, disk_path)?;

    if meta.has_vars
        && let Some(vp) = vars_path
    {
        let src_vars = snap_dir.join(SNAPSHOT_VARS_FILE);
        if src_vars.is_file() {
            fs::copy(&src_vars, vp)?;
        }
    }
    Ok(meta)
}

/// Delete snapshot `name` from `snapshots_dir`.
pub fn delete_snapshot(snapshots_dir: &Path, name: &str) -> io::Result<()> {
    let snap_dir = snapshots_dir.join(name.trim());
    if !snap_dir.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("snapshot '{}' not found", name.trim()),
        ));
    }
    fs::remove_dir_all(&snap_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiskFormat, create_disk, open_disk};

    #[test]
    fn snapshot_create_mutate_restore_and_delete_rolls_back_disk_and_vars() {
        let tmp = std::env::temp_dir().join(format!("myvm-snap-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let disk_path = tmp.join("disk.qcow2");
        let vars_path = tmp.join("vars.fd");
        let snaps_dir = tmp.join("snapshots");

        // Write initial state to disk + vars.
        {
            let disk = create_disk(&disk_path, DiskFormat::Qcow2, 4 << 20).unwrap();
            let mut sector = [0u8; 512];
            sector[..12].copy_from_slice(b"STATE_BEFORE");
            disk.write_at(0, &sector).unwrap();
            disk.flush().unwrap();
        }
        fs::write(&vars_path, b"VARS_V1").unwrap();

        // Take snapshot.
        let created = create_snapshot(&snaps_dir, "clean-install", "Fresh OS", &disk_path, Some(&vars_path)).unwrap();
        assert_eq!(created.meta.name, "clean-install");
        assert!(created.meta.has_vars);
        assert_eq!(list_snapshots(&snaps_dir).unwrap().len(), 1);

        // Mutate disk + vars after snapshot.
        {
            let disk = open_disk(&disk_path, false).unwrap();
            let mut sector = [0u8; 512];
            sector[..11].copy_from_slice(b"STATE_AFTER");
            disk.write_at(0, &sector).unwrap();
            disk.flush().unwrap();
        }
        fs::write(&vars_path, b"VARS_V2_DIRTY").unwrap();

        // Restore snapshot and verify byte-for-byte rollback!
        restore_snapshot(&snaps_dir, "clean-install", &disk_path, Some(&vars_path)).unwrap();
        {
            let disk = open_disk(&disk_path, true).unwrap();
            let mut sector = [0u8; 512];
            disk.read_at(0, &mut sector).unwrap();
            assert_eq!(&sector[..12], b"STATE_BEFORE");
        }
        assert_eq!(fs::read(&vars_path).unwrap(), b"VARS_V1");

        delete_snapshot(&snaps_dir, "clean-install").unwrap();
        assert!(list_snapshots(&snaps_dir).unwrap().is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }
}
