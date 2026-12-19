//! The container editor's state machine (doc section 3.9, phase 2b slice A): what the edit window shows and
//! which step it is on. Pure: no egui and no engine call. The UI reads the engine (see `container_editor`
//! in the dockui crate), feeds the results in with [`EditorState::loaded`] and [`EditorState::finished`], and
//! runs the [`ApplyJob`] that [`EditorState::confirm`] returns.
//!
//! Phases: `Loading` -> `Editing` <-> `Confirming` -> `Applying` -> `Done` or `Failed`. A failed load can be
//! retried, and a recreate that rolled back can be retried from the confirm step. Every edit helper is a no-op
//! outside `Editing`, and every edit re-runs the checks ([`EditorState::problems`]).

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use crate::api::{self, ContainerSummary, Proto};
use crate::desktop_access::LABEL_DESKTOP;
use crate::edit::{
    self, ContainerForm, FormField, FormProblem, PortRow, ProblemKind, RestartChoice, VolumeKind, VolumeRow,
};
use crate::recreate::{self, RecreateError, RecreateOutcome, RecreateStep};
use crate::templates::free_host_port;

/// Label on the desktop container: `"1"` when its X11 socket directory is shared with other containers.
pub const LABEL_DESKTOP_X11: &str = "io.myvm.desktop.x11";

/// What the UI read from the engine when the editor opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedData {
    /// The container's inspect JSON, which [`edit::create_body_from_form`] starts from.
    pub container: Value,
    /// The form built from `container` and its image (see [`edit::form_from_inspect`]).
    pub form: ContainerForm,
    /// Files changed inside the container, or `None` when the engine could not say.
    pub changes: Option<usize>,
    /// Every container, running or not. Used for the ports and names the other containers hold.
    pub containers: Vec<ContainerSummary>,
    /// The names of the named volumes on the engine.
    pub volumes: Vec<String>,
}

/// Where the editor is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// Reading the container from the engine.
    Loading,
    /// The form can be changed.
    Editing,
    /// The user reviews the diff and the loss warning. The form is frozen.
    Confirming,
    /// The recreate is running. `step` is the last step reported (`None` until the first one).
    Applying { step: Option<RecreateStep> },
    /// The recreate finished.
    Done(RecreateOutcome),
    /// The load or the recreate failed.
    Failed(Failure),
}

/// Why the editor failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The container could not be read, or the change could not be prepared. Nothing was changed on the engine.
    Load(String),
    /// The recreate failed at one step. `RecreateError::rolled_back` says whether the old container is back.
    Apply(RecreateError),
}

/// The engine work of an apply, in the order the UI runs it: create the new named volumes, then recreate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyJob {
    /// The id of the container being replaced.
    pub old_id: String,
    /// The name the new container gets.
    pub name: String,
    /// The create body for the new container.
    pub body: Value,
    /// Named volumes the form uses that the engine does not have yet.
    pub create_volumes: Vec<String>,
}

/// What the user is warned about before a recreate. The UI turns it into text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LossWarning {
    /// Files changed inside the container's own filesystem are lost (`count` of them).
    ChangedFiles { count: usize },
    /// Anonymous volumes stay with the old container and are not attached to the new one. `paths` are their mount points.
    AnonymousVolumes { paths: Vec<String> },
    /// Both at once.
    ChangedFilesAndAnonymousVolumes { count: usize, paths: Vec<String> },
}

/// The warning for a recreate, or `None` when nothing the user made is lost. Named volumes and bind mounts
/// are kept by a recreate, so they never warrant one.
pub fn loss_warning(changes: Option<usize>, kept_anonymous: &[String]) -> Option<LossWarning> {
    let count = changes.unwrap_or(0);
    match (count > 0, kept_anonymous.is_empty()) {
        (false, true) => None,
        (true, true) => Some(LossWarning::ChangedFiles { count }),
        (false, false) => Some(LossWarning::AnonymousVolumes { paths: kept_anonymous.to_vec() }),
        (true, false) => {
            Some(LossWarning::ChangedFilesAndAnonymousVolumes { count, paths: kept_anonymous.to_vec() })
        }
    }
}

/// The host ports that containers other than `own_id` publish. The container's own ports are not in the set,
/// so keeping them is not a conflict.
pub fn taken_by_others(containers: &[ContainerSummary], own_id: &str) -> HashSet<u16> {
    containers
        .iter()
        .filter(|c| c.id != own_id)
        .flat_map(|c| c.ports.iter().filter_map(|p| p.public_port))
        .collect()
}

/// The names of the containers other than `own_id`, without the leading slash.
fn other_names(containers: &[ContainerSummary], own_id: &str) -> HashSet<String> {
    containers
        .iter()
        .filter(|c| c.id != own_id)
        .flat_map(|c| c.names.iter())
        .map(|name| name.trim_start_matches('/').to_owned())
        .collect()
}

/// Whether the desktop runs with X11 shared, read from its label on any container in the list.
pub fn desktop_x11_on(containers: &[ContainerSummary]) -> bool {
    containers.iter().any(|c| c.labels.get(LABEL_DESKTOP_X11).is_some_and(|value| value == "1"))
}

/// Whether a container carries the desktop label (`io.myvm.desktop=1`).
pub fn is_on_desktop(labels: &BTreeMap<String, String>) -> bool {
    labels.get(LABEL_DESKTOP).is_some_and(|value| value == "1")
}

/// A free host port for a new row: `preferred` when nothing takes it, otherwise the next free one. `taken`
/// holds the host ports the form already uses, so a suggestion never repeats one of them.
pub fn suggest_host_port(preferred: u16, taken: &HashSet<u16>) -> u16 {
    free_host_port(preferred, taken)
}

// ---------------------------------------------------------------------------------------------
// Command text and `.env` text
// ---------------------------------------------------------------------------------------------

/// Why command text cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitError {
    /// A double quote is not closed.
    UnclosedQuote,
    /// The text ends with a backslash.
    TrailingBackslash,
}

impl SplitError {
    fn problem(self) -> ProblemKind {
        match self {
            Self::UnclosedQuote => ProblemKind::CommandUnclosedQuote,
            Self::TrailingBackslash => ProblemKind::CommandTrailingBackslash,
        }
    }
}

/// Split command text into words, the way a shell would. Whitespace separates words. Double quotes group
/// words (spaces inside them are kept), and a backslash takes the next character literally, inside quotes or
/// out. An empty pair of quotes is an empty word. An unclosed quote or a trailing backslash is an error.
pub fn split_words(text: &str) -> Result<Vec<String>, SplitError> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut in_quotes = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(next) => {
                    current.push(next);
                    in_word = true;
                }
                None => return Err(SplitError::TrailingBackslash),
            },
            '"' => {
                in_quotes = !in_quotes;
                in_word = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            c => {
                current.push(c);
                in_word = true;
            }
        }
    }
    if in_quotes {
        return Err(SplitError::UnclosedQuote);
    }
    if in_word {
        words.push(current);
    }
    Ok(words)
}

/// The text that [`split_words`] reads back as `words`. A word with spaces, quotes, backslashes or nothing in it
/// is wrapped in double quotes, and the quotes and backslashes inside it are escaped.
pub fn join_words(words: &[String]) -> String {
    words.iter().map(|word| join_word(word)).collect::<Vec<_>>().join(" ")
}

fn join_word(word: &str) -> String {
    let plain = !word.is_empty() && word.chars().all(|c| !c.is_whitespace() && c != '"' && c != '\\');
    if plain {
        return word.to_owned();
    }
    let mut out = String::from('"');
    for c in word.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The `NAME=value` pairs in pasted `.env` text. Blank lines and `#` comments are skipped, a leading `export `
/// is dropped, the value is trimmed, and one pair of matching quotes around it is removed. A line with no `=`
/// or an empty name is skipped too. Only the first `=` splits a line, so a value may contain `=`.
pub fn parse_env_paste(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let line = line.strip_prefix("export ").map_or(line, str::trim_start);
            let (name, value) = line.split_once('=')?;
            let name = name.trim();
            if name.is_empty() {
                return None;
            }
            Some((name.to_owned(), unquote(value.trim()).to_owned()))
        })
        .collect()
}

/// Remove one pair of matching double or single quotes around `text`.
fn unquote(text: &str) -> &str {
    for quote in ['"', '\''] {
        if text.len() >= 2 && text.starts_with(quote) && text.ends_with(quote) {
            return &text[1..text.len() - 1];
        }
    }
    text
}

// ---------------------------------------------------------------------------------------------
// The state machine
// ---------------------------------------------------------------------------------------------

/// One container's edit, from loading to the end of the recreate.
#[derive(Debug, Clone)]
pub struct EditorState {
    container_id: String,
    /// The name the container had when the editor was asked to open it.
    name: String,
    /// The "Recreate with desktop" entry point: the desktop settings are applied on load.
    desktop_requested: bool,
    phase: Phase,
    /// Whether [`EditorState::loaded`] has accepted data (a retry after a later failure goes to `Editing`).
    loaded: bool,
    old: Value,
    before: ContainerForm,
    form: ContainerForm,
    changes: Option<usize>,
    taken_ports: HashSet<u16>,
    other_names: HashSet<String>,
    known_volumes: HashSet<String>,
    entrypoint_text: String,
    cmd_text: String,
    entrypoint_error: Option<SplitError>,
    cmd_error: Option<SplitError>,
    problems: Vec<FormProblem>,
}

impl EditorState {
    /// A new editor in `Loading`. `name` is shown until the container is read.
    pub fn new(container_id: &str, name: &str, desktop_requested: bool) -> Self {
        Self {
            container_id: container_id.to_owned(),
            name: name.to_owned(),
            desktop_requested,
            phase: Phase::Loading,
            loaded: false,
            old: Value::Null,
            before: ContainerForm::default(),
            form: ContainerForm::default(),
            changes: None,
            taken_ports: HashSet::new(),
            other_names: HashSet::new(),
            known_volumes: HashSet::new(),
            entrypoint_text: String::new(),
            cmd_text: String::new(),
            entrypoint_error: None,
            cmd_error: None,
            problems: Vec::new(),
        }
    }

    // ----- reading the state ---------------------------------------------------------------------

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn container_id(&self) -> &str {
        &self.container_id
    }

    /// The container's name: the one it has on the engine once loaded, else the name it was opened with.
    pub fn name(&self) -> &str {
        if self.loaded { &self.before.name } else { &self.name }
    }

    pub fn desktop_requested(&self) -> bool {
        self.desktop_requested
    }

    /// The form as the user has changed it.
    pub fn form(&self) -> &ContainerForm {
        &self.form
    }

    /// The form as the container is now.
    pub fn before(&self) -> &ContainerForm {
        &self.before
    }

    /// The container's inspect JSON.
    pub fn old(&self) -> &Value {
        &self.old
    }

    /// Files changed inside the container, or `None` while loading or when the engine could not say.
    pub fn changes(&self) -> Option<usize> {
        self.changes
    }

    /// Every problem with the form, recomputed after each change. Empty means the form can be applied.
    pub fn problems(&self) -> &[FormProblem] {
        &self.problems
    }

    /// The first problem about `field`, for a row or a text box. The UI translates its kind.
    pub fn problem_for(&self, field: &FormField) -> Option<&ProblemKind> {
        self.problems.iter().find(|p| &p.field == field).map(|p| &p.kind)
    }

    /// Whether the form differs from the container.
    pub fn dirty(&self) -> bool {
        self.loaded && self.form != self.before
    }

    /// One line per change, in English (see [`edit::diff_forms`]).
    pub fn diff_lines(&self) -> Vec<String> {
        edit::diff_forms(&self.before, &self.form)
    }

    /// The changes as items, so the UI can translate each one (see [`edit::diff_items`]).
    pub fn diff_items(&self) -> Vec<edit::DiffItem> {
        edit::diff_items(&self.before, &self.form)
    }

    /// The names of the named volumes on the engine, sorted, for the volume picker.
    pub fn volume_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.known_volumes.iter().cloned().collect();
        names.sort();
        names
    }

    /// The loss warning for the confirm step.
    pub fn warning(&self) -> Option<LossWarning> {
        loss_warning(self.changes, &self.form.kept_anonymous)
    }

    /// The entrypoint as the user typed it. It can differ from the form while the text has an error.
    pub fn entrypoint_text(&self) -> &str {
        &self.entrypoint_text
    }

    /// The command as the user typed it.
    pub fn cmd_text(&self) -> &str {
        &self.cmd_text
    }

    pub fn entrypoint_error(&self) -> Option<SplitError> {
        self.entrypoint_error
    }

    pub fn cmd_error(&self) -> Option<SplitError> {
        self.cmd_error
    }

    /// Whether the Review button is enabled: the form is editing, changed, and has no problems.
    pub fn can_review(&self) -> bool {
        self.phase == Phase::Editing && self.dirty() && self.problems.is_empty()
    }

    /// A free host port for a new port row. Ports the form already uses are skipped, along with the ports of
    /// other containers.
    pub fn suggest_port(&self, preferred: u16) -> u16 {
        let mut taken = self.taken_ports.clone();
        taken.extend(self.form.ports.iter().filter_map(|p| p.host));
        suggest_host_port(preferred, &taken)
    }

    // ----- the load ------------------------------------------------------------------------------

    /// The result of the load. Only accepted while `Loading`. A failed load goes to `Failed(Load)`. When the editor
    /// was opened with [`EditorState::new`]`(.., true)`, the desktop settings are applied, and the editor goes
    /// straight to `Confirming` when that change is valid and changes something.
    pub fn loaded(&mut self, result: Result<LoadedData, String>) {
        if self.phase != Phase::Loading {
            return;
        }
        let data = match result {
            Ok(data) => data,
            Err(message) => {
                self.phase = Phase::Failed(Failure::Load(message));
                return;
            }
        };
        let LoadedData { container, form, changes, containers, volumes } = data;
        let x11 = desktop_x11_on(&containers);
        self.taken_ports = taken_by_others(&containers, &self.container_id);
        self.other_names = other_names(&containers, &self.container_id);
        self.known_volumes = volumes.into_iter().collect();
        self.old = container;
        self.before = form.clone();
        self.form = form;
        self.changes = changes;
        self.entrypoint_text = join_words(self.form.entrypoint.as_deref().unwrap_or_default());
        self.cmd_text = join_words(self.form.cmd.as_deref().unwrap_or_default());
        self.entrypoint_error = None;
        self.cmd_error = None;
        self.loaded = true;
        self.phase = Phase::Editing;
        if self.desktop_requested {
            edit::apply_desktop(&mut self.form, x11);
        }
        self.revalidate();
        if self.desktop_requested && self.can_review() {
            self.phase = Phase::Confirming;
        }
    }

    // ----- editing (only in `Editing`) -----------------------------------------------------------

    /// Run `change` on the form and re-check it. Does nothing outside `Editing`.
    fn edit_form(&mut self, change: impl FnOnce(&mut ContainerForm)) {
        if self.phase != Phase::Editing {
            return;
        }
        change(&mut self.form);
        self.revalidate();
    }

    pub fn set_name(&mut self, name: &str) {
        self.edit_form(|f| f.name = name.to_owned());
    }

    pub fn set_tty(&mut self, tty: bool) {
        self.edit_form(|f| f.tty = tty);
    }

    pub fn set_open_stdin(&mut self, open_stdin: bool) {
        self.edit_form(|f| f.open_stdin = open_stdin);
    }

    pub fn set_restart(&mut self, restart: RestartChoice) {
        self.edit_form(|f| f.restart = restart);
    }

    /// Add an empty environment row. It is a problem until it has a name.
    pub fn add_env_row(&mut self) {
        self.edit_form(|f| f.env.push((String::new(), String::new())));
    }

    /// Replace the variable at `index`. An index past the end does nothing.
    pub fn set_env(&mut self, index: usize, name: &str, value: &str) {
        self.edit_form(|f| {
            if let Some(slot) = f.env.get_mut(index) {
                *slot = (name.to_owned(), value.to_owned());
            }
        });
    }

    pub fn remove_env(&mut self, index: usize) {
        self.edit_form(|f| {
            if index < f.env.len() {
                f.env.remove(index);
            }
        });
    }

    pub fn move_env(&mut self, from: usize, to: usize) {
        self.edit_form(|f| move_row(&mut f.env, from, to));
    }

    /// Paste `.env` text (see [`parse_env_paste`]). A name the form already has takes the pasted value; the
    /// others are added at the end.
    pub fn paste_env(&mut self, text: &str) {
        let entries = parse_env_paste(text);
        self.edit_form(|f| {
            for (name, value) in entries {
                match f.env.iter_mut().find(|entry| entry.0 == name) {
                    Some(slot) => slot.1 = value,
                    None => f.env.push((name, value)),
                }
            }
        });
    }

    pub fn add_port(&mut self, row: PortRow) {
        self.edit_form(|f| f.ports.push(row));
    }

    pub fn set_port(&mut self, index: usize, row: PortRow) {
        self.edit_form(|f| {
            if let Some(slot) = f.ports.get_mut(index) {
                *slot = row;
            }
        });
    }

    pub fn remove_port(&mut self, index: usize) {
        self.edit_form(|f| {
            if index < f.ports.len() {
                f.ports.remove(index);
            }
        });
    }

    pub fn move_port(&mut self, from: usize, to: usize) {
        self.edit_form(|f| move_row(&mut f.ports, from, to));
    }

    pub fn add_volume(&mut self, row: VolumeRow) {
        self.edit_form(|f| f.volumes.push(row));
    }

    pub fn set_volume(&mut self, index: usize, row: VolumeRow) {
        self.edit_form(|f| {
            if let Some(slot) = f.volumes.get_mut(index) {
                *slot = row;
            }
        });
    }

    pub fn remove_volume(&mut self, index: usize) {
        self.edit_form(|f| {
            if index < f.volumes.len() {
                f.volumes.remove(index);
            }
        });
    }

    pub fn move_volume(&mut self, from: usize, to: usize) {
        self.edit_form(|f| move_row(&mut f.volumes, from, to));
    }

    /// Mount `source` (a config file under `/srv/myvm`) at `target`, as the file editor's "Keep as config file" asks.
    /// A row that already uses `target` is replaced (see [`edit::add_config_bind`]). Returns whether the change was
    /// made: it is refused outside `Editing`, as every other edit is.
    pub fn apply_config_bind(&mut self, source: &str, target: &str, read_only: bool) -> bool {
        if self.phase != Phase::Editing {
            return false;
        }
        self.edit_form(|f| edit::add_config_bind(f, source.to_owned(), target.to_owned(), read_only));
        true
    }

    /// The entrypoint from the text. Empty text means the image's entrypoint. Text that cannot be read keeps the
    /// last good entrypoint and is reported as a problem.
    pub fn set_entrypoint_text(&mut self, text: &str) {
        self.set_command(text, true);
    }

    /// The command from the text. Empty text means the image's command.
    pub fn set_cmd_text(&mut self, text: &str) {
        self.set_command(text, false);
    }

    fn set_command(&mut self, text: &str, entrypoint: bool) {
        if self.phase != Phase::Editing {
            return;
        }
        let parsed = split_words(text);
        let (error, words) = match parsed {
            Ok(words) => (None, Some(words)),
            Err(error) => (Some(error), None),
        };
        let value = words.map(|words| (!words.is_empty()).then_some(words));
        if entrypoint {
            self.entrypoint_text = text.to_owned();
            self.entrypoint_error = error;
            if let Some(value) = value {
                self.form.entrypoint = value;
            }
        } else {
            self.cmd_text = text.to_owned();
            self.cmd_error = error;
            if let Some(value) = value {
                self.form.cmd = value;
            }
        }
        self.revalidate();
    }

    /// Re-run every check on the form.
    fn revalidate(&mut self) {
        let mut problems = edit::validate_form(&self.form, &self.taken_ports);
        if self.other_names.contains(&self.form.name) {
            problems.push(FormProblem {
                field: FormField::Name,
                kind: ProblemKind::NameTaken(self.form.name.clone()),
            });
        }
        if let Some(error) = self.entrypoint_error {
            problems.push(FormProblem { field: FormField::Entrypoint, kind: error.problem() });
        }
        if let Some(error) = self.cmd_error {
            problems.push(FormProblem { field: FormField::Command, kind: error.problem() });
        }
        self.problems = problems;
    }

    // ----- the steps -----------------------------------------------------------------------------

    /// Go to the confirm step. Only when [`EditorState::can_review`] holds. Returns whether it moved.
    pub fn request_apply(&mut self) -> bool {
        if self.can_review() {
            self.phase = Phase::Confirming;
            true
        } else {
            false
        }
    }

    /// Back from the confirm step to the form.
    pub fn back(&mut self) {
        if self.phase == Phase::Confirming {
            self.phase = Phase::Editing;
        }
    }

    /// Start the apply. Returns the job to run, and moves to `Applying`. If the create body cannot be built,
    /// the editor fails instead (`Failed(Load)`) and returns `None`.
    pub fn confirm(&mut self) -> Option<ApplyJob> {
        if self.phase != Phase::Confirming {
            return None;
        }
        match edit::create_body_from_form(&self.old, &self.form) {
            Ok(body) => {
                let job = ApplyJob {
                    old_id: self.container_id.clone(),
                    name: self.form.name.clone(),
                    body,
                    create_volumes: self.new_volumes(),
                };
                self.phase = Phase::Applying { step: None };
                Some(job)
            }
            Err(message) => {
                self.phase = Phase::Failed(Failure::Load(message));
                None
            }
        }
    }

    /// The named volumes the form uses that the engine did not have when the editor opened, each once.
    fn new_volumes(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for volume in &self.form.volumes {
            let new = volume.kind == VolumeKind::Named && !self.known_volumes.contains(&volume.source);
            if new && !out.contains(&volume.source) {
                out.push(volume.source.clone());
            }
        }
        out
    }

    /// The recreate reached `step`. Only while `Applying`.
    pub fn progress(&mut self, step: RecreateStep) {
        if matches!(self.phase, Phase::Applying { .. }) {
            self.phase = Phase::Applying { step: Some(step) };
        }
    }

    /// The recreate ended. Only while `Applying`: success goes to `Done`, an error to `Failed(Apply)`.
    pub fn finished(&mut self, result: Result<RecreateOutcome, RecreateError>) {
        if matches!(self.phase, Phase::Applying { .. }) {
            self.phase = match result {
                Ok(outcome) => Phase::Done(outcome),
                Err(error) => Phase::Failed(Failure::Apply(error)),
            };
        }
    }

    /// Try again. A failed load goes back to `Loading` (or to `Editing` when the data is already here). A recreate
    /// that rolled back goes to `Confirming`, so the user confirms again. A recreate that did not roll back, and a
    /// `Done` editor, cannot be retried.
    pub fn retry(&mut self) {
        self.phase = match &self.phase {
            Phase::Failed(Failure::Load(_)) => {
                if self.loaded {
                    Phase::Editing
                } else {
                    Phase::Loading
                }
            }
            Phase::Failed(Failure::Apply(error)) if error.rolled_back => Phase::Confirming,
            _ => return,
        };
    }
}

/// Move the row at `from` to `to`. Indexes past the end do nothing.
fn move_row<T>(rows: &mut Vec<T>, from: usize, to: usize) {
    if from < rows.len() && to < rows.len() && from != to {
        let row = rows.remove(from);
        rows.insert(to, row);
    }
}

/// A port row for the add button: container port and protocol, with the host port left to the engine when
/// `host` is `None`.
pub fn port_row(host: Option<u16>, container: u16, proto: Proto) -> PortRow {
    PortRow { host, container, proto, host_ip: String::new() }
}

// ---------------------------------------------------------------------------------------------
// The engine work. These two are the only functions here that call the engine; the UI runs them in
// background tasks and feeds the results to the state machine above.
// ---------------------------------------------------------------------------------------------

/// Read everything the editor needs: the container, its image, its changed-file count, every container (for
/// the ports and names in use) and the volumes. A missing image is not fatal: without it every variable counts
/// as the container's own, which gives the same new container. A failed change count only hides the warning.
pub fn load_container(port: u16, id: &str) -> Result<LoadedData, String> {
    let container = api::inspect_container_raw(port, id)?;
    let image_ref = container.pointer("/Config/Image").and_then(Value::as_str).unwrap_or_default().to_owned();
    let image = api::inspect_image_raw(port, &image_ref).unwrap_or(Value::Null);
    let form = edit::form_from_inspect(&container, &image)?;
    let changes = api::container_changes(port, id).ok().map(|list| list.len());
    let containers = api::all_containers(port)?;
    let volumes = api::list_volumes(port)?.into_iter().map(|volume| volume.name).collect();
    Ok(LoadedData { container, form, changes, containers, volumes })
}

/// Run the apply job: create the new named volumes, then recreate the container. A failed volume creation
/// happens before anything is stopped, so the old container is untouched, and the error says so.
pub fn run_apply(
    port: u16,
    job: ApplyJob,
    progress: &mut dyn FnMut(RecreateStep),
) -> Result<RecreateOutcome, RecreateError> {
    if !job.create_volumes.is_empty() {
        progress(RecreateStep::Creating);
    }
    for volume in &job.create_volumes {
        if let Err(message) = api::create_volume(port, volume, &BTreeMap::new()) {
            return Err(RecreateError {
                step: RecreateStep::Creating,
                message: format!("could not create the volume {volume}: {message}"),
                rolled_back: true,
                old_kept_as: None,
            });
        }
    }
    let engine = recreate::Live { port };
    recreate::recreate(&engine, &job.old_id, &job.body, &job.name, &mut |step| progress(step))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{MountEntry, PortEntry};
    use serde_json::json;

    const OWN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn summary(id: &str, name: &str, host_ports: &[u16]) -> ContainerSummary {
        ContainerSummary {
            id: id.to_owned(),
            names: vec![format!("/{name}")],
            image: "nginx:alpine".to_owned(),
            state: "running".to_owned(),
            status: "Up 1 minute".to_owned(),
            ports: host_ports
                .iter()
                .map(|p| PortEntry { public_port: Some(*p), private_port: Some(80), kind: "tcp".to_owned() })
                .collect(),
            labels: BTreeMap::new(),
            mounts: Vec::<MountEntry>::new(),
        }
    }

    /// The form of a container `web` from `nginx:alpine`: one variable, a command, port 8080 -> 80, a named
    /// volume `data` at `/data`, and the restart policy `unless-stopped`.
    fn form() -> ContainerForm {
        ContainerForm {
            name: "web".to_owned(),
            image: "nginx:alpine".to_owned(),
            env: vec![("MODE".to_owned(), "dev".to_owned())],
            entrypoint: None,
            cmd: Some(vec!["nginx".to_owned(), "-g".to_owned(), "daemon off;".to_owned()]),
            ports: vec![PortRow { host: Some(8080), container: 80, proto: Proto::Tcp, host_ip: String::new() }],
            volumes: vec![VolumeRow {
                kind: VolumeKind::Named,
                source: "data".to_owned(),
                target: "/data".to_owned(),
                read_only: false,
            }],
            restart: RestartChoice::UnlessStopped,
            network_mode: "bridge".to_owned(),
            ..ContainerForm::default()
        }
    }

    /// The inspect JSON the create body starts from. Only `Id`, `Config` and `HostConfig` matter here.
    fn old_json() -> Value {
        json!({
            "Id": OWN,
            "Name": "/web",
            "Config": {"Image": "nginx:alpine", "Env": ["MODE=dev"], "Cmd": ["nginx"], "Labels": {}},
            "HostConfig": {"RestartPolicy": {"Name": "unless-stopped", "MaximumRetryCount": 0}, "NetworkMode": "bridge"}
        })
    }

    /// Loaded data: the container itself (published on 8080), another container on 9000, and the volume `data`.
    fn data() -> LoadedData {
        LoadedData {
            container: old_json(),
            form: form(),
            changes: Some(3),
            containers: vec![summary(OWN, "web", &[8080]), summary(OTHER, "db", &[9000])],
            volumes: vec!["data".to_owned()],
        }
    }

    /// The English text of the problem about `field`, for the assertions.
    fn msg(state: &EditorState, field: FormField) -> Option<String> {
        state.problem_for(&field).map(ProblemKind::english)
    }

    /// An editor loaded from [`data`], in `Editing`.
    fn editing() -> EditorState {
        let mut state = EditorState::new(OWN, "web", false);
        state.loaded(Ok(data()));
        assert_eq!(state.phase(), &Phase::Editing);
        state
    }

    /// An editor in `Confirming` with one change (a new variable).
    fn confirming() -> EditorState {
        let mut state = editing();
        state.add_env_row();
        state.set_env(1, "LEVEL", "debug");
        assert!(state.request_apply());
        state
    }

    fn recreate_done() -> RecreateOutcome {
        RecreateOutcome { new_id: "c".repeat(64), old_removed: true, old_kept_as: None, old_remove_error: None }
    }

    fn recreate_error(rolled_back: bool) -> RecreateError {
        RecreateError {
            step: RecreateStep::Starting,
            message: "the port is busy".to_owned(),
            rolled_back,
            old_kept_as: if rolled_back { None } else { Some("web-old-1".to_owned()) },
        }
    }

    // ----- words and .env text -------------------------------------------------------------------

    #[test]
    fn split_words_follows_quotes_and_escapes() {
        assert_eq!(split_words("nginx -g 'daemon off;'").unwrap(), vec!["nginx", "-g", "'daemon", "off;'"]);
        assert_eq!(split_words("sh -c \"echo hi there\"").unwrap(), vec!["sh", "-c", "echo hi there"]);
        assert_eq!(split_words(r"a\ b c").unwrap(), vec!["a b", "c"]);
        assert_eq!(split_words(r#""a\"b""#).unwrap(), vec![r#"a"b"#]);
        assert_eq!(split_words("   ").unwrap(), Vec::<String>::new());
        assert_eq!(split_words("").unwrap(), Vec::<String>::new());
        assert_eq!(split_words("\"\" x").unwrap(), vec!["", "x"]);
        assert_eq!(split_words("a\t\tb").unwrap(), vec!["a", "b"]);
    }

    #[test]
    fn split_words_reports_unbalanced_quotes_and_a_trailing_backslash() {
        assert_eq!(split_words("sh -c \"echo").unwrap_err(), SplitError::UnclosedQuote);
        assert_eq!(split_words("a\\").unwrap_err(), SplitError::TrailingBackslash);
    }

    #[test]
    fn join_words_round_trips_through_split_words() {
        let cases: Vec<Vec<String>> = vec![
            vec![],
            vec!["nginx".into(), "-g".into(), "daemon off;".into()],
            vec![String::new(), "x".into()],
            vec!["a\"b".into(), "c\\".into(), "\\\"".into()],
            vec!["tab\there".into(), " lead".into(), "trail ".into()],
            vec!["plain-word_1.2".into(), "ünïcode 字".into()],
        ];
        for words in cases {
            let text = join_words(&words);
            assert_eq!(split_words(&text).unwrap(), words, "joined as {text:?}");
        }
        assert_eq!(join_words(&["a".into(), "b c".into()]), "a \"b c\"");
        assert_eq!(join_words(&[String::new()]), "\"\"");
    }

    #[test]
    fn parse_env_paste_reads_key_value_lines() {
        let text = "# database\r\nDB_HOST=db\r\n\r\nexport DB_USER = admin \nDB_PASS=\"p=w d\"\nSINGLE='it''s'\nBARE\n=novalue\nURL=https://x/?a=b\nEMPTY=\n";
        assert_eq!(
            parse_env_paste(text),
            vec![
                ("DB_HOST".to_owned(), "db".to_owned()),
                ("DB_USER".to_owned(), "admin".to_owned()),
                ("DB_PASS".to_owned(), "p=w d".to_owned()),
                ("SINGLE".to_owned(), "it''s".to_owned()),
                ("URL".to_owned(), "https://x/?a=b".to_owned()),
                ("EMPTY".to_owned(), String::new()),
            ]
        );
        assert!(parse_env_paste("  \n# only a comment\nno equals").is_empty());
    }

    // ----- pure helpers --------------------------------------------------------------------------

    #[test]
    fn suggest_host_port_skips_taken_ports() {
        let preferred = 47_311;
        let taken: HashSet<u16> = HashSet::from([preferred, preferred + 1]);
        let suggestion = suggest_host_port(preferred, &taken);
        assert!(!taken.contains(&suggestion), "suggested {suggestion}");
        assert_ne!(suggestion, 0);
    }

    #[test]
    fn loss_warning_covers_every_combination() {
        let anon = vec!["/cache".to_owned()];
        assert_eq!(loss_warning(None, &[]), None);
        assert_eq!(loss_warning(Some(0), &[]), None);
        assert_eq!(loss_warning(None, &anon), Some(LossWarning::AnonymousVolumes { paths: anon.clone() }));
        assert_eq!(loss_warning(Some(4), &[]), Some(LossWarning::ChangedFiles { count: 4 }));
        assert_eq!(
            loss_warning(Some(4), &anon),
            Some(LossWarning::ChangedFilesAndAnonymousVolumes { count: 4, paths: anon.clone() })
        );
        assert_eq!(loss_warning(Some(0), &anon), Some(LossWarning::AnonymousVolumes { paths: anon }));
    }

    #[test]
    fn taken_ports_come_from_other_containers_only() {
        let containers = vec![summary(OWN, "web", &[8080]), summary(OTHER, "db", &[9000, 9000])];
        assert_eq!(taken_by_others(&containers, OWN), HashSet::from([9000]));
        assert_eq!(taken_by_others(&containers, OTHER), HashSet::from([8080]));
        assert!(taken_by_others(&[], OWN).is_empty());
    }

    #[test]
    fn desktop_x11_and_desktop_labels_are_read_from_the_labels() {
        let mut desktop = summary(OTHER, "myvm-desktop", &[]);
        desktop.labels.insert(LABEL_DESKTOP_X11.to_owned(), "1".to_owned());
        assert!(desktop_x11_on(&[desktop.clone()]));
        desktop.labels.insert(LABEL_DESKTOP_X11.to_owned(), "0".to_owned());
        assert!(!desktop_x11_on(&[desktop]));
        assert!(!desktop_x11_on(&[summary(OWN, "web", &[])]));
        assert!(is_on_desktop(&BTreeMap::from([(LABEL_DESKTOP.to_owned(), "1".to_owned())])));
        assert!(!is_on_desktop(&BTreeMap::new()));
    }

    // ----- the load ------------------------------------------------------------------------------

    #[test]
    fn a_new_editor_is_loading_and_shows_the_name_it_was_opened_with() {
        let state = EditorState::new(OWN, "web", false);
        assert_eq!(state.phase(), &Phase::Loading);
        assert_eq!(state.name(), "web");
        assert!(!state.dirty());
        assert!(!state.can_review());
        assert_eq!(state.changes(), None);
    }

    #[test]
    fn loading_accepts_the_data_once_and_then_edits() {
        let mut state = EditorState::new(OWN, "web", false);
        state.set_name("renamed");
        assert_eq!(state.form(), &ContainerForm::default(), "edits are no-ops while loading");
        state.loaded(Ok(data()));
        assert_eq!(state.phase(), &Phase::Editing);
        assert_eq!(state.name(), "web");
        assert_eq!(state.changes(), Some(3));
        assert_eq!(state.form(), state.before());
        assert!(!state.dirty());
        assert!(state.problems().is_empty());
        state.loaded(Ok(LoadedData { changes: None, ..data() }));
        assert_eq!(state.changes(), Some(3), "a second load is ignored");
    }

    #[test]
    fn a_failed_load_fails_and_a_retry_loads_again() {
        let mut state = EditorState::new(OWN, "web", false);
        state.loaded(Err("GET /containers/x/json: HTTP 500".to_owned()));
        assert_eq!(state.phase(), &Phase::Failed(Failure::Load("GET /containers/x/json: HTTP 500".to_owned())));
        state.loaded(Ok(data()));
        assert!(matches!(state.phase(), Phase::Failed(_)), "a load result after failing is ignored");
        state.retry();
        assert_eq!(state.phase(), &Phase::Loading);
        state.loaded(Ok(data()));
        assert_eq!(state.phase(), &Phase::Editing);
    }

    #[test]
    fn a_missing_change_count_does_not_fail_the_load() {
        let mut state = EditorState::new(OWN, "web", false);
        state.loaded(Ok(LoadedData { changes: None, ..data() }));
        assert_eq!(state.phase(), &Phase::Editing);
        assert_eq!(state.warning(), None);
    }

    #[test]
    fn taken_ports_exclude_the_own_container_and_count_the_others() {
        let mut state = editing();
        // 8080 is the container's own port, so keeping it is fine.
        assert!(state.problems().is_empty());
        state.add_port(port_row(Some(9000), 81, Proto::Tcp));
        assert_eq!(msg(&state, FormField::Port(1)).as_deref(), Some("Host port 9000 is used by another container"));
        state.set_port(1, port_row(Some(9001), 81, Proto::Tcp));
        assert!(state.problems().is_empty());
    }

    #[test]
    fn a_name_another_container_has_is_a_problem() {
        let mut state = editing();
        state.set_name("db");
        assert_eq!(msg(&state, FormField::Name).as_deref(), Some("A container named db already exists"));
        assert!(!state.can_review());
        state.set_name("web");
        assert!(state.problems().is_empty());
    }

    // ----- editing -------------------------------------------------------------------------------

    #[test]
    fn dirty_tracks_the_form_against_the_container() {
        let mut state = editing();
        state.set_tty(true);
        assert!(state.dirty());
        assert_eq!(state.diff_lines(), vec!["Terminal (TTY): no -> yes".to_owned()]);
        state.set_tty(false);
        assert!(!state.dirty());
        assert!(state.diff_lines().is_empty());
    }

    #[test]
    fn every_row_helper_changes_the_form_and_rechecks_it() {
        let mut state = editing();
        state.add_env_row();
        assert_eq!(
            msg(&state, FormField::Env(1)).as_deref(),
            Some("A variable name cannot be empty or contain '=' or spaces")
        );
        state.set_env(1, "A", "1");
        assert!(state.problems().is_empty());
        state.set_env(1, "MODE", "1");
        assert_eq!(msg(&state, FormField::Env(1)).as_deref(), Some("Variable MODE is set twice"));
        state.set_env(1, "B", "2");
        state.move_env(0, 1);
        assert_eq!(state.form().env, vec![("B".to_owned(), "2".to_owned()), ("MODE".to_owned(), "dev".to_owned())]);
        state.remove_env(0);
        assert_eq!(state.form().env, vec![("MODE".to_owned(), "dev".to_owned())]);
        state.remove_env(9);
        state.set_env(9, "X", "y");
        state.move_env(0, 9);
        assert_eq!(state.form().env.len(), 1);

        state.add_port(port_row(None, 6379, Proto::Udp));
        assert!(state.problems().is_empty(), "a random host port is fine");
        state.add_port(port_row(Some(0), 1, Proto::Tcp));
        assert_eq!(msg(&state, FormField::Port(2)).as_deref(), Some("The host port must be from 1 to 65535"));
        state.remove_port(2);
        state.add_port(port_row(Some(7000), 0, Proto::Tcp));
        assert_eq!(msg(&state, FormField::Port(2)).as_deref(), Some("The container port must be from 1 to 65535"));
        state.remove_port(2);
        state.move_port(0, 0);
        state.move_port(0, 9);
        assert_eq!(state.form().ports.len(), 2);

        state.add_volume(VolumeRow { kind: VolumeKind::Bind, source: "relative".into(), target: "/x".into(), read_only: true });
        assert_eq!(msg(&state, FormField::Volume(1)).as_deref(), Some("The host path must be absolute (start with /)"));
        state.set_volume(1, VolumeRow { kind: VolumeKind::Bind, source: "/srv/x".into(), target: "/x".into(), read_only: true });
        assert!(state.problems().is_empty());
        state.add_volume(VolumeRow { kind: VolumeKind::Named, source: "cache".into(), target: "/x".into(), read_only: false });
        assert_eq!(msg(&state, FormField::Volume(2)).as_deref(), Some("/x is already mounted"));
        state.move_volume(1, 2);
        assert_eq!(state.form().volumes[1].source, "cache");
        state.remove_volume(1);
        state.remove_volume(7);
        assert_eq!(state.form().volumes.len(), 2);
    }

    #[test]
    fn paste_env_updates_known_names_and_adds_the_rest() {
        let mut state = editing();
        state.paste_env("# comment\nMODE=prod\nLEVEL=\"warn\"\n");
        assert_eq!(
            state.form().env,
            vec![("MODE".to_owned(), "prod".to_owned()), ("LEVEL".to_owned(), "warn".to_owned())]
        );
        assert!(state.dirty());
    }

    #[test]
    fn command_text_becomes_the_command_and_empty_text_means_the_image_default() {
        let mut state = editing();
        assert_eq!(state.cmd_text(), "nginx -g \"daemon off;\"");
        state.set_entrypoint_text("sh -c \"echo hi there\"");
        assert_eq!(state.form().entrypoint, Some(vec!["sh".into(), "-c".into(), "echo hi there".into()]));
        assert_eq!(state.entrypoint_text(), "sh -c \"echo hi there\"");
        state.set_entrypoint_text("   ");
        assert_eq!(state.form().entrypoint, None);
        state.set_cmd_text("");
        assert_eq!(state.form().cmd, None);
        assert!(state.dirty());
    }

    #[test]
    fn unbalanced_command_text_keeps_the_last_good_value_and_blocks_review() {
        let mut state = confirming();
        state.back();
        let before_cmd = state.form().cmd.clone();
        state.set_cmd_text("sh -c \"echo");
        assert_eq!(state.cmd_error(), Some(SplitError::UnclosedQuote));
        assert_eq!(state.form().cmd, before_cmd, "the form keeps the last good command");
        assert_eq!(state.cmd_text(), "sh -c \"echo", "the typed text is kept");
        assert_eq!(msg(&state, FormField::Command).as_deref(), Some("a double quote is not closed"));
        assert!(!state.can_review());
        state.set_cmd_text("sh -c echo");
        assert_eq!(state.cmd_error(), None);
        assert!(state.problems().is_empty());
        state.set_entrypoint_text("\\");
        assert_eq!(msg(&state, FormField::Entrypoint).as_deref(), Some("the text ends with a backslash"));
    }

    #[test]
    fn helpers_outside_editing_are_no_ops() {
        let mut state = EditorState::new(OWN, "web", false);
        state.add_env_row();
        state.set_restart(RestartChoice::Always);
        assert_eq!(state.form(), &ContainerForm::default());

        let mut state = confirming();
        let before = state.form().clone();
        state.set_name("other");
        state.add_port(port_row(Some(7000), 80, Proto::Tcp));
        state.paste_env("A=1");
        state.set_cmd_text("x");
        assert_eq!(state.form(), &before);
        assert_eq!(state.phase(), &Phase::Confirming);
    }

    #[test]
    fn suggest_port_skips_the_other_containers_and_the_form() {
        let state = editing();
        // 9000 belongs to `db`; 8080 is in the form.
        let suggestion = state.suggest_port(9000);
        assert!(suggestion != 9000 && suggestion != 8080, "suggested {suggestion}");
    }

    // ----- review and apply ----------------------------------------------------------------------

    #[test]
    fn review_needs_a_change_without_problems() {
        let mut state = editing();
        assert!(!state.request_apply(), "nothing changed");
        assert_eq!(state.phase(), &Phase::Editing);
        state.set_name("web-two");
        state.add_env_row();
        assert!(!state.request_apply(), "a blank variable is a problem");
        state.set_env(1, "X", "1");
        assert!(state.request_apply());
        assert_eq!(state.phase(), &Phase::Confirming);
        state.back();
        assert_eq!(state.phase(), &Phase::Editing);
        state.back();
        assert_eq!(state.phase(), &Phase::Editing, "back does nothing outside Confirming");
    }

    #[test]
    fn confirm_builds_the_job_with_only_the_new_named_volumes() {
        let mut state = confirming();
        state.back();
        state.add_volume(VolumeRow { kind: VolumeKind::Named, source: "fresh".into(), target: "/fresh".into(), read_only: false });
        state.add_volume(VolumeRow { kind: VolumeKind::Named, source: "fresh".into(), target: "/fresh2".into(), read_only: false });
        state.add_volume(VolumeRow { kind: VolumeKind::Bind, source: "/srv/x".into(), target: "/x".into(), read_only: false });
        assert!(state.request_apply());
        let job = state.confirm().expect("a job");
        assert_eq!(job.old_id, OWN);
        assert_eq!(job.name, "web");
        assert_eq!(job.create_volumes, vec!["fresh".to_owned()]);
        assert_eq!(job.body["Image"], json!("nginx:alpine"));
        assert_eq!(job.body["Env"], json!(["MODE=dev", "LEVEL=debug"]));
        assert_eq!(job.body["HostConfig"]["Binds"], json!(["data:/data", "fresh:/fresh", "fresh:/fresh2", "/srv/x:/x"]));
        assert_eq!(state.phase(), &Phase::Applying { step: None });
    }

    #[test]
    fn confirm_without_a_review_returns_nothing() {
        let mut state = editing();
        assert!(state.confirm().is_none());
        assert_eq!(state.phase(), &Phase::Editing);
    }

    #[test]
    fn a_renamed_container_gets_the_new_name_in_the_job() {
        let mut state = editing();
        state.set_name("web-2");
        assert!(state.request_apply());
        let job = state.confirm().unwrap();
        assert_eq!(job.name, "web-2");
        assert!(job.create_volumes.is_empty(), "the volume exists already");
    }

    #[test]
    fn progress_and_finish_move_only_while_applying() {
        let mut state = confirming();
        state.progress(RecreateStep::Stopping);
        assert_eq!(state.phase(), &Phase::Confirming, "progress before confirm is ignored");
        state.finished(Ok(recreate_done()));
        assert_eq!(state.phase(), &Phase::Confirming, "a result before confirm is ignored");

        state.confirm().unwrap();
        state.progress(RecreateStep::Stopping);
        assert_eq!(state.phase(), &Phase::Applying { step: Some(RecreateStep::Stopping) });
        state.progress(RecreateStep::WaitingRunning);
        assert_eq!(state.phase(), &Phase::Applying { step: Some(RecreateStep::WaitingRunning) });
        state.finished(Ok(recreate_done()));
        assert_eq!(state.phase(), &Phase::Done(recreate_done()));
        state.progress(RecreateStep::Creating);
        state.finished(Err(recreate_error(true)));
        assert_eq!(state.phase(), &Phase::Done(recreate_done()), "a finished editor stays finished");
    }

    #[test]
    fn a_failed_recreate_records_the_error() {
        let mut state = confirming();
        state.confirm().unwrap();
        state.finished(Err(recreate_error(false)));
        assert_eq!(state.phase(), &Phase::Failed(Failure::Apply(recreate_error(false))));
    }

    #[test]
    fn retry_goes_back_to_confirming_only_after_a_rollback() {
        let mut state = confirming();
        state.confirm().unwrap();
        state.finished(Err(recreate_error(true)));
        state.retry();
        assert_eq!(state.phase(), &Phase::Confirming);
        state.confirm().unwrap();
        state.finished(Err(recreate_error(false)));
        state.retry();
        assert_eq!(state.phase(), &Phase::Failed(Failure::Apply(recreate_error(false))), "no retry without a rollback");
    }

    #[test]
    fn retry_after_a_load_failure_reloads_or_goes_back_to_editing() {
        let mut state = EditorState::new(OWN, "web", false);
        state.loaded(Err("boom".to_owned()));
        state.retry();
        assert_eq!(state.phase(), &Phase::Loading);

        let mut state = editing();
        state.confirm();
        assert_eq!(state.phase(), &Phase::Editing, "confirm needs Confirming");
        let mut state = confirming();
        state.confirm().unwrap();
        state.finished(Err(recreate_error(true)));
        state.retry();
        assert_eq!(state.phase(), &Phase::Confirming);
    }

    #[test]
    fn a_body_that_cannot_be_built_fails_the_load_without_applying() {
        let mut state = EditorState::new(OWN, "web", false);
        let mut broken = data();
        broken.container = json!({"Id": OWN});
        state.loaded(Ok(broken));
        state.set_tty(true);
        assert!(state.request_apply());
        assert!(state.confirm().is_none());
        assert!(matches!(state.phase(), Phase::Failed(Failure::Load(_))));
        state.retry();
        assert_eq!(state.phase(), &Phase::Editing, "a loaded editor goes back to editing");
    }

    #[test]
    fn the_loss_warning_follows_the_changes_and_the_anonymous_volumes() {
        let state = editing();
        assert_eq!(state.warning(), Some(LossWarning::ChangedFiles { count: 3 }));
        let mut data = data();
        data.changes = Some(0);
        data.form.kept_anonymous = vec!["/var/lib/cache".to_owned()];
        let mut state = EditorState::new(OWN, "web", false);
        state.loaded(Ok(data));
        assert_eq!(
            state.warning(),
            Some(LossWarning::AnonymousVolumes { paths: vec!["/var/lib/cache".to_owned()] })
        );
    }

    // ----- the desktop entry point -------------------------------------------------------------

    #[test]
    fn recreate_with_desktop_goes_straight_to_confirming() {
        let mut state = EditorState::new(OWN, "web", true);
        assert!(state.desktop_requested());
        state.loaded(Ok(data()));
        assert_eq!(state.phase(), &Phase::Confirming);
        assert!(state.form().labels_add.contains_key(LABEL_DESKTOP));
        assert_eq!(state.form().shm_size, Some(crate::desktop_access::APP_SHM_BYTES));
        assert!(state.form().volumes.iter().any(|v| v.target == crate::desktop_access::APP_RUN_DIR));
        assert!(state.dirty());
        state.back();
        assert_eq!(state.phase(), &Phase::Editing);
    }

    #[test]
    fn recreate_with_desktop_shares_x11_when_the_desktop_does() {
        let mut desktop = summary(OTHER, "myvm-desktop", &[]);
        desktop.labels.insert(LABEL_DESKTOP_X11.to_owned(), "1".to_owned());
        let mut loaded = data();
        loaded.containers.push(desktop);
        let mut state = EditorState::new(OWN, "web", true);
        state.loaded(Ok(loaded));
        assert!(state.form().env.iter().any(|(name, value)| name == "DISPLAY" && value == ":0"));
    }

    #[test]
    fn recreate_with_desktop_stays_in_editing_when_the_change_has_a_problem() {
        // Port 9000 belongs to `db`, so the desktop change is valid only if the form does not publish it.
        let mut loaded = data();
        loaded.form.ports.push(port_row(Some(9000), 81, Proto::Tcp));
        let mut state = EditorState::new(OWN, "web", true);
        state.loaded(Ok(loaded));
        assert_eq!(state.phase(), &Phase::Editing, "a problem keeps the editor on the form");
        assert_eq!(msg(&state, FormField::Port(1)).as_deref(), Some("Host port 9000 is used by another container"));
        assert!(!state.can_review());
    }

    #[test]
    fn a_plain_edit_never_applies_the_desktop_settings() {
        let state = editing();
        assert!(!state.desktop_requested());
        assert!(!state.form().labels_add.contains_key(LABEL_DESKTOP));
        assert_eq!(state.form().shm_size, None);
    }

    #[test]
    fn apply_config_bind_adds_the_bind_and_the_review_lists_it() {
        let mut state = editing();
        assert!(state.apply_config_bind("/srv/myvm/web/nginx.conf", "/etc/nginx/nginx.conf", false));
        assert_eq!(state.phase(), &Phase::Editing);
        assert!(state.problems().is_empty(), "{:?}", state.problems());
        assert!(state.dirty());
        assert!(state.can_review());
        assert_eq!(
            state.diff_lines(),
            vec!["Config file /srv/myvm/web/nginx.conf -> /etc/nginx/nginx.conf added".to_owned()]
        );
        assert!(state.request_apply());
        let job = state.confirm().expect("a job");
        let binds = job.body["HostConfig"]["Binds"].as_array().expect("binds");
        assert!(binds.iter().any(|b| b == "/srv/myvm/web/nginx.conf:/etc/nginx/nginx.conf"), "{binds:?}");
    }

    #[test]
    fn apply_config_bind_replaces_the_row_with_the_same_target_and_keeps_the_form_valid() {
        let mut state = editing();
        // `data` is a named volume at /data; the config file takes that target instead of adding a second row.
        let rows_before = state.form().volumes.len();
        assert!(state.apply_config_bind("/srv/myvm/web/data.conf", "/data", true));
        assert_eq!(state.form().volumes.len(), rows_before, "the row with that target is replaced");
        let row = state.form().volumes.iter().find(|v| v.target == "/data").expect("a /data row");
        assert_eq!(row.kind, VolumeKind::Bind);
        assert_eq!(row.source, "/srv/myvm/web/data.conf");
        assert!(row.read_only);
        assert!(state.problems().is_empty(), "{:?}", state.problems());
        assert_eq!(state.diff_lines(), vec![
            "Config file /srv/myvm/web/data.conf -> /data (read-only) added".to_owned(),
            "Volume data -> /data removed".to_owned(),
        ]);
    }

    #[test]
    fn apply_config_bind_is_refused_outside_editing_and_changes_nothing() {
        let mut state = confirming();
        let before = state.form().clone();
        assert!(!state.apply_config_bind("/srv/myvm/web/a.conf", "/a", false));
        assert_eq!(state.form(), &before);
        assert_eq!(state.phase(), &Phase::Confirming);

        let mut loading = EditorState::new(OWN, "web", false);
        assert!(!loading.apply_config_bind("/srv/myvm/web/a.conf", "/a", false));
        assert_eq!(loading.form(), &ContainerForm::default());
    }
}
