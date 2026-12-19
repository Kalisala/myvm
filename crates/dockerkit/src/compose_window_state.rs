//! The pure state of the compose window (doc section 3.9, phase 2b slice D1): the project list, the file editor's dirty
//! tracking, the active override list, the merged preview, the status refresh, and the rules for which actions may run.
//! It makes no engine calls and draws nothing, so the window (slice D2) and the tests share one set of rules. Problems are
//! typed ([`ProblemKind`]); the window words them.
//!
//! The files an action runs with are the saved ones: `run_files` is the active list as last saved, so an unsaved change to
//! the list never reaches the command. Up and Config need every edit saved, unless the user chose to run the saved files
//! ([`ComposeWindowState::choose_saved_files`]).
//!
//! Slice D2 adds what the window needs beyond that: the storage read (the dock must run, and `/srv/myvm` must be there),
//! the status dots of every project, the Up options, the save and settings bookkeeping, the two-step delete, the name
//! checks, the service rows with their port links, and the template pickers. Still no engine calls here; the window
//! runs them and reports each result.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::common::DOCK_CONTAINER;
use crate::compose::{
    ComposeAction, ComposeError, ComposeLine, ComposePhase, ComposeProblem, ComposeProject, ComposeSession, ComposeTemplate,
    ENV_FILE, LintIssue, MAIN_FILE, MergedPreview, ProjectEntry, ProjectError, ProjectFile, ProjectSummary, PullPolicy,
    Recreate, RunOutcome, ServiceStatus, lint_yaml, list_projects, summarize, templates, unique_project_name,
    valid_override_name, valid_project_name,
};
use crate::files::FileEngine;

/// How long a status refresh waits before the next one.
pub const STATUS_PERIOD: Duration = Duration::from_secs(5);
/// How long the status dots of every project stay as they are before they are read again.
pub const DOTS_PERIOD: Duration = Duration::from_secs(30);
/// The folder that the dock binds from the engine. Without it, projects would be written into the container's own
/// filesystem, so the window refuses to save.
pub const SRV_MOUNT: &str = "/srv/myvm";
/// How many lines of `logs` the window asks for.
pub const LOG_TAIL: u32 = 200;
/// The first line of the `.env` file a new project or an add-on gets.
pub const ENV_TEMPLATE: &str = "# Values for compose.yaml, read as ${NAME}. Keep secrets out of version control.\n";
/// The main file of an empty project: no services yet, and a comment that shows how to add some.
const EMPTY_MAIN: &str = "# Add services here, for example:\n# services:\n#   web:\n#     image: nginx:alpine\nservices: {}\n";
/// The text of a blank override file.
const BLANK_OVERRIDE: &str = "# Settings here are applied after compose.yaml. Add services or changes below.\n";
/// The id of the empty project template.
pub const EMPTY_PROJECT_ID: &str = "empty";
/// The id of the blank override template.
pub const BLANK_OVERRIDE_ID: &str = "override-blank";

/// One file in the editor. `saved` is the text on disk; the file is dirty when `text` differs from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditFile {
    pub name: String,
    pub saved: String,
    pub text: String,
}

impl EditFile {
    pub fn dirty(&self) -> bool {
        self.text != self.saved
    }
}

/// Why an action or a preview may not run now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemKind {
    /// No project is selected.
    NoProject,
    /// The dock is not running.
    DockNotRunning,
    /// The dock runs, but its projects storage (`/srv/myvm`) is not there or could not be read.
    StorageUnavailable,
    /// Another action or a delete is running.
    Busy,
    /// The project folder has no `compose.yaml`.
    Broken,
    /// There are edits or list changes that are not saved, and the action needs the saved files.
    Unsaved,
    /// A `down --volumes` needs the user to confirm first.
    NotConfirmed,
}

/// The merged preview's state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PreviewState {
    #[default]
    Idle,
    /// A `config` is running.
    Loading,
    Ready(MergedPreview),
    Problem(ComposeProblem),
}

/// Why the projects cannot be listed or used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageReason {
    /// The dock container is not running. Nothing can run in it, and the body stays off.
    DockStopped,
    /// The dock runs, but `/srv/myvm` is not a folder in it.
    NoSrvMount,
    /// The dock runs, but the projects folder could not be read. The text is the engine's or the storage's.
    Unavailable(ProjectError),
}

/// Read the project list: the dock must run, `/srv/myvm` must be a folder in it, and then the projects folder is listed
/// (a missing projects folder is an empty list).
pub fn load_storage(engine: &dyn FileEngine) -> Result<Vec<ProjectEntry>, StorageReason> {
    match engine.state(DOCK_CONTAINER) {
        Ok(state) if state == "running" => {}
        Ok(_) => return Err(StorageReason::DockStopped),
        Err(message) => return Err(StorageReason::Unavailable(ProjectError::Engine(message))),
    }
    match engine.stat(DOCK_CONTAINER, SRV_MOUNT) {
        Ok(Some(stat)) if stat.is_dir => {}
        Ok(_) => return Err(StorageReason::NoSrvMount),
        Err(message) => return Err(StorageReason::Unavailable(ProjectError::Engine(message))),
    }
    list_projects(engine).map_err(StorageReason::Unavailable)
}

/// The colour of a project's status dot: grey for none running, amber for some, green for all, red when a service has
/// exited or is unhealthy. `Unknown` before a status was read (or after a read failed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusTone {
    #[default]
    Unknown,
    /// No service runs.
    Stopped,
    /// Some services run and some do not.
    Partial,
    /// Every service runs.
    Running,
    /// A service has exited, or is unhealthy.
    Problem,
}

/// The status tone of a project from its services. A project with no services is stopped.
pub fn tone_of(services: &[ServiceStatus]) -> StatusTone {
    if services.is_empty() {
        return StatusTone::Stopped;
    }
    let summary = summarize(services);
    if summary.unhealthy > 0 || summary.any_exited {
        StatusTone::Problem
    } else if summary.all_running {
        StatusTone::Running
    } else if summary.running > 0 {
        StatusTone::Partial
    } else {
        StatusTone::Stopped
    }
}

/// The Up button's options. `build`, a pull policy, `--force-recreate` and `--remove-orphans`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpOptions {
    pub build: bool,
    pub pull: PullPolicy,
    pub force_recreate: bool,
    pub remove_orphans: bool,
}

impl Default for UpOptions {
    fn default() -> Self {
        Self { build: false, pull: PullPolicy::Missing, force_recreate: false, remove_orphans: false }
    }
}

impl UpOptions {
    /// The Up action these options give.
    pub fn action(&self) -> ComposeAction {
        ComposeAction::Up {
            build: self.build,
            pull: self.pull,
            recreate: if self.force_recreate { Recreate::Force } else { Recreate::Auto },
            remove_orphans: self.remove_orphans,
        }
    }
}

/// Why a new project name is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectNameProblem {
    /// Not a valid project name.
    Invalid,
    /// A project with that name exists.
    Taken,
}

/// Why a new override file name is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileNameProblem {
    /// Not an override file name (`*.yml` or `*.yaml`, not `compose.yaml`).
    Invalid,
    /// A file with that name is in the project already.
    Taken,
}

/// The steps of a delete. Stopping the containers is a `down` (volumes kept); removing the files is `rm` as root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeletePhase {
    /// The `down` runs.
    Stopping,
    /// The `down` finished; the folder is removed next.
    RemovingFiles,
    /// A step failed. Nothing after it ran.
    Failed(DeleteFailure),
    /// The project folder is gone.
    Deleted,
}

/// Which step of a delete failed, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteFailure {
    /// The `down` failed or was cancelled. The folder was not touched.
    Stop(ComposeError),
    /// The folder could not be removed. The containers were already stopped.
    Files(ProjectError),
}

/// The delete of one project, while it runs and after it ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deleting {
    pub project: String,
    pub phase: DeletePhase,
}

/// A service's published port as the window links it. `text` is the engine's text. `url` is set when the port is published
/// where the host can reach it (any address, or localhost), so the link opens `http://localhost:<port>/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortLink {
    pub text: String,
    pub url: Option<String>,
}

/// One row of the services table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceRow {
    pub service: String,
    pub name: String,
    pub state: String,
    pub health: String,
    pub image: String,
    pub ports: Vec<PortLink>,
}

/// The order key of a file in the editor: the main file first, the environment file last, overrides between by name.
fn file_rank(name: &str) -> u8 {
    if name == MAIN_FILE {
        0
    } else if name == ENV_FILE {
        2
    } else {
        1
    }
}

/// The compose window's state for one open project.
#[derive(Debug, Clone, Default)]
pub struct ComposeWindowState {
    projects: Vec<ProjectEntry>,
    selected: Option<String>,
    broken: bool,
    files: Vec<EditFile>,
    selected_file: Option<String>,
    active: Vec<String>,
    saved_active: Vec<String>,
    dock_running: bool,
    session: ComposeSession,
    preview: PreviewState,
    services: Option<Vec<ServiceStatus>>,
    status_error: Option<ComposeError>,
    status_in_flight: bool,
    last_status: Option<Instant>,
    volumes_confirmed: bool,
    saved_only: bool,
    /// Why the projects cannot be used, when the dock runs but its storage does not.
    storage_problem: Option<StorageReason>,
    last_storage: Option<Instant>,
    storage_in_flight: bool,
    /// The status dot of each project, as last read.
    tones: BTreeMap<String, StatusTone>,
    dots_in_flight: bool,
    last_dots: Option<Instant>,
    up: UpOptions,
    deleting: Option<Deleting>,
}

impl ComposeWindowState {
    pub fn new() -> Self {
        Self::default()
    }

    // -- projects and the dock ----------------------------------------------------------------

    /// Replace the project list. A selected project that is no longer listed is deselected.
    pub fn set_projects(&mut self, projects: Vec<ProjectEntry>) {
        let still_listed = self.selected.as_ref().is_some_and(|name| projects.iter().any(|p| &p.name == name));
        self.projects = projects;
        if !still_listed {
            self.deselect();
        }
    }

    pub fn projects(&self) -> &[ProjectEntry] {
        &self.projects
    }

    pub fn set_dock_running(&mut self, running: bool) {
        self.dock_running = running;
    }

    pub fn dock_running(&self) -> bool {
        self.dock_running
    }

    // -- the selected project -----------------------------------------------------------------

    /// Show `project`: its files (saved as they are), its active list, and no preview or status.
    pub fn open(&mut self, project: ComposeProject) {
        self.deselect();
        self.selected = Some(project.name);
        let mut files: Vec<EditFile> = project
            .files
            .into_iter()
            .map(|file| EditFile { name: file.name, saved: file.text.clone(), text: file.text })
            .collect();
        if let Some(env) = project.env {
            files.push(EditFile { name: ENV_FILE.to_owned(), saved: env.clone(), text: env });
        }
        self.files = files;
        self.sort_files();
        self.selected_file = Some(MAIN_FILE.to_owned());
        self.active = project.active_overrides.clone();
        self.saved_active = project.active_overrides;
    }

    /// Show project `name` as broken (no `compose.yaml`). Nothing can run in it.
    pub fn mark_broken(&mut self, name: &str) {
        self.deselect();
        self.selected = Some(name.to_owned());
        self.broken = true;
    }

    /// Clear the selection and everything that belongs to it.
    pub fn deselect(&mut self) {
        self.selected = None;
        self.broken = false;
        self.files.clear();
        self.selected_file = None;
        self.active.clear();
        self.saved_active.clear();
        self.preview = PreviewState::Idle;
        self.services = None;
        self.status_error = None;
        self.status_in_flight = false;
        self.last_status = None;
        self.volumes_confirmed = false;
        self.saved_only = false;
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    pub fn is_broken(&self) -> bool {
        self.broken
    }

    fn sort_files(&mut self) {
        self.files.sort_by(|a, b| file_rank(&a.name).cmp(&file_rank(&b.name)).then_with(|| a.name.cmp(&b.name)));
    }

    /// Any change to what a run would use: the preview is stale and "run with saved files" no longer applies.
    fn inputs_changed(&mut self) {
        self.preview = PreviewState::Idle;
        self.saved_only = false;
    }

    // -- files --------------------------------------------------------------------------------

    /// The files in editor order: the main file, the overrides by name, then `.env`.
    pub fn files(&self) -> &[EditFile] {
        &self.files
    }

    pub fn file(&self, name: &str) -> Option<&EditFile> {
        self.files.iter().find(|f| f.name == name)
    }

    pub fn selected_file(&self) -> Option<&str> {
        self.selected_file.as_deref()
    }

    /// Show `name` in the editor. Returns false when there is no such file.
    pub fn select_file(&mut self, name: &str) -> bool {
        if self.file(name).is_some() {
            self.selected_file = Some(name.to_owned());
            true
        } else {
            false
        }
    }

    /// Replace a file's text. Returns false when there is no such file.
    pub fn edit_file(&mut self, name: &str, text: String) -> bool {
        let Some(file) = self.files.iter_mut().find(|f| f.name == name) else {
            return false;
        };
        if file.text != text {
            file.text = text;
            self.inputs_changed();
        }
        true
    }

    pub fn dirty(&self, name: &str) -> bool {
        self.file(name).is_some_and(EditFile::dirty)
    }

    /// Whether any file or the active list differs from what is saved.
    pub fn any_unsaved(&self) -> bool {
        self.files.iter().any(EditFile::dirty) || self.settings_dirty()
    }

    /// Record that file `name` was saved with its current text. Returns false when there is no such file.
    pub fn mark_saved(&mut self, name: &str) -> bool {
        match self.files.iter_mut().find(|f| f.name == name) {
            Some(file) => {
                file.saved = file.text.clone();
                true
            }
            None => false,
        }
    }

    /// Record a file that was created with `text` on disk. Accepted: an override name, or `.env`, that is not in the
    /// editor yet. The new override is not active until the list is saved.
    pub fn file_added(&mut self, name: &str, text: String) -> bool {
        let allowed = name == ENV_FILE || valid_override_name(name);
        if !allowed || self.file(name).is_some() {
            return false;
        }
        self.files.push(EditFile { name: name.to_owned(), saved: text.clone(), text });
        self.sort_files();
        self.inputs_changed();
        true
    }

    /// Record that file `name` was deleted. The main file cannot be removed; an override also leaves the active list.
    pub fn file_deleted(&mut self, name: &str) -> bool {
        if name == MAIN_FILE || self.file(name).is_none() {
            return false;
        }
        self.files.retain(|f| f.name != name);
        self.active.retain(|a| a != name);
        self.saved_active.retain(|a| a != name);
        if self.selected_file.as_deref() == Some(name) {
            self.selected_file = Some(MAIN_FILE.to_owned());
        }
        self.inputs_changed();
        true
    }

    // -- the active override list -------------------------------------------------------------

    /// Whether `name` is an override file in the editor.
    fn is_override_file(&self, name: &str) -> bool {
        valid_override_name(name) && self.file(name).is_some()
    }

    /// The active overrides, in the order they are applied (not including the main file).
    pub fn active_overrides(&self) -> &[String] {
        &self.active
    }

    /// The active list as last saved: the files a run uses.
    pub fn saved_active(&self) -> &[String] {
        &self.saved_active
    }

    /// The override files a run uses, which are the saved ones. [`crate::compose::run_action`] takes these.
    pub fn run_files(&self) -> &[String] {
        &self.saved_active
    }

    /// The main file, then the active overrides in order: the order compose applies them.
    pub fn file_order(&self) -> Vec<String> {
        let mut order = vec![MAIN_FILE.to_owned()];
        order.extend(self.active.iter().cloned());
        order
    }

    /// Whether `name` is applied: the main file always is.
    pub fn is_active(&self, name: &str) -> bool {
        name == MAIN_FILE || self.active.iter().any(|a| a == name)
    }

    /// Turn an override on (appended to the end) or off. The main file is always active, and `.env` and unknown names
    /// cannot be switched. Returns whether the list changed.
    pub fn set_active(&mut self, name: &str, on: bool) -> bool {
        if !self.is_override_file(name) {
            return false;
        }
        let position = self.active.iter().position(|a| a == name);
        match (on, position) {
            (true, None) => self.active.push(name.to_owned()),
            (false, Some(index)) => {
                self.active.remove(index);
            }
            _ => return false,
        }
        self.inputs_changed();
        true
    }

    /// Move an active override one place earlier. Returns false for an inactive file or one already first.
    pub fn reorder_up(&mut self, name: &str) -> bool {
        match self.active.iter().position(|a| a == name) {
            Some(index) if index > 0 => {
                self.active.swap(index - 1, index);
                self.inputs_changed();
                true
            }
            _ => false,
        }
    }

    /// Move an active override one place later. Returns false for an inactive file or one already last.
    pub fn reorder_down(&mut self, name: &str) -> bool {
        match self.active.iter().position(|a| a == name) {
            Some(index) if index + 1 < self.active.len() => {
                self.active.swap(index, index + 1);
                self.inputs_changed();
                true
            }
            _ => false,
        }
    }

    /// Whether the active list differs from the saved one.
    pub fn settings_dirty(&self) -> bool {
        self.active != self.saved_active
    }

    /// Record that the active list was saved.
    pub fn mark_settings_saved(&mut self) {
        self.saved_active = self.active.clone();
    }

    // -- choices ------------------------------------------------------------------------------

    /// The user chose to run the saved files although some edits are not saved. Any later change clears the choice.
    pub fn choose_saved_files(&mut self) {
        self.saved_only = true;
    }

    pub fn saved_files_chosen(&self) -> bool {
        self.saved_only
    }

    /// Answer the "delete volumes too?" question. `down --volumes` runs only after a yes.
    pub fn confirm_down_volumes(&mut self, yes: bool) {
        self.volumes_confirmed = yes;
    }

    pub fn down_volumes_confirmed(&self) -> bool {
        self.volumes_confirmed
    }

    // -- the preview --------------------------------------------------------------------------

    pub fn preview(&self) -> &PreviewState {
        &self.preview
    }

    /// Start the merged preview. Uses the same rules as Up, so unsaved edits block it.
    pub fn begin_preview(&mut self) -> Result<(), ProblemKind> {
        self.can_run(&ComposeAction::Config { quiet: false })?;
        self.preview = PreviewState::Loading;
        Ok(())
    }

    /// The preview finished. Only a preview that is still loading takes the result: an edit in the meantime makes the
    /// result stale. Returns whether it was taken.
    pub fn preview_finished(&mut self, result: Result<MergedPreview, ComposeProblem>) -> bool {
        if self.preview != PreviewState::Loading {
            return false;
        }
        self.preview = match result {
            Ok(preview) => PreviewState::Ready(preview),
            Err(problem) => PreviewState::Problem(problem),
        };
        true
    }

    // -- actions ------------------------------------------------------------------------------

    pub fn session(&self) -> &ComposeSession {
        &self.session
    }

    /// Whether an action is running.
    pub fn busy(&self) -> bool {
        self.session.is_running()
    }

    /// Whether `action` may run now, and if not, why. Every action needs a selected project, a running dock, no other
    /// action running and a project with `compose.yaml`. Up and Config also need the saved files (unless the user chose
    /// them), and `down --volumes` needs a confirmation.
    pub fn can_run(&self, action: &ComposeAction) -> Result<(), ProblemKind> {
        if self.selected.is_none() {
            return Err(ProblemKind::NoProject);
        }
        if !self.dock_running {
            return Err(ProblemKind::DockNotRunning);
        }
        if self.storage_problem.is_some() {
            return Err(ProblemKind::StorageUnavailable);
        }
        if self.busy_or_deleting() {
            return Err(ProblemKind::Busy);
        }
        if self.broken {
            return Err(ProblemKind::Broken);
        }
        match action {
            ComposeAction::Up { .. } | ComposeAction::Config { .. } if self.any_unsaved() && !self.saved_only => {
                Err(ProblemKind::Unsaved)
            }
            ComposeAction::Down { volumes: true, .. } if !self.volumes_confirmed => Err(ProblemKind::NotConfirmed),
            _ => Ok(()),
        }
    }

    /// Start `action`. Returns the problem when it may not run. A confirmed `down --volumes` is used up by the start.
    pub fn begin_action(&mut self, action: ComposeAction) -> Result<(), ProblemKind> {
        self.can_run(&action)?;
        if !self.session.start(action) {
            return Err(ProblemKind::Busy);
        }
        if matches!(action, ComposeAction::Down { volumes: true, .. }) {
            self.volumes_confirmed = false;
        }
        Ok(())
    }

    /// Add an output line of the running action.
    pub fn action_line(&mut self, line: ComposeLine) {
        self.session.line(line);
    }

    /// The action ended. The next status refresh is due at once, since the action may have changed the containers.
    pub fn action_finished(&mut self, result: Result<RunOutcome, ComposeError>) {
        let failure = result.as_ref().err().cloned();
        if self.session.finished(result) {
            self.last_status = None;
            self.last_dots = None;
            // A delete's `down` ends here: a clean stop moves on to the folder, anything else ends the delete.
            if let Some(deleting) = self.deleting.as_mut().filter(|d| d.phase == DeletePhase::Stopping) {
                deleting.phase = match failure {
                    None => DeletePhase::RemovingFiles,
                    Some(error) => DeletePhase::Failed(DeleteFailure::Stop(error)),
                };
            }
        }
    }

    /// The action's phase, for the window's buttons and text.
    pub fn action_phase(&self) -> &ComposePhase {
        self.session.phase()
    }

    // -- status -------------------------------------------------------------------------------

    /// The services as last read, or `None` before the first read.
    pub fn services(&self) -> Option<&[ServiceStatus]> {
        self.services.as_deref()
    }

    /// The counts for the selected project, once the services are known.
    pub fn summary(&self) -> Option<ProjectSummary> {
        self.services.as_deref().map(summarize)
    }

    /// The last status refresh's error, if it failed.
    pub fn status_error(&self) -> Option<&ComposeError> {
        self.status_error.as_ref()
    }

    /// Whether a status refresh is due at `now`: none is in flight, the status can be read (the same rules as `ps`), and
    /// the last one started at least [`STATUS_PERIOD`] ago.
    pub fn status_due(&self, now: Instant) -> bool {
        if self.status_in_flight || self.can_run(&ComposeAction::Ps).is_err() {
            return false;
        }
        self.last_status.is_none_or(|last| now.saturating_duration_since(last) >= STATUS_PERIOD)
    }

    /// Start a status refresh if one is due. Returns whether it started.
    pub fn status_started(&mut self, now: Instant) -> bool {
        if !self.status_due(now) {
            return false;
        }
        self.status_in_flight = true;
        self.last_status = Some(now);
        true
    }

    /// A status refresh finished for `project`. A result for a project that is no longer selected is dropped. Returns
    /// whether it was applied.
    pub fn status_finished(&mut self, project: &str, result: Result<Vec<ServiceStatus>, ComposeError>) -> bool {
        self.status_in_flight = false;
        if self.selected.as_deref() != Some(project) {
            return false;
        }
        match result {
            Ok(services) => {
                self.tones.insert(project.to_owned(), tone_of(&services));
                self.services = Some(services);
                self.status_error = None;
            }
            Err(error) => {
                self.services = None;
                self.status_error = Some(error);
            }
        }
        true
    }
}

impl ComposeWindowState {
    // -- storage and the dock -----------------------------------------------------------------

    /// Whether the dock runs and `/srv/myvm` is there: what every compose action and every save needs.
    pub fn dock_ready(&self) -> bool {
        self.dock_running && self.storage_problem.is_none()
    }

    /// Why the storage cannot be used, when the dock runs but `/srv/myvm` is missing or unreadable.
    pub fn storage_problem(&self) -> Option<&StorageReason> {
        self.storage_problem.as_ref()
    }

    /// Record a storage read. A stopped dock keeps the selection (its files stay in the editor), and the body stays off
    /// until the dock runs again.
    pub fn set_storage(&mut self, result: Result<Vec<ProjectEntry>, StorageReason>) {
        match result {
            Ok(projects) => {
                self.dock_running = true;
                self.storage_problem = None;
                self.set_projects(projects);
            }
            Err(StorageReason::DockStopped) => {
                self.dock_running = false;
                self.storage_problem = None;
            }
            Err(reason) => {
                self.dock_running = true;
                self.storage_problem = Some(reason);
            }
        }
        self.request_dots_refresh();
    }

    /// Whether a storage read is due: none is in flight, and either none was started, or the dock is not ready and the
    /// last read is at least [`STATUS_PERIOD`] old (so a stopped dock is noticed when it starts).
    pub fn storage_due(&self, now: Instant) -> bool {
        if self.storage_in_flight {
            return false;
        }
        match self.last_storage {
            None => true,
            Some(last) => !self.dock_ready() && now.saturating_duration_since(last) >= STATUS_PERIOD,
        }
    }

    /// Start a storage read if one is due. Returns whether it started.
    pub fn storage_started(&mut self, now: Instant) -> bool {
        if !self.storage_due(now) {
            return false;
        }
        self.storage_in_flight = true;
        self.last_storage = Some(now);
        true
    }

    pub fn storage_in_flight(&self) -> bool {
        self.storage_in_flight
    }

    /// Read the storage again at the next chance: after a create or a delete, or at Refresh.
    pub fn request_storage_refresh(&mut self) {
        self.last_storage = None;
    }

    /// A storage read finished.
    pub fn storage_finished(&mut self, result: Result<Vec<ProjectEntry>, StorageReason>) {
        self.storage_in_flight = false;
        self.set_storage(result);
    }

    // -- the status dots ----------------------------------------------------------------------

    /// The status tone of project `project`, or `Unknown` before a read.
    pub fn tone(&self, project: &str) -> StatusTone {
        self.tones.get(project).copied().unwrap_or_default()
    }

    /// Whether the status dots are due: none is in flight, the dock is ready and nothing runs, there is a project that is
    /// not broken, and the last read is at least [`DOTS_PERIOD`] old (or none was started).
    pub fn dots_due(&self, now: Instant) -> bool {
        !self.dots_in_flight
            && self.dock_ready()
            && !self.busy_or_deleting()
            && self.projects.iter().any(|p| !p.broken)
            && self.last_dots.is_none_or(|last| now.saturating_duration_since(last) >= DOTS_PERIOD)
    }

    /// Start the status reads of every project that is not broken. Returns the names to read, or `None` when not due.
    pub fn dots_started(&mut self, now: Instant) -> Option<Vec<String>> {
        if !self.dots_due(now) {
            return None;
        }
        self.dots_in_flight = true;
        self.last_dots = Some(now);
        Some(self.projects.iter().filter(|p| !p.broken).map(|p| p.name.clone()).collect())
    }

    /// The status reads of the dots finished. A read that failed clears that project's dot; a project no longer listed
    /// loses its dot.
    pub fn dots_finished(&mut self, results: Vec<(String, Result<Vec<ServiceStatus>, ComposeError>)>) {
        self.dots_in_flight = false;
        for (name, result) in results {
            match result {
                Ok(services) => {
                    self.tones.insert(name, tone_of(&services));
                }
                Err(_) => {
                    self.tones.remove(&name);
                }
            }
        }
        let projects = &self.projects;
        self.tones.retain(|name, _| projects.iter().any(|p| &p.name == name));
    }

    /// The dots are read again at the next chance.
    pub fn request_dots_refresh(&mut self) {
        self.last_dots = None;
    }

    /// Ask for the services to be read again now (the Refresh button).
    pub fn request_status_refresh(&mut self) {
        self.last_status = None;
    }

    // -- Up options and the permission rules --------------------------------------------------

    pub fn up_options(&self) -> UpOptions {
        self.up
    }

    pub fn set_up_options(&mut self, options: UpOptions) {
        self.up = options;
    }

    /// Whether an action or a delete is running. Both block everything else.
    fn busy_or_deleting(&self) -> bool {
        self.busy() || self.deleting.as_ref().is_some_and(|d| matches!(d.phase, DeletePhase::Stopping | DeletePhase::RemovingFiles))
    }

    /// Whether files may be edited, added, saved or deleted: a project is open, it is not broken, the dock is ready, and
    /// nothing runs.
    pub fn can_edit(&self) -> bool {
        self.selected.is_some() && !self.broken && self.dock_ready() && !self.busy_or_deleting()
    }

    /// Whether a new project may be created.
    pub fn can_new_project(&self) -> bool {
        self.dock_ready() && !self.busy_or_deleting()
    }

    /// Whether the selected project may be deleted (a broken one too).
    pub fn can_delete_project(&self) -> bool {
        self.selected.is_some() && self.dock_ready() && !self.busy_or_deleting()
    }

    /// Whether the editor may switch to another project. Unsaved text is kept by the caller until the user agrees to drop it.
    pub fn may_switch(&self) -> bool {
        !self.any_unsaved()
    }

    /// Whether the file `name` may be deleted: an edit is allowed, the file exists, and it is not the main file.
    pub fn can_delete_file(&self, name: &str) -> bool {
        self.can_edit() && name != MAIN_FILE && self.file(name).is_some()
    }

    /// Whether the selected project has a `.env` file.
    pub fn has_env(&self) -> bool {
        self.file(ENV_FILE).is_some()
    }

    // -- names --------------------------------------------------------------------------------

    /// The name a new project would get from `base`, by the same rule as Dockerfile projects.
    pub fn unique_project_name(&self, base: &str) -> String {
        let names: Vec<String> = self.projects.iter().map(|p| p.name.clone()).collect();
        unique_project_name(&names, base)
    }

    /// Why `name` cannot be a new project, or `None` when it can.
    pub fn project_name_problem(&self, name: &str) -> Option<ProjectNameProblem> {
        if !valid_project_name(name) {
            Some(ProjectNameProblem::Invalid)
        } else if self.projects.iter().any(|p| p.name == name) {
            Some(ProjectNameProblem::Taken)
        } else {
            None
        }
    }

    /// Why `name` cannot be a new override file, or `None` when it can.
    pub fn override_name_problem(&self, name: &str) -> Option<FileNameProblem> {
        if !valid_override_name(name) {
            Some(FileNameProblem::Invalid)
        } else if self.file(name).is_some() {
            Some(FileNameProblem::Taken)
        } else {
            None
        }
    }

    // -- saving -------------------------------------------------------------------------------

    /// What Save writes for `name`: its name and text, when the file is dirty and may be edited.
    pub fn save_request(&self, name: &str) -> Option<(String, String)> {
        if !self.can_edit() {
            return None;
        }
        let file = self.file(name)?;
        file.dirty().then(|| (name.to_owned(), file.text.clone()))
    }

    /// The first dirty file in editor order, for Save all.
    pub fn next_dirty(&self) -> Option<String> {
        self.files.iter().find(|f| f.dirty()).map(|f| f.name.clone())
    }

    /// A save of `name` with `text` succeeded. The file counts as saved with that text, so an edit made while it ran
    /// keeps the file dirty. Returns whether the file exists.
    pub fn save_finished(&mut self, name: &str, text: &str) -> bool {
        match self.files.iter_mut().find(|f| f.name == name) {
            Some(file) => {
                file.saved = text.to_owned();
                true
            }
            None => false,
        }
    }

    /// The active list to write now, when it differs from the saved one and may be saved.
    pub fn settings_save_request(&self) -> Option<Vec<String>> {
        (self.can_edit() && self.settings_dirty()).then(|| self.active.clone())
    }

    /// A save of the active list with `written` succeeded. A list changed while it ran stays unsaved.
    pub fn settings_finished(&mut self, written: &[String]) {
        self.saved_active = written.to_vec();
    }

    // -- the delete ---------------------------------------------------------------------------

    /// The delete in progress or its last result.
    pub fn deleting(&self) -> Option<&Deleting> {
        self.deleting.as_ref()
    }

    /// Start deleting the selected project. A running project is stopped first (`down`, volumes kept), and then its folder
    /// is removed as root. A broken project has nothing to stop, so its folder goes at once.
    pub fn begin_delete(&mut self) -> Result<(), ProblemKind> {
        let Some(name) = self.selected.clone() else {
            return Err(ProblemKind::NoProject);
        };
        if !self.dock_running {
            return Err(ProblemKind::DockNotRunning);
        }
        if self.storage_problem.is_some() {
            return Err(ProblemKind::StorageUnavailable);
        }
        if self.busy_or_deleting() {
            return Err(ProblemKind::Busy);
        }
        if self.broken {
            self.deleting = Some(Deleting { project: name, phase: DeletePhase::RemovingFiles });
            return Ok(());
        }
        self.begin_action(ComposeAction::Down { volumes: false, remove_orphans: false })?;
        self.deleting = Some(Deleting { project: name, phase: DeletePhase::Stopping });
        Ok(())
    }

    /// The folder removal finished. On success the project leaves the list and the selection clears; on failure the
    /// delete says which step failed. Only in the removing step.
    pub fn delete_finished(&mut self, result: Result<(), ProjectError>) {
        let Some(deleting) = self.deleting.as_mut() else {
            return;
        };
        if deleting.phase != DeletePhase::RemovingFiles {
            return;
        }
        match result {
            Ok(()) => {
                let name = deleting.project.clone();
                deleting.phase = DeletePhase::Deleted;
                self.projects.retain(|p| p.name != name);
                self.deselect();
                self.request_storage_refresh();
                self.request_dots_refresh();
            }
            Err(error) => deleting.phase = DeletePhase::Failed(DeleteFailure::Files(error)),
        }
    }

    /// Clear a finished delete (after its result is shown). A running one is not cleared.
    pub fn dismiss_delete(&mut self) {
        if self.deleting.as_ref().is_some_and(|d| matches!(d.phase, DeletePhase::Failed(_) | DeletePhase::Deleted)) {
            self.deleting = None;
        }
    }

    // -- lint and services --------------------------------------------------------------------

    /// The light lint of the selected file (not the environment file, which is not YAML).
    pub fn lint_selected(&self) -> Vec<LintIssue> {
        match self.selected_file.as_deref().and_then(|name| self.file(name)) {
            Some(file) if file.name != ENV_FILE => lint_yaml(&file.text, file.name == MAIN_FILE),
            _ => Vec::new(),
        }
    }

    /// The services table's rows for the selected project, when read.
    pub fn service_rows(&self) -> Option<Vec<ServiceRow>> {
        self.services.as_deref().map(service_rows)
    }
}

// -- pure helpers ----------------------------------------------------------------------------------

/// The link of a published port as `ps` reports it (`ip:published->target/proto`). The link opens
/// `http://localhost:<published>/` when the port is published on an address the host reaches (any address, IPv4 or IPv6,
/// or localhost). A port that is not published, a range, or a specific other address has no link.
pub fn port_link(text: &str) -> PortLink {
    PortLink { text: text.to_owned(), url: published_local_url(text) }
}

fn published_local_url(text: &str) -> Option<String> {
    let (left, _target) = text.split_once("->")?;
    let (ip, published) = left.rsplit_once(':')?;
    let ip = ip.trim_start_matches('[').trim_end_matches(']');
    let local = matches!(ip, "" | "0.0.0.0" | "::" | "127.0.0.1" | "localhost");
    let port: u16 = published.parse().ok().filter(|port| *port != 0)?;
    local.then(|| format!("http://localhost:{port}/"))
}

/// The services table's rows, with each port's link.
pub fn service_rows(services: &[ServiceStatus]) -> Vec<ServiceRow> {
    services
        .iter()
        .map(|s| ServiceRow {
            service: s.service.clone(),
            name: s.name.clone(),
            state: s.state.clone(),
            health: s.health.clone(),
            image: s.image.clone(),
            ports: s.ports.iter().map(|p| port_link(p)).collect(),
        })
        .collect()
}

/// The project templates for a new project: the starters that have a main file, then an empty project.
pub fn project_templates() -> Vec<ComposeTemplate> {
    let mut list: Vec<ComposeTemplate> =
        templates().into_iter().filter(|t| t.files.iter().any(|f| f.name == MAIN_FILE)).collect();
    list.push(ComposeTemplate {
        id: EMPTY_PROJECT_ID,
        title_key: "compose.template.empty",
        files: vec![ProjectFile { name: MAIN_FILE.to_owned(), text: EMPTY_MAIN.to_owned() }],
    });
    list
}

/// The templates for an override file: a blank one, then the three examples. A template's text is what the new file gets;
/// the user names the file.
pub fn override_templates() -> Vec<ComposeTemplate> {
    let mut list: Vec<ComposeTemplate> =
        templates().into_iter().filter(|t| t.files.iter().all(|f| f.name != MAIN_FILE)).collect();
    list.insert(
        0,
        ComposeTemplate {
            id: BLANK_OVERRIDE_ID,
            title_key: "compose.override.blank",
            files: vec![ProjectFile { name: "override.yaml".to_owned(), text: BLANK_OVERRIDE.to_owned() }],
        },
    );
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ExecOutput, PathStat, Stream};
    use crate::compose::{LineKind, ProjectFile, PullPolicy, Recreate, YamlLintKind};

    fn project(overrides: &[(&str, &str)], active: &[&str], env: Option<&str>) -> ComposeProject {
        let mut files = vec![ProjectFile { name: MAIN_FILE.to_owned(), text: "services: {}\n".to_owned() }];
        for (name, text) in overrides {
            files.push(ProjectFile { name: (*name).to_owned(), text: (*text).to_owned() });
        }
        ComposeProject {
            name: "app".to_owned(),
            files,
            active_overrides: active.iter().map(|a| (*a).to_owned()).collect(),
            env: env.map(str::to_owned),
        }
    }

    fn up() -> ComposeAction {
        ComposeAction::Up { build: false, pull: PullPolicy::Missing, recreate: Recreate::Auto, remove_orphans: false }
    }

    fn names(state: &ComposeWindowState) -> Vec<String> {
        state.files().iter().map(|f| f.name.clone()).collect()
    }

    /// A state with project `app` open, a running dock, and two overrides `a.yaml` and `b.yaml` (`a` active).
    fn ready() -> ComposeWindowState {
        let mut state = ComposeWindowState::new();
        state.set_projects(vec![ProjectEntry { name: "app".into(), broken: false }]);
        state.open(project(&[("a.yaml", "x"), ("b.yaml", "y")], &["a.yaml"], None));
        state.set_dock_running(true);
        state
    }

    #[test]
    fn open_puts_the_main_file_first_and_env_last() {
        let mut state = ComposeWindowState::new();
        state.open(project(&[("b.yaml", "x"), ("a.yaml", "y")], &[], Some("A=1\n")));
        assert_eq!(names(&state), [MAIN_FILE, "a.yaml", "b.yaml", ENV_FILE]);
        assert_eq!(state.selected_file(), Some(MAIN_FILE));
        assert_eq!(state.selected(), Some("app"));
    }

    #[test]
    fn editing_marks_a_file_dirty_until_it_is_saved_or_reverted() {
        let mut state = ready();
        assert!(!state.any_unsaved());
        assert!(state.edit_file(MAIN_FILE, "services: {x: 1}\n".into()));
        assert!(state.dirty(MAIN_FILE));
        assert!(state.any_unsaved());
        assert!(state.edit_file(MAIN_FILE, "services: {}\n".into()), "back to the saved text");
        assert!(!state.dirty(MAIN_FILE));
        assert!(state.edit_file(MAIN_FILE, "changed\n".into()));
        assert!(state.mark_saved(MAIN_FILE));
        assert!(!state.dirty(MAIN_FILE));
        assert!(!state.edit_file("nope.yaml", "x".into()), "no such file");
    }

    #[test]
    fn set_active_switches_overrides_and_refuses_the_main_file_env_and_unknown_names() {
        let mut state = ready();
        assert!(!state.set_active(MAIN_FILE, false), "the main file is always active");
        assert!(state.is_active(MAIN_FILE));
        assert!(!state.set_active("nope.yaml", true));
        assert!(state.set_active("b.yaml", true));
        assert_eq!(state.active_overrides(), ["a.yaml", "b.yaml"]);
        assert!(!state.set_active("b.yaml", true), "already on");
        assert!(state.set_active("a.yaml", false));
        assert_eq!(state.active_overrides(), ["b.yaml"]);
        let mut with_env = ready();
        with_env.open(project(&[], &[], Some("A=1\n")));
        assert!(!with_env.set_active(ENV_FILE, true), ".env is not an override");
    }

    #[test]
    fn reordering_moves_active_overrides_and_stops_at_the_ends() {
        let mut state = ComposeWindowState::new();
        state.open(project(&[("a.yaml", ""), ("b.yaml", ""), ("c.yaml", "")], &["a.yaml", "b.yaml", "c.yaml"], None));
        assert!(state.reorder_up("b.yaml"));
        assert_eq!(state.active_overrides(), ["b.yaml", "a.yaml", "c.yaml"]);
        assert!(!state.reorder_up("b.yaml"), "already first");
        assert!(!state.reorder_down("c.yaml"), "already last");
        assert!(state.reorder_down("a.yaml"));
        assert_eq!(state.active_overrides(), ["b.yaml", "c.yaml", "a.yaml"]);
        assert!(!state.reorder_up("nope.yaml"), "an inactive file cannot move");
        assert!(!state.reorder_down("nope.yaml"));
    }

    #[test]
    fn the_file_order_always_starts_with_the_main_file() {
        let mut state = ready();
        assert_eq!(state.file_order(), [MAIN_FILE, "a.yaml"]);
        state.set_active("b.yaml", true);
        assert_eq!(state.file_order(), [MAIN_FILE, "a.yaml", "b.yaml"]);
    }

    #[test]
    fn an_unsaved_active_list_counts_as_unsaved_until_it_is_saved() {
        let mut state = ready();
        state.set_active("b.yaml", true);
        assert!(state.settings_dirty());
        assert!(state.any_unsaved());
        assert_eq!(state.run_files(), ["a.yaml"], "a run uses the saved list");
        state.mark_settings_saved();
        assert!(!state.any_unsaved());
        assert_eq!(state.run_files(), ["a.yaml", "b.yaml"]);
    }

    #[test]
    fn files_can_be_added_and_deleted_under_the_storage_rules() {
        let mut state = ready();
        assert!(!state.file_added(MAIN_FILE, "x".into()), "the main file is never added");
        assert!(!state.file_added("a.yaml", "x".into()), "already in the editor");
        assert!(!state.file_added("../x.yaml", "x".into()));
        assert!(state.file_added("c.yaml", "z".into()));
        assert!(state.file("c.yaml").is_some_and(|f| !f.dirty()));
        assert!(state.file_added(ENV_FILE, "A=1\n".into()));
        assert_eq!(names(&state), [MAIN_FILE, "a.yaml", "b.yaml", "c.yaml", ENV_FILE]);

        assert!(!state.file_deleted(MAIN_FILE), "the main file cannot be deleted");
        assert!(state.select_file("a.yaml"));
        assert!(state.file_deleted("a.yaml"));
        assert!(state.active_overrides().is_empty(), "a deleted override leaves the active list");
        assert_eq!(state.selected_file(), Some(MAIN_FILE), "the editor falls back to the main file");
        assert!(!state.file_deleted("a.yaml"), "already gone");
    }

    #[test]
    fn a_selection_that_disappears_from_the_list_is_cleared() {
        let mut state = ready();
        state.set_projects(vec![ProjectEntry { name: "other".into(), broken: false }]);
        assert_eq!(state.selected(), None);
        assert!(state.files().is_empty());
    }

    #[test]
    fn the_run_rules_check_project_dock_busy_and_broken_in_that_order() {
        let mut state = ComposeWindowState::new();
        assert_eq!(state.can_run(&ComposeAction::Ps), Err(ProblemKind::NoProject));
        state.set_projects(vec![ProjectEntry { name: "app".into(), broken: false }]);
        state.open(project(&[], &[], None));
        assert_eq!(state.can_run(&ComposeAction::Ps), Err(ProblemKind::DockNotRunning));
        state.set_dock_running(true);
        assert_eq!(state.can_run(&ComposeAction::Ps), Ok(()));

        state.begin_action(ComposeAction::Stop).unwrap();
        assert_eq!(state.can_run(&ComposeAction::Ps), Err(ProblemKind::Busy));
        assert_eq!(state.can_run(&ComposeAction::Stop), Err(ProblemKind::Busy));
        state.action_finished(Ok(RunOutcome { exit_code: 0 }));
        assert_eq!(state.can_run(&ComposeAction::Ps), Ok(()));

        state.mark_broken("app");
        assert!(state.is_broken());
        assert_eq!(state.can_run(&ComposeAction::Stop), Err(ProblemKind::Broken));
    }

    #[test]
    fn up_and_config_wait_for_saved_files_unless_the_user_chose_them() {
        let mut state = ready();
        assert_eq!(state.can_run(&up()), Ok(()));
        state.edit_file(MAIN_FILE, "changed\n".into());
        assert_eq!(state.can_run(&up()), Err(ProblemKind::Unsaved));
        assert_eq!(state.can_run(&ComposeAction::Config { quiet: false }), Err(ProblemKind::Unsaved));
        assert_eq!(state.can_run(&ComposeAction::Stop), Ok(()), "stopping does not need the saved edits");
        assert_eq!(state.can_run(&ComposeAction::Ps), Ok(()));

        state.choose_saved_files();
        assert!(state.saved_files_chosen());
        assert_eq!(state.can_run(&up()), Ok(()));
        state.edit_file(MAIN_FILE, "changed again\n".into());
        assert!(!state.saved_files_chosen(), "a new edit clears the choice");
        assert_eq!(state.can_run(&up()), Err(ProblemKind::Unsaved));
    }

    #[test]
    fn down_with_volumes_needs_a_confirmation_that_one_run_uses_up() {
        let mut state = ready();
        let down = ComposeAction::Down { volumes: true, remove_orphans: false };
        assert_eq!(state.can_run(&down), Err(ProblemKind::NotConfirmed));
        assert_eq!(state.can_run(&ComposeAction::Down { volumes: false, remove_orphans: false }), Ok(()));
        state.confirm_down_volumes(true);
        assert!(state.down_volumes_confirmed());
        assert_eq!(state.can_run(&down), Ok(()));
        state.begin_action(down).unwrap();
        assert!(!state.down_volumes_confirmed(), "the confirmation is used up by the start");
        state.action_finished(Ok(RunOutcome { exit_code: 0 }));
        assert_eq!(state.can_run(&down), Err(ProblemKind::NotConfirmed));
        state.confirm_down_volumes(false);
        assert_eq!(state.can_run(&down), Err(ProblemKind::NotConfirmed));
    }

    #[test]
    fn begin_action_is_refused_by_the_same_rules_and_records_the_action() {
        let mut state = ready();
        state.edit_file(MAIN_FILE, "changed\n".into());
        assert_eq!(state.begin_action(up()), Err(ProblemKind::Unsaved));
        assert_eq!(state.session().phase(), &ComposePhase::Idle, "a refused start runs nothing");
        state.begin_action(ComposeAction::Pull).unwrap();
        assert_eq!(state.session().phase(), &ComposePhase::Running(ComposeAction::Pull));
        state.action_line(ComposeLine { stream: Stream::Stdout, text: "web Pulling".into(), kind: LineKind::Progress });
        assert_eq!(state.session().log().len(), 1);
        state.action_finished(Err(ComposeError::Cancelled));
        assert_eq!(state.session().phase(), &ComposePhase::Failed(ComposeError::Cancelled));
    }

    #[test]
    fn the_preview_follows_the_saved_rules_and_goes_stale_on_an_edit() {
        let mut state = ready();
        assert_eq!(state.preview(), &PreviewState::Idle);
        assert!(!state.preview_finished(Ok(MergedPreview::default())), "nothing is loading");
        state.edit_file(MAIN_FILE, "changed\n".into());
        assert_eq!(state.begin_preview(), Err(ProblemKind::Unsaved));
        state.mark_saved(MAIN_FILE);
        assert_eq!(state.begin_preview(), Ok(()));
        assert_eq!(state.preview(), &PreviewState::Loading);

        let merged = MergedPreview { yaml: "services: {}\n".into(), warnings: vec![] };
        assert!(state.preview_finished(Ok(merged.clone())));
        assert_eq!(state.preview(), &PreviewState::Ready(merged));

        state.set_active("b.yaml", true);
        assert_eq!(state.preview(), &PreviewState::Idle, "a list change makes the preview stale");
        state.begin_preview().unwrap_err();
        assert_eq!(state.preview(), &PreviewState::Idle);
    }

    #[test]
    fn a_preview_that_finishes_after_an_edit_is_dropped() {
        let mut state = ready();
        state.begin_preview().unwrap();
        state.edit_file(MAIN_FILE, "later\n".into());
        let problem = ComposeProblem { line: Some(2), text: "bad".into() };
        assert!(!state.preview_finished(Err(problem)), "the edit made the result stale");
        assert_eq!(state.preview(), &PreviewState::Idle);
    }

    #[test]
    fn a_failed_preview_keeps_its_problem() {
        let mut state = ready();
        state.begin_preview().unwrap();
        let problem = ComposeProblem { line: Some(3), text: "did not find expected key".into() };
        assert!(state.preview_finished(Err(problem.clone())));
        assert_eq!(state.preview(), &PreviewState::Problem(problem));
    }

    #[test]
    fn status_is_due_at_most_every_five_seconds_and_never_during_an_action() {
        let mut state = ready();
        let t0 = Instant::now();
        assert!(state.status_due(t0), "the first status is due at once");
        assert!(state.status_started(t0));
        assert!(!state.status_due(t0), "one is in flight");
        assert!(state.status_finished("app", Ok(vec![ServiceStatus { service: "web".into(), ..Default::default() }])));
        assert_eq!(state.summary().map(|s| s.total), Some(1));
        assert!(!state.status_due(t0 + Duration::from_secs(1)), "not yet five seconds");
        assert!(state.status_due(t0 + STATUS_PERIOD));

        state.begin_action(ComposeAction::Stop).unwrap();
        assert!(!state.status_due(t0 + STATUS_PERIOD * 3), "no status while an action runs");
    }

    #[test]
    fn a_finished_action_makes_the_next_status_due_at_once() {
        let mut state = ready();
        let t0 = Instant::now();
        assert!(state.status_started(t0));
        state.status_finished("app", Ok(vec![]));
        state.begin_action(ComposeAction::Restart).unwrap();
        state.action_finished(Ok(RunOutcome { exit_code: 0 }));
        assert!(state.status_due(t0 + Duration::from_secs(1)), "the containers may have changed");
    }

    #[test]
    fn a_status_is_refused_without_a_dock_and_a_result_for_another_project_is_dropped() {
        let mut state = ready();
        state.set_dock_running(false);
        assert!(!state.status_started(Instant::now()));

        state.set_dock_running(true);
        assert!(state.status_started(Instant::now()));
        assert!(!state.status_finished("other", Ok(vec![])), "not the selected project");
        assert_eq!(state.services(), None);
    }

    #[test]
    fn a_failed_status_keeps_its_error_and_clears_the_services() {
        let mut state = ready();
        assert!(state.status_started(Instant::now()));
        assert!(state.status_finished("app", Err(ComposeError::Engine("gone".into()))));
        assert_eq!(state.status_error(), Some(&ComposeError::Engine("gone".into())));
        assert_eq!(state.services(), None);
        assert_eq!(state.summary(), None);
    }

    #[test]
    fn a_broken_project_or_no_dock_never_refreshes_status() {
        let mut state = ready();
        state.mark_broken("app");
        assert!(!state.status_due(Instant::now()));
        assert_eq!(state.can_run(&ComposeAction::Ps), Err(ProblemKind::Broken));
    }

    // -- slice D2: storage, dots, options, saving, the delete, names, rows, templates --------------

    /// An engine that answers the dock's state and the `/srv/myvm` stat, for [`load_storage`].
    struct StorageEngine {
        state: Result<String, String>,
        srv: Result<Option<PathStat>, String>,
    }

    impl FileEngine for StorageEngine {
        fn state(&self, _container: &str) -> Result<String, String> {
            self.state.clone()
        }
        fn stat(&self, _container: &str, path: &str) -> Result<Option<PathStat>, String> {
            if path == SRV_MOUNT { self.srv.clone() } else { Ok(None) }
        }
        fn get_archive(&self, _: &str, _: &str) -> Result<Vec<u8>, String> {
            Err("not used".to_owned())
        }
        fn put_archive(&self, _: &str, _: &str, _: &[u8]) -> Result<(), String> {
            Err("not used".to_owned())
        }
        fn exec(&self, _: &str, _: &[String]) -> Result<ExecOutput, String> {
            Err("not used".to_owned())
        }
    }

    fn srv_stat(is_dir: bool) -> PathStat {
        PathStat {
            name: "myvm".to_owned(),
            size: 0,
            mode: 0o755,
            is_dir,
            is_symlink: false,
            link_target: String::new(),
        }
    }

    fn entry(name: &str) -> ProjectEntry {
        ProjectEntry { name: name.to_owned(), broken: false }
    }

    fn service(state: &str, health: &str) -> ServiceStatus {
        ServiceStatus { state: state.to_owned(), health: health.to_owned(), ..Default::default() }
    }

    #[test]
    fn storage_reads_the_dock_then_the_mount_then_the_list() {
        let stopped = StorageEngine { state: Ok("exited".into()), srv: Ok(Some(srv_stat(true))) };
        assert_eq!(load_storage(&stopped), Err(StorageReason::DockStopped));
        let unreachable = StorageEngine { state: Err("refused".into()), srv: Ok(None) };
        assert_eq!(
            load_storage(&unreachable),
            Err(StorageReason::Unavailable(ProjectError::Engine("refused".into())))
        );
        let no_mount = StorageEngine { state: Ok("running".into()), srv: Ok(None) };
        assert_eq!(load_storage(&no_mount), Err(StorageReason::NoSrvMount));
        let file_not_folder = StorageEngine { state: Ok("running".into()), srv: Ok(Some(srv_stat(false))) };
        assert_eq!(load_storage(&file_not_folder), Err(StorageReason::NoSrvMount));
        let mount_error = StorageEngine { state: Ok("running".into()), srv: Err("gone".into()) };
        assert_eq!(load_storage(&mount_error), Err(StorageReason::Unavailable(ProjectError::Engine("gone".into()))));
        let ok = StorageEngine { state: Ok("running".into()), srv: Ok(Some(srv_stat(true))) };
        assert_eq!(load_storage(&ok), Ok(Vec::new()), "no projects folder yet is an empty list");
    }

    #[test]
    fn a_storage_result_sets_the_dock_and_the_problem_and_keeps_the_selection() {
        let mut state = ready();
        state.set_storage(Err(StorageReason::DockStopped));
        assert!(!state.dock_ready());
        assert_eq!(state.selected(), Some("app"), "the selection stays while the dock is stopped");
        assert_eq!(state.can_run(&ComposeAction::Ps), Err(ProblemKind::DockNotRunning));

        state.set_storage(Err(StorageReason::NoSrvMount));
        assert!(state.dock_running());
        assert_eq!(state.storage_problem(), Some(&StorageReason::NoSrvMount));
        assert_eq!(state.can_run(&ComposeAction::Ps), Err(ProblemKind::StorageUnavailable));
        assert!(!state.can_edit());

        state.set_storage(Ok(vec![entry("app")]));
        assert!(state.dock_ready());
        assert_eq!(state.can_run(&ComposeAction::Ps), Ok(()));

        state.set_storage(Ok(vec![entry("other")]));
        assert_eq!(state.selected(), None, "a project that is gone is deselected");
    }

    #[test]
    fn a_storage_read_is_due_at_once_then_on_a_timer_only_while_the_dock_is_not_ready() {
        let mut state = ComposeWindowState::new();
        let t0 = Instant::now();
        assert!(state.storage_started(t0));
        assert!(state.storage_in_flight());
        assert!(!state.storage_started(t0), "one read in flight");
        state.storage_finished(Ok(vec![entry("app")]));
        assert!(!state.storage_due(t0 + STATUS_PERIOD * 3), "a ready dock is not read on a timer");
        state.request_storage_refresh();
        assert!(state.storage_started(t0), "Refresh asks at once");
        state.storage_finished(Err(StorageReason::DockStopped));
        assert!(!state.storage_due(t0 + Duration::from_secs(1)));
        assert!(state.storage_due(t0 + STATUS_PERIOD), "a stopped dock is read again every five seconds");
    }

    #[test]
    fn the_status_tone_follows_the_services_the_way_the_dot_shows_them() {
        assert_eq!(tone_of(&[]), StatusTone::Stopped);
        assert_eq!(tone_of(&[service("running", "")]), StatusTone::Running);
        assert_eq!(tone_of(&[service("running", ""), service("exited", "")]), StatusTone::Problem);
        assert_eq!(tone_of(&[service("running", "unhealthy")]), StatusTone::Problem);
        assert_eq!(tone_of(&[service("running", ""), service("created", "")]), StatusTone::Partial);
        assert_eq!(tone_of(&[service("created", "")]), StatusTone::Stopped);
    }

    #[test]
    fn the_status_dots_are_read_every_thirty_seconds_and_wait_for_an_action() {
        let mut state = ready();
        state.set_projects(vec![entry("app"), ProjectEntry { name: "old".into(), broken: true }]);
        let t0 = Instant::now();
        assert_eq!(state.dots_started(t0), Some(vec!["app".to_owned()]), "a broken project has no dot read");
        assert_eq!(state.dots_started(t0), None, "one read in flight");
        state.dots_finished(vec![("app".into(), Ok(vec![service("running", "")]))]);
        assert_eq!(state.tone("app"), StatusTone::Running);
        assert_eq!(state.tone("old"), StatusTone::Unknown);
        assert_eq!(state.dots_started(t0 + Duration::from_secs(29)), None);
        assert!(state.dots_started(t0 + DOTS_PERIOD).is_some());
        state.dots_finished(vec![("app".into(), Err(ComposeError::Engine("gone".into())))]);
        assert_eq!(state.tone("app"), StatusTone::Unknown, "a failed read clears the dot");

        state.begin_action(ComposeAction::Stop).unwrap();
        assert_eq!(state.dots_started(t0 + DOTS_PERIOD * 3), None, "no dots while an action runs");
        state.action_finished(Ok(RunOutcome { exit_code: 0 }));
        assert!(state.dots_started(t0 + DOTS_PERIOD * 3).is_some(), "an action's end makes them due at once");
    }

    #[test]
    fn a_dot_for_a_project_that_is_gone_is_dropped() {
        let mut state = ready();
        state.dots_finished(vec![("app".into(), Ok(vec![service("running", "")]))]);
        state.set_projects(vec![entry("other")]);
        state.dots_finished(vec![]);
        assert_eq!(state.tone("app"), StatusTone::Unknown);
    }

    #[test]
    fn up_options_make_the_up_action_and_that_action_may_run() {
        let mut state = ready();
        assert_eq!(state.up_options(), UpOptions::default());
        assert_eq!(
            state.up_options().action(),
            ComposeAction::Up { build: false, pull: PullPolicy::Missing, recreate: Recreate::Auto, remove_orphans: false }
        );
        state.set_up_options(UpOptions { build: true, pull: PullPolicy::Always, force_recreate: true, remove_orphans: true });
        let action = state.up_options().action();
        assert_eq!(
            action,
            ComposeAction::Up { build: true, pull: PullPolicy::Always, recreate: Recreate::Force, remove_orphans: true }
        );
        assert_eq!(state.can_run(&action), Ok(()));
    }

    #[test]
    fn the_edit_new_and_delete_rules_follow_the_dock_the_selection_and_the_broken_state() {
        let mut state = ComposeWindowState::new();
        assert!(!state.can_new_project(), "no dock yet");
        state.set_dock_running(true);
        assert!(state.can_new_project());
        assert!(!state.can_edit() && !state.can_delete_project(), "nothing is selected");

        let mut state = ready();
        assert!(state.can_edit() && state.can_delete_project() && state.can_new_project());
        state.begin_action(ComposeAction::Stop).unwrap();
        assert!(!state.can_edit() && !state.can_new_project() && !state.can_delete_project());
        state.action_finished(Ok(RunOutcome { exit_code: 0 }));

        state.mark_broken("app");
        state.set_dock_running(true);
        assert!(!state.can_edit(), "a broken project cannot be edited");
        assert!(state.can_delete_project(), "but it can be deleted");
    }

    #[test]
    fn switching_projects_waits_for_unsaved_text() {
        let mut state = ready();
        assert!(state.may_switch());
        state.edit_file(MAIN_FILE, "x\n".into());
        assert!(!state.may_switch());
    }

    #[test]
    fn a_save_writes_the_text_that_was_sent_and_an_edit_during_it_stays_unsaved() {
        let mut state = ready();
        assert_eq!(state.save_request(MAIN_FILE), None, "nothing is dirty");
        state.edit_file(MAIN_FILE, "one\n".into());
        let (name, text) = state.save_request(MAIN_FILE).expect("dirty and editable");
        assert_eq!((name.as_str(), text.as_str()), (MAIN_FILE, "one\n"));
        state.edit_file(MAIN_FILE, "two\n".into());
        assert!(state.save_finished(MAIN_FILE, &text));
        assert!(state.dirty(MAIN_FILE), "the edit made during the save is still unsaved");
        let (_, text) = state.save_request(MAIN_FILE).expect("dirty again");
        assert!(state.save_finished(MAIN_FILE, &text));
        assert!(!state.any_unsaved());
        assert!(!state.save_finished("nope.yaml", "x"));
    }

    #[test]
    fn save_all_goes_through_the_dirty_files_in_editor_order() {
        let mut state = ready();
        state.edit_file("b.yaml", "B\n".into());
        state.edit_file(MAIN_FILE, "M\n".into());
        assert_eq!(state.next_dirty().as_deref(), Some(MAIN_FILE));
        state.save_finished(MAIN_FILE, "M\n");
        assert_eq!(state.next_dirty().as_deref(), Some("b.yaml"));
    }

    #[test]
    fn saving_is_refused_when_the_project_cannot_be_edited() {
        let mut state = ready();
        state.edit_file(MAIN_FILE, "x\n".into());
        state.set_dock_running(false);
        assert_eq!(state.save_request(MAIN_FILE), None);
        assert_eq!(state.settings_save_request(), None);
    }

    #[test]
    fn the_active_list_is_saved_as_it_was_written_and_a_later_change_stays_unsaved() {
        let mut state = ready();
        assert_eq!(state.settings_save_request(), None);
        state.set_active("b.yaml", true);
        let written = state.settings_save_request().expect("the list changed");
        assert_eq!(written, ["a.yaml", "b.yaml"]);
        state.set_active("a.yaml", false);
        state.settings_finished(&written);
        assert_eq!(state.saved_active(), ["a.yaml", "b.yaml"]);
        assert!(state.settings_dirty(), "the later change is still to be saved");
        let next = state.settings_save_request().expect("due again");
        assert_eq!(next, ["b.yaml"]);
        state.settings_finished(&next);
        assert!(!state.settings_dirty());
    }

    #[test]
    fn a_delete_stops_the_project_first_and_then_removes_the_folder() {
        let mut state = ready();
        state.begin_delete().expect("the delete starts");
        assert_eq!(state.deleting().map(|d| &d.phase), Some(&DeletePhase::Stopping));
        assert!(!state.can_edit(), "nothing is edited while it stops");
        assert_eq!(state.can_run(&ComposeAction::Ps), Err(ProblemKind::Busy));

        state.action_finished(Ok(RunOutcome { exit_code: 0 }));
        assert_eq!(state.deleting().map(|d| d.phase.clone()), Some(DeletePhase::RemovingFiles));
        state.delete_finished(Ok(()));
        assert_eq!(state.deleting().map(|d| d.phase.clone()), Some(DeletePhase::Deleted));
        assert_eq!(state.selected(), None);
        assert!(state.projects().is_empty(), "the project leaves the list");
        state.dismiss_delete();
        assert!(state.deleting().is_none());
    }

    #[test]
    fn a_failed_stop_ends_the_delete_and_the_folder_stays() {
        let mut state = ready();
        state.begin_delete().expect("the delete starts");
        let failure = ComposeError::Failed { exit_code: 1, last_error_line: Some("boom".into()) };
        state.action_finished(Err(failure.clone()));
        assert_eq!(
            state.deleting().map(|d| d.phase.clone()),
            Some(DeletePhase::Failed(DeleteFailure::Stop(failure)))
        );
        state.delete_finished(Ok(()));
        assert_eq!(state.selected(), Some("app"), "no removal ran after a failed stop");
        state.dismiss_delete();
        assert!(state.deleting().is_none());
    }

    #[test]
    fn a_failed_removal_keeps_the_project_listed_and_names_the_step() {
        let mut state = ready();
        state.begin_delete().expect("the delete starts");
        state.action_finished(Ok(RunOutcome { exit_code: 0 }));
        state.delete_finished(Err(ProjectError::Engine("busy".into())));
        assert_eq!(
            state.deleting().map(|d| d.phase.clone()),
            Some(DeletePhase::Failed(DeleteFailure::Files(ProjectError::Engine("busy".into()))))
        );
        assert_eq!(state.projects().len(), 1);
        assert_eq!(state.selected(), Some("app"));
    }

    #[test]
    fn a_broken_project_loses_its_folder_without_a_stop_and_a_running_delete_is_not_dismissed() {
        let mut state = ComposeWindowState::new();
        state.set_projects(vec![ProjectEntry { name: "app".into(), broken: true }]);
        state.mark_broken("app");
        state.set_dock_running(true);
        state.begin_delete().expect("the delete starts");
        assert_eq!(
            state.deleting().map(|d| d.phase.clone()),
            Some(DeletePhase::RemovingFiles),
            "a broken project has nothing to stop"
        );
        state.dismiss_delete();
        assert!(state.deleting().is_some(), "a delete in progress is not dismissed");
        state.delete_finished(Ok(()));
        assert_eq!(state.deleting().map(|d| d.phase.clone()), Some(DeletePhase::Deleted));
    }

    #[test]
    fn a_delete_is_refused_without_a_project_a_dock_storage_or_while_busy() {
        let mut state = ComposeWindowState::new();
        assert_eq!(state.begin_delete(), Err(ProblemKind::NoProject));
        let mut state = ready();
        state.set_dock_running(false);
        assert_eq!(state.begin_delete(), Err(ProblemKind::DockNotRunning));
        state.set_storage(Err(StorageReason::NoSrvMount));
        assert_eq!(state.begin_delete(), Err(ProblemKind::StorageUnavailable));
        state.set_storage(Ok(vec![entry("app")]));
        state.begin_action(ComposeAction::Stop).unwrap();
        assert_eq!(state.begin_delete(), Err(ProblemKind::Busy));
        assert!(state.deleting().is_none(), "a refused delete changes nothing");
    }

    #[test]
    fn new_project_and_override_names_are_checked_against_the_rules_and_the_list() {
        let state = ready();
        assert_eq!(state.project_name_problem("app"), Some(ProjectNameProblem::Taken));
        assert_eq!(state.project_name_problem("Bad.Name"), Some(ProjectNameProblem::Invalid));
        assert_eq!(state.project_name_problem("web-2"), None);
        let proposed = state.unique_project_name("app");
        assert_ne!(proposed, "app");
        assert!(valid_project_name(&proposed));
        assert_eq!(state.override_name_problem("a.yaml"), Some(FileNameProblem::Taken));
        assert_eq!(state.override_name_problem(MAIN_FILE), Some(FileNameProblem::Invalid), "the main file is not an override");
        assert_eq!(state.override_name_problem(ENV_FILE), Some(FileNameProblem::Invalid));
        assert_eq!(state.override_name_problem("new.yml"), None);
    }

    #[test]
    fn a_file_can_be_deleted_unless_it_is_the_main_file_or_nothing_can_be_edited() {
        let mut state = ready();
        state.open(project(&[("a.yaml", "x")], &[], Some("A=1\n")));
        assert!(state.has_env());
        assert!(!state.can_delete_file(MAIN_FILE));
        assert!(state.can_delete_file("a.yaml"));
        assert!(state.can_delete_file(ENV_FILE));
        state.set_dock_running(false);
        assert!(!state.can_delete_file("a.yaml"));
    }

    #[test]
    fn the_selected_yaml_file_is_linted_and_the_env_file_is_not() {
        let mut state = ready();
        assert!(state.lint_selected().is_empty());
        state.edit_file(MAIN_FILE, "x: 1\n".into());
        assert!(state.lint_selected().iter().any(|i| i.kind == YamlLintKind::NoServices));
        state.open(project(&[], &[], Some("A=1\n\tB=2\n")));
        assert!(state.select_file(ENV_FILE));
        assert!(state.lint_selected().is_empty(), "the environment file is not YAML");
    }

    #[test]
    fn a_published_port_links_only_when_the_host_reaches_it() {
        assert_eq!(port_link("0.0.0.0:8080->80/tcp").url.as_deref(), Some("http://localhost:8080/"));
        assert_eq!(port_link("127.0.0.1:8081->80/tcp").url.as_deref(), Some("http://localhost:8081/"));
        assert_eq!(port_link("[::]:8082->80/tcp").url.as_deref(), Some("http://localhost:8082/"));
        assert_eq!(port_link("192.168.1.5:8084->80/tcp").url, None, "another address");
        assert_eq!(port_link("8080-8081->80-81/tcp").url, None, "a range");
        assert_eq!(port_link("80/tcp").url, None, "not published");
        assert_eq!(port_link("0.0.0.0:0->80/tcp").url, None, "no host port");
        assert_eq!(port_link("0.0.0.0:8080->80/tcp").text, "0.0.0.0:8080->80/tcp", "the engine's text stays");
    }

    #[test]
    fn the_services_table_has_a_row_per_service_with_its_links_and_the_tone() {
        let mut state = ready();
        assert_eq!(state.service_rows(), None, "nothing before a read");
        let web = ServiceStatus {
            service: "web".into(),
            name: "app-web-1".into(),
            state: "running".into(),
            health: String::new(),
            status_text: "Up".into(),
            image: "nginx:alpine".into(),
            ports: vec!["0.0.0.0:8080->80/tcp".into()],
        };
        assert!(state.status_finished("app", Ok(vec![web])));
        let rows = state.service_rows().expect("read");
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].service.as_str(), rows[0].image.as_str()), ("web", "nginx:alpine"));
        assert_eq!(rows[0].ports[0].url.as_deref(), Some("http://localhost:8080/"));
        assert_eq!(state.tone("app"), StatusTone::Running);
    }

    #[test]
    fn the_project_templates_end_with_an_empty_project_and_the_overrides_start_with_a_blank_one() {
        let projects: Vec<String> = project_templates().iter().map(|t| t.id.to_owned()).collect();
        assert_eq!(projects, ["web-database", "single-service", EMPTY_PROJECT_ID]);
        for template in project_templates() {
            let main = template.files.iter().find(|f| f.name == MAIN_FILE).expect("a main file");
            assert!(lint_yaml(&main.text, true).is_empty(), "{} lints clean", template.id);
        }
        let overrides: Vec<&str> = override_templates().iter().map(|t| t.id).collect();
        assert_eq!(overrides, [BLANK_OVERRIDE_ID, "override-port", "override-env", "override-config"]);
        for template in override_templates() {
            assert!(template.files.iter().all(|f| f.name != MAIN_FILE));
            assert!(lint_yaml(&template.files[0].text, false).is_empty(), "{} lints clean", template.id);
        }
    }
}
