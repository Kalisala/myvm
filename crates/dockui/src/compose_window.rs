//! The Compose window (phase 2b slice D2): the compose projects in the dock, their files and override files, the merged
//! result, and Up, Down, Restart, Stop, Pull and Logs with their output. Opened from "Compose…" in the Images header. The
//! rules are in [`dockerkit::compose_window_state`] and [`dockerkit::compose`]; this module draws them and runs the reads,
//! saves, deletes and actions on background tasks.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use eframe::egui::{self, Color32, RichText, TextEdit};

use dockerkit::compose::{
    self, ComposeAction, ComposeError, ComposeLine, ComposePhase, ComposeProblem, ComposeTemplate, Live as ComposeLive,
    LineKind, MergedPreview, ProjectEntry, ProjectError, PullPolicy, RunOutcome, ServiceStatus, ENV_FILE, MAIN_FILE,
};
use dockerkit::compose_window_state::{
    self as cws, ComposeWindowState as State, DeletePhase, PreviewState, ProblemKind, StatusTone, StorageReason,
};
use dockerkit::dockerfile::RootLive;
use dockerkit::files;

use crate::docker_apps_ui::{AppsRequest, Task};
use crate::i18n::{self, ComposeLabel, Locale};
use crate::icons;
use crate::theme::{self, Palette};
use crate::widgets::{notice_line, strip_terminal_codes};

/// The name a new project proposes before the user types one.
const NEW_PROJECT_BASE: &str = "app";
/// The name an override file proposes before the user types one.
const NEW_FILE_NAME: &str = "override.yaml";

type StorageTask = Task<(), Result<Vec<ProjectEntry>, StorageReason>>;
type LoadTask = Task<(), Result<compose::ComposeProject, ProjectError>>;
type FileTask = Task<(), Result<(), ProjectError>>;
type RunTask = Task<ComposeLine, Result<RunOutcome, ComposeError>>;
type PreviewTask = Task<(), Result<MergedPreview, ComposeProblem>>;
type StatusTask = Task<(), Result<Vec<ServiceStatus>, ComposeError>>;
type DotsTask = Task<(), Vec<(String, Result<Vec<ServiceStatus>, ComposeError>)>>;

fn say(l: Locale, label: ComposeLabel) -> &'static str {
    i18n::compose_label(l, label)
}

fn spawn_storage(ctx: &egui::Context, port: u16) -> StorageTask {
    Task::spawn(ctx, move |_| Ok(cws::load_storage(&files::Live { port })))
}

fn spawn_load(ctx: &egui::Context, port: u16, name: String) -> LoadTask {
    Task::spawn(ctx, move |_| Ok(compose::load_project(&files::Live { port }, &name)))
}

fn spawn_create(ctx: &egui::Context, port: u16, name: String, template: ComposeTemplate) -> FileTask {
    Task::spawn(ctx, move |_| Ok(compose::create_project(&files::Live { port }, &name, &template)))
}

fn spawn_save(ctx: &egui::Context, port: u16, project: String, file: String, text: String) -> FileTask {
    Task::spawn(ctx, move |_| Ok(compose::save_file(&files::Live { port }, &project, &file, &text)))
}

fn spawn_settings(ctx: &egui::Context, port: u16, project: String, active: Vec<String>) -> FileTask {
    Task::spawn(ctx, move |_| Ok(compose::save_settings(&files::Live { port }, &project, &active)))
}

fn spawn_add(ctx: &egui::Context, port: u16, project: String, file: String, text: String) -> FileTask {
    Task::spawn(ctx, move |_| Ok(compose::add_override(&files::Live { port }, &project, &file, &text)))
}

fn spawn_remove(ctx: &egui::Context, port: u16, project: String, file: String) -> FileTask {
    Task::spawn(ctx, move |_| Ok(compose::delete_file(&files::Live { port }, &RootLive { port }, &project, &file)))
}

fn spawn_delete_files(ctx: &egui::Context, port: u16, project: String) -> FileTask {
    Task::spawn(ctx, move |_| Ok(compose::delete_project(&RootLive { port }, &project)))
}

fn spawn_run(
    ctx: &egui::Context,
    port: u16,
    project: String,
    active: Vec<String>,
    action: ComposeAction,
    cancel: Arc<AtomicBool>,
) -> RunTask {
    Task::spawn(ctx, move |progress| {
        let stop = || cancel.load(Ordering::Relaxed);
        Ok(compose::run_action(&ComposeLive { port }, &project, &active, &action, &mut |line| progress(line), &stop))
    })
}

fn spawn_preview(ctx: &egui::Context, port: u16, project: String, active: Vec<String>) -> PreviewTask {
    Task::spawn(ctx, move |_| Ok(compose::merged_preview(&ComposeLive { port }, &project, &active)))
}

fn spawn_status(ctx: &egui::Context, port: u16, project: String, active: Vec<String>) -> StatusTask {
    Task::spawn(ctx, move |_| Ok(compose::fetch_status(&ComposeLive { port }, &project, &active)))
}

/// The status reads of several projects, one after another. A project whose settings cannot be read has no status.
fn spawn_dots(ctx: &egui::Context, port: u16, names: Vec<String>) -> DotsTask {
    Task::spawn(ctx, move |_| {
        let engine = ComposeLive { port };
        let store = files::Live { port };
        Ok(names
            .into_iter()
            .map(|name| {
                let result = match compose::load_project(&store, &name) {
                    Ok(project) => compose::fetch_status(&engine, &project.name, &project.active_overrides),
                    Err(error) => Err(ComposeError::Invalid(error)),
                };
                (name, result)
            })
            .collect())
    })
}

/// The colour of a project's status dot.
fn tone_color(pal: &Palette, tone: StatusTone) -> Color32 {
    match tone {
        StatusTone::Unknown | StatusTone::Stopped => pal.muted,
        StatusTone::Partial => pal.amber,
        StatusTone::Running => pal.green,
        StatusTone::Problem => pal.red,
    }
}

/// Which tab of the editor is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Editor,
    Merged,
}

/// A failure or result the window shows until the user dismisses it.
enum Notice {
    Project(ProjectError),
    Problem(ProblemKind),
    Done(ComposeLabel),
}

/// The form for a new project or a new override file: its name and the index of its template.
#[derive(Debug, Clone)]
struct NewForm {
    name: String,
    template: usize,
}

/// One Compose window and the state behind it.
pub struct ComposeWindow {
    port: u16,
    state: State,
    storage: Option<StorageTask>,
    load: Option<LoadTask>,
    create: Option<(String, FileTask)>,
    /// A save in progress: project, file, and the text it writes.
    save: Option<(String, String, String, FileTask)>,
    /// A save of the active override list: project, and the list it writes.
    settings: Option<(String, Vec<String>, FileTask)>,
    /// A file added in progress: project, file, and its text.
    add: Option<(String, String, String, FileTask)>,
    /// A file removal in progress: project and file.
    remove: Option<(String, String, FileTask)>,
    /// The running compose action, and the flag that cancels its output.
    run: Option<RunTask>,
    cancel: Arc<AtomicBool>,
    preview: Option<(String, PreviewTask)>,
    status: Option<(String, StatusTask)>,
    dots: Option<DotsTask>,
    /// The folder removal of a delete, once its `down` has finished.
    delete_files: Option<FileTask>,
    notice: Option<Notice>,
    tab: Tab,
    new_project: Option<NewForm>,
    new_file: Option<NewForm>,
    confirm_delete_project: bool,
    confirm_down: bool,
    /// The file whose removal the user is asked to confirm.
    confirm_remove: Option<String>,
    /// The project to open once the user agrees to drop the unsaved text.
    pending_open: Option<String>,
    /// The project to open as soon as the list shows it (after a create).
    open_when_listed: Option<String>,
    options_open: bool,
    save_all: bool,
    /// A save of the active list failed. It is not retried until the user changes the list again.
    settings_failed: bool,
    /// Whether the window stays open. Clearing it closes the window, except while an action or a folder removal runs.
    open: bool,
    /// Requests for the other windows, taken by the Docker panel through [`ComposeWindow::take_requests`].
    outbox: Vec<AppsRequest>,
}

impl ComposeWindow {
    /// A window that reads the projects in the dock now. Until the read finishes the window shows no projects.
    pub fn start(ctx: &egui::Context, port: u16) -> Self {
        let mut window = Self::idle(port);
        // The state records the read, so its result is not read again at once (the timer decides when).
        if window.state.storage_started(Instant::now()) {
            window.storage = Some(spawn_storage(ctx, port));
        }
        window
    }

    fn idle(port: u16) -> Self {
        Self {
            port,
            state: State::new(),
            storage: None,
            load: None,
            create: None,
            save: None,
            settings: None,
            add: None,
            remove: None,
            run: None,
            cancel: Arc::new(AtomicBool::new(false)),
            preview: None,
            status: None,
            dots: None,
            delete_files: None,
            notice: None,
            tab: Tab::Editor,
            new_project: None,
            new_file: None,
            confirm_delete_project: false,
            confirm_down: false,
            confirm_remove: None,
            pending_open: None,
            open_when_listed: None,
            options_open: false,
            save_all: false,
            settings_failed: false,
            open: true,
            outbox: Vec::new(),
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Show the window again, when it was closed.
    pub fn raise(&mut self) {
        self.open = true;
    }

    /// The requests this window made (to open a link, for instance).
    pub fn take_requests(&mut self) -> Vec<AppsRequest> {
        std::mem::take(&mut self.outbox)
    }

    /// Whether an action or a folder removal runs. The window stays open while one does.
    fn busy(&self) -> bool {
        self.run.is_some() || self.delete_files.is_some()
    }

    /// Whether the editor may leave the selected project or the list may pick another one: nothing runs and nothing is
    /// being deleted.
    fn switching_blocked(&self) -> bool {
        self.state.busy()
            || self.state.deleting().is_some_and(|d| matches!(d.phase, DeletePhase::Stopping | DeletePhase::RemovingFiles))
    }

    /// Collect the finished reads, saves, deletes and actions, and start the due reads, once per frame.
    pub fn poll(&mut self, ctx: &egui::Context) {
        self.poll_storage();
        self.poll_load(ctx);
        self.poll_create();
        self.poll_save(ctx);
        self.poll_settings();
        self.poll_add();
        self.poll_remove();
        self.poll_run();
        self.poll_preview();
        self.poll_status();
        self.poll_dots();
        self.poll_delete_files();
        self.start_due(ctx);
        if self.open {
            ctx.request_repaint_after(cws::STATUS_PERIOD);
        }
    }

    fn poll_storage(&mut self) {
        let Some(mut task) = self.storage.take() else { return };
        match task.drain().1 {
            None => self.storage = Some(task),
            Some(done) => self
                .state
                .storage_finished(done.unwrap_or_else(|message| Err(StorageReason::Unavailable(ProjectError::Engine(message))))),
        }
    }

    fn poll_load(&mut self, ctx: &egui::Context) {
        let Some(mut task) = self.load.take() else { return };
        let Some(done) = task.drain().1 else {
            self.load = Some(task);
            return;
        };
        match done.unwrap_or_else(|message| Err(ProjectError::Engine(message))) {
            Ok(project) => {
                self.state.open(project);
                self.tab = Tab::Editor;
                self.notice = None;
                // A preview that cannot start (the dock is down, say) simply leaves the merged tab idle.
                let _ = self.start_preview(ctx);
            }
            Err(error) => self.notice = Some(Notice::Project(error)),
        }
    }

    fn poll_create(&mut self) {
        let Some((name, mut task)) = self.create.take() else { return };
        let Some(done) = task.drain().1 else {
            self.create = Some((name, task));
            return;
        };
        match done.unwrap_or_else(|message| Err(ProjectError::Engine(message))) {
            Ok(()) => {
                self.new_project = None;
                self.notice = Some(Notice::Done(ComposeLabel::ProjectCreated));
                self.state.request_storage_refresh();
                self.open_when_listed = Some(name);
            }
            Err(error) => self.notice = Some(Notice::Project(error)),
        }
    }

    fn poll_save(&mut self, ctx: &egui::Context) {
        let Some((project, file, text, mut task)) = self.save.take() else { return };
        let Some(done) = task.drain().1 else {
            self.save = Some((project, file, text, task));
            return;
        };
        match done.unwrap_or_else(|message| Err(ProjectError::Engine(message))) {
            Ok(()) => {
                if self.state.selected() == Some(project.as_str()) {
                    self.state.save_finished(&file, &text);
                    self.notice = Some(Notice::Done(ComposeLabel::Saved));
                    if !self.state.any_unsaved() {
                        let _ = self.start_preview(ctx);
                    }
                }
            }
            Err(error) => self.notice = Some(Notice::Project(error)),
        }
    }

    fn poll_settings(&mut self) {
        let Some((project, active, mut task)) = self.settings.take() else { return };
        let Some(done) = task.drain().1 else {
            self.settings = Some((project, active, task));
            return;
        };
        match done.unwrap_or_else(|message| Err(ProjectError::Engine(message))) {
            Ok(()) => {
                if self.state.selected() == Some(project.as_str()) {
                    self.state.settings_finished(&active);
                }
            }
            Err(error) => {
                self.settings_failed = true;
                self.notice = Some(Notice::Project(error));
            }
        }
    }

    fn poll_add(&mut self) {
        let Some((project, file, text, mut task)) = self.add.take() else { return };
        let Some(done) = task.drain().1 else {
            self.add = Some((project, file, text, task));
            return;
        };
        match done.unwrap_or_else(|message| Err(ProjectError::Engine(message))) {
            Ok(()) => {
                if self.state.selected() == Some(project.as_str()) && self.state.file_added(&file, text) {
                    let label = if file == ENV_FILE { ComposeLabel::EnvAdded } else { ComposeLabel::OverrideAdded };
                    self.notice = Some(Notice::Done(label));
                }
            }
            Err(error) => self.notice = Some(Notice::Project(error)),
        }
    }

    fn poll_remove(&mut self) {
        let Some((project, file, mut task)) = self.remove.take() else { return };
        let Some(done) = task.drain().1 else {
            self.remove = Some((project, file, task));
            return;
        };
        match done.unwrap_or_else(|message| Err(ProjectError::Engine(message))) {
            Ok(()) => {
                if self.state.selected() == Some(project.as_str()) && self.state.file_deleted(&file) {
                    self.notice = Some(Notice::Done(ComposeLabel::FileDeleted));
                }
            }
            Err(error) => self.notice = Some(Notice::Project(error)),
        }
    }

    fn poll_run(&mut self) {
        let Some(mut task) = self.run.take() else { return };
        let (lines, done) = task.drain();
        for line in lines {
            self.state.action_line(line);
        }
        match done {
            None => self.run = Some(task),
            Some(done) => self.state.action_finished(done.unwrap_or_else(|message| Err(ComposeError::Engine(message)))),
        }
    }

    fn poll_preview(&mut self) {
        let Some((project, mut task)) = self.preview.take() else { return };
        let Some(done) = task.drain().1 else {
            self.preview = Some((project, task));
            return;
        };
        if self.state.selected() == Some(project.as_str()) {
            let result = done.unwrap_or_else(|message| Err(ComposeProblem { line: None, text: message }));
            self.state.preview_finished(result);
        }
    }

    fn poll_status(&mut self) {
        let Some((project, mut task)) = self.status.take() else { return };
        let Some(done) = task.drain().1 else {
            self.status = Some((project, task));
            return;
        };
        self.state.status_finished(&project, done.unwrap_or_else(|message| Err(ComposeError::Engine(message))));
    }

    fn poll_dots(&mut self) {
        let Some(mut task) = self.dots.take() else { return };
        match task.drain().1 {
            None => self.dots = Some(task),
            Some(done) => self.state.dots_finished(done.unwrap_or_default()),
        }
    }

    fn poll_delete_files(&mut self) {
        let Some(mut task) = self.delete_files.take() else { return };
        match task.drain().1 {
            None => self.delete_files = Some(task),
            Some(done) => self.state.delete_finished(done.unwrap_or_else(|message| Err(ProjectError::Engine(message)))),
        }
    }

    /// Start the reads, saves and steps that are due. Runs after the polls, so a finished step can start the next one.
    fn start_due(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        if self.storage.is_none() && self.state.storage_started(now) {
            self.storage = Some(spawn_storage(ctx, self.port));
        }
        if let Some(name) = self.open_when_listed.clone()
            && self.state.projects().iter().any(|p| p.name == name)
        {
            self.open_when_listed = None;
            self.request_open(ctx, name);
        }
        if self.status.is_none()
            && let Some(project) = self.state.selected().map(str::to_owned)
            && self.state.status_started(now)
        {
            let task = spawn_status(ctx, self.port, project.clone(), self.state.run_files().to_vec());
            self.status = Some((project, task));
        }
        if self.dots.is_none()
            && let Some(names) = self.state.dots_started(now)
        {
            self.dots = Some(spawn_dots(ctx, self.port, names));
        }
        if self.delete_files.is_none()
            && let Some(deleting) = self.state.deleting()
            && deleting.phase == DeletePhase::RemovingFiles
        {
            self.delete_files = Some(spawn_delete_files(ctx, self.port, deleting.project.clone()));
        }
        if self.save.is_none() && self.save_all {
            let started = match self.state.next_dirty() {
                Some(file) => self.start_save(ctx, &file),
                None => false,
            };
            if !started {
                self.save_all = false;
            }
        }
        if self.settings.is_none()
            && !self.settings_failed
            && let Some(active) = self.state.settings_save_request()
            && let Some(project) = self.state.selected().map(str::to_owned)
        {
            let task = spawn_settings(ctx, self.port, project.clone(), active.clone());
            self.settings = Some((project, active, task));
        }
    }

    /// Open `name` now, or ask first when the editor holds unsaved text.
    fn request_open(&mut self, ctx: &egui::Context, name: String) {
        if self.state.may_switch() {
            self.start_open(ctx, name);
        } else {
            self.pending_open = Some(name);
        }
    }

    fn start_open(&mut self, ctx: &egui::Context, name: String) {
        let broken = self.state.projects().iter().any(|p| p.name == name && p.broken);
        if broken {
            // Nothing to read: a project without compose.yaml can only be shown and deleted.
            self.state.mark_broken(&name);
            self.tab = Tab::Editor;
            self.notice = None;
            return;
        }
        self.load = Some(spawn_load(ctx, self.port, name));
    }

    /// Ask the merged preview to be read. Returns why it cannot be read now, if it cannot.
    fn start_preview(&mut self, ctx: &egui::Context) -> Result<(), ProblemKind> {
        if self.preview.is_some() {
            return Ok(());
        }
        let Some(project) = self.state.selected().map(str::to_owned) else {
            return Err(ProblemKind::NoProject);
        };
        self.state.begin_preview()?;
        let task = spawn_preview(ctx, self.port, project.clone(), self.state.run_files().to_vec());
        self.preview = Some((project, task));
        Ok(())
    }

    /// Save file `file` of the selected project. Returns false when there is nothing to save or a save is running.
    fn start_save(&mut self, ctx: &egui::Context, file: &str) -> bool {
        if self.save.is_some() {
            return false;
        }
        let Some(project) = self.state.selected().map(str::to_owned) else {
            return false;
        };
        let Some((file, text)) = self.state.save_request(file) else {
            return false;
        };
        let task = spawn_save(ctx, self.port, project.clone(), file.clone(), text.clone());
        self.save = Some((project, file, text, task));
        true
    }

    /// Start an action, when the state allows it. The state records the action and its session; this starts the worker.
    fn start_action(&mut self, ctx: &egui::Context, action: ComposeAction) {
        match self.state.begin_action(action) {
            Ok(()) => self.launch(ctx, action),
            Err(kind) => self.notice = Some(Notice::Problem(kind)),
        }
    }

    /// Start the worker of an action the state already recorded.
    fn launch(&mut self, ctx: &egui::Context, action: ComposeAction) {
        let Some(project) = self.state.selected().map(str::to_owned) else {
            return;
        };
        self.cancel = Arc::new(AtomicBool::new(false));
        self.run = Some(spawn_run(
            ctx,
            self.port,
            project,
            self.state.run_files().to_vec(),
            action,
            self.cancel.clone(),
        ));
        self.notice = None;
    }

    fn start_delete(&mut self, ctx: &egui::Context) {
        self.confirm_delete_project = false;
        match self.state.begin_delete() {
            Ok(()) => {
                if self.state.deleting().is_some_and(|d| d.phase == DeletePhase::Stopping) {
                    self.launch(ctx, ComposeAction::Down { volumes: false, remove_orphans: false });
                }
            }
            Err(kind) => self.notice = Some(Notice::Problem(kind)),
        }
    }

    /// Draw the window. It stays open while an action runs, even if its close button is clicked.
    pub fn show(&mut self, ctx: &egui::Context) {
        let l = i18n::locale_ctx(ctx);
        let screen = ctx.screen_rect();
        let busy = self.busy();
        let mut open = self.open;
        egui::Window::new(say(l, ComposeLabel::Title))
            .id(egui::Id::new("myvm-compose"))
            .open(&mut open)
            .collapsible(false)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(screen.center())
            .default_size([960.0_f32.min(screen.width() - 40.0), 700.0_f32.min(screen.height() - 60.0)])
            .max_width(screen.width() - 40.0)
            .max_height(screen.height() - 60.0)
            .show(ctx, |ui| self.body(ui, ctx, l));
        self.open = open || busy;
        self.down_dialog(ctx, l);
    }

    fn body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        self.hint(ui, l);
        let ready = self.state.dock_ready();
        ui.add_enabled_ui(ready, |ui| {
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(210.0);
                    self.projects_panel(ui, ctx, l);
                });
                ui.separator();
                ui.vertical(|ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("myvm-compose-main")
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.project_panel(ui, ctx, l));
                });
            });
        });
    }

    /// Why the body is off, when it is: the dock is stopped, or its projects folder cannot be used.
    fn hint(&self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        if let Some(reason) = self.state.storage_problem() {
            ui.colored_label(pal.amber, i18n::storage_reason_text(l, reason));
        } else if !self.state.dock_running() && self.storage.is_none() {
            ui.colored_label(pal.amber, say(l, ComposeLabel::DockHintIntro));
            ui.label(RichText::new(say(l, ComposeLabel::NeedsEngine)).small().color(pal.muted));
        }
    }

    fn projects_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let pal = theme::palette(ui);
        ui.strong(say(l, ComposeLabel::Projects));
        if self.storage.is_some() {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(say(l, ComposeLabel::Reading));
            });
        }
        let projects = self.state.projects().to_vec();
        if projects.is_empty() && self.storage.is_none() {
            ui.label(RichText::new(say(l, ComposeLabel::NoProjects)).color(pal.secondary));
        }
        let selected = self.state.selected().map(str::to_owned);
        let switchable = !self.switching_blocked();
        for entry in &projects {
            let is_selected = selected.as_deref() == Some(entry.name.as_str());
            ui.horizontal(|ui| {
                let tone = self.state.tone(&entry.name);
                icons::dot(ui, tone_color(&pal, tone)).on_hover_text(i18n::status_tone_text(l, tone));
                let response = ui.add_enabled(switchable, egui::SelectableLabel::new(is_selected, entry.name.as_str()));
                if response.clicked() && !is_selected {
                    self.request_open(ctx, entry.name.clone());
                }
            });
        }
        if let Some(name) = self.pending_open.clone() {
            ui.add_space(4.0);
            ui.colored_label(pal.amber, say(l, ComposeLabel::DiscardQuestion));
            ui.label(RichText::new(&name).monospace().small());
            ui.horizontal(|ui| {
                if ui.button(say(l, ComposeLabel::DiscardAndOpen)).clicked() {
                    self.pending_open = None;
                    self.start_open(ctx, name);
                }
                if ui.button(say(l, ComposeLabel::KeepEditing)).clicked() {
                    self.pending_open = None;
                }
            });
        }
        ui.add_space(6.0);
        if self.new_project.is_some() {
            self.new_project_form(ui, ctx, l);
        } else if ui
            .add_enabled(self.state.can_new_project() && self.create.is_none(), egui::Button::new(say(l, ComposeLabel::NewProject)))
            .clicked()
        {
            self.new_project = Some(NewForm { name: self.state.unique_project_name(NEW_PROJECT_BASE), template: 0 });
        }
        ui.add_space(4.0);
        self.delete_project_section(ui, ctx, l);
        ui.add_space(4.0);
        if ui.button(say(l, ComposeLabel::Refresh)).clicked() {
            self.state.request_storage_refresh();
            self.state.request_dots_refresh();
            self.state.request_status_refresh();
        }
    }

    fn new_project_form(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let pal = theme::palette(ui);
        let Some(mut form) = self.new_project.take() else { return };
        let templates = cws::project_templates();
        ui.add(
            TextEdit::singleline(&mut form.name)
                .hint_text(say(l, ComposeLabel::ProjectNameHint))
                .desired_width(180.0),
        );
        let problem = self.state.project_name_problem(&form.name);
        if let Some(problem) = problem {
            ui.colored_label(pal.red, i18n::project_name_problem_text(l, problem));
        }
        let title = templates.get(form.template).map_or("", |t| i18n::compose_template_title(l, t.id));
        egui::ComboBox::from_id_salt("myvm-compose-template").selected_text(title).show_ui(ui, |ui| {
            for (index, template) in templates.iter().enumerate() {
                ui.selectable_value(&mut form.template, index, i18n::compose_template_title(l, template.id));
            }
        });
        let mut keep = true;
        ui.horizontal(|ui| {
            let can = problem.is_none() && self.state.can_new_project() && self.create.is_none();
            if ui.add_enabled(can, egui::Button::new(say(l, ComposeLabel::Create))).clicked()
                && let Some(template) = templates.get(form.template).cloned()
            {
                self.create = Some((form.name.clone(), spawn_create(ctx, self.port, form.name.clone(), template)));
            }
            if ui.button(say(l, ComposeLabel::Cancel)).clicked() {
                keep = false;
            }
        });
        if keep {
            self.new_project = Some(form);
        }
    }

    fn delete_project_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let pal = theme::palette(ui);
        self.delete_status(ui, l);
        if self.confirm_delete_project {
            ui.colored_label(pal.red, say(l, ComposeLabel::DeleteProjectQuestion));
            if let Some(name) = self.state.selected() {
                ui.label(RichText::new(name).monospace().small());
            }
            ui.label(say(l, ComposeLabel::DeleteStepsHeading));
            ui.label(RichText::new(say(l, ComposeLabel::DeleteStepStop)).small());
            ui.label(RichText::new(say(l, ComposeLabel::DeleteStepFiles)).small());
            ui.horizontal(|ui| {
                if ui.button(say(l, ComposeLabel::DeleteNow)).clicked() {
                    self.start_delete(ctx);
                }
                if ui.button(say(l, ComposeLabel::Back)).clicked() {
                    self.confirm_delete_project = false;
                }
            });
        } else if ui
            .add_enabled(self.state.can_delete_project(), egui::Button::new(say(l, ComposeLabel::DeleteProject)))
            .clicked()
        {
            self.confirm_delete_project = true;
        }
    }

    /// The steps of a delete while they run, and its result after.
    fn delete_status(&mut self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        let Some(deleting) = self.state.deleting().cloned() else { return };
        match &deleting.phase {
            DeletePhase::Stopping | DeletePhase::RemovingFiles => {
                let step = if deleting.phase == DeletePhase::Stopping {
                    ComposeLabel::DeleteStepStop
                } else {
                    ComposeLabel::DeleteStepFiles
                };
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(say(l, step));
                });
            }
            DeletePhase::Failed(failure) => {
                ui.colored_label(pal.red, i18n::delete_failure_text(l, failure));
                if ui.small_button(say(l, ComposeLabel::Dismiss)).clicked() {
                    self.state.dismiss_delete();
                }
            }
            DeletePhase::Deleted => {
                notice_line(ui, true, &i18n::delete_done_text(l, &deleting.project));
                if ui.small_button(say(l, ComposeLabel::Dismiss)).clicked() {
                    self.state.dismiss_delete();
                }
            }
        }
    }

    /// The right-hand side: the notice, the files, the editor or merged result, the action bar, the log and the services.
    fn project_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let pal = theme::palette(ui);
        self.notice_bar(ui, l);
        let Some(project) = self.state.selected().map(str::to_owned) else {
            ui.label(RichText::new(say(l, ComposeLabel::PickProject)).color(pal.secondary));
            return;
        };
        ui.label(RichText::new(&project).strong().monospace());
        if self.state.is_broken() {
            ui.colored_label(pal.red, i18n::compose_project_error_text(l, &ProjectError::MissingMain));
            return;
        }
        self.files_section(ui, ctx, l, &project);
        ui.separator();
        self.tabs_section(ui, ctx, l, &project);
        ui.separator();
        self.action_bar(ui, ctx, l);
        self.log_section(ui, l);
        ui.separator();
        self.services_section(ui, l);
    }

    fn notice_bar(&mut self, ui: &mut egui::Ui, l: Locale) {
        let Some(notice) = &self.notice else { return };
        let (ok, message) = match notice {
            Notice::Project(error) => (false, i18n::compose_project_error_text(l, error)),
            Notice::Problem(kind) => (false, i18n::compose_problem_text(l, *kind).to_owned()),
            Notice::Done(label) => (true, say(l, *label).to_owned()),
        };
        ui.horizontal(|ui| {
            notice_line(ui, ok, &message);
            if ui.small_button(say(l, ComposeLabel::Dismiss)).clicked() {
                self.notice = None;
            }
        });
    }

    fn files_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale, project: &str) {
        let pal = theme::palette(ui);
        let editable = self.state.can_edit();
        ui.strong(say(l, ComposeLabel::Files));
        let names: Vec<String> = self.state.files().iter().map(|f| f.name.clone()).collect();
        let selected_file = self.state.selected_file().map(str::to_owned);
        for name in &names {
            ui.horizontal(|ui| {
                if dockerkit::compose::valid_override_name(name) {
                    let mut on = self.state.is_active(name);
                    let response = ui.add_enabled(
                        editable,
                        egui::Checkbox::new(&mut on, say(l, ComposeLabel::Active)),
                    );
                    if response.on_hover_text(say(l, ComposeLabel::ActiveHint)).changed() && self.state.set_active(name, on) {
                        self.settings_failed = false;
                    }
                    let position = self.state.active_overrides().iter().position(|a| a == name);
                    let count = self.state.active_overrides().len();
                    let up = matches!(position, Some(index) if index > 0);
                    let down = matches!(position, Some(index) if index + 1 < count);
                    if ui.add_enabled(editable && up, egui::Button::new("^")).on_hover_text(say(l, ComposeLabel::MoveUp)).clicked()
                        && self.state.reorder_up(name)
                    {
                        self.settings_failed = false;
                    }
                    if ui.add_enabled(editable && down, egui::Button::new("v")).on_hover_text(say(l, ComposeLabel::MoveDown)).clicked()
                        && self.state.reorder_down(name)
                    {
                        self.settings_failed = false;
                    }
                }
                let is_selected = selected_file.as_deref() == Some(name.as_str());
                if ui.selectable_label(is_selected, RichText::new(name).monospace()).clicked() {
                    self.state.select_file(name);
                }
                if name == MAIN_FILE {
                    ui.label(RichText::new(say(l, ComposeLabel::MainFile)).small().color(pal.muted));
                } else if name == ENV_FILE {
                    ui.label(RichText::new(say(l, ComposeLabel::EnvFile)).small().color(pal.muted));
                }
                if self.state.dirty(name) {
                    ui.colored_label(pal.amber, say(l, ComposeLabel::Unsaved));
                }
            });
        }
        if !names.iter().any(|n| dockerkit::compose::valid_override_name(n)) {
            ui.label(RichText::new(say(l, ComposeLabel::NoOverrides)).small().color(pal.muted));
        }
        let no_add_running = self.add.is_none() && self.new_file.is_none();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(editable && no_add_running, egui::Button::new(say(l, ComposeLabel::AddOverride)))
                .clicked()
            {
                self.new_file = Some(NewForm { name: NEW_FILE_NAME.to_owned(), template: 0 });
            }
            if ui
                .add_enabled(editable && !self.state.has_env() && self.add.is_none(), egui::Button::new(say(l, ComposeLabel::AddEnv)))
                .clicked()
            {
                let task = spawn_save(ctx, self.port, project.to_owned(), ENV_FILE.to_owned(), cws::ENV_TEMPLATE.to_owned());
                self.add = Some((project.to_owned(), ENV_FILE.to_owned(), cws::ENV_TEMPLATE.to_owned(), task));
            }
        });
        if self.new_file.is_some() {
            self.new_file_form(ui, ctx, l);
        }
    }

    fn new_file_form(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let pal = theme::palette(ui);
        let Some(mut form) = self.new_file.take() else { return };
        let templates = cws::override_templates();
        let mut keep = true;
        ui.horizontal(|ui| {
            ui.add(TextEdit::singleline(&mut form.name).hint_text(say(l, ComposeLabel::FileNameHint)).desired_width(180.0));
            let title = templates.get(form.template).map_or("", |t| i18n::compose_template_title(l, t.id));
            egui::ComboBox::from_id_salt("myvm-compose-file-template").selected_text(title).show_ui(ui, |ui| {
                for (index, template) in templates.iter().enumerate() {
                    ui.selectable_value(&mut form.template, index, i18n::compose_template_title(l, template.id));
                }
            });
        });
        let problem = self.state.override_name_problem(&form.name);
        if let Some(problem) = problem {
            ui.colored_label(pal.red, i18n::file_name_problem_text(l, problem));
        }
        ui.horizontal(|ui| {
            let can = problem.is_none() && self.state.can_edit() && self.add.is_none();
            if ui.add_enabled(can, egui::Button::new(say(l, ComposeLabel::Create))).clicked()
                && let Some(project) = self.state.selected().map(str::to_owned)
            {
                let text = templates
                    .get(form.template)
                    .and_then(|t| t.files.first())
                    .map(|f| f.text.clone())
                    .unwrap_or_default();
                // The examples are written for a service called app: name the project's own first service.
                let text = match self.state.file(MAIN_FILE).and_then(|f| compose::first_service(&f.text)) {
                    Some(service) if service != "app" => compose::retarget_override(&text, &service),
                    _ => text,
                };
                let task = spawn_add(ctx, self.port, project.clone(), form.name.clone(), text.clone());
                self.add = Some((project, form.name.clone(), text, task));
                keep = false;
            }
            if ui.button(say(l, ComposeLabel::Cancel)).clicked() {
                keep = false;
            }
        });
        if keep {
            self.new_file = Some(form);
        }
    }

    fn tabs_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale, project: &str) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Editor, say(l, ComposeLabel::Editor));
            ui.selectable_value(&mut self.tab, Tab::Merged, say(l, ComposeLabel::Merged));
        });
        match self.tab {
            Tab::Editor => self.editor(ui, ctx, l, project),
            Tab::Merged => self.merged(ui, ctx, l),
        }
    }

    fn editor(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale, project: &str) {
        let pal = theme::palette(ui);
        let Some(file) = self.state.selected_file().map(str::to_owned) else { return };
        let editable = self.state.can_edit();
        let dirty = self.state.dirty(&file);
        ui.horizontal(|ui| {
            ui.label(RichText::new(&file).monospace());
            if dirty {
                ui.colored_label(pal.amber, say(l, ComposeLabel::Unsaved));
            }
            if ui.add_enabled(editable && dirty && self.save.is_none(), egui::Button::new(say(l, ComposeLabel::Save))).clicked() {
                self.start_save(ctx, &file);
            }
            if ui
                .add_enabled(editable && self.state.any_unsaved() && !self.save_all, egui::Button::new(say(l, ComposeLabel::SaveAll)))
                .on_hover_text(say(l, ComposeLabel::SaveHint))
                .clicked()
            {
                self.save_all = true;
            }
            let removable = self.state.can_delete_file(&file) && self.remove.is_none();
            if ui.add_enabled(removable, egui::Button::new(say(l, ComposeLabel::DeleteFile))).clicked() {
                self.confirm_remove = Some(file.clone());
            }
        });
        if self.confirm_remove.as_deref() == Some(file.as_str()) {
            ui.horizontal(|ui| {
                ui.colored_label(pal.red, say(l, ComposeLabel::DeleteFileQuestion));
                if ui.button(say(l, ComposeLabel::DeleteFileNow)).clicked() {
                    self.confirm_remove = None;
                    let task = spawn_remove(ctx, self.port, project.to_owned(), file.clone());
                    self.remove = Some((project.to_owned(), file.clone(), task));
                }
                if ui.button(say(l, ComposeLabel::Back)).clicked() {
                    self.confirm_remove = None;
                }
            });
        }
        let mut buffer = self.state.file(&file).map(|f| f.text.clone()).unwrap_or_default();
        let output = TextEdit::multiline(&mut buffer)
            .code_editor()
            .desired_rows(12)
            .desired_width(f32::INFINITY)
            .interactive(editable)
            .show(ui);
        if output.response.changed() {
            self.state.edit_file(&file, buffer);
        }
        if output.response.has_focus() && ctx.input(|input| input.modifiers.command && input.key_pressed(egui::Key::S)) {
            self.start_save(ctx, &file);
        }
        for issue in self.state.lint_selected() {
            let message = i18n::compose_line_text(l, issue.line, &i18n::yaml_lint_text(l, &issue.kind));
            let color = if issue.is_info() { pal.amber } else { pal.red };
            ui.colored_label(color, message);
        }
    }

    fn merged(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let pal = theme::palette(ui);
        ui.horizontal(|ui| {
            let ready = self.state.dock_ready() && !self.state.busy();
            if ui.add_enabled(ready, egui::Button::new(say(l, ComposeLabel::Refresh))).clicked()
                && let Err(kind) = self.start_preview(ctx)
            {
                self.notice = Some(Notice::Problem(kind));
            }
            ui.label(RichText::new(say(l, ComposeLabel::MergedHint)).small().color(pal.muted));
        });
        match self.state.preview() {
            PreviewState::Idle => {
                ui.label(RichText::new(say(l, ComposeLabel::MergedIdle)).color(pal.secondary));
            }
            PreviewState::Loading => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(say(l, ComposeLabel::MergedLoading));
                });
            }
            PreviewState::Ready(preview) => {
                for warning in &preview.warnings {
                    ui.label(RichText::new(warning).small().color(pal.amber));
                }
                // A `&str` buffer cannot be edited, so the text stays selectable and copyable but read-only.
                let mut yaml: &str = preview.yaml.as_str();
                TextEdit::multiline(&mut yaml).code_editor().desired_rows(12).desired_width(f32::INFINITY).show(ui);
            }
            PreviewState::Problem(problem) => {
                ui.colored_label(pal.red, i18n::preview_problem_text(l, problem));
            }
        }
    }

    fn action_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let pal = theme::palette(ui);
        let up = self.state.up_options().action();
        let down = ComposeAction::Down { volumes: false, remove_orphans: false };
        ui.horizontal_wrapped(|ui| {
            if self.action_button(ui, l, say(l, ComposeLabel::Up), up) {
                self.start_action(ctx, up);
            }
            if matches!(self.state.can_run(&up), Err(ProblemKind::Unsaved))
                && ui.button(say(l, ComposeLabel::RunSavedAnyway)).clicked()
            {
                self.state.choose_saved_files();
            }
            ui.toggle_value(&mut self.options_open, say(l, ComposeLabel::Options));
            if self.action_button(ui, l, say(l, ComposeLabel::Down), down) {
                self.state.confirm_down_volumes(false);
                self.confirm_down = true;
            }
            for (label, action) in [
                (ComposeLabel::Restart, ComposeAction::Restart),
                (ComposeLabel::Stop, ComposeAction::Stop),
                (ComposeLabel::Pull, ComposeAction::Pull),
                (ComposeLabel::Logs, ComposeAction::Logs { tail: cws::LOG_TAIL }),
            ] {
                if self.action_button(ui, l, say(l, label), action) {
                    self.start_action(ctx, action);
                }
            }
            if self.run.is_some() && ui.button(say(l, ComposeLabel::CancelRun)).clicked() {
                self.cancel.store(true, Ordering::Relaxed);
            }
        });
        if self.state.any_unsaved() {
            ui.colored_label(pal.amber, i18n::compose_problem_text(l, ProblemKind::Unsaved));
        }
        if self.options_open {
            self.options_row(ui, l);
        }
        if self.run.is_some() {
            ui.label(RichText::new(say(l, ComposeLabel::CancelNote)).small().color(pal.muted));
        }
    }

    /// A button for `action`. It is off when the action may not run now, and its hover text says why. Returns whether
    /// it was clicked while it may run.
    fn action_button(&self, ui: &mut egui::Ui, l: Locale, label: &str, action: ComposeAction) -> bool {
        let check = self.state.can_run(&action);
        let response = ui.add_enabled(check.is_ok(), egui::Button::new(label));
        let response = match check {
            Err(kind) => response.on_disabled_hover_text(i18n::compose_problem_text(l, kind)),
            Ok(()) => response,
        };
        response.clicked()
    }

    fn options_row(&mut self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        let before = self.state.up_options();
        let mut options = before;
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut options.build, say(l, ComposeLabel::OptBuild));
            ui.label(say(l, ComposeLabel::OptPull));
            egui::ComboBox::from_id_salt("myvm-compose-pull")
                .selected_text(i18n::pull_policy_label(l, options.pull))
                .show_ui(ui, |ui| {
                    for policy in [PullPolicy::Missing, PullPolicy::Always, PullPolicy::Never] {
                        ui.selectable_value(&mut options.pull, policy, i18n::pull_policy_label(l, policy));
                    }
                });
            ui.checkbox(&mut options.force_recreate, say(l, ComposeLabel::OptForce));
            ui.checkbox(&mut options.remove_orphans, say(l, ComposeLabel::OptOrphans));
        });
        if options != before {
            self.state.set_up_options(options);
        }
        ui.label(RichText::new(say(l, ComposeLabel::OptionsHint)).small().color(pal.muted));
    }

    /// The output of the last action (or the running one), with its status line.
    fn log_section(&self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        let phase = self.state.action_phase();
        let color = match phase {
            ComposePhase::Idle => pal.muted,
            ComposePhase::Running(_) => pal.secondary,
            ComposePhase::Done(_) => pal.green,
            ComposePhase::Failed(_) => pal.red,
        };
        let status = i18n::compose_phase_text(l, phase);
        // Wrapped, because the status can carry a long engine message and must not widen the window.
        ui.horizontal_wrapped(|ui| {
            ui.strong(say(l, ComposeLabel::Log));
            ui.label(RichText::new(status).color(color));
        });
        let log = self.state.session().log();
        if log.is_empty() {
            ui.label(RichText::new(say(l, ComposeLabel::LogEmpty)).color(pal.muted));
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("myvm-compose-log")
            .max_height(160.0)
            .auto_shrink([false, true])
            .stick_to_bottom(self.run.is_some())
            .show(ui, |ui| {
                let lines: Vec<_> = log.iter().collect();
                for (i, line) in lines.iter().enumerate() {
                    // A pull prints a progress line for every chunk. Only the last of a run is worth a row.
                    if line.kind == LineKind::Progress
                        && lines.get(i + 1).is_some_and(|next| next.kind == LineKind::Progress)
                    {
                        continue;
                    }
                    let color = match line.kind {
                        LineKind::Error => pal.red,
                        LineKind::Warning => pal.amber,
                        LineKind::Progress => pal.secondary,
                        LineKind::Plain => pal.text,
                    };
                    ui.add(
                        egui::Label::new(RichText::new(strip_terminal_codes(&line.text)).monospace().color(color))
                            .wrap_mode(egui::TextWrapMode::Wrap),
                    );
                }
            });
    }

    fn services_section(&mut self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        ui.horizontal(|ui| {
            ui.strong(say(l, ComposeLabel::Services));
            if ui.small_button(say(l, ComposeLabel::Refresh)).clicked() {
                self.state.request_status_refresh();
            }
        });
        if let Some(error) = self.state.status_error() {
            ui.colored_label(pal.red, i18n::compose_error_text(l, error));
        }
        match self.state.service_rows() {
            None => {
                if self.status.is_some() {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(14.0));
                        ui.label(say(l, ComposeLabel::ServicesReading));
                    });
                }
            }
            Some(rows) if rows.is_empty() => {
                ui.label(RichText::new(say(l, ComposeLabel::ServicesEmpty)).color(pal.secondary));
            }
            Some(rows) => {
                egui::Grid::new("myvm-compose-services").striped(true).num_columns(5).show(ui, |ui| {
                    for header in [
                        ComposeLabel::ColService,
                        ComposeLabel::ColState,
                        ComposeLabel::ColHealth,
                        ComposeLabel::ColPorts,
                        ComposeLabel::ColImage,
                    ] {
                        ui.strong(say(l, header));
                    }
                    ui.end_row();
                    for row in &rows {
                        ui.label(RichText::new(row.service.as_str()).monospace());
                        ui.label(row.state.as_str());
                        ui.label(row.health.as_str());
                        ui.horizontal(|ui| {
                            for port in &row.ports {
                                match &port.url {
                                    Some(url) => {
                                        if ui.link(port.text.as_str()).on_hover_text(say(l, ComposeLabel::OpenInBrowser)).clicked() {
                                            self.outbox.push(AppsRequest::OpenUrl(url.clone()));
                                        }
                                    }
                                    None => {
                                        ui.label(port.text.as_str());
                                    }
                                }
                            }
                        });
                        ui.label(RichText::new(row.image.as_str()).monospace());
                        ui.end_row();
                    }
                });
            }
        }
    }

    /// The Down confirmation: the project's containers are stopped, and the volumes too when the box is ticked.
    fn down_dialog(&mut self, ctx: &egui::Context, l: Locale) {
        if !self.confirm_down {
            return;
        }
        let Some(project) = self.state.selected().map(str::to_owned) else {
            self.confirm_down = false;
            return;
        };
        let screen = ctx.screen_rect();
        let mut open = true;
        let mut go = false;
        let mut cancel = false;
        egui::Window::new(say(l, ComposeLabel::DownQuestion))
            .id(egui::Id::new("myvm-compose-down"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(screen.center())
            .show(ctx, |ui| {
                let pal = theme::palette(ui);
                ui.label(RichText::new(&project).monospace());
                let mut volumes = self.state.down_volumes_confirmed();
                if ui.checkbox(&mut volumes, say(l, ComposeLabel::DownVolumes)).changed() {
                    self.state.confirm_down_volumes(volumes);
                }
                if self.state.down_volumes_confirmed() {
                    ui.colored_label(pal.red, say(l, ComposeLabel::VolumesWarning));
                }
                ui.horizontal(|ui| {
                    if ui.button(say(l, ComposeLabel::DownConfirm)).clicked() {
                        go = true;
                    }
                    if ui.button(say(l, ComposeLabel::Cancel)).clicked() {
                        cancel = true;
                    }
                });
            });
        if go {
            self.confirm_down = false;
            let volumes = self.state.down_volumes_confirmed();
            self.start_action(ctx, ComposeAction::Down { volumes, remove_orphans: false });
        } else if cancel || !open {
            self.confirm_down = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;
    use dockerkit::api::Stream;
    use dockerkit::compose::{ComposeProject, ProjectFile};

    fn draw(ctx: &egui::Context, w: &mut ComposeWindow) {
        let _ = ctx.run(egui::RawInput::default(), |ctx| w.show(ctx));
    }

    fn project(name: &str) -> ComposeProject {
        ComposeProject {
            name: name.to_owned(),
            files: vec![ProjectFile { name: MAIN_FILE.to_owned(), text: "services:\n  web:\n    image: nginx\n".to_owned() }],
            active_overrides: Vec::new(),
            env: None,
        }
    }

    /// A dock that runs, with a project `web` and a broken project `old`.
    fn listed() -> State {
        let mut state = State::new();
        state.set_dock_running(true);
        state.set_projects(vec![
            ProjectEntry { name: "web".to_owned(), broken: false },
            ProjectEntry { name: "old".to_owned(), broken: true },
        ]);
        state
    }

    fn service() -> ServiceStatus {
        ServiceStatus {
            service: "web".to_owned(),
            name: "web-1".to_owned(),
            state: "running".to_owned(),
            health: String::new(),
            status_text: "Up".to_owned(),
            image: "nginx".to_owned(),
            ports: vec!["0.0.0.0:8080->80/tcp".to_owned()],
        }
    }

    #[test]
    fn a_new_window_starts_open_and_hands_back_its_requests_once() {
        let mut window = ComposeWindow::idle(1);
        assert!(window.is_open());
        window.open = false;
        window.raise();
        assert!(window.is_open());
        assert!(window.take_requests().is_empty());
    }

    #[test]
    fn the_first_storage_read_is_not_repeated_at_once_after_its_result() {
        let ctx = egui::Context::default();
        // Port 1 has no engine behind it, so the read ends with a failure at once.
        let mut window = ComposeWindow::start(&ctx, 1);
        assert!(window.storage.is_some());
        let started = Instant::now();
        while window.storage.is_some() && started.elapsed() < std::time::Duration::from_secs(5) {
            window.poll_storage();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(window.storage.is_none(), "the read finished");
        assert!(!window.state.storage_due(Instant::now()), "the next read waits for the timer");
    }

    #[test]
    fn a_broken_project_opens_without_a_read_and_a_switch_waits_for_unsaved_text() {
        let ctx = egui::Context::default();
        let mut window = ComposeWindow::idle(1);
        window.state = listed();
        window.start_open(&ctx, "old".to_owned());
        assert!(window.state.is_broken());
        assert!(window.load.is_none());

        window.state.open(project("web"));
        window.state.edit_file(MAIN_FILE, "services: {}\n".to_owned());
        window.request_open(&ctx, "old".to_owned());
        assert_eq!(window.pending_open.as_deref(), Some("old"));
        assert_eq!(window.state.selected(), Some("web"));
    }

    #[test]
    fn a_finished_create_asks_for_the_list_and_opens_the_project_when_it_shows() {
        let mut window = ComposeWindow::idle(1);
        window.state = listed();
        window.new_project = Some(NewForm { name: "api".to_owned(), template: 0 });
        window.create = Some(("api".to_owned(), Task::spawn(&egui::Context::default(), |_| Ok(Ok(())))));
        // The worker finishes on its own thread; poll until its result is in (or give up after a while).
        let started = Instant::now();
        while window.create.is_some() && started.elapsed() < std::time::Duration::from_secs(5) {
            window.poll_create();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(window.create.is_none());
        assert!(window.new_project.is_none());
        assert_eq!(window.open_when_listed.as_deref(), Some("api"));
        assert!(matches!(window.notice, Some(Notice::Done(ComposeLabel::ProjectCreated))));
    }

    #[test]
    fn the_log_and_services_follow_the_state_and_the_ports_open_in_the_browser() {
        let mut window = ComposeWindow::idle(1);
        window.state = listed();
        window.state.open(project("web"));
        window.state.status_finished("web", Ok(vec![service()]));
        let rows = window.state.service_rows().expect("the services are read");
        assert_eq!(rows[0].ports[0].url.as_deref(), Some("http://localhost:8080/"));
        window.outbox.push(AppsRequest::OpenUrl("http://localhost:8080/".to_owned()));
        assert!(matches!(window.take_requests().as_slice(), [AppsRequest::OpenUrl(url)] if url == "http://localhost:8080/"));
    }

    #[test]
    fn every_screen_renders_in_both_locales_and_themes_without_panicking() {
        let ctx = egui::Context::default();
        for theme in [Theme::Dark, Theme::Light] {
            theme::apply(&ctx, theme);
            for locale in [Locale::EnUs, Locale::ZhTw] {
                i18n::set_locale(&ctx, locale);

                // Nothing read yet, and the dock stopped.
                let mut w = ComposeWindow::idle(1);
                draw(&ctx, &mut w);

                // The dock stopped after a read.
                let mut w = ComposeWindow::idle(1);
                w.state.set_storage(Err(StorageReason::DockStopped));
                draw(&ctx, &mut w);

                // The dock runs, but its projects folder is missing.
                let mut w = ComposeWindow::idle(1);
                w.state.set_storage(Err(StorageReason::NoSrvMount));
                draw(&ctx, &mut w);

                // No project yet, with the new project form open and a name refused.
                let mut w = ComposeWindow::idle(1);
                w.state.set_storage(Ok(Vec::new()));
                w.new_project = Some(NewForm { name: "bad name".to_owned(), template: 0 });
                draw(&ctx, &mut w);

                // A project selected, with services, a link, and the delete confirmation.
                let mut state = listed();
                state.open(project("web"));
                state.status_finished("web", Ok(vec![service()]));
                let mut w = ComposeWindow::idle(1);
                w.state = state;
                w.confirm_delete_project = true;
                draw(&ctx, &mut w);

                // A broken project and the discard prompt for unsaved text.
                let mut state = listed();
                state.open(project("web"));
                state.edit_file(MAIN_FILE, "services: {}\n".to_owned());
                let mut w = ComposeWindow::idle(1);
                w.state = state;
                w.pending_open = Some("old".to_owned());
                draw(&ctx, &mut w);
                let mut state = listed();
                state.mark_broken("old");
                let mut w = ComposeWindow::idle(1);
                w.state = state;
                draw(&ctx, &mut w);

                // A merged preview that failed, on the merged tab, with the Down dialog open.
                let mut state = listed();
                state.open(project("web"));
                state.begin_preview().expect("the preview may start");
                state.preview_finished(Err(ComposeProblem { line: Some(3), text: "bad indent".to_owned() }));
                let mut w = ComposeWindow::idle(1);
                w.state = state;
                w.tab = Tab::Merged;
                w.confirm_down = true;
                draw(&ctx, &mut w);

                // An action running, with output, and the file form open.
                let mut state = listed();
                state.open(project("web"));
                state.begin_action(ComposeAction::Up {
                    build: false,
                    pull: PullPolicy::Missing,
                    recreate: dockerkit::compose::Recreate::Auto,
                    remove_orphans: false,
                })
                .expect("up may start");
                state.action_line(ComposeLine {
                    stream: Stream::Stdout,
                    text: "Container web  Started".to_owned(),
                    kind: LineKind::Progress,
                });
                let mut w = ComposeWindow::idle(1);
                w.state = state;
                w.new_file = Some(NewForm { name: "dev.yaml".to_owned(), template: 0 });
                w.options_open = true;
                draw(&ctx, &mut w);
            }
        }
    }
}
