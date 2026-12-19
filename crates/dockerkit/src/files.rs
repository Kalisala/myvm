//! Files inside a container: read and write a text file, list a directory, say whether a path lives in a
//! volume, a bind mount or the container's own writable layer, and copy a file into `/srv/myvm` (doc section
//! 3.9, phase 2b slice B1).
//!
//! Everything reaches the engine through [`FileEngine`], so the rules are tested with a fake engine that keeps a
//! small filesystem in memory. [`Live`] is the real engine on its loopback port. Reading and writing use the
//! archive endpoints, so they work on a stopped container. Listing a directory runs `ls` in the container, so it
//! needs a running one.
//!
//! Text is edited with LF line endings. A file that uses CRLF is shown with LF and saved with CRLF; a file that
//! ends with a newline keeps one, and one that does not keep none. A file that mixes the two is kept byte for
//! byte. [`FileSession`] is the state of the editor window: where it is in a load or a save, what it holds, and
//! whether the text differs from the file.
//!
//! Known limits: a save does not check that the file changed since it was read (the last save wins); a saved
//! file is owned by root, as the archive names it; and a symbolic link is refused rather than followed by a
//! save (use [`follow_symlink`] first).

use std::time::Duration;

use serde_json::Value;

use crate::api::{self, ExecOutput, PathStat};
use crate::tar::{self, EntryKind, TarBuilder, TarError, UnpackLimits};

/// Largest text file the editor opens or saves: 1 MiB.
pub const MAX_TEXT_BYTES: u64 = 1 << 20;
/// Largest file [`export_to_srv`] copies: 4 MiB.
pub const MAX_EXPORT_BYTES: u64 = 4 << 20;
/// The folder of config files on the engine. The dock binds it at the same path, so an export shows up on the
/// engine's own filesystem, where other containers can bind it too.
pub const SRV_MYVM: &str = "/srv/myvm";
/// How long a command run for a listing or a directory creation may take.
pub const EXEC_TIMEOUT: Duration = Duration::from_secs(10);
/// Most symbolic links [`follow_symlink`] follows before it gives up.
pub const MAX_SYMLINK_HOPS: usize = 8;
/// Permission bits of a file the editor creates when it has no original.
const NEW_FILE_MODE: u32 = 0o644;
/// Permission bits of a directory created for an export.
const DIR_MODE: u32 = 0o755;
/// The longest file name a tar header holds without a prefix.
const NAME_MAX: usize = 100;

/// The engine calls the file functions need. Each returns the engine's message on failure.
pub trait FileEngine {
    /// The container's state, such as `running` or `exited`.
    fn state(&self, container: &str) -> Result<String, String>;
    /// What `path` is, without following a final symbolic link. `None` when it does not exist.
    fn stat(&self, container: &str, path: &str) -> Result<Option<PathStat>, String>;
    /// The tar archive of `path`.
    fn get_archive(&self, container: &str, path: &str) -> Result<Vec<u8>, String>;
    /// Unpack the tar archive `tar` into the existing directory `dir`.
    fn put_archive(&self, container: &str, dir: &str, tar: &[u8]) -> Result<(), String>;
    /// Run `cmd` in a running container and return what it printed.
    fn exec(&self, container: &str, cmd: &[String]) -> Result<ExecOutput, String>;
}

/// The real engine, reached on `127.0.0.1:port`.
pub struct Live {
    pub port: u16,
}

impl FileEngine for Live {
    fn state(&self, container: &str) -> Result<String, String> {
        api::inspect_container(self.port, container).map(|info| info.state)
    }

    fn stat(&self, container: &str, path: &str) -> Result<Option<PathStat>, String> {
        api::stat_path(self.port, container, path)
    }

    fn get_archive(&self, container: &str, path: &str) -> Result<Vec<u8>, String> {
        api::get_archive(self.port, container, path)
    }

    fn put_archive(&self, container: &str, dir: &str, tar: &[u8]) -> Result<(), String> {
        api::put_archive(self.port, container, dir, tar)
    }

    fn exec(&self, container: &str, cmd: &[String]) -> Result<ExecOutput, String> {
        api::exec_capture(self.port, container, cmd, EXEC_TIMEOUT)
    }
}

// ---------------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------------

/// Why a path cannot be used. The UI words it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathProblem {
    Empty,
    /// Does not start with `/`.
    NotAbsolute,
    /// Has a component `..`. Refused for a write.
    ParentRef,
    /// Has a NUL byte.
    Nul,
    /// Has a backslash, which is never a separator in a container path.
    Backslash,
    /// Starts with a Windows drive, such as `C:`.
    DriveLetter,
    /// Ends with `/`, which names a directory where a file is needed.
    TrailingSlash,
    /// The root directory `/`, where a file is needed.
    Root,
    /// A config path that is not under `/srv/myvm`.
    OutsideSrvMyvm,
}

/// Why a file operation failed. The UI words it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileError {
    Path(PathProblem),
    /// The path does not exist.
    NotFound,
    /// The path is a directory, where a file is needed.
    IsDirectory,
    /// The path is a symbolic link. `target` is where it points; [`follow_symlink`] can resolve it.
    IsSymlink { target: String },
    /// The path is a file, where a directory is needed.
    NotDirectory,
    /// A config file copy would overwrite something already at its destination in `/srv/myvm`.
    AlreadyExists,
    /// The directory to write into does not exist.
    ParentMissing,
    /// A directory to write into is a file.
    ParentNotDirectory,
    /// The file is larger than the limit.
    TooLarge { size: u64, max: u64 },
    /// The file is not valid UTF-8.
    NotUtf8,
    /// The file has NUL bytes, so it is binary.
    Binary,
    /// The container is not running, which this operation needs.
    NotRunning,
    /// More symbolic links than [`MAX_SYMLINK_HOPS`].
    TooManySymlinks,
    /// A file name longer than a tar header holds (100 bytes).
    NameTooLong,
    /// A container name that cannot be used in a config path.
    BadContainerName,
    /// An archive from the engine that could not be read safely.
    Archive(TarError),
    /// The engine failed; the text is its message.
    Engine(String),
}

/// Why an editor request is refused. The UI words it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemKind {
    /// The text differs from the file, and the reload was not forced.
    Unsaved,
    /// Another load or save is still running.
    Busy,
    /// No file is open to edit.
    NotEditing,
    /// A result arrived that nothing asked for.
    NoRequest,
}

/// How the lines of a file end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnding {
    Lf,
    Crlf,
}

/// A text file as read: the text the editor shows, and what a save must keep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileData {
    /// The text with LF line endings. A final newline is in it when the file has one.
    pub text: String,
    /// Permission bits of the file.
    pub mode: u32,
    pub line_ending: LineEnding,
    pub trailing_newline: bool,
    /// Size on disk, in bytes.
    pub size: u64,
}

/// One entry of a directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
}

/// The kind of a mount, as the engine reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountKind {
    Volume,
    Bind,
    /// Anything else (a tmpfs, for one). It keeps nothing across a recreate, so it is not a place to save files.
    Other,
}

/// One mount of a container, as far as persistence needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountInfo {
    pub kind: MountKind,
    /// The volume name for a volume, the host path for a bind.
    pub name_or_source: String,
    /// The path inside the container.
    pub destination: String,
    pub read_only: bool,
}

/// Where a file lives, and so whether it survives a recreate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Persistence {
    /// Inside a named volume: kept by a recreate.
    Volume { name: String, mount_dest: String },
    /// Inside a host folder: kept by a recreate.
    Bind { source: String, mount_dest: String, read_only: bool },
    /// In the container's own writable layer: lost by a recreate unless the container is committed first.
    Layer,
}

/// A directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub dir: String,
    pub entries: Vec<DirEntry>,
}

// ---------------------------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------------------------

fn has_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// An absolute container path with its `//` and `.` components collapsed and no trailing `/` (except the root).
/// A `..` component is kept: it is only refused for a write, see [`check_write_path`].
pub fn normalize_path(path: &str) -> Result<String, PathProblem> {
    if path.is_empty() {
        return Err(PathProblem::Empty);
    }
    if path.contains('\0') {
        return Err(PathProblem::Nul);
    }
    if has_drive_prefix(path) {
        return Err(PathProblem::DriveLetter);
    }
    if path.contains('\\') {
        return Err(PathProblem::Backslash);
    }
    if !path.starts_with('/') {
        return Err(PathProblem::NotAbsolute);
    }
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
    Ok(format!("/{}", parts.join("/")))
}

/// A path to write a file at: absolute, normalised, with no `..` and no trailing `/`, and not the root.
pub fn check_write_path(path: &str) -> Result<String, PathProblem> {
    let normal = normalize_path(path)?;
    if path.split('/').any(|part| part == "..") {
        return Err(PathProblem::ParentRef);
    }
    if normal == "/" {
        return Err(PathProblem::Root);
    }
    if path.ends_with('/') {
        return Err(PathProblem::TrailingSlash);
    }
    Ok(normal)
}

/// The directory that holds `path` (a normalised absolute path). The parent of `/x` is `/`.
pub fn parent_dir(path: &str) -> String {
    match path.rfind('/') {
        Some(0) | None => "/".to_owned(),
        Some(index) => path[..index].to_owned(),
    }
}

/// The last component of `path`. Empty for the root.
pub fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}

/// `name` inside `dir`, with exactly one `/` between them.
pub fn join_path(dir: &str, name: &str) -> String {
    format!("{}/{}", dir.trim_end_matches('/'), name)
}

/// Where a symbolic link at `link_path` that holds `target` points, as a normalised absolute path. A relative
/// target is taken from the link's directory. `..` is resolved on the text (so the result is only right when no
/// directory on the way is itself a link), and a `..` above the root stays at the root, as Linux does.
pub fn resolve_link(link_path: &str, target: &str) -> Result<String, PathProblem> {
    if target.is_empty() {
        return Err(PathProblem::Empty);
    }
    if has_drive_prefix(target) {
        return Err(PathProblem::DriveLetter);
    }
    let joined = if target.starts_with('/') { target.to_owned() } else { join_path(&parent_dir(link_path), target) };
    normalize_path(&joined)?;
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

/// The directories from `root` down to `path`, both absolute, inclusive: `root`, then each longer prefix.
fn dirs_between(root: &str, path: &str) -> Vec<String> {
    let mut out = vec![root.to_owned()];
    if let Some(rest) = path.strip_prefix(root) {
        let mut current = root.to_owned();
        for part in rest.split('/').filter(|part| !part.is_empty()) {
            current = format!("{current}/{part}");
            out.push(current.clone());
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------------------------

/// Whether `text` has a `\n` that is not preceded by `\r`.
fn has_bare_lf(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.iter().enumerate().any(|(index, &byte)| byte == b'\n' && (index == 0 || bytes[index - 1] != b'\r'))
}

/// Turn the bytes of a file into text for the editor: NUL bytes make it binary, invalid UTF-8 is refused, and
/// a file whose every line ends in CRLF is shown with LF.
fn decode_text(data: Vec<u8>, mode: u32) -> Result<FileData, FileError> {
    let size = data.len() as u64;
    if data.contains(&0) {
        return Err(FileError::Binary);
    }
    let text = String::from_utf8(data).map_err(|_| FileError::NotUtf8)?;
    let line_ending = if text.contains("\r\n") && !has_bare_lf(&text) { LineEnding::Crlf } else { LineEnding::Lf };
    let text = match line_ending {
        LineEnding::Crlf => text.replace("\r\n", "\n"),
        LineEnding::Lf => text,
    };
    Ok(FileData { trailing_newline: text.ends_with('\n'), text, mode, line_ending, size })
}

/// The text a save leaves in the file, in the form the editor holds it: the editor's LF is kept for a CRLF file,
/// and the final newline follows the file's rule (a file that had one keeps one, and one that had none gets none).
/// A new file (`base` is `None`) keeps its text as typed.
fn to_saved_text(text: &str, base: Option<&FileData>) -> String {
    let Some(base) = base else { return text.to_owned() };
    let mut out = match base.line_ending {
        LineEnding::Crlf => text.replace("\r\n", "\n"),
        LineEnding::Lf => text.to_owned(),
    };
    if base.trailing_newline {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
    } else if out.ends_with("\r\n") {
        out.truncate(out.len() - 2);
    } else if out.ends_with('\n') {
        out.pop();
    }
    out
}

/// The bytes a file in `style` holds for the LF `text`.
fn to_disk(text: &str, style: LineEnding) -> Vec<u8> {
    match style {
        LineEnding::Crlf => text.replace('\n', "\r\n").into_bytes(),
        LineEnding::Lf => text.as_bytes().to_vec(),
    }
}

/// How many bytes `text` would take on disk if saved over `base` (see [`write_file`]). For a new file (`base` is
/// `None`) it is the text's own length.
pub fn encoded_len(text: &str, base: Option<&FileData>) -> usize {
    let style = base.map_or(LineEnding::Lf, |file| file.line_ending);
    to_disk(&to_saved_text(text, base), style).len()
}

// ---------------------------------------------------------------------------------------------
// Reading and writing
// ---------------------------------------------------------------------------------------------

/// The bytes and permission bits of the regular file at `path`, which must be normalised. Refuses a missing
/// path, a directory and a symbolic link, and a file over `max` bytes.
fn read_raw(engine: &dyn FileEngine, container: &str, path: &str, max: u64) -> Result<(Vec<u8>, u32), FileError> {
    let stat = engine.stat(container, path).map_err(FileError::Engine)?.ok_or(FileError::NotFound)?;
    if stat.is_symlink {
        return Err(FileError::IsSymlink { target: stat.link_target });
    }
    if stat.is_dir {
        return Err(FileError::IsDirectory);
    }
    if stat.size > max {
        return Err(FileError::TooLarge { size: stat.size, max });
    }
    let archive = engine.get_archive(container, path).map_err(FileError::Engine)?;
    let limits = UnpackLimits { max_entries: 16, max_total_bytes: max, max_file_bytes: max };
    let entries = tar::unpack(&archive, limits).map_err(|error| match error {
        TarError::FileTooLarge { .. } | TarError::TooManyBytes { .. } => FileError::TooLarge { size: stat.size, max },
        other => FileError::Archive(other),
    })?;
    match entries.into_iter().next() {
        Some(entry) => match entry.kind {
            EntryKind::File => Ok((entry.data, entry.mode & 0o777)),
            EntryKind::Dir => Err(FileError::IsDirectory),
            EntryKind::Symlink { target } => Err(FileError::IsSymlink { target }),
        },
        None => Err(FileError::NotFound),
    }
}

/// Read the text file at `path` in container `container`, of at most `max_bytes`. Errors are typed: a missing
/// path, a directory, a symbolic link (with its target), a file too large, binary data and text that is not UTF-8.
pub fn read_file(engine: &dyn FileEngine, container: &str, path: &str, max_bytes: u64) -> Result<FileData, FileError> {
    let path = normalize_path(path).map_err(FileError::Path)?;
    let (data, mode) = read_raw(engine, container, &path, max_bytes)?;
    decode_text(data, mode)
}

/// Save `new_text` as the file at `path`. `base` is the file as it was read, or `None` for a new file. A saved file
/// keeps the base's mode and line endings; a new file gets mode 0644 and the text as typed. The parent directory
/// must exist, unless `create_parents` makes it (which needs a running container). The file is written through the
/// archive endpoint, so the container can be stopped.
pub fn write_file(
    engine: &dyn FileEngine,
    container: &str,
    path: &str,
    base: Option<&FileData>,
    new_text: &str,
    create_parents: bool,
) -> Result<(), FileError> {
    let path = check_write_path(path).map_err(FileError::Path)?;
    let parent = parent_dir(&path);
    let name = basename(&path).to_owned();
    if name.len() > NAME_MAX {
        return Err(FileError::NameTooLong);
    }
    ensure_parent(engine, container, &parent, create_parents)?;

    let existing = engine.stat(container, &path).map_err(FileError::Engine)?;
    let mode = match &existing {
        Some(stat) if stat.is_dir => return Err(FileError::IsDirectory),
        Some(stat) if stat.is_symlink => return Err(FileError::IsSymlink { target: stat.link_target.clone() }),
        Some(stat) => base.map_or(stat.mode, |file| file.mode),
        None => base.map_or(NEW_FILE_MODE, |file| file.mode),
    };
    let style = base.map_or(LineEnding::Lf, |file| file.line_ending);
    let bytes = to_disk(&to_saved_text(new_text, base), style);
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        return Err(FileError::TooLarge { size: bytes.len() as u64, max: MAX_TEXT_BYTES });
    }
    let mut tar = TarBuilder::new();
    tar.set_mtime(now_seconds());
    tar.add_file(&name, mode, &bytes).map_err(FileError::Engine)?;
    engine.put_archive(container, &parent, &tar.finish()).map_err(FileError::Engine)
}

/// Make sure `parent` is an existing directory: create it when asked, otherwise fail.
fn ensure_parent(engine: &dyn FileEngine, container: &str, parent: &str, create: bool) -> Result<(), FileError> {
    match engine.stat(container, parent).map_err(FileError::Engine)? {
        Some(stat) if stat.is_dir => Ok(()),
        Some(_) => Err(FileError::ParentNotDirectory),
        None if create => {
            require_running(engine, container)?;
            let cmd = ["mkdir", "-p", "--", parent].map(str::to_owned);
            let out = engine.exec(container, &cmd).map_err(FileError::Engine)?;
            if out.exit_code == 0 {
                Ok(())
            } else {
                let text = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                Err(FileError::Engine(if text.is_empty() { format!("mkdir exited with {}", out.exit_code) } else { text }))
            }
        }
        None => Err(FileError::ParentMissing),
    }
}

/// The current time in Unix seconds, the modification time of a file the editor writes.
fn now_seconds() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn require_running(engine: &dyn FileEngine, container: &str) -> Result<(), FileError> {
    match engine.state(container).map_err(FileError::Engine)?.as_str() {
        "running" => Ok(()),
        _ => Err(FileError::NotRunning),
    }
}

/// The entries of the directory `path`, directories first and then names, both case-insensitively. Needs a running
/// container: the listing runs `ls -1Ap` in it. A symbolic link is refused (with its target) rather than followed.
pub fn list_dir(engine: &dyn FileEngine, container: &str, path: &str) -> Result<Vec<DirEntry>, FileError> {
    let path = normalize_path(path).map_err(FileError::Path)?;
    require_running(engine, container)?;
    let stat = engine.stat(container, &path).map_err(FileError::Engine)?.ok_or(FileError::NotFound)?;
    if stat.is_symlink {
        return Err(FileError::IsSymlink { target: stat.link_target });
    }
    if !stat.is_dir {
        return Err(FileError::NotDirectory);
    }
    let cmd = ["ls", "-1Ap", "--", path.as_str()].map(str::to_owned);
    let out = engine.exec(container, &cmd).map_err(FileError::Engine)?;
    if out.exit_code != 0 {
        let text = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if text.contains("No such file or directory") {
            FileError::NotFound
        } else if text.contains("Not a directory") {
            FileError::NotDirectory
        } else {
            FileError::Engine(text)
        });
    }
    Ok(parse_listing(&out.stdout))
}

/// Parse the output of `ls -1Ap`: one name per line, with a `/` after each directory. Sorted directories first,
/// then by name without regard to case (and then exactly, to keep the order fixed).
fn parse_listing(stdout: &[u8]) -> Vec<DirEntry> {
    let text = String::from_utf8_lossy(stdout);
    let mut entries: Vec<DirEntry> = text
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| match line.strip_suffix('/') {
            Some(name) => DirEntry { name: name.to_owned(), is_dir: true },
            None => DirEntry { name: line.to_owned(), is_dir: false },
        })
        .collect();
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    entries
}

/// Resolve a symbolic link chain from `path` to the path it finally names, following at most
/// [`MAX_SYMLINK_HOPS`] links. A path that is not a link is returned as it is (normalised).
pub fn follow_symlink(engine: &dyn FileEngine, container: &str, path: &str) -> Result<String, FileError> {
    let mut current = normalize_path(path).map_err(FileError::Path)?;
    for _ in 0..=MAX_SYMLINK_HOPS {
        let stat = engine.stat(container, &current).map_err(FileError::Engine)?.ok_or(FileError::NotFound)?;
        if !stat.is_symlink {
            return Ok(current);
        }
        current = resolve_link(&current, &stat.link_target).map_err(FileError::Path)?;
    }
    Err(FileError::TooManySymlinks)
}

// ---------------------------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------------------------

/// Where `path` (normalised) lives: in the volume or bind mount with the longest destination that contains it, or in
/// the container's writable layer when no volume or bind does. A destination contains a path when it is the path or
/// a parent of it, compared by whole components (`/etc/nginx` does not contain `/etc/nginx2`).
pub fn persistence_of(path: &str, mounts: &[MountInfo]) -> Persistence {
    match covering_mount(path, mounts) {
        Some(mount) if mount.kind == MountKind::Volume => Persistence::Volume {
            name: mount.name_or_source.clone(),
            mount_dest: mount.destination.clone(),
        },
        Some(mount) => Persistence::Bind {
            source: mount.name_or_source.clone(),
            mount_dest: mount.destination.clone(),
            read_only: mount.read_only,
        },
        None => Persistence::Layer,
    }
}

/// The volume or bind mount that holds `path` (normalised): the one with the longest destination that contains it,
/// compared by whole components. `None` when only the container's writable layer holds it.
pub fn covering_mount<'a>(path: &str, mounts: &'a [MountInfo]) -> Option<&'a MountInfo> {
    let mut best: Option<&MountInfo> = None;
    for mount in mounts.iter().filter(|mount| mount.kind != MountKind::Other) {
        let dest = mount.destination.trim_end_matches('/');
        let contains = path == dest || (path.starts_with(dest) && path[dest.len()..].starts_with('/'));
        let longer = best.is_none_or(|current| dest.len() > current.destination.trim_end_matches('/').len());
        if contains && longer {
            best = Some(mount);
        }
    }
    best
}

/// True when a recreate would lose the file: it is in the writable layer.
pub fn loss_warning(persistence: &Persistence) -> bool {
    matches!(persistence, Persistence::Layer)
}

/// The mounts of a container from its raw inspect JSON (`Mounts`: `Type`, `Name`, `Source`, `Destination`, `RW`).
/// A mount with no `RW` is read-write, as the engine means it.
pub fn mounts_from_inspect(inspect: &Value) -> Vec<MountInfo> {
    let Some(mounts) = inspect.get("Mounts").and_then(Value::as_array) else { return Vec::new() };
    mounts
        .iter()
        .map(|mount| {
            let text = |key: &str| mount.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
            let kind = match mount.get("Type").and_then(Value::as_str) {
                Some("volume") => MountKind::Volume,
                Some("bind") => MountKind::Bind,
                _ => MountKind::Other,
            };
            let name_or_source = if kind == MountKind::Volume { text("Name") } else { text("Source") };
            MountInfo {
                kind,
                name_or_source,
                destination: text("Destination"),
                read_only: !mount.get("RW").and_then(Value::as_bool).unwrap_or(true),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Config files in /srv/myvm
// ---------------------------------------------------------------------------------------------

/// A container name that can be a directory name under `/srv/myvm`: Docker's characters, starting with a letter or
/// digit, at least two characters, and no `..`.
fn valid_container_name(name: &str) -> bool {
    api::valid_container_ref(name)
        && name.len() >= 2
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !name.contains("..")
}

/// Where a config file copied out of container `container_name` goes in `/srv/myvm`: `/srv/myvm/<name>/<base name>`.
/// `container_path` must be a file path (see [`check_write_path`]); its directory is not kept.
pub fn config_bind_path(container_name: &str, container_path: &str) -> Result<String, FileError> {
    if !valid_container_name(container_name) {
        return Err(FileError::BadContainerName);
    }
    let path = check_write_path(container_path).map_err(FileError::Path)?;
    Ok(format!("{SRV_MYVM}/{container_name}/{}", basename(&path)))
}

/// `candidate` if no path in `existing` has it, otherwise the first of `-2`, `-3`, ... added to its file name before
/// the extension (`nginx.conf` becomes `nginx-2.conf`). A name with no extension gets the suffix at its end.
pub fn unique_config_path(existing: &[String], candidate: &str) -> String {
    if !existing.iter().any(|path| path == candidate) {
        return candidate.to_owned();
    }
    let prefix_len = candidate.rfind('/').map_or(0, |index| index + 1);
    let (prefix, base) = candidate.split_at(prefix_len);
    let (stem, extension) = match base.rfind('.') {
        Some(index) if index > 0 => base.split_at(index),
        _ => (base, ""),
    };
    let mut number = 2;
    loop {
        let next = format!("{prefix}{stem}-{number}{extension}");
        if !existing.contains(&next) {
            return next;
        }
        number += 1;
    }
}

/// Copy the file `src_path` out of `src_container` into `dest_path` in the dock container `dock_container`, which
/// must be under `/srv/myvm`. The bytes are copied as they are (not only UTF-8), up to [`MAX_EXPORT_BYTES`], with
/// the source file's permission bits. Missing folders between `/srv/myvm` and the file are created with the archive.
/// A destination that is a directory or a symbolic link is refused. The caller picks a free name first
/// ([`unique_config_path`]).
pub fn export_to_srv(
    src: &dyn FileEngine,
    src_container: &str,
    src_path: &str,
    dock: &dyn FileEngine,
    dock_container: &str,
    dest_path: &str,
) -> Result<(), FileError> {
    let dest = check_write_path(dest_path).map_err(FileError::Path)?;
    let under = dest
        .strip_prefix(SRV_MYVM)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|rest| !rest.is_empty());
    if !under {
        return Err(FileError::Path(PathProblem::OutsideSrvMyvm));
    }
    let src_path = normalize_path(src_path).map_err(FileError::Path)?;
    let (data, mode) = read_raw(src, src_container, &src_path, MAX_EXPORT_BYTES)?;

    let mut missing = Vec::new();
    for dir in dirs_between(SRV_MYVM, &parent_dir(&dest)) {
        match dock.stat(dock_container, &dir).map_err(FileError::Engine)? {
            Some(stat) if stat.is_dir => {}
            Some(_) => return Err(FileError::ParentNotDirectory),
            None => missing.push(dir),
        }
    }
    match dock.stat(dock_container, &dest).map_err(FileError::Engine)? {
        Some(stat) if stat.is_dir => return Err(FileError::IsDirectory),
        Some(stat) if stat.is_symlink => return Err(FileError::IsSymlink { target: stat.link_target }),
        _ => {}
    }

    // The archive is unpacked in `/`, so every name in it is relative to `/`.
    let mut tar = TarBuilder::new();
    tar.set_mtime(now_seconds());
    for dir in &missing {
        tar.add_dir(dir.trim_start_matches('/'), DIR_MODE).map_err(FileError::Engine)?;
    }
    tar.add_file(dest.trim_start_matches('/'), mode, &data).map_err(FileError::Engine)?;
    dock.put_archive(dock_container, "/", &tar.finish()).map_err(FileError::Engine)
}

/// [`export_to_srv`] for a new config file: refuses, with [`FileError::AlreadyExists`], when anything is already at
/// the destination on the dock, so a file that no container binds yet is not overwritten by accident. The name is
/// checked as a write path first, so a bad name is reported as such.
pub fn export_new_config(
    src: &dyn FileEngine,
    src_container: &str,
    src_path: &str,
    dock: &dyn FileEngine,
    dock_container: &str,
    dest_path: &str,
) -> Result<(), FileError> {
    let dest = check_write_path(dest_path).map_err(FileError::Path)?;
    if dock.stat(dock_container, &dest).map_err(FileError::Engine)?.is_some() {
        return Err(FileError::AlreadyExists);
    }
    export_to_srv(src, src_container, src_path, dock, dock_container, &dest)
}

// ---------------------------------------------------------------------------------------------
// The editor's state
// ---------------------------------------------------------------------------------------------

/// Where the editor is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Loading,
    Editing,
    Saving,
    Saved,
}

/// What the file editor window holds. The window calls the engine functions itself, on a worker, and reports each
/// start and result here. Every request is checked against the phase, so a result that does not match the request in
/// flight is an error and nothing changes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileSession {
    pub phase: Phase,
    /// The path as the user typed it.
    pub path_text: String,
    pub listing: Option<Listing>,
    /// Why the last listing failed.
    pub listing_error: Option<FileError>,
    /// The file as it was last read or saved. `None` for a new file.
    pub loaded: Option<FileData>,
    /// The text in the editor.
    pub text: String,
    /// Why the last load or save failed.
    pub last_error: Option<FileError>,
}

impl FileSession {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the text differs from the file (for a new file: whether anything was typed).
    pub fn dirty(&self) -> bool {
        match &self.loaded {
            Some(file) => file.text != self.text,
            None => !self.text.is_empty(),
        }
    }

    /// Start loading `path`. Refused while another load or save runs, and, unless `force`, while the text is
    /// unsaved: the edits would be lost.
    pub fn load_started(&mut self, path: &str, force: bool) -> Result<(), ProblemKind> {
        if matches!(self.phase, Phase::Loading | Phase::Saving) {
            return Err(ProblemKind::Busy);
        }
        if self.dirty() && !force {
            return Err(ProblemKind::Unsaved);
        }
        self.phase = Phase::Loading;
        self.path_text = path.to_owned();
        self.loaded = None;
        self.text.clear();
        self.last_error = None;
        Ok(())
    }

    /// The load finished with `file`: the editor shows its text.
    pub fn loaded(&mut self, file: FileData) -> Result<(), ProblemKind> {
        self.expect(Phase::Loading)?;
        self.text = file.text.clone();
        self.loaded = Some(file);
        self.phase = Phase::Editing;
        Ok(())
    }

    /// The load failed. A missing file opens as a new, empty file to edit and save; any other failure goes back to
    /// idle with the error kept.
    pub fn load_failed(&mut self, error: FileError) -> Result<(), ProblemKind> {
        self.expect(Phase::Loading)?;
        if error == FileError::NotFound {
            self.phase = Phase::Editing;
        } else {
            self.phase = Phase::Idle;
        }
        self.loaded = None;
        self.text.clear();
        self.last_error = Some(error);
        Ok(())
    }

    /// Start saving the text. Allowed when a file is open (editing or just saved).
    pub fn save_started(&mut self) -> Result<(), ProblemKind> {
        match self.phase {
            Phase::Editing | Phase::Saved => {}
            Phase::Loading | Phase::Saving => return Err(ProblemKind::Busy),
            Phase::Idle => return Err(ProblemKind::NotEditing),
        }
        self.phase = Phase::Saving;
        self.last_error = None;
        Ok(())
    }

    /// The save succeeded. The file is now the text as saved (see the save rules in the module docs).
    pub fn saved(&mut self) -> Result<(), ProblemKind> {
        self.expect(Phase::Saving)?;
        let base = self.loaded.as_ref();
        let text = to_saved_text(&self.text, base);
        let style = base.map_or(LineEnding::Lf, |file| file.line_ending);
        let file = FileData {
            size: to_disk(&text, style).len() as u64,
            mode: base.map_or(NEW_FILE_MODE, |file| file.mode),
            line_ending: style,
            trailing_newline: text.ends_with('\n'),
            text: text.clone(),
        };
        self.text = text;
        self.loaded = Some(file);
        self.phase = Phase::Saved;
        Ok(())
    }

    /// The save failed. The text is still unsaved, so the editor is back in editing.
    pub fn save_failed(&mut self, error: FileError) -> Result<(), ProblemKind> {
        self.expect(Phase::Saving)?;
        self.phase = Phase::Editing;
        self.last_error = Some(error);
        Ok(())
    }

    /// The user changed the text. Refused while a file is not open or while a load or save runs.
    pub fn edit_text(&mut self, text: String) -> Result<(), ProblemKind> {
        match self.phase {
            Phase::Idle => return Err(ProblemKind::NotEditing),
            Phase::Loading | Phase::Saving => return Err(ProblemKind::Busy),
            Phase::Editing | Phase::Saved => {}
        }
        self.text = text;
        self.phase = Phase::Editing;
        Ok(())
    }

    /// A listing of `dir` arrived.
    pub fn set_listing(&mut self, dir: String, entries: Vec<DirEntry>) {
        self.listing = Some(Listing { dir, entries });
        self.listing_error = None;
    }

    /// The listing failed. The last good listing is kept.
    pub fn listing_failed(&mut self, error: FileError) {
        self.listing_error = Some(error);
    }

    fn expect(&self, phase: Phase) -> Result<(), ProblemKind> {
        if self.phase == phase {
            Ok(())
        } else {
            Err(ProblemKind::NoRequest)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    /// A node of the fake container's filesystem.
    #[derive(Clone, Debug, PartialEq)]
    enum Node {
        File { data: Vec<u8>, mode: u32 },
        Dir { mode: u32 },
        Link(String),
    }

    /// An in-memory container: a filesystem of absolute paths, a state, the answer to `ls`, and the commands run.
    struct Fake {
        state: RefCell<String>,
        nodes: RefCell<BTreeMap<String, Node>>,
        ls: RefCell<Option<ExecOutput>>,
        execs: RefCell<Vec<Vec<String>>>,
    }

    impl Fake {
        /// A container in `state` whose filesystem has only the root directory.
        fn new(state: &str) -> Self {
            let fake = Self {
                state: RefCell::new(state.to_owned()),
                nodes: RefCell::new(BTreeMap::new()),
                ls: RefCell::new(None),
                execs: RefCell::new(Vec::new()),
            };
            fake.nodes.borrow_mut().insert("/".to_owned(), Node::Dir { mode: 0o755 });
            fake
        }

        /// Add the directories above `path` that are missing, as the real container would have them.
        fn make_parents(&self, path: &str) {
            let mut nodes = self.nodes.borrow_mut();
            let mut current = String::new();
            let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
            for part in parts.iter().take(parts.len().saturating_sub(1)) {
                current = format!("{current}/{part}");
                nodes.entry(current.clone()).or_insert(Node::Dir { mode: 0o755 });
            }
        }

        fn with_file(self, path: &str, data: &[u8], mode: u32) -> Self {
            self.make_parents(path);
            self.nodes.borrow_mut().insert(path.to_owned(), Node::File { data: data.to_vec(), mode });
            self
        }

        fn with_dir(self, path: &str, mode: u32) -> Self {
            self.make_parents(path);
            self.nodes.borrow_mut().insert(path.to_owned(), Node::Dir { mode });
            self
        }

        fn with_link(self, path: &str, target: &str) -> Self {
            self.make_parents(path);
            self.nodes.borrow_mut().insert(path.to_owned(), Node::Link(target.to_owned()));
            self
        }

        fn with_ls(self, exit_code: i64, stdout: &str, stderr: &str) -> Self {
            *self.ls.borrow_mut() = Some(ExecOutput {
                exit_code,
                stdout: stdout.as_bytes().to_vec(),
                stderr: stderr.as_bytes().to_vec(),
            });
            self
        }

        fn node(&self, path: &str) -> Option<Node> {
            self.nodes.borrow().get(path).cloned()
        }

        fn bytes(&self, path: &str) -> Vec<u8> {
            match self.node(path) {
                Some(Node::File { data, .. }) => data,
                other => panic!("{path} is not a file: {other:?}"),
            }
        }

        fn text(&self, path: &str) -> String {
            String::from_utf8(self.bytes(path)).unwrap()
        }

        fn mode(&self, path: &str) -> u32 {
            match self.node(path) {
                Some(Node::File { mode, .. } | Node::Dir { mode }) => mode,
                other => panic!("{path} has no mode: {other:?}"),
            }
        }

        fn commands(&self) -> Vec<Vec<String>> {
            self.execs.borrow().clone()
        }
    }

    impl FileEngine for Fake {
        fn state(&self, _container: &str) -> Result<String, String> {
            Ok(self.state.borrow().clone())
        }

        fn stat(&self, _container: &str, path: &str) -> Result<Option<PathStat>, String> {
            Ok(self.nodes.borrow().get(path).map(|node| {
                let name = basename(path).to_owned();
                match node {
                    Node::File { data, mode } => PathStat {
                        name,
                        size: data.len() as u64,
                        mode: mode & 0o777,
                        is_dir: false,
                        is_symlink: false,
                        link_target: String::new(),
                    },
                    Node::Dir { mode } => PathStat {
                        name,
                        size: 4096,
                        mode: mode & 0o777,
                        is_dir: true,
                        is_symlink: false,
                        link_target: String::new(),
                    },
                    Node::Link(target) => PathStat {
                        name,
                        size: target.len() as u64,
                        mode: 0o777,
                        is_dir: false,
                        is_symlink: true,
                        link_target: target.clone(),
                    },
                }
            }))
        }

        fn get_archive(&self, _container: &str, path: &str) -> Result<Vec<u8>, String> {
            let nodes = self.nodes.borrow();
            let node = nodes.get(path).ok_or_else(|| "no such file".to_owned())?;
            let mut tar = TarBuilder::new();
            let name = basename(path);
            match node {
                Node::File { data, mode } => tar.add_file(name, *mode, data)?,
                Node::Dir { mode } => tar.add_dir(name, *mode)?,
                Node::Link(target) => tar.add_symlink(name, target)?,
            }
            Ok(tar.finish())
        }

        fn put_archive(&self, _container: &str, dir: &str, archive: &[u8]) -> Result<(), String> {
            let mut nodes = self.nodes.borrow_mut();
            if !matches!(nodes.get(dir), Some(Node::Dir { .. })) {
                return Err("No such directory".to_owned());
            }
            let entries = tar::unpack(archive, UnpackLimits::default()).map_err(|e| e.to_string())?;
            for entry in entries {
                let path = join_path(dir, &entry.path);
                if !matches!(nodes.get(&parent_dir(&path)), Some(Node::Dir { .. })) {
                    return Err("No such directory".to_owned());
                }
                let is_dir = entry.kind == EntryKind::Dir;
                let node = match entry.kind {
                    EntryKind::File => Node::File { data: entry.data, mode: entry.mode },
                    EntryKind::Dir => Node::Dir { mode: entry.mode },
                    EntryKind::Symlink { target } => Node::Link(target),
                };
                if is_dir {
                    nodes.entry(path).or_insert(node);
                } else {
                    nodes.insert(path, node);
                }
            }
            Ok(())
        }

        fn exec(&self, _container: &str, cmd: &[String]) -> Result<ExecOutput, String> {
            self.execs.borrow_mut().push(cmd.to_vec());
            match cmd.first().map(String::as_str) {
                Some("mkdir") => {
                    let target = cmd.last().unwrap();
                    let mut nodes = self.nodes.borrow_mut();
                    let mut current = String::new();
                    for part in target.split('/').filter(|part| !part.is_empty()) {
                        current = format!("{current}/{part}");
                        nodes.entry(current.clone()).or_insert(Node::Dir { mode: 0o755 });
                    }
                    Ok(ExecOutput { exit_code: 0, stdout: vec![], stderr: vec![] })
                }
                Some("ls") => self.ls.borrow().clone().ok_or_else(|| "no listing scripted".to_owned()),
                _ => Err("unexpected command".to_owned()),
            }
        }
    }

    fn s(text: &str) -> String {
        text.to_owned()
    }

    // ----- paths -----

    #[test]
    fn normalize_collapses_slashes_and_dots_and_keeps_dot_dot_for_reads() {
        assert_eq!(normalize_path("//a//./b/").unwrap(), "/a/b");
        assert_eq!(normalize_path("/").unwrap(), "/");
        assert_eq!(normalize_path("/a/../b").unwrap(), "/a/../b", "reads may resolve .. in the container");
    }

    #[test]
    fn normalize_names_each_kind_of_bad_path() {
        assert_eq!(normalize_path("").unwrap_err(), PathProblem::Empty);
        assert_eq!(normalize_path("a/b").unwrap_err(), PathProblem::NotAbsolute);
        assert_eq!(normalize_path("/a\0b").unwrap_err(), PathProblem::Nul);
        assert_eq!(normalize_path("/a\\b").unwrap_err(), PathProblem::Backslash);
        assert_eq!(normalize_path("C:\\x").unwrap_err(), PathProblem::DriveLetter, "Windows-looking junk is invalid");
        assert_eq!(normalize_path("C:/x").unwrap_err(), PathProblem::DriveLetter);
    }

    #[test]
    fn write_paths_refuse_relative_empty_trailing_slash_parent_refs_and_the_root() {
        assert_eq!(check_write_path("/etc/hosts").unwrap(), "/etc/hosts");
        assert_eq!(check_write_path("//etc//hosts").unwrap(), "/etc/hosts");
        assert_eq!(check_write_path("").unwrap_err(), PathProblem::Empty);
        assert_eq!(check_write_path("etc/hosts").unwrap_err(), PathProblem::NotAbsolute);
        assert_eq!(check_write_path("/etc/").unwrap_err(), PathProblem::TrailingSlash);
        assert_eq!(check_write_path("/etc/../hosts").unwrap_err(), PathProblem::ParentRef);
        assert_eq!(check_write_path("/").unwrap_err(), PathProblem::Root);
        assert_eq!(check_write_path("/a\0").unwrap_err(), PathProblem::Nul);
    }

    #[test]
    fn parent_basename_and_join_split_at_the_last_slash() {
        assert_eq!(parent_dir("/a/b"), "/a");
        assert_eq!(parent_dir("/a"), "/");
        assert_eq!(parent_dir("/"), "/");
        assert_eq!(basename("/a/b.conf"), "b.conf");
        assert_eq!(basename("/"), "");
        assert_eq!(join_path("/", "x"), "/x");
        assert_eq!(join_path("/a/", "b"), "/a/b");
        assert_eq!(join_path("/a", "b"), "/a/b");
    }

    #[test]
    fn link_targets_resolve_against_the_link_directory_and_stop_at_the_root() {
        assert_eq!(resolve_link("/etc/x", "../lib/y").unwrap(), "/lib/y");
        assert_eq!(resolve_link("/etc/x", "/abs/z").unwrap(), "/abs/z");
        assert_eq!(resolve_link("/a/b", "c/./d").unwrap(), "/a/c/d");
        assert_eq!(resolve_link("/a", "../../../x").unwrap(), "/x", "above the root stays at the root");
        assert_eq!(resolve_link("/a", "").unwrap_err(), PathProblem::Empty);
        assert_eq!(resolve_link("/a", "C:\\x").unwrap_err(), PathProblem::DriveLetter);
    }

    #[test]
    fn dirs_between_lists_each_level_from_the_root() {
        assert_eq!(dirs_between("/srv/myvm", "/srv/myvm/web"), vec![s("/srv/myvm"), s("/srv/myvm/web")]);
        assert_eq!(dirs_between("/srv/myvm", "/srv/myvm"), vec![s("/srv/myvm")]);
    }

    // ----- text rules -----

    #[test]
    fn decode_detects_crlf_and_the_final_newline() {
        let crlf = decode_text(b"a\r\nb\r\n".to_vec(), 0o600).unwrap();
        assert_eq!((crlf.text.as_str(), crlf.line_ending, crlf.trailing_newline, crlf.mode, crlf.size), ("a\nb\n", LineEnding::Crlf, true, 0o600, 6));
        let lf = decode_text(b"a\nb".to_vec(), 0o644).unwrap();
        assert_eq!((lf.text.as_str(), lf.line_ending, lf.trailing_newline), ("a\nb", LineEnding::Lf, false));
        let mixed = decode_text(b"a\r\nb\n".to_vec(), 0o644).unwrap();
        assert_eq!((mixed.text.as_str(), mixed.line_ending), ("a\r\nb\n", LineEnding::Lf), "mixed files are kept as they are");
        let empty = decode_text(vec![], 0o644).unwrap();
        assert_eq!((empty.text.as_str(), empty.trailing_newline, empty.size), ("", false, 0));
    }

    #[test]
    fn decode_refuses_binary_and_text_that_is_not_utf8() {
        assert_eq!(decode_text(b"a\0b".to_vec(), 0o644).unwrap_err(), FileError::Binary);
        assert_eq!(decode_text(vec![0xff, b'x'], 0o644).unwrap_err(), FileError::NotUtf8);
    }

    #[test]
    fn the_saved_text_follows_the_base_rules() {
        let crlf_with_newline = FileData { text: s("a\n"), mode: 0o644, line_ending: LineEnding::Crlf, trailing_newline: true, size: 0 };
        assert_eq!(to_saved_text("x\ny", Some(&crlf_with_newline)), "x\ny\n", "a final newline is added back");
        assert_eq!(to_saved_text("x\r\ny\r\n", Some(&crlf_with_newline)), "x\ny\n", "pasted CRLF becomes LF");
        assert_eq!(to_saved_text("", Some(&crlf_with_newline)), "", "an empty text stays empty");
        let no_newline = FileData { text: s("a"), mode: 0o644, line_ending: LineEnding::Lf, trailing_newline: false, size: 1 };
        assert_eq!(to_saved_text("a\nb\n", Some(&no_newline)), "a\nb", "a newline that was not there is taken away");
        assert_eq!(to_saved_text("a\r\n", Some(&no_newline)), "a", "and so is a CRLF one");
        assert_eq!(to_saved_text("a\nb", None), "a\nb", "a new file keeps its text");
        assert_eq!(to_disk("a\nb\n", LineEnding::Crlf), b"a\r\nb\r\n".to_vec());
        assert_eq!(to_disk("a\nb\n", LineEnding::Lf), b"a\nb\n".to_vec());
    }

    // ----- read_file -----

    #[test]
    fn read_file_returns_the_text_with_its_mode_and_line_rules() {
        let fake = Fake::new("running").with_file("/etc/app.conf", b"key=1\r\nname=x\r\n", 0o640);
        let file = read_file(&fake, "web", "/etc/app.conf", MAX_TEXT_BYTES).unwrap();
        assert_eq!(file.text, "key=1\nname=x\n");
        assert_eq!(file.mode, 0o640);
        assert_eq!(file.line_ending, LineEnding::Crlf);
        assert!(file.trailing_newline);
        assert_eq!(file.size, 15);
    }

    #[test]
    fn read_file_errors_are_typed() {
        let fake = Fake::new("running")
            .with_file("/big", &[b'x'; 10], 0o644)
            .with_file("/bin", b"ab\0cd", 0o644)
            .with_file("/bad", &[0xff, 0xfe], 0o644)
            .with_dir("/dir", 0o755)
            .with_link("/link", "/etc/hosts");
        assert_eq!(read_file(&fake, "web", "/missing", 100).unwrap_err(), FileError::NotFound);
        assert_eq!(read_file(&fake, "web", "/dir", 100).unwrap_err(), FileError::IsDirectory);
        assert_eq!(
            read_file(&fake, "web", "/link", 100).unwrap_err(),
            FileError::IsSymlink { target: s("/etc/hosts") }
        );
        assert_eq!(read_file(&fake, "web", "/big", 5).unwrap_err(), FileError::TooLarge { size: 10, max: 5 });
        assert_eq!(read_file(&fake, "web", "/bin", 100).unwrap_err(), FileError::Binary);
        assert_eq!(read_file(&fake, "web", "/bad", 100).unwrap_err(), FileError::NotUtf8);
        assert_eq!(read_file(&fake, "web", "relative", 100).unwrap_err(), FileError::Path(PathProblem::NotAbsolute));
    }

    #[test]
    fn a_file_that_is_too_big_for_the_archive_limit_is_too_large_too() {
        // The stat says the size is fine, but the archive is bigger than the limit: refused, not read whole.
        struct Lying(Fake);
        impl FileEngine for Lying {
            fn state(&self, c: &str) -> Result<String, String> {
                self.0.state(c)
            }
            fn stat(&self, c: &str, p: &str) -> Result<Option<PathStat>, String> {
                Ok(self.0.stat(c, p)?.map(|mut stat| {
                    stat.size = 1;
                    stat
                }))
            }
            fn get_archive(&self, c: &str, p: &str) -> Result<Vec<u8>, String> {
                self.0.get_archive(c, p)
            }
            fn put_archive(&self, c: &str, d: &str, t: &[u8]) -> Result<(), String> {
                self.0.put_archive(c, d, t)
            }
            fn exec(&self, c: &str, cmd: &[String]) -> Result<ExecOutput, String> {
                self.0.exec(c, cmd)
            }
        }
        let fake = Lying(Fake::new("running").with_file("/f", b"0123456789", 0o644));
        assert_eq!(read_file(&fake, "web", "/f", 4).unwrap_err(), FileError::TooLarge { size: 1, max: 4 });
    }

    #[test]
    fn a_symlink_is_reported_with_its_target_and_can_be_followed() {
        let fake = Fake::new("running")
            .with_link("/etc/l1", "l2")
            .with_link("/etc/l2", "/srv/app.conf")
            .with_file("/srv/app.conf", b"x", 0o644);
        assert_eq!(follow_symlink(&fake, "web", "/etc/l1").unwrap(), "/srv/app.conf");
        assert_eq!(follow_symlink(&fake, "web", "/srv/app.conf").unwrap(), "/srv/app.conf", "not a link: unchanged");
        assert_eq!(read_file(&fake, "web", &follow_symlink(&fake, "web", "/etc/l1").unwrap(), 100).unwrap().text, "x");
        assert_eq!(follow_symlink(&fake, "web", "/nope").unwrap_err(), FileError::NotFound);
    }

    #[test]
    fn symlink_chains_are_followed_up_to_the_hop_limit_and_no_further() {
        let mut eight = Fake::new("running");
        for i in 0..8 {
            eight = eight.with_link(&format!("/c{i}"), &format!("/c{}", i + 1));
        }
        eight = eight.with_file("/c8", b"end", 0o644);
        assert_eq!(follow_symlink(&eight, "web", "/c0").unwrap(), "/c8", "eight hops is allowed");

        let mut nine = Fake::new("running");
        for i in 0..9 {
            nine = nine.with_link(&format!("/c{i}"), &format!("/c{}", i + 1));
        }
        nine = nine.with_file("/c9", b"end", 0o644);
        assert_eq!(follow_symlink(&nine, "web", "/c0").unwrap_err(), FileError::TooManySymlinks);

        let loop_fake = Fake::new("running").with_link("/a", "/b").with_link("/b", "/a");
        assert_eq!(follow_symlink(&loop_fake, "web", "/a").unwrap_err(), FileError::TooManySymlinks);
    }

    // ----- write_file -----

    #[test]
    fn a_save_keeps_the_mode_crlf_and_the_final_newline() {
        let fake = Fake::new("running").with_file("/etc/app.conf", b"key=1\r\nname=x\r\n", 0o600);
        let base = read_file(&fake, "web", "/etc/app.conf", MAX_TEXT_BYTES).unwrap();
        write_file(&fake, "web", "/etc/app.conf", Some(&base), "key=2\nname=y", false).unwrap();
        assert_eq!(fake.bytes("/etc/app.conf"), b"key=2\r\nname=y\r\n");
        assert_eq!(fake.mode("/etc/app.conf"), 0o600, "the mode is kept");
        let again = read_file(&fake, "web", "/etc/app.conf", MAX_TEXT_BYTES).unwrap();
        assert_eq!(again.text, "key=2\nname=y\n", "reading the saved file gives back the text the editor holds");
        assert_eq!(again.line_ending, LineEnding::Crlf);
    }

    #[test]
    fn a_save_takes_away_a_newline_that_the_file_did_not_have() {
        let fake = Fake::new("running").with_file("/notes", b"one", 0o644);
        let base = read_file(&fake, "web", "/notes", MAX_TEXT_BYTES).unwrap();
        write_file(&fake, "web", "/notes", Some(&base), "one\ntwo\n", false).unwrap();
        assert_eq!(fake.bytes("/notes"), b"one\ntwo");
    }

    #[test]
    fn a_new_file_is_created_with_mode_0644_in_an_existing_directory() {
        let fake = Fake::new("running").with_dir("/srv", 0o755);
        write_file(&fake, "web", "/srv/new.txt", None, "hi", false).unwrap();
        assert_eq!(fake.text("/srv/new.txt"), "hi");
        assert_eq!(fake.mode("/srv/new.txt"), 0o644);
        assert_eq!(read_file(&fake, "web", "/srv/new.txt", 100).unwrap().text, "hi");
    }

    #[test]
    fn a_save_to_an_existing_file_without_a_base_keeps_the_file_mode() {
        let fake = Fake::new("running").with_file("/x", b"old", 0o700);
        write_file(&fake, "web", "/x", None, "new", false).unwrap();
        assert_eq!(fake.mode("/x"), 0o700);
    }

    #[test]
    fn write_errors_are_typed() {
        let fake = Fake::new("exited")
            .with_file("/file", b"x", 0o644)
            .with_dir("/dir", 0o755)
            .with_link("/link", "/etc/hosts");
        assert_eq!(write_file(&fake, "web", "/nodir/x", None, "", false).unwrap_err(), FileError::ParentMissing);
        assert_eq!(write_file(&fake, "web", "/file/x", None, "", false).unwrap_err(), FileError::ParentNotDirectory);
        assert_eq!(write_file(&fake, "web", "/dir", None, "", false).unwrap_err(), FileError::IsDirectory);
        assert_eq!(
            write_file(&fake, "web", "/link", None, "", false).unwrap_err(),
            FileError::IsSymlink { target: s("/etc/hosts") }
        );
        assert_eq!(write_file(&fake, "web", "/x/", None, "", false).unwrap_err(), FileError::Path(PathProblem::TrailingSlash));
        assert_eq!(write_file(&fake, "web", "/a/../b", None, "", false).unwrap_err(), FileError::Path(PathProblem::ParentRef));
        assert_eq!(write_file(&fake, "web", "rel", None, "", false).unwrap_err(), FileError::Path(PathProblem::NotAbsolute));
        assert_eq!(write_file(&fake, "web", "/", None, "", false).unwrap_err(), FileError::Path(PathProblem::Root));
        let long = format!("/{}", "n".repeat(101));
        assert_eq!(write_file(&fake, "web", &long, None, "", false).unwrap_err(), FileError::NameTooLong);
        let big = "x".repeat(MAX_TEXT_BYTES as usize + 1);
        assert_eq!(
            write_file(&fake, "web", "/big", None, &big, false).unwrap_err(),
            FileError::TooLarge { size: MAX_TEXT_BYTES + 1, max: MAX_TEXT_BYTES }
        );
    }

    #[test]
    fn create_parents_makes_the_folders_only_in_a_running_container() {
        let running = Fake::new("running");
        write_file(&running, "web", "/a/b/c.txt", None, "deep", true).unwrap();
        assert_eq!(running.text("/a/b/c.txt"), "deep");
        assert_eq!(running.commands(), vec![vec![s("mkdir"), s("-p"), s("--"), s("/a/b")]]);

        let stopped = Fake::new("exited");
        assert_eq!(write_file(&stopped, "web", "/a/c.txt", None, "x", true).unwrap_err(), FileError::NotRunning);
        assert!(stopped.commands().is_empty(), "nothing runs in a stopped container");
    }

    #[test]
    fn a_failed_mkdir_reports_the_engine_text() {
        struct Refusing(Fake);
        impl FileEngine for Refusing {
            fn state(&self, c: &str) -> Result<String, String> {
                self.0.state(c)
            }
            fn stat(&self, c: &str, p: &str) -> Result<Option<PathStat>, String> {
                self.0.stat(c, p)
            }
            fn get_archive(&self, c: &str, p: &str) -> Result<Vec<u8>, String> {
                self.0.get_archive(c, p)
            }
            fn put_archive(&self, c: &str, d: &str, t: &[u8]) -> Result<(), String> {
                self.0.put_archive(c, d, t)
            }
            fn exec(&self, _c: &str, _cmd: &[String]) -> Result<ExecOutput, String> {
                Ok(ExecOutput { exit_code: 1, stdout: vec![], stderr: b"mkdir: Read-only file system\n".to_vec() })
            }
        }
        let fake = Refusing(Fake::new("running"));
        assert_eq!(
            write_file(&fake, "web", "/ro/x", None, "", true).unwrap_err(),
            FileError::Engine(s("mkdir: Read-only file system"))
        );
    }

    #[test]
    fn save_then_read_round_trips_through_the_archive() {
        let fake = Fake::new("exited").with_dir("/data", 0o755);
        write_file(&fake, "web", "/data/notes.md", None, "# title\n\ntext\n", false).unwrap();
        let back = read_file(&fake, "web", "/data/notes.md", MAX_TEXT_BYTES).unwrap();
        assert_eq!(back.text, "# title\n\ntext\n");
        assert_eq!(back.size, 14);
    }

    // ----- list_dir -----

    #[test]
    fn list_dir_sorts_directories_first_then_names_without_regard_to_case() {
        let fake = Fake::new("running")
            .with_dir("/srv", 0o755)
            .with_ls(0, "b.txt\nDir/\na.txt\nalpha/\nB.log\n", "");
        let entries = list_dir(&fake, "web", "/srv").unwrap();
        let names: Vec<(&str, bool)> = entries.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
        assert_eq!(names, vec![("alpha", true), ("Dir", true), ("a.txt", false), ("B.log", false), ("b.txt", false)]);
        assert_eq!(fake.commands(), vec![vec![s("ls"), s("-1Ap"), s("--"), s("/srv")]]);
    }

    #[test]
    fn list_dir_needs_a_running_container() {
        let fake = Fake::new("exited").with_dir("/srv", 0o755).with_ls(0, "", "");
        assert_eq!(list_dir(&fake, "web", "/srv").unwrap_err(), FileError::NotRunning);
        assert!(fake.commands().is_empty());
    }

    #[test]
    fn list_dir_errors_are_typed() {
        let fake = Fake::new("running")
            .with_dir("/srv", 0o755)
            .with_file("/etc/hosts", b"x", 0o644)
            .with_link("/link", "/srv")
            .with_ls(1, "", "ls: /srv/x: No such file or directory\n");
        assert_eq!(list_dir(&fake, "web", "/missing").unwrap_err(), FileError::NotFound);
        assert_eq!(list_dir(&fake, "web", "/etc/hosts").unwrap_err(), FileError::NotDirectory);
        assert_eq!(list_dir(&fake, "web", "/link").unwrap_err(), FileError::IsSymlink { target: s("/srv") });
        assert_eq!(list_dir(&fake, "web", "/srv").unwrap_err(), FileError::NotFound, "ls's message says so");

        let denied = Fake::new("running").with_dir("/root", 0o700).with_ls(2, "", "ls: /root: Permission denied\n");
        assert_eq!(list_dir(&denied, "web", "/root").unwrap_err(), FileError::Engine(s("ls: /root: Permission denied")));
    }

    // ----- persistence -----

    fn mount(kind: MountKind, source: &str, dest: &str, read_only: bool) -> MountInfo {
        MountInfo { kind, name_or_source: source.to_owned(), destination: dest.to_owned(), read_only }
    }

    #[test]
    fn persistence_takes_the_longest_destination_on_whole_components() {
        let mounts = [
            mount(MountKind::Volume, "data", "/var/lib/data", false),
            mount(MountKind::Bind, "/host/etc", "/etc", false),
            mount(MountKind::Bind, "/host/nginx", "/etc/nginx", true),
            mount(MountKind::Other, "", "/run", false),
        ];
        assert_eq!(
            persistence_of("/etc/nginx/nginx.conf", &mounts),
            Persistence::Bind { source: s("/host/nginx"), mount_dest: s("/etc/nginx"), read_only: true },
            "the longer destination wins"
        );
        assert_eq!(
            persistence_of("/etc/nginx2/x", &mounts),
            Persistence::Bind { source: s("/host/etc"), mount_dest: s("/etc"), read_only: false },
            "/etc/nginx does not contain /etc/nginx2"
        );
        assert_eq!(
            persistence_of("/var/lib/data", &mounts),
            Persistence::Volume { name: s("data"), mount_dest: s("/var/lib/data") },
            "the mount point itself is inside the mount"
        );
        assert_eq!(persistence_of("/var/lib/datax/f", &mounts), Persistence::Layer, "a sibling name is not inside");
        assert_eq!(persistence_of("/tmp/x", &mounts), Persistence::Layer);
        assert_eq!(persistence_of("/run/x", &mounts), Persistence::Layer, "a tmpfs keeps nothing: the layer");
    }

    #[test]
    fn a_trailing_slash_on_a_destination_and_the_root_mount_are_handled() {
        let slashed = [mount(MountKind::Volume, "v", "/data/", false)];
        assert_eq!(persistence_of("/data/x", &slashed), Persistence::Volume { name: s("v"), mount_dest: s("/data/") });
        let root = [mount(MountKind::Bind, "/host", "/", false)];
        assert_eq!(
            persistence_of("/any/where", &root),
            Persistence::Bind { source: s("/host"), mount_dest: s("/"), read_only: false }
        );
    }

    #[test]
    fn only_the_writable_layer_warns_about_a_recreate() {
        assert!(loss_warning(&Persistence::Layer));
        assert!(!loss_warning(&Persistence::Volume { name: s("v"), mount_dest: s("/d") }));
        assert!(!loss_warning(&Persistence::Bind { source: s("/s"), mount_dest: s("/d"), read_only: true }));
    }

    #[test]
    fn mounts_are_read_from_the_inspect_json() {
        let inspect = serde_json::json!({"Mounts": [
            {"Type": "volume", "Name": "data", "Source": "/var/lib/docker/volumes/data/_data", "Destination": "/var/lib/data", "RW": true},
            {"Type": "bind", "Source": "/srv/myvm/web", "Destination": "/etc/app", "RW": false},
            {"Type": "tmpfs", "Destination": "/run"},
            {"Type": "volume", "Name": "anon", "Destination": "/cache"}
        ]});
        let mounts = mounts_from_inspect(&inspect);
        assert_eq!(mounts.len(), 4);
        assert_eq!(mounts[0], mount(MountKind::Volume, "data", "/var/lib/data", false));
        assert_eq!(mounts[1], mount(MountKind::Bind, "/srv/myvm/web", "/etc/app", true));
        assert_eq!(mounts[2].kind, MountKind::Other);
        assert!(!mounts[2].read_only, "no RW means read-write");
        assert_eq!(mounts[3].name_or_source, "anon");
        assert!(mounts_from_inspect(&serde_json::json!({})).is_empty());
        assert!(mounts_from_inspect(&serde_json::json!({"Mounts": null})).is_empty());
    }

    // ----- config files -----

    #[test]
    fn config_paths_go_under_srv_myvm_by_container_and_base_name() {
        assert_eq!(config_bind_path("web", "/etc/nginx/nginx.conf").unwrap(), "/srv/myvm/web/nginx.conf");
        assert_eq!(config_bind_path("my-app.1", "/app/.env").unwrap(), "/srv/myvm/my-app.1/.env");
        assert_eq!(config_bind_path("a", "/x").unwrap_err(), FileError::BadContainerName, "two characters at least");
        assert_eq!(config_bind_path("-web", "/x").unwrap_err(), FileError::BadContainerName);
        assert_eq!(config_bind_path("we/b", "/x").unwrap_err(), FileError::BadContainerName);
        assert_eq!(config_bind_path("web..x", "/x").unwrap_err(), FileError::BadContainerName);
        assert_eq!(config_bind_path("", "/x").unwrap_err(), FileError::BadContainerName);
        assert_eq!(config_bind_path("web", "/etc/..").unwrap_err(), FileError::Path(PathProblem::ParentRef));
        assert_eq!(config_bind_path("web", "/").unwrap_err(), FileError::Path(PathProblem::Root));
        assert_eq!(config_bind_path("web", "/etc/").unwrap_err(), FileError::Path(PathProblem::TrailingSlash));
    }

    #[test]
    fn unique_config_paths_add_a_number_before_the_extension() {
        let existing = vec![s("/srv/myvm/web/nginx.conf")];
        assert_eq!(unique_config_path(&existing, "/srv/myvm/web/other.conf"), "/srv/myvm/web/other.conf");
        assert_eq!(unique_config_path(&existing, "/srv/myvm/web/nginx.conf"), "/srv/myvm/web/nginx-2.conf");
        let more = vec![s("/srv/myvm/web/nginx.conf"), s("/srv/myvm/web/nginx-2.conf")];
        assert_eq!(unique_config_path(&more, "/srv/myvm/web/nginx.conf"), "/srv/myvm/web/nginx-3.conf");
        let bare = vec![s("/srv/myvm/web/Makefile")];
        assert_eq!(unique_config_path(&bare, "/srv/myvm/web/Makefile"), "/srv/myvm/web/Makefile-2");
        let dotfile = vec![s("/srv/myvm/web/.env")];
        assert_eq!(unique_config_path(&dotfile, "/srv/myvm/web/.env"), "/srv/myvm/web/.env-2", "a leading dot is not an extension");
    }

    #[test]
    fn export_copies_binary_bytes_and_creates_the_missing_folders_in_the_dock() {
        let source = Fake::new("running").with_file("/etc/app.bin", &[0, 1, 2, 255], 0o640);
        let dock = Fake::new("running").with_dir("/srv", 0o755).with_dir("/srv/myvm", 0o755);
        export_to_srv(&source, "web", "/etc/app.bin", &dock, "myvm-dock", "/srv/myvm/web/app.bin").unwrap();
        assert_eq!(dock.bytes("/srv/myvm/web/app.bin"), vec![0, 1, 2, 255]);
        assert_eq!(dock.mode("/srv/myvm/web/app.bin"), 0o640, "the source's mode");
        assert_eq!(dock.mode("/srv/myvm/web"), DIR_MODE, "the folder the archive made");
    }

    #[test]
    fn export_overwrites_an_existing_file_and_keeps_existing_folders() {
        let source = Fake::new("running").with_file("/a.conf", b"new", 0o644);
        let dock = Fake::new("running")
            .with_dir("/srv", 0o755)
            .with_dir("/srv/myvm", 0o711)
            .with_dir("/srv/myvm/web", 0o700)
            .with_file("/srv/myvm/web/a.conf", b"old", 0o644);
        export_to_srv(&source, "web", "/a.conf", &dock, "myvm-dock", "/srv/myvm/web/a.conf").unwrap();
        assert_eq!(dock.text("/srv/myvm/web/a.conf"), "new");
        assert_eq!(dock.mode("/srv/myvm/web"), 0o700, "an existing folder is not touched");
    }

    #[test]
    fn export_refuses_destinations_outside_srv_myvm_and_bad_sources() {
        let source = Fake::new("running").with_file("/a", b"x", 0o644).with_dir("/d", 0o755);
        let dock = Fake::new("running").with_dir("/srv", 0o755).with_dir("/srv/myvm", 0o755);
        for bad in ["/srv/myvm", "/srv/myvm/", "/etc/app", "/srv/myvmx/a", "/srv/myvm/../etc/a"] {
            assert!(export_to_srv(&source, "web", "/a", &dock, "myvm-dock", bad).is_err(), "{bad}");
        }
        assert_eq!(
            export_to_srv(&source, "web", "/a", &dock, "myvm-dock", "/etc/app").unwrap_err(),
            FileError::Path(PathProblem::OutsideSrvMyvm)
        );
        assert_eq!(
            export_to_srv(&source, "web", "/nope", &dock, "myvm-dock", "/srv/myvm/a").unwrap_err(),
            FileError::NotFound
        );
        assert_eq!(
            export_to_srv(&source, "web", "/d", &dock, "myvm-dock", "/srv/myvm/a").unwrap_err(),
            FileError::IsDirectory
        );
        assert!(dock.node("/srv/myvm/a").is_none(), "nothing was written");
    }

    #[test]
    fn export_refuses_a_dock_destination_that_is_a_directory_or_a_link_or_a_file_in_the_way() {
        let source = Fake::new("running").with_file("/a", b"x", 0o644);
        let dock = Fake::new("running")
            .with_dir("/srv", 0o755)
            .with_dir("/srv/myvm", 0o755)
            .with_dir("/srv/myvm/web", 0o755)
            .with_dir("/srv/myvm/web/d", 0o755)
            .with_link("/srv/myvm/web/l", "/etc/hosts")
            .with_file("/srv/myvm/f", b"file", 0o644);
        assert_eq!(
            export_to_srv(&source, "web", "/a", &dock, "myvm-dock", "/srv/myvm/web/d").unwrap_err(),
            FileError::IsDirectory
        );
        assert_eq!(
            export_to_srv(&source, "web", "/a", &dock, "myvm-dock", "/srv/myvm/web/l").unwrap_err(),
            FileError::IsSymlink { target: s("/etc/hosts") }
        );
        assert_eq!(
            export_to_srv(&source, "web", "/a", &dock, "myvm-dock", "/srv/myvm/f/x").unwrap_err(),
            FileError::ParentNotDirectory
        );
    }

    #[test]
    fn covering_mount_picks_the_deepest_mount_and_keeps_its_read_only_flag() {
        let mounts = [mount(MountKind::Bind, "/home/x", "/etc/app", true), mount(MountKind::Volume, "data", "/etc/app/data", false)];
        let ro = covering_mount("/etc/app/conf", &mounts).expect("the bind covers it");
        assert!(ro.read_only);
        assert_eq!(ro.name_or_source, "/home/x");
        let vol = covering_mount("/etc/app/data/x", &mounts).expect("the volume covers it");
        assert_eq!(vol.kind, MountKind::Volume);
        assert!(!vol.read_only);
        assert!(covering_mount("/etc/app2", &mounts).is_none(), "whole components only");
        assert!(covering_mount("/var/x", &mounts).is_none());
        assert_eq!(persistence_of("/etc/app/conf", &mounts), Persistence::Bind {
            source: s("/home/x"),
            mount_dest: s("/etc/app"),
            read_only: true,
        });
    }

    #[test]
    fn encoded_len_counts_the_bytes_a_save_would_write() {
        let crlf = loaded_file("a\r\nb\r\n");
        assert_eq!(encoded_len("a\nb\n", Some(&crlf)), 6, "CRLF file: each newline is two bytes");
        assert_eq!(encoded_len("a\nb", Some(&crlf)), 6, "a file that ended with a newline keeps one");
        let no_final = loaded_file("a\r\nb");
        assert_eq!(encoded_len("a\nb\n", Some(&no_final)), 4, "a file with no final newline keeps none");
        assert_eq!(encoded_len("abc", None), 3, "a new file is the text as typed");
    }

    #[test]
    fn a_new_config_copy_refuses_a_destination_that_is_already_taken_on_the_dock() {
        let source = Fake::new("running").with_file("/etc/app.conf", b"x=1\n", 0o644);
        let dock = Fake::new("running")
            .with_dir("/srv", 0o755)
            .with_dir("/srv/myvm", 0o755)
            .with_dir("/srv/myvm/web", 0o755)
            .with_file("/srv/myvm/web/app.conf", b"old", 0o644);
        assert_eq!(
            export_new_config(&source, "web", "/etc/app.conf", &dock, "myvm-dock", "/srv/myvm/web/app.conf").unwrap_err(),
            FileError::AlreadyExists
        );
        assert_eq!(dock.bytes("/srv/myvm/web/app.conf"), b"old", "the file on the dock is untouched");
        assert_eq!(
            export_new_config(&source, "web", "/etc/app.conf", &dock, "myvm-dock", "/srv/myvm/web/app.conf/").unwrap_err(),
            FileError::Path(PathProblem::TrailingSlash),
            "a bad name is reported as a path problem before the dock is asked"
        );
        export_new_config(&source, "web", "/etc/app.conf", &dock, "myvm-dock", "/srv/myvm/web/app-2.conf").unwrap();
        assert_eq!(dock.text("/srv/myvm/web/app-2.conf"), "x=1\n");
    }

    // ----- FileSession -----

    fn loaded_file(text: &str) -> FileData {
        decode_text(text.as_bytes().to_vec(), 0o644).unwrap()
    }

    #[test]
    fn a_new_session_is_idle_and_clean() {
        let session = FileSession::new();
        assert_eq!(session.phase, Phase::Idle);
        assert!(!session.dirty());
    }

    #[test]
    fn a_load_goes_loading_then_editing_and_is_clean_until_the_text_changes() {
        let mut session = FileSession::new();
        session.load_started("/etc/hosts", false).unwrap();
        assert_eq!(session.phase, Phase::Loading);
        assert_eq!(session.path_text, "/etc/hosts");
        session.loaded(loaded_file("127.0.0.1 localhost\n")).unwrap();
        assert_eq!(session.phase, Phase::Editing);
        assert_eq!(session.text, "127.0.0.1 localhost\n");
        assert!(!session.dirty());
        session.edit_text("127.0.0.1 host\n".to_owned()).unwrap();
        assert!(session.dirty());
        session.edit_text("127.0.0.1 localhost\n".to_owned()).unwrap();
        assert!(!session.dirty(), "typing the old text back is not a change");
    }

    #[test]
    fn a_reload_while_dirty_is_refused_unless_forced() {
        let mut session = FileSession::new();
        session.load_started("/a", false).unwrap();
        session.loaded(loaded_file("one\n")).unwrap();
        session.edit_text("two\n".to_owned()).unwrap();
        assert_eq!(session.load_started("/b", false), Err(ProblemKind::Unsaved));
        assert_eq!(session.phase, Phase::Editing, "refused means nothing changed");
        assert_eq!(session.text, "two\n");
        session.load_started("/b", true).unwrap();
        assert_eq!(session.phase, Phase::Loading);
        assert_eq!(session.text, "", "a forced reload drops the edits");
    }

    #[test]
    fn a_load_or_save_in_flight_refuses_another_request() {
        let mut session = FileSession::new();
        session.load_started("/a", false).unwrap();
        assert_eq!(session.load_started("/b", true), Err(ProblemKind::Busy));
        assert_eq!(session.save_started(), Err(ProblemKind::Busy));
        assert_eq!(session.edit_text("x".into()), Err(ProblemKind::Busy));
        session.loaded(loaded_file("x\n")).unwrap();
        session.edit_text("y\n".into()).unwrap();
        session.save_started().unwrap();
        assert_eq!(session.load_started("/b", true), Err(ProblemKind::Busy));
        assert_eq!(session.edit_text("z".into()), Err(ProblemKind::Busy));
    }

    #[test]
    fn a_save_goes_saving_then_saved_with_the_file_as_saved() {
        let mut session = FileSession::new();
        session.load_started("/app.conf", false).unwrap();
        session.loaded(decode_text(b"a\r\nb\r\n".to_vec(), 0o600).unwrap()).unwrap();
        session.edit_text("a\nc".to_owned()).unwrap();
        session.save_started().unwrap();
        assert_eq!(session.phase, Phase::Saving);
        session.saved().unwrap();
        assert_eq!(session.phase, Phase::Saved);
        assert_eq!(session.text, "a\nc\n", "the final newline follows the file's rule");
        let file = session.loaded.clone().unwrap();
        assert_eq!((file.line_ending, file.mode, file.trailing_newline), (LineEnding::Crlf, 0o600, true));
        assert_eq!(file.size, 6, "a CRLF file of two lines is six bytes after the save");
        assert!(!session.dirty());
        session.edit_text("a\nc\nd".to_owned()).unwrap();
        assert_eq!(session.phase, Phase::Editing, "an edit after a save makes it editing again");
    }

    #[test]
    fn a_failed_save_keeps_the_text_and_the_error() {
        let mut session = FileSession::new();
        session.load_started("/a", false).unwrap();
        session.loaded(loaded_file("x\n")).unwrap();
        session.edit_text("y\n".to_owned()).unwrap();
        session.save_started().unwrap();
        session.save_failed(FileError::ParentMissing).unwrap();
        assert_eq!(session.phase, Phase::Editing);
        assert_eq!(session.last_error, Some(FileError::ParentMissing));
        assert!(session.dirty(), "still unsaved");
        session.save_started().unwrap();
        assert_eq!(session.last_error, None, "a new attempt clears the error");
    }

    #[test]
    fn a_missing_file_opens_as_a_new_file_that_can_be_saved() {
        let mut session = FileSession::new();
        session.load_started("/srv/new.txt", false).unwrap();
        session.load_failed(FileError::NotFound).unwrap();
        assert_eq!(session.phase, Phase::Editing);
        assert_eq!(session.last_error, Some(FileError::NotFound));
        assert!(!session.dirty(), "nothing typed yet");
        session.edit_text("hello".to_owned()).unwrap();
        assert!(session.dirty(), "a new file is dirty once something is typed");
        session.save_started().unwrap();
        session.saved().unwrap();
        assert_eq!(session.loaded.as_ref().unwrap().text, "hello");
        assert!(!session.dirty());
    }

    #[test]
    fn any_other_load_failure_goes_back_to_idle_and_refuses_edits() {
        let mut session = FileSession::new();
        session.load_started("/bin", false).unwrap();
        session.load_failed(FileError::Binary).unwrap();
        assert_eq!(session.phase, Phase::Idle);
        assert_eq!(session.last_error, Some(FileError::Binary));
        assert_eq!(session.edit_text("x".into()), Err(ProblemKind::NotEditing));
        assert_eq!(session.save_started(), Err(ProblemKind::NotEditing));
    }

    #[test]
    fn results_that_match_no_request_are_refused_and_change_nothing() {
        let mut session = FileSession::new();
        assert_eq!(session.loaded(loaded_file("x")), Err(ProblemKind::NoRequest));
        assert_eq!(session.load_failed(FileError::NotFound), Err(ProblemKind::NoRequest));
        assert_eq!(session.saved(), Err(ProblemKind::NoRequest));
        assert_eq!(session.save_failed(FileError::NotUtf8), Err(ProblemKind::NoRequest));
        assert_eq!(session, FileSession::new());
    }

    #[test]
    fn a_save_is_refused_before_anything_is_open() {
        let mut session = FileSession::new();
        assert_eq!(session.save_started(), Err(ProblemKind::NotEditing));
        assert_eq!(session.phase, Phase::Idle);
    }

    #[test]
    fn listings_replace_and_keep_the_last_good_one_on_failure() {
        let mut session = FileSession::new();
        session.set_listing("/srv".to_owned(), vec![DirEntry { name: "a".into(), is_dir: false }]);
        session.listing_failed(FileError::NotRunning);
        assert_eq!(session.listing_error, Some(FileError::NotRunning));
        assert_eq!(session.listing.as_ref().unwrap().dir, "/srv", "the last good listing is kept");
        session.set_listing("/".to_owned(), vec![]);
        assert_eq!(session.listing_error, None);
        assert_eq!(session.listing.as_ref().unwrap().dir, "/");
    }

    #[test]
    fn a_session_round_trips_through_a_fake_container() {
        let fake = Fake::new("running").with_file("/etc/app.conf", b"x=1\r\n", 0o644);
        let mut session = FileSession::new();
        session.load_started("/etc/app.conf", false).unwrap();
        match read_file(&fake, "web", &session.path_text, MAX_TEXT_BYTES) {
            Ok(file) => session.loaded(file).unwrap(),
            Err(error) => session.load_failed(error).unwrap(),
        }
        session.edit_text("x=2\n".to_owned()).unwrap();
        session.save_started().unwrap();
        let base = session.loaded.clone();
        match write_file(&fake, "web", &session.path_text, base.as_ref(), &session.text, false) {
            Ok(()) => session.saved().unwrap(),
            Err(error) => session.save_failed(error).unwrap(),
        }
        assert_eq!(fake.bytes("/etc/app.conf"), b"x=2\r\n");
        assert_eq!(session.phase, Phase::Saved);
    }
}
