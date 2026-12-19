//! The file editor's state (doc section 3.9, phase 2b slice B2): the container file open in the editor window, the
//! folder it browses, where the file is kept, the restart after a save, and the "Keep as config file" step. Pure: no
//! egui and no engine call. The window reads the engine (see `file_editor` in the dockui crate), feeds each result
//! in with the matching `*_finished` method, and starts the job that a method returns.
//!
//! The text rules (load, save, the unsaved-changes guard, the typed problems) are [`FileSession`]'s, in
//! [`crate::files`]. This module adds what the window needs around them: the container's mounts and working
//! directory ([`EditorContext`]), the places list ([`places`]), the folder listing, the new-file step, and the
//! config-file proposal. Every "start" method refuses while another job runs, and returns `None` or an error rather
//! than panic.

use serde_json::Value;

use crate::api;
use crate::common::DOCK_CONTAINER;
use crate::files::{
    self, DirEntry, FileData, FileError, FileSession, Listing, LineEnding, MountInfo, MountKind, Persistence,
    PathProblem, Phase, ProblemKind, SRV_MYVM,
};
use crate::state;

/// What the engine said about the container when the window opened (see [`load_context`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EditorContext {
    /// The container runs. A listing needs it, and a save can restart it.
    pub running: bool,
    /// Its mounts, as [`files::mounts_from_inspect`] reads them.
    pub mounts: Vec<MountInfo>,
    /// The working directory from the container's config, or empty when none is set.
    pub working_dir: String,
    /// The dock container runs.
    pub dock_running: bool,
    /// The dock binds `/srv/myvm`. A dock without that bind would keep a config file in its own layer, where the
    /// container it is bound into could not see it.
    pub dock_has_srv_mount: bool,
    /// The bind sources under `/srv/myvm` that any container uses. A new config file must not take one of these.
    pub srv_in_use: Vec<String>,
}

/// One entry of the places list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub path: String,
    pub kind: PlaceKind,
    pub read_only: bool,
}

/// What a place is, so the window can label it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceKind {
    /// A named volume mounted at the place.
    Volume { name: String },
    /// A host path bind-mounted at the place.
    Bind { source: String },
    /// The container's working directory.
    WorkingDir,
    /// `/etc`, where most config files are.
    Etc,
    /// The root directory.
    Root,
}

/// The places to browse: one per volume or bind mount (a tmpfs keeps nothing and is left out), then the working
/// directory when it is set and is not `/`, then `/etc` and `/`. A path appears once, with the first label it got.
/// Mount destinations that do not normalise are skipped.
pub fn places(mounts: &[MountInfo], working_dir: &str) -> Vec<Place> {
    let mut out = Vec::new();
    for mount in mounts.iter().filter(|mount| mount.kind != MountKind::Other) {
        let Ok(path) = files::normalize_path(&mount.destination) else { continue };
        let kind = match mount.kind {
            MountKind::Volume => PlaceKind::Volume { name: mount.name_or_source.clone() },
            _ => PlaceKind::Bind { source: mount.name_or_source.clone() },
        };
        push_place(&mut out, Place { path, kind, read_only: mount.read_only });
    }
    if let Ok(path) = files::normalize_path(working_dir)
        && path != "/"
    {
        push_place(&mut out, Place { path, kind: PlaceKind::WorkingDir, read_only: false });
    }
    push_place(&mut out, Place { path: "/etc".to_owned(), kind: PlaceKind::Etc, read_only: false });
    push_place(&mut out, Place { path: "/".to_owned(), kind: PlaceKind::Root, read_only: false });
    out
}

fn push_place(out: &mut Vec<Place>, place: Place) {
    if !out.iter().any(|known| known.path == place.path) {
        out.push(place);
    }
}

/// A byte count for the status line: `512 B`, `1.2 KB`, `3.4 MB`. Files are at most 1 MiB, so MB is the top unit.
pub fn human_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    let value = bytes as f64;
    if value < KIB {
        format!("{bytes} B")
    } else if value < MIB {
        format!("{:.1} KB", value / KIB)
    } else {
        format!("{:.1} MB", value / MIB)
    }
}

/// `path` as the editor reads it: normalised, with `..` resolved on the text. Refuses what [`files::normalize_path`]
/// refuses.
fn read_path(text: &str) -> Result<String, PathProblem> {
    let normal = files::normalize_path(text)?;
    files::resolve_link("/", &normal)
}

/// Whether `path` is `/srv/myvm` or a path under it.
fn is_under_srv(path: &str) -> bool {
    path == SRV_MYVM || path.starts_with("/srv/myvm/")
}

/// Read what the file editor needs from the engine: the container's state, mounts and working directory, the dock,
/// and the bind sources under `/srv/myvm` that any container uses. A container that cannot be inspected is an error;
/// a container whose binds cannot be read adds nothing to the list (the names it holds are then not avoided).
pub fn load_context(port: u16, id: &str) -> Result<EditorContext, String> {
    let raw = api::inspect_container_raw(port, id)?;
    let mounts = files::mounts_from_inspect(&raw);
    let working_dir = raw.pointer("/Config/WorkingDir").and_then(Value::as_str).unwrap_or_default().to_owned();
    let running = raw.pointer("/State/Running").and_then(Value::as_bool).unwrap_or(false);
    let containers = api::all_containers(port)?;
    let mut dock_running = false;
    let mut dock_has_srv_mount = false;
    let mut srv_in_use: Vec<String> = Vec::new();
    for container in &containers {
        let is_dock = container.names.iter().any(|name| name.trim_start_matches('/') == DOCK_CONTAINER);
        if is_dock {
            dock_running = state::is_running(container);
        }
        if !container.mounts.iter().any(|mount| mount.kind == "bind") {
            continue;
        }
        let Ok(inspect) = api::inspect_container_raw(port, &container.id) else { continue };
        for mount in files::mounts_from_inspect(&inspect) {
            if mount.kind != MountKind::Bind {
                continue;
            }
            if is_dock && mount.destination == SRV_MYVM {
                dock_has_srv_mount = true;
            }
            if is_under_srv(&mount.name_or_source) && !srv_in_use.contains(&mount.name_or_source) {
                srv_in_use.push(mount.name_or_source);
            }
        }
    }
    Ok(EditorContext { running, mounts, working_dir, dock_running, dock_has_srv_mount, srv_in_use })
}

// ---------------------------------------------------------------------------------------------
// Requests the window carries out, and what a finished step leads to
// ---------------------------------------------------------------------------------------------

/// Why a file cannot be opened right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// The text has unsaved edits. The window asks, and [`FileEditorState::discard_and_continue`] goes on.
    Unsaved,
    /// A load or a save is still running.
    Busy,
    /// Reload was asked when no file is open.
    NothingOpen,
    /// The path cannot be read.
    Path(PathProblem),
}

/// A file to read: the normalised path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadJob {
    pub path: String,
}

/// A file to write, with what the write needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveJob {
    pub path: String,
    /// The file as it was read or last saved. `None` for a new file.
    pub base: Option<FileData>,
    pub text: String,
    /// Make missing folders, which needs a running container (the folders are made inside it).
    pub create_parents: bool,
    /// Restart the container after a successful save.
    pub restart: bool,
}

/// What a symbolic-link follow is for: a file to open, or a folder to browse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowFor {
    File,
    Dir,
}

/// A symbolic link to resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowJob {
    pub path: String,
    pub purpose: FollowFor,
}

/// A config file to copy into `/srv/myvm` on the dock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigJob {
    /// The file in the container.
    pub source: String,
    /// The destination on the dock, under `/srv/myvm`.
    pub dest: String,
}

/// A config file that is now in `/srv/myvm`, and the container path it should be mounted at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigBound {
    /// The path under `/srv/myvm` on the engine.
    pub source: String,
    /// The path inside the container.
    pub target: String,
}

/// The next job a finished step starts, or that the window closes for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    Load(LoadJob),
    Close,
    Nothing,
}

/// What the window does after the user answers the unsaved-changes question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Discard {
    /// Open this text as a path.
    Open(String),
    /// Read this path again.
    Reload(String),
    /// Close the window.
    Close,
}

/// The result of a save, for the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveStatus {
    Saved,
    /// Saved, and the container was restarted.
    Restarted,
    /// Saved, but the restart failed; the text is the engine's message.
    RestartFailed(String),
}

/// Line and size figures of the text in the editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextStats {
    pub lines: usize,
    pub line_ending: LineEnding,
    /// The bytes a save would write.
    pub bytes: usize,
}

/// Why "Keep as config file" is unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigBlock {
    /// The container has not been read yet.
    NotRead,
    /// No file is open, or the open file is not a text file the editor loaded.
    NoFile,
    /// The file is new and not saved yet.
    NewDocument,
    /// The text has edits that are not saved; the copy would be the old text.
    Unsaved,
    /// The file is in a named volume, which a recreate keeps already.
    InVolume,
    /// The file is already a bind from `/srv/myvm`.
    AlreadyInSrv,
    /// The dock container is not running.
    DockStopped,
    /// The dock does not bind `/srv/myvm`, so the copy would not be visible to the container.
    DockWithoutSrvMount,
    /// The container's name cannot name a folder under `/srv/myvm`.
    BadContainerName,
    /// A load, save or copy is running.
    Busy,
}

/// Why a destination for a config file is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigPathProblem {
    /// Not a file path under `/srv/myvm`, or not a path at all.
    Path(PathProblem),
    /// Another container already binds this file.
    Taken,
}

/// The "Keep as config file" dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDialog {
    /// The file in the container.
    pub container_path: String,
    /// The name the copy is proposed under, with a number added when the first choice is taken.
    pub proposed: String,
    /// The name as the user has edited it.
    pub text: String,
    /// The copy is running. The text cannot change while it runs.
    pub busy: bool,
    /// Why the last copy failed.
    pub failure: Option<FileError>,
}

// ---------------------------------------------------------------------------------------------
// The state
// ---------------------------------------------------------------------------------------------

/// One container's file editor, from the first read of the container to the last save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEditorState {
    container_id: String,
    container_name: String,
    context: Option<EditorContext>,
    context_error: Option<String>,
    session: FileSession,
    /// The file the editor shows, normalised. Set when a load ends, cleared when one starts.
    open_path: Option<String>,
    /// The folder the listing shows.
    browse_dir: String,
    /// The folder a listing is running for.
    listing_in_flight: Option<String>,
    /// The folder a listing was last asked for, so a failed one is not asked for again by itself.
    listing_attempted: Option<String>,
    following: bool,
    exporting: bool,
    status: Option<SaveStatus>,
    pending: Option<Discard>,
    config: Option<ConfigDialog>,
}

impl FileEditorState {
    /// A new editor for container `container_id`, named `container_name`. Nothing is open and the listing shows `/`
    /// until the container is read.
    pub fn new(container_id: &str, container_name: &str) -> Self {
        Self {
            container_id: container_id.to_owned(),
            container_name: container_name.to_owned(),
            context: None,
            context_error: None,
            session: FileSession::new(),
            open_path: None,
            browse_dir: "/".to_owned(),
            listing_in_flight: None,
            listing_attempted: None,
            following: false,
            exporting: false,
            status: None,
            pending: None,
            config: None,
        }
    }

    pub fn container_id(&self) -> &str {
        &self.container_id
    }

    pub fn container_name(&self) -> &str {
        &self.container_name
    }

    pub fn context(&self) -> Option<&EditorContext> {
        self.context.as_ref()
    }

    pub fn context_error(&self) -> Option<&str> {
        self.context_error.as_deref()
    }

    pub fn session(&self) -> &FileSession {
        &self.session
    }

    /// The file the editor shows, once its load has ended.
    pub fn open_path(&self) -> Option<&str> {
        self.open_path.as_deref()
    }

    pub fn browse_dir(&self) -> &str {
        &self.browse_dir
    }

    /// The last listing that succeeded, with the folder it is for.
    pub fn listing(&self) -> Option<&Listing> {
        self.session.listing.as_ref()
    }

    pub fn listing_error(&self) -> Option<&FileError> {
        self.session.listing_error.as_ref()
    }

    /// A listing is running.
    pub fn listing_loading(&self) -> bool {
        self.listing_in_flight.is_some()
    }

    pub fn status(&self) -> Option<&SaveStatus> {
        self.status.as_ref()
    }

    /// The question the window asks, when there is one.
    pub fn pending(&self) -> Option<&Discard> {
        self.pending.as_ref()
    }

    pub fn config_dialog(&self) -> Option<&ConfigDialog> {
        self.config.as_ref()
    }

    /// The container runs (false until it is read).
    pub fn running(&self) -> bool {
        self.context.as_ref().is_some_and(|context| context.running)
    }

    /// The places to browse, from the container's mounts and working directory. Empty until the container is read.
    pub fn places(&self) -> Vec<Place> {
        match &self.context {
            Some(context) => places(&context.mounts, &context.working_dir),
            None => places(&[], ""),
        }
    }

    /// Where the open file is kept, or `None` until the container is read or while no file is open.
    pub fn persistence(&self) -> Option<Persistence> {
        let path = self.open_path.as_deref()?;
        let context = self.context.as_ref()?;
        Some(files::persistence_of(path, &context.mounts))
    }

    /// The open file's mount is read-only. Its volume or bind refuses writes, so the editor does not offer them.
    pub fn read_only(&self) -> bool {
        match (self.open_path.as_deref(), self.context.as_ref()) {
            (Some(path), Some(context)) => files::covering_mount(path, &context.mounts).is_some_and(|mount| mount.read_only),
            _ => false,
        }
    }

    /// The text differs from the file (for a new file: anything is typed).
    pub fn dirty(&self) -> bool {
        self.session.dirty()
    }

    /// A file was not found. The window offers to create it, and the text stays locked until the user does.
    pub fn needs_create(&self) -> bool {
        self.session.phase == Phase::Editing
            && self.session.loaded.is_none()
            && self.session.last_error == Some(FileError::NotFound)
    }

    /// A new file the user chose to create, not yet saved.
    pub fn is_new_document(&self) -> bool {
        self.open_path.is_some()
            && self.session.phase == Phase::Editing
            && self.session.loaded.is_none()
            && self.session.last_error.is_none()
    }

    /// Something is running that the editor waits for: a load, a save, a symbolic-link follow or a config copy.
    pub fn busy(&self) -> bool {
        matches!(self.session.phase, Phase::Loading | Phase::Saving)
            || self.following
            || self.exporting
            || self.config.as_ref().is_some_and(|dialog| dialog.busy)
    }

    /// The text can be typed in: a file is open, nothing is running, and the mount is writable.
    pub fn editable(&self) -> bool {
        !self.busy()
            && self.open_path.is_some()
            && matches!(self.session.phase, Phase::Editing | Phase::Saved)
            && !self.needs_create()
            && !self.read_only()
    }

    /// The Save button and Ctrl+S: an editable file with edits, or a new file being created.
    pub fn can_save(&self) -> bool {
        self.editable() && (self.dirty() || self.is_new_document())
    }

    /// Line, line-ending and size figures of the text.
    pub fn stats(&self) -> TextStats {
        let base = self.session.loaded.as_ref();
        let text = self.session.text.as_str();
        TextStats {
            lines: text.lines().count().max(1),
            line_ending: base.map_or(LineEnding::Lf, |file| file.line_ending),
            bytes: files::encoded_len(text, base),
        }
    }

    // ----- the container ---------------------------------------------------------------------------

    /// The container was read. A new editor with no file asked for browses the working directory.
    pub fn set_context(&mut self, context: EditorContext) {
        if self.open_path.is_none()
            && self.browse_dir == "/"
            && !context.working_dir.is_empty()
            && let Ok(dir) = files::normalize_path(&context.working_dir)
        {
            self.browse_dir = dir;
        }
        self.context = Some(context);
        self.context_error = None;
        self.listing_attempted = None;
    }

    /// The container could not be read. The window shows the message and offers to read it again.
    pub fn context_failed(&mut self, message: String) {
        self.context_error = Some(message);
    }

    // ----- opening and reloading -------------------------------------------------------------------

    /// Open the file at `text` (a path). Refused while a load or save runs, and while there are unsaved edits: then the
    /// question is kept for the window (see [`FileEditorState::pending`]).
    pub fn open(&mut self, text: &str) -> Result<LoadJob, OpenError> {
        self.begin_open(text, false)
    }

    /// Read the open file again. Like [`FileEditorState::open`] it asks before discarding edits.
    pub fn reload(&mut self) -> Result<LoadJob, OpenError> {
        let Some(path) = self.open_path.clone() else { return Err(OpenError::NothingOpen) };
        match self.begin_open(&path, false) {
            Err(OpenError::Unsaved) => {
                self.pending = Some(Discard::Reload(path));
                Err(OpenError::Unsaved)
            }
            other => other,
        }
    }

    /// The user chose to throw away the edits and go on with what was asked. Returns the load to start, or the close.
    pub fn discard_and_continue(&mut self) -> Next {
        match self.pending.take() {
            Some(Discard::Open(text)) => Self::next(self.begin_open(&text, true)),
            Some(Discard::Reload(path)) => Self::next(self.begin_open(&path, true)),
            Some(Discard::Close) => Next::Close,
            None => Next::Nothing,
        }
    }

    /// The user kept the edits: the question is dropped.
    pub fn cancel_discard(&mut self) {
        self.pending = None;
    }

    /// The window's close button. Returns `true` to close; with unsaved edits it asks first and returns `false`.
    pub fn request_close(&mut self) -> bool {
        if self.dirty() {
            self.pending = Some(Discard::Close);
            false
        } else {
            true
        }
    }

    fn begin_open(&mut self, text: &str, force: bool) -> Result<LoadJob, OpenError> {
        let path = read_path(text).map_err(OpenError::Path)?;
        match self.session.load_started(&path, force) {
            Ok(()) => {
                self.open_path = None;
                self.status = None;
                self.pending = None;
                Ok(LoadJob { path })
            }
            Err(ProblemKind::Unsaved) => {
                self.pending = Some(Discard::Open(text.to_owned()));
                Err(OpenError::Unsaved)
            }
            Err(_) => Err(OpenError::Busy),
        }
    }

    fn next(result: Result<LoadJob, OpenError>) -> Next {
        match result {
            Ok(job) => Next::Load(job),
            Err(_) => Next::Nothing,
        }
    }

    /// The load of `path` ended. A file opens; a folder is browsed instead; a missing file opens as a new one (see
    /// [`FileEditorState::create_file`]); any other failure keeps its error for the banner. A result that no load
    /// asked for is ignored.
    pub fn load_finished(&mut self, path: &str, result: Result<FileData, FileError>) {
        let is_dir = result == Err(FileError::IsDirectory);
        let accepted = match result {
            Ok(file) => self.session.loaded(file),
            Err(error) => self.session.load_failed(error),
        };
        if accepted.is_err() {
            return;
        }
        if is_dir {
            self.browse_dir = path.to_owned();
            self.open_path = None;
        } else {
            self.browse_dir = files::parent_dir(path);
            self.open_path = Some(path.to_owned());
        }
        self.listing_attempted = None;
    }

    /// The user chose to create the missing file. The text unlocks, and the first save creates it.
    pub fn create_file(&mut self) -> bool {
        if !self.needs_create() || self.busy() {
            return false;
        }
        self.session.last_error = None;
        true
    }

    /// The user changed the text. Refused where [`FileEditorState::editable`] is false.
    pub fn set_text(&mut self, text: String) -> bool {
        self.editable() && self.session.edit_text(text).is_ok()
    }

    /// Throw away the edits: the text goes back to the file as last read or saved. Not asked for, because the user
    /// pressed Revert for this.
    pub fn revert(&mut self) -> bool {
        if !self.editable() || !self.dirty() {
            return false;
        }
        let text = self.session.loaded.as_ref().map(|file| file.text.clone()).unwrap_or_default();
        self.session.edit_text(text).is_ok()
    }

    // ----- saving -----------------------------------------------------------------------------------

    /// Start a save. `restart` also restarts the container afterwards, which needs it running. Refused with
    /// [`ProblemKind::Busy`] while a job runs, and with [`ProblemKind::NotEditing`] when the file cannot be saved.
    pub fn save_request(&mut self, restart: bool) -> Result<SaveJob, ProblemKind> {
        if self.busy() {
            return Err(ProblemKind::Busy);
        }
        if !self.can_save() || (restart && !self.running()) {
            return Err(ProblemKind::NotEditing);
        }
        let path = self.open_path.clone().ok_or(ProblemKind::NotEditing)?;
        self.session.save_started()?;
        self.status = None;
        Ok(SaveJob {
            path,
            base: self.session.loaded.clone(),
            text: self.session.text.clone(),
            create_parents: self.running(),
            restart,
        })
    }

    /// The save ended. `write` is the write's result; `restart` is the restart's, when one was asked for and the write
    /// succeeded. A failed write keeps the text unsaved and its error for the banner.
    pub fn save_finished(&mut self, write: Result<(), FileError>, restart: Option<Result<(), String>>) {
        match write {
            Ok(()) => {
                if self.session.saved().is_ok() {
                    self.listing_attempted = None;
                    self.status = Some(match restart {
                        None => SaveStatus::Saved,
                        Some(Ok(())) => SaveStatus::Restarted,
                        Some(Err(message)) => SaveStatus::RestartFailed(message),
                    });
                }
            }
            Err(error) => {
                let _ = self.session.save_failed(error);
            }
        }
    }

    // ----- browsing ----------------------------------------------------------------------------------

    /// Move the listing to the parent folder.
    pub fn go_up(&mut self) {
        self.browse_dir = files::parent_dir(&self.browse_dir);
    }

    /// Move the listing to `dir`. Returns `false` when the path cannot be read.
    pub fn go_to(&mut self, dir: &str) -> bool {
        match read_path(dir) {
            Ok(dir) => {
                self.browse_dir = dir;
                true
            }
            Err(_) => false,
        }
    }

    /// Move the listing into the folder `name` of the listing.
    pub fn enter(&mut self, name: &str) {
        self.browse_dir = files::join_path(&self.browse_dir, name);
    }

    /// The folder to list now, when the container runs and that folder is not listed or asked for yet.
    pub fn listing_wanted(&self) -> Option<String> {
        if !self.running() || self.listing_in_flight.is_some() {
            return None;
        }
        (self.listing_attempted.as_deref() != Some(self.browse_dir.as_str())).then(|| self.browse_dir.clone())
    }

    /// Ask for the listing of `dir` (from [`FileEditorState::listing_wanted`]).
    pub fn listing_started(&mut self, dir: &str) {
        self.listing_in_flight = Some(dir.to_owned());
        self.listing_attempted = Some(dir.to_owned());
    }

    /// The listing of `dir` ended. A result for a folder the user has left is dropped.
    pub fn listing_finished(&mut self, dir: &str, result: Result<Vec<DirEntry>, FileError>) {
        self.listing_in_flight = None;
        if dir != self.browse_dir {
            return;
        }
        match result {
            Ok(entries) => self.session.set_listing(dir.to_owned(), entries),
            Err(error) => self.session.listing_failed(error),
        }
    }

    /// Ask for the listing again, after the container started or the user pressed Refresh.
    pub fn refresh_listing(&mut self) {
        self.listing_attempted = None;
    }

    // ----- symbolic links ----------------------------------------------------------------------------

    /// Follow the link at `path` (the open file, or the folder the listing shows). `None` while another job runs.
    pub fn follow_started(&mut self, path: &str, purpose: FollowFor) -> Option<FollowJob> {
        if self.busy() {
            return None;
        }
        self.following = true;
        Some(FollowJob { path: path.to_owned(), purpose })
    }

    /// The link was resolved to `result`. A file target opens; a folder target is browsed; an error goes to the banner
    /// (or the listing's error line).
    pub fn follow_finished(&mut self, job: FollowJob, result: Result<String, FileError>) -> Next {
        self.following = false;
        match (result, job.purpose) {
            (Ok(target), FollowFor::File) => Self::next(self.begin_open(&target, false)),
            (Ok(target), FollowFor::Dir) => {
                self.browse_dir = target;
                Next::Nothing
            }
            (Err(error), FollowFor::File) => {
                self.session.last_error = Some(error);
                Next::Nothing
            }
            (Err(error), FollowFor::Dir) => {
                self.session.listing_failed(error);
                Next::Nothing
            }
        }
    }

    // ----- keeping a file as a config file -------------------------------------------------------------

    /// Why "Keep as config file" is unavailable, or `None` when it is available.
    pub fn config_block(&self) -> Option<ConfigBlock> {
        if self.busy() {
            return Some(ConfigBlock::Busy);
        }
        let Some(context) = self.context.as_ref() else { return Some(ConfigBlock::NotRead) };
        if self.needs_create() || self.is_new_document() {
            return Some(ConfigBlock::NewDocument);
        }
        let Some(path) = self.open_path.as_deref() else { return Some(ConfigBlock::NoFile) };
        if self.session.loaded.is_none() {
            return Some(ConfigBlock::NoFile);
        }
        if self.dirty() {
            return Some(ConfigBlock::Unsaved);
        }
        match files::persistence_of(path, &context.mounts) {
            Persistence::Volume { .. } => return Some(ConfigBlock::InVolume),
            Persistence::Bind { source, .. } if is_under_srv(&source) => return Some(ConfigBlock::AlreadyInSrv),
            _ => {}
        }
        if !context.dock_running {
            return Some(ConfigBlock::DockStopped);
        }
        if !context.dock_has_srv_mount {
            return Some(ConfigBlock::DockWithoutSrvMount);
        }
        if files::config_bind_path(&self.container_name, path).is_err() {
            return Some(ConfigBlock::BadContainerName);
        }
        None
    }

    /// Open the "Keep as config file" dialog, with the name it is proposed under: `/srv/myvm/<container>/<file name>`,
    /// with a number before the extension when another container already binds that name.
    pub fn config_open(&mut self) -> Result<(), ConfigBlock> {
        if let Some(block) = self.config_block() {
            return Err(block);
        }
        let Some(context) = self.context.as_ref() else { return Err(ConfigBlock::NotRead) };
        let Some(path) = self.open_path.clone() else { return Err(ConfigBlock::NoFile) };
        let candidate =
            files::config_bind_path(&self.container_name, &path).map_err(|_| ConfigBlock::BadContainerName)?;
        let proposed = files::unique_config_path(&context.srv_in_use, &candidate);
        self.config = Some(ConfigDialog {
            container_path: path,
            text: proposed.clone(),
            proposed,
            busy: false,
            failure: None,
        });
        Ok(())
    }

    /// The name in the dialog was edited. Refused while the copy runs.
    pub fn config_set_text(&mut self, text: &str) -> bool {
        match self.config.as_mut() {
            Some(dialog) if !dialog.busy => {
                dialog.text = text.to_owned();
                dialog.failure = None;
                true
            }
            _ => false,
        }
    }

    /// Why the name in the dialog cannot be used, or `None` when it can.
    pub fn config_problem(&self) -> Option<ConfigPathProblem> {
        self.config.as_ref().and_then(|dialog| self.check_config_text(&dialog.text))
    }

    fn check_config_text(&self, text: &str) -> Option<ConfigPathProblem> {
        let path = match files::check_write_path(text) {
            Ok(path) => path,
            Err(problem) => return Some(ConfigPathProblem::Path(problem)),
        };
        if !path.starts_with("/srv/myvm/") {
            return Some(ConfigPathProblem::Path(PathProblem::OutsideSrvMyvm));
        }
        let taken = self.context.as_ref().is_some_and(|context| context.srv_in_use.contains(&path));
        taken.then_some(ConfigPathProblem::Taken)
    }

    /// Start copying the file into `/srv/myvm` under the dialog's name. Refused while a check fails or the copy runs.
    pub fn config_start(&mut self) -> Result<ConfigJob, ConfigPathProblem> {
        let Some(dialog) = self.config.as_ref() else { return Err(ConfigPathProblem::Path(PathProblem::Empty)) };
        let text = dialog.text.clone();
        let source = dialog.container_path.clone();
        if let Some(problem) = self.check_config_text(&text) {
            return Err(problem);
        }
        let dest = files::check_write_path(&text).map_err(ConfigPathProblem::Path)?;
        if let Some(dialog) = self.config.as_mut() {
            dialog.busy = true;
            dialog.failure = None;
        }
        self.exporting = true;
        Ok(ConfigJob { source, dest })
    }

    /// The copy ended. On success the dialog closes and the bind to make is returned; on failure the error stays in
    /// the dialog.
    pub fn config_finished(&mut self, result: Result<(), FileError>) -> Option<ConfigBound> {
        self.exporting = false;
        let dialog = self.config.as_mut()?;
        dialog.busy = false;
        match result {
            Ok(()) => {
                let source = files::check_write_path(&dialog.text).ok()?;
                let target = dialog.container_path.clone();
                self.config = None;
                Some(ConfigBound { source, target })
            }
            Err(error) => {
                dialog.failure = Some(error);
                None
            }
        }
    }

    /// Close the dialog. Refused while the copy runs.
    pub fn config_close(&mut self) -> bool {
        if self.config.as_ref().is_some_and(|dialog| dialog.busy) {
            return false;
        }
        self.config = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "web1";

    fn mount(kind: MountKind, source: &str, dest: &str, read_only: bool) -> MountInfo {
        MountInfo { kind, name_or_source: source.to_owned(), destination: dest.to_owned(), read_only }
    }

    fn file(text: &str) -> FileData {
        FileData {
            text: text.to_owned(),
            mode: 0o644,
            line_ending: LineEnding::Lf,
            trailing_newline: text.ends_with('\n'),
            size: text.len() as u64,
        }
    }

    fn context(running: bool, mounts: Vec<MountInfo>) -> EditorContext {
        EditorContext { running, mounts, dock_running: true, dock_has_srv_mount: true, ..EditorContext::default() }
    }

    /// An editor for container `web` with the context set, nothing open.
    fn ready(running: bool, mounts: Vec<MountInfo>) -> FileEditorState {
        let mut state = FileEditorState::new(ID, "web");
        state.set_context(context(running, mounts));
        state
    }

    /// An editor with `path` open and loaded with `text`.
    fn open_file(running: bool, mounts: Vec<MountInfo>, path: &str, text: &str) -> FileEditorState {
        let mut state = ready(running, mounts);
        let job = state.open(path).expect("open");
        assert_eq!(job.path, path);
        state.load_finished(path, Ok(file(text)));
        state
    }

    // ----- places and sizes -----

    #[test]
    fn places_list_each_mount_then_the_working_directory_then_etc_and_root_once() {
        let mounts = [
            mount(MountKind::Volume, "data", "/var/lib/data", false),
            mount(MountKind::Bind, "/home/me/conf", "/etc/app", true),
            mount(MountKind::Other, "", "/tmp", false),
        ];
        let got = places(&mounts, "/app");
        assert_eq!(
            got,
            vec![
                Place { path: "/var/lib/data".into(), kind: PlaceKind::Volume { name: "data".into() }, read_only: false },
                Place { path: "/etc/app".into(), kind: PlaceKind::Bind { source: "/home/me/conf".into() }, read_only: true },
                Place { path: "/app".into(), kind: PlaceKind::WorkingDir, read_only: false },
                Place { path: "/etc".into(), kind: PlaceKind::Etc, read_only: false },
                Place { path: "/".into(), kind: PlaceKind::Root, read_only: false },
            ]
        );
    }

    #[test]
    fn a_place_that_is_already_listed_keeps_its_first_label() {
        let mounts = [mount(MountKind::Bind, "/home/me/etc", "/etc", true), mount(MountKind::Volume, "v", "/var/lib/v", false)];
        let got = places(&mounts, "/var/lib/v");
        assert_eq!(got.iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), ["/etc", "/var/lib/v", "/"]);
        assert_eq!(got[0].kind, PlaceKind::Bind { source: "/home/me/etc".into() }, "the mount beat the fixed /etc label");
        assert!(got[0].read_only);
        // The root directory as a working directory is not a separate place.
        assert_eq!(places(&[], "/").len(), 2);
        assert_eq!(places(&[], "").len(), 2, "no working directory: only /etc and /");
    }

    #[test]
    fn a_mount_whose_destination_does_not_normalise_is_left_out() {
        let mounts = [mount(MountKind::Volume, "v", "relative", false)];
        assert_eq!(places(&mounts, "").iter().map(|p| p.path.as_str()).collect::<Vec<_>>(), ["/etc", "/"]);
    }

    #[test]
    fn sizes_read_in_bytes_kilobytes_and_megabytes() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(1024 * 1024), "1.0 MB");
    }

    // ----- opening, editing and saving -----

    #[test]
    fn a_file_opens_loads_edits_and_saves_and_the_folder_follows_it() {
        let mut state = open_file(true, vec![], "/etc/app.conf", "x=1\n");
        assert_eq!(state.open_path(), Some("/etc/app.conf"));
        assert_eq!(state.browse_dir(), "/etc");
        assert!(!state.dirty());
        assert!(state.editable());
        assert!(!state.can_save(), "a clean file has nothing to save");
        assert!(state.set_text("x=2\n".to_owned()));
        assert!(state.dirty());
        assert!(state.can_save());
        let job = state.save_request(false).expect("a save");
        assert_eq!(job.path, "/etc/app.conf");
        assert_eq!(job.text, "x=2\n");
        assert!(job.create_parents, "a running container can have folders made");
        assert!(!job.restart);
        assert_eq!(job.base.as_ref().map(|f| f.text.as_str()), Some("x=1\n"));
        state.save_finished(Ok(()), None);
        assert_eq!(state.status(), Some(&SaveStatus::Saved));
        assert!(!state.dirty());
        assert!(!state.can_save());
    }

    #[test]
    fn a_failed_save_keeps_the_edits_and_the_error_and_can_be_tried_again() {
        let mut state = open_file(true, vec![], "/etc/app.conf", "x=1\n");
        state.set_text("x=2\n".to_owned());
        state.save_request(false).unwrap();
        state.save_finished(Err(FileError::Engine("disk full".into())), None);
        assert_eq!(state.session().last_error, Some(FileError::Engine("disk full".into())));
        assert!(state.dirty());
        assert!(state.status().is_none());
        assert!(state.save_request(false).is_ok(), "the text can be saved again");
    }

    #[test]
    fn save_and_restart_needs_a_running_container_and_reports_the_restart() {
        let mut stopped = open_file(false, vec![], "/etc/app.conf", "x=1\n");
        stopped.set_text("x=2\n".to_owned());
        assert_eq!(stopped.save_request(true).unwrap_err(), ProblemKind::NotEditing);
        let job = stopped.save_request(false).expect("a plain save still works when stopped");
        assert!(!job.create_parents, "a stopped container cannot have folders made");

        let mut running = open_file(true, vec![], "/etc/app.conf", "x=1\n");
        running.set_text("x=2\n".to_owned());
        let job = running.save_request(true).unwrap();
        assert!(job.restart);
        running.save_finished(Ok(()), Some(Ok(())));
        assert_eq!(running.status(), Some(&SaveStatus::Restarted));

        let mut failed = open_file(true, vec![], "/etc/app.conf", "x=1\n");
        failed.set_text("x=3\n".to_owned());
        failed.save_request(true).unwrap();
        failed.save_finished(Ok(()), Some(Err("container is paused".into())));
        assert_eq!(failed.status(), Some(&SaveStatus::RestartFailed("container is paused".into())));
        assert!(!failed.dirty(), "the file is saved even when the restart fails");

        let mut no_write = open_file(true, vec![], "/etc/app.conf", "x=1\n");
        no_write.set_text("x=4\n".to_owned());
        no_write.save_request(true).unwrap();
        no_write.save_finished(Err(FileError::NotFound), Some(Ok(())));
        assert!(no_write.status().is_none(), "no restart is reported when the save failed");
    }

    #[test]
    fn a_read_only_mount_blocks_typing_and_saving() {
        let mounts = vec![mount(MountKind::Bind, "/home/me/conf", "/etc/app", true)];
        let mut state = open_file(true, mounts, "/etc/app/conf", "x=1\n");
        assert!(state.read_only());
        assert!(!state.editable());
        assert!(!state.set_text("x=2\n".to_owned()));
        assert!(!state.can_save());
        assert_eq!(state.save_request(false).unwrap_err(), ProblemKind::NotEditing);

        let volumes = vec![mount(MountKind::Volume, "data", "/data", true)];
        let state = open_file(true, volumes, "/data/a.txt", "a\n");
        assert!(state.read_only(), "a read-only volume refuses writes too");
        assert_eq!(state.persistence(), Some(Persistence::Volume { name: "data".into(), mount_dest: "/data".into() }));
    }

    #[test]
    fn a_missing_file_opens_locked_until_it_is_created_and_then_saves_as_a_new_document() {
        let mut state = ready(false, vec![]);
        state.open("/etc/new.conf").unwrap();
        state.load_finished("/etc/new.conf", Err(FileError::NotFound));
        assert!(state.needs_create());
        assert!(!state.editable(), "the text stays locked until the user creates the file");
        assert!(!state.set_text("hello".to_owned()));
        assert!(!state.can_save());

        assert!(state.create_file());
        assert!(!state.needs_create());
        assert!(state.is_new_document());
        assert!(state.editable());
        assert!(state.can_save(), "a new file can be saved even while it is empty");
        assert!(state.set_text("hello\n".to_owned()));
        assert!(state.can_save());
        let job = state.save_request(false).unwrap();
        assert_eq!(job.base, None, "a new file has no base");
        assert!(!job.create_parents, "the container is stopped, so folders are not made");
        state.save_finished(Ok(()), None);
        assert!(!state.is_new_document());
        assert!(!state.dirty());
    }

    #[test]
    fn an_empty_new_document_can_be_saved_as_it_is() {
        let mut state = ready(true, vec![]);
        state.open("/etc/empty.conf").unwrap();
        state.load_finished("/etc/empty.conf", Err(FileError::NotFound));
        state.create_file();
        assert!(state.can_save(), "creating a file makes an empty one that can be saved");
        let job = state.save_request(false).unwrap();
        assert_eq!(job.text, "");
        assert!(job.create_parents);
    }

    #[test]
    fn a_folder_opened_as_a_file_is_browsed_instead() {
        let mut state = ready(true, vec![]);
        state.open("/srv/data").unwrap();
        state.load_finished("/srv/data", Err(FileError::IsDirectory));
        assert_eq!(state.browse_dir(), "/srv/data");
        assert_eq!(state.open_path(), None);
        assert!(!state.editable());
    }

    #[test]
    fn a_file_that_cannot_be_read_as_text_keeps_its_error_and_opens_nothing() {
        let mut state = ready(true, vec![]);
        state.open("/bin/tool").unwrap();
        state.load_finished("/bin/tool", Err(FileError::Binary));
        assert_eq!(state.session().last_error, Some(FileError::Binary));
        assert!(!state.editable());
        assert!(!state.can_save());
    }

    // ----- unsaved changes -----

    #[test]
    fn leaving_a_file_with_edits_asks_first_and_discarding_goes_on() {
        let mut state = open_file(true, vec![], "/etc/a.conf", "a\n");
        state.set_text("changed\n".to_owned());
        assert_eq!(state.open("/etc/b.conf"), Err(OpenError::Unsaved));
        assert_eq!(state.pending(), Some(&Discard::Open("/etc/b.conf".into())));
        state.cancel_discard();
        assert_eq!(state.pending(), None);
        assert!(state.dirty(), "cancelling keeps the edits");

        assert_eq!(state.open("/etc/b.conf"), Err(OpenError::Unsaved));
        assert_eq!(state.discard_and_continue(), Next::Load(LoadJob { path: "/etc/b.conf".into() }));
        assert!(!state.dirty(), "the edits are gone with the discard");
        assert_eq!(state.open_path(), None, "the new file is still loading");
    }

    #[test]
    fn reload_asks_before_throwing_edits_away_and_refuses_when_nothing_is_open() {
        let mut nothing = ready(true, vec![]);
        assert_eq!(nothing.reload(), Err(OpenError::NothingOpen));

        let mut state = open_file(true, vec![], "/etc/a.conf", "a\n");
        state.set_text("edited\n".to_owned());
        assert_eq!(state.reload(), Err(OpenError::Unsaved));
        assert_eq!(state.pending(), Some(&Discard::Reload("/etc/a.conf".into())));
        assert_eq!(state.discard_and_continue(), Next::Load(LoadJob { path: "/etc/a.conf".into() }));

        let mut clean = open_file(true, vec![], "/etc/a.conf", "a\n");
        assert_eq!(clean.reload(), Ok(LoadJob { path: "/etc/a.conf".into() }));
    }

    #[test]
    fn closing_with_edits_asks_first_and_discarding_closes() {
        let mut state = open_file(true, vec![], "/etc/a.conf", "a\n");
        assert!(state.request_close(), "a clean window closes at once");
        state.set_text("edited\n".to_owned());
        assert!(!state.request_close());
        assert_eq!(state.pending(), Some(&Discard::Close));
        assert_eq!(state.discard_and_continue(), Next::Close);
    }

    #[test]
    fn a_second_load_while_one_runs_is_busy_and_a_stray_result_changes_nothing() {
        let mut state = ready(true, vec![]);
        state.open("/etc/a.conf").unwrap();
        assert_eq!(state.open("/etc/b.conf"), Err(OpenError::Busy));
        assert!(state.busy());
        state.load_finished("/etc/a.conf", Ok(file("a\n")));
        state.load_finished("/etc/a.conf", Ok(file("again\n")));
        assert_eq!(state.session().text, "a\n", "a result nothing asked for is ignored");
    }

    #[test]
    fn a_path_is_read_with_its_dots_resolved_and_a_bad_path_is_refused() {
        let mut state = ready(true, vec![]);
        assert_eq!(state.open("/etc/../etc//hosts").unwrap().path, "/etc/hosts");
        assert_eq!(state.open_path(), None);
        state.load_finished("/etc/hosts", Ok(file("127.0.0.1\n")));
        assert_eq!(ready(true, vec![]).open("etc/hosts"), Err(OpenError::Path(PathProblem::NotAbsolute)));
        assert_eq!(ready(true, vec![]).open("C:\\hosts"), Err(OpenError::Path(PathProblem::DriveLetter)));
    }

    // ----- browsing and listing -----

    #[test]
    fn a_listing_runs_only_for_a_running_container_and_each_folder_once() {
        let mut stopped = ready(false, vec![]);
        assert_eq!(stopped.listing_wanted(), None, "a stopped container cannot be listed");
        stopped.refresh_listing();
        assert_eq!(stopped.listing_wanted(), None);

        let mut state = ready(true, vec![]);
        assert_eq!(state.listing_wanted(), Some("/".to_owned()));
        state.listing_started("/");
        assert!(state.listing_loading());
        assert_eq!(state.listing_wanted(), None, "one listing at a time");
        state.listing_finished("/", Ok(vec![DirEntry { name: "etc".into(), is_dir: true }]));
        assert!(!state.listing_loading());
        assert_eq!(state.listing_wanted(), None, "already listed");
        assert_eq!(state.listing().unwrap().entries.len(), 1);

        state.refresh_listing();
        assert_eq!(state.listing_wanted(), Some("/".to_owned()), "Refresh asks again");
    }

    #[test]
    fn a_failed_listing_keeps_the_last_good_one_and_is_not_asked_for_again_by_itself() {
        let mut state = ready(true, vec![]);
        state.listing_started("/");
        state.listing_finished("/", Ok(vec![DirEntry { name: "a".into(), is_dir: false }]));
        state.enter("nowhere");
        state.listing_started("/nowhere");
        state.listing_finished("/nowhere", Err(FileError::NotFound));
        assert_eq!(state.listing_error(), Some(&FileError::NotFound));
        assert_eq!(state.listing().unwrap().dir, "/", "the last good listing is kept");
        assert_eq!(state.listing_wanted(), None, "the failed folder is not retried until asked");
        state.go_up();
        assert_eq!(state.listing_wanted(), Some("/".to_owned()), "moving to a folder lists it again");
    }

    #[test]
    fn a_listing_for_a_folder_the_user_has_left_is_dropped() {
        let mut state = ready(true, vec![]);
        state.enter("etc");
        state.listing_started("/etc");
        state.go_up();
        state.listing_finished("/etc", Ok(vec![DirEntry { name: "hosts".into(), is_dir: false }]));
        assert!(state.listing().is_none(), "the result for /etc is not shown from /");
        assert_eq!(state.listing_wanted(), Some("/".to_owned()));
    }

    #[test]
    fn folders_are_entered_and_left_and_a_typed_folder_is_read_with_its_dots_resolved() {
        let mut state = ready(true, vec![]);
        state.enter("etc");
        assert_eq!(state.browse_dir(), "/etc");
        state.enter("nginx");
        assert_eq!(state.browse_dir(), "/etc/nginx");
        state.go_up();
        assert_eq!(state.browse_dir(), "/etc");
        state.go_up();
        state.go_up();
        assert_eq!(state.browse_dir(), "/", "the root stays the root");
        assert!(state.go_to("/var/../srv/"));
        assert_eq!(state.browse_dir(), "/srv");
        assert!(!state.go_to("relative"));
    }

    #[test]
    fn the_container_working_directory_is_where_a_new_editor_starts_browsing() {
        let mut state = FileEditorState::new(ID, "web");
        state.set_context(EditorContext { working_dir: "/usr/share/nginx".into(), ..EditorContext::default() });
        assert_eq!(state.browse_dir(), "/usr/share/nginx");
        let mut opened = FileEditorState::new(ID, "web");
        opened.open("/etc/a.conf").unwrap();
        opened.load_finished("/etc/a.conf", Ok(file("a\n")));
        opened.set_context(EditorContext { working_dir: "/usr/share/nginx".into(), ..EditorContext::default() });
        assert_eq!(opened.browse_dir(), "/etc", "an open file's folder wins");
    }

    // ----- symbolic links -----

    #[test]
    fn a_link_to_a_file_is_followed_and_the_target_opens() {
        let mut state = ready(true, vec![]);
        state.open("/etc/link.conf").unwrap();
        state.load_finished("/etc/link.conf", Err(FileError::IsSymlink { target: "../real.conf".into() }));
        assert!(matches!(state.session().last_error, Some(FileError::IsSymlink { .. })));
        let job = state.follow_started("/etc/link.conf", FollowFor::File).expect("a follow");
        assert!(state.busy());
        assert_eq!(state.follow_started("/etc/link.conf", FollowFor::File), None, "one follow at a time");
        assert_eq!(
            state.follow_finished(job, Ok("/real.conf".into())),
            Next::Load(LoadJob { path: "/real.conf".into() })
        );
        assert!(state.busy(), "the target is loading now");
        assert_eq!(state.open_path(), None);
    }

    #[test]
    fn a_link_that_cannot_be_followed_keeps_its_error_on_the_banner() {
        let mut state = ready(true, vec![]);
        state.open("/etc/link.conf").unwrap();
        state.load_finished("/etc/link.conf", Err(FileError::IsSymlink { target: "/gone".into() }));
        let job = state.follow_started("/etc/link.conf", FollowFor::File).unwrap();
        assert_eq!(state.follow_finished(job, Err(FileError::NotFound)), Next::Nothing);
        assert_eq!(state.session().last_error, Some(FileError::NotFound));
    }

    #[test]
    fn a_link_to_a_folder_in_the_listing_moves_the_listing() {
        let mut state = ready(true, vec![]);
        state.listing_started("/");
        state.listing_finished("/", Err(FileError::IsSymlink { target: "/srv".into() }));
        let job = state.follow_started("/", FollowFor::Dir).unwrap();
        assert_eq!(state.follow_finished(job, Ok("/srv".into())), Next::Nothing);
        assert_eq!(state.browse_dir(), "/srv");
        assert_eq!(state.listing_wanted(), Some("/srv".to_owned()));
    }

    // ----- keeping a file as a config file -----

    #[test]
    fn a_layer_file_is_proposed_under_srv_myvm_by_container_and_file_name() {
        let mut state = open_file(true, vec![], "/etc/nginx/nginx.conf", "events {}\n");
        assert_eq!(state.config_block(), None);
        state.config_open().unwrap();
        let dialog = state.config_dialog().unwrap();
        assert_eq!(dialog.proposed, "/srv/myvm/web/nginx.conf");
        assert_eq!(dialog.text, "/srv/myvm/web/nginx.conf");
        assert_eq!(dialog.container_path, "/etc/nginx/nginx.conf");
        assert_eq!(state.config_problem(), None);
    }

    #[test]
    fn a_name_another_container_binds_gets_a_number_before_its_extension() {
        let mut state = ready(true, vec![]);
        state.set_context(EditorContext {
            running: true,
            dock_running: true,
            dock_has_srv_mount: true,
            srv_in_use: vec!["/srv/myvm/web/nginx.conf".into(), "/srv/myvm/web/nginx-2.conf".into()],
            ..EditorContext::default()
        });
        state.open("/etc/nginx/nginx.conf").unwrap();
        state.load_finished("/etc/nginx/nginx.conf", Ok(file("events {}\n")));
        state.config_open().unwrap();
        assert_eq!(state.config_dialog().unwrap().proposed, "/srv/myvm/web/nginx-3.conf");
        // A name the user types over a taken one is refused, but the rest of the path is fine.
        assert!(state.config_set_text("/srv/myvm/web/nginx.conf"));
        assert_eq!(state.config_problem(), Some(ConfigPathProblem::Taken));
        assert!(state.config_set_text("/srv/myvm/web/mine.conf"));
        assert_eq!(state.config_problem(), None);
    }

    #[test]
    fn each_reason_the_copy_is_unavailable_is_named() {
        // Not read yet.
        let mut unread = FileEditorState::new(ID, "web");
        assert_eq!(unread.config_block(), Some(ConfigBlock::NotRead));
        assert_eq!(unread.config_open(), Err(ConfigBlock::NotRead));
        // No file open.
        assert_eq!(ready(true, vec![]).config_block(), Some(ConfigBlock::NoFile));
        // A new document not saved.
        let mut new_doc = ready(true, vec![]);
        new_doc.open("/etc/new.conf").unwrap();
        new_doc.load_finished("/etc/new.conf", Err(FileError::NotFound));
        assert_eq!(new_doc.config_block(), Some(ConfigBlock::NewDocument));
        // Unsaved edits.
        let mut dirty = open_file(true, vec![], "/etc/a.conf", "a\n");
        dirty.set_text("b\n".to_owned());
        assert_eq!(dirty.config_block(), Some(ConfigBlock::Unsaved));
        // In a volume.
        let volume = open_file(true, vec![mount(MountKind::Volume, "data", "/etc", false)], "/etc/a.conf", "a\n");
        assert_eq!(volume.config_block(), Some(ConfigBlock::InVolume));
        // Already a /srv/myvm bind.
        let bound = open_file(true, vec![mount(MountKind::Bind, "/srv/myvm/web/a.conf", "/etc/a.conf", false)], "/etc/a.conf", "a\n");
        assert_eq!(bound.config_block(), Some(ConfigBlock::AlreadyInSrv));
        // A bind from another folder is eligible.
        let other = open_file(true, vec![mount(MountKind::Bind, "/home/me/a", "/etc", false)], "/etc/a.conf", "a\n");
        assert_eq!(other.config_block(), None);
        // The dock stopped, or without the /srv/myvm bind.
        let mut stopped_dock = FileEditorState::new(ID, "web");
        stopped_dock.set_context(EditorContext { running: true, dock_running: false, ..EditorContext::default() });
        stopped_dock.open("/etc/a.conf").unwrap();
        stopped_dock.load_finished("/etc/a.conf", Ok(file("a\n")));
        assert_eq!(stopped_dock.config_block(), Some(ConfigBlock::DockStopped));
        let mut no_mount = FileEditorState::new(ID, "web");
        no_mount.set_context(EditorContext { running: true, dock_running: true, ..EditorContext::default() });
        no_mount.open("/etc/a.conf").unwrap();
        no_mount.load_finished("/etc/a.conf", Ok(file("a\n")));
        assert_eq!(no_mount.config_block(), Some(ConfigBlock::DockWithoutSrvMount));
        // A name that cannot be a folder.
        let mut short = FileEditorState::new("a", "a");
        short.set_context(EditorContext { running: true, dock_running: true, dock_has_srv_mount: true, ..EditorContext::default() });
        short.open("/etc/a.conf").unwrap();
        short.load_finished("/etc/a.conf", Ok(file("a\n")));
        assert_eq!(short.config_block(), Some(ConfigBlock::BadContainerName));
    }

    #[test]
    fn the_config_name_must_be_a_file_under_srv_myvm_and_not_taken() {
        let mut state = open_file(true, vec![], "/etc/a.conf", "a\n");
        state.config_open().unwrap();
        assert!(state.config_set_text("/srv/myvm/web/a.conf/"));
        assert_eq!(state.config_problem(), Some(ConfigPathProblem::Path(PathProblem::TrailingSlash)));
        assert!(state.config_set_text("/etc/a.conf"));
        assert_eq!(state.config_problem(), Some(ConfigPathProblem::Path(PathProblem::OutsideSrvMyvm)));
        assert!(state.config_set_text("/srv/myvm"));
        assert_eq!(state.config_problem(), Some(ConfigPathProblem::Path(PathProblem::OutsideSrvMyvm)));
        assert!(state.config_set_text("/srv/myvm/web/../web/a.conf"));
        assert_eq!(state.config_problem(), Some(ConfigPathProblem::Path(PathProblem::ParentRef)));
        assert_eq!(state.config_start().unwrap_err(), ConfigPathProblem::Path(PathProblem::ParentRef));
        assert!(state.config_dialog().is_some_and(|d| !d.busy), "a refused name starts nothing");
    }

    #[test]
    fn a_copy_that_succeeds_closes_the_dialog_and_names_the_bind() {
        let mut state = open_file(true, vec![], "/etc/nginx/nginx.conf", "events {}\n");
        state.config_open().unwrap();
        let job = state.config_start().unwrap();
        assert_eq!(job, ConfigJob { source: "/etc/nginx/nginx.conf".into(), dest: "/srv/myvm/web/nginx.conf".into() });
        assert!(state.busy());
        assert!(!state.config_set_text("/srv/myvm/web/other.conf"), "the name is locked while the copy runs");
        assert!(!state.config_close(), "the dialog cannot close while the copy runs");
        assert_eq!(
            state.config_finished(Ok(())),
            Some(ConfigBound { source: "/srv/myvm/web/nginx.conf".into(), target: "/etc/nginx/nginx.conf".into() })
        );
        assert!(state.config_dialog().is_none());
        assert!(!state.busy());
    }

    #[test]
    fn a_copy_that_fails_keeps_the_dialog_open_with_its_error() {
        let mut state = open_file(true, vec![], "/etc/nginx/nginx.conf", "events {}\n");
        state.config_open().unwrap();
        state.config_start().unwrap();
        assert_eq!(state.config_finished(Err(FileError::AlreadyExists)), None);
        let dialog = state.config_dialog().expect("still open");
        assert!(!dialog.busy);
        assert_eq!(dialog.failure, Some(FileError::AlreadyExists));
        assert!(state.config_set_text("/srv/myvm/web/nginx-2.conf"), "the name can be changed and tried again");
        assert_eq!(state.config_dialog().unwrap().failure, None, "editing clears the old failure");
        assert!(state.config_close());
    }
}
