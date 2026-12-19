//! The file editor window (doc section 3.9, phase 2b slice B2): one window per container for reading and editing a
//! text file inside it, through the archive API, and for keeping a file as a config file in `/srv/myvm` on the dock.
//! The rules are in [`dockerkit::file_editor_state`] and [`dockerkit::files`]; this module draws them and runs the
//! engine calls on background tasks, as the rest of the Docker UI does.
//!
//! The window never changes a container itself. "Keep as config file" copies the file to the dock, then asks the
//! container editor (through [`AppsRequest::ConfigBind`]) to add the bind mount, which the user applies there.

use eframe::egui::{self, RichText, TextEdit};

use dockerkit::api::{self, ContainerAction};
use dockerkit::common::DOCK_CONTAINER;
use dockerkit::file_editor_state::{
    self as fes, ConfigJob, EditorContext, FileEditorState, FollowFor, FollowJob, LoadJob, Next, OpenError, SaveJob,
    SaveStatus,
};
use dockerkit::files::{self, DirEntry, FileData, FileError, Live, MAX_TEXT_BYTES};

use crate::docker_apps_ui::{AppsRequest, Task, pill};
use crate::i18n::{self, Locale};
use crate::theme;
use crate::widgets::notice_line;

/// What a save reports: the write, and the restart when one was asked for and the write succeeded.
type SaveOutcome = (Result<(), FileError>, Option<Result<(), String>>);

/// A file being read, with the path it was asked for.
type ReadSlot = (String, Task<(), Result<FileData, FileError>>);

/// A folder being listed, with the folder it is for.
type ListSlot = (String, Task<(), Result<Vec<DirEntry>, FileError>>);

/// A symbolic link being resolved, with the job that asked for it.
type FollowSlot = (FollowJob, Task<(), Result<String, FileError>>);

// ----- background work ---------------------------------------------------------------------------

fn spawn_context(ctx: &egui::Context, port: u16, id: &str) -> Task<(), EditorContext> {
    let id = id.to_owned();
    Task::spawn(ctx, move |_| fes::load_context(port, &id))
}

fn spawn_load(ctx: &egui::Context, port: u16, id: &str, path: String) -> Task<(), Result<FileData, FileError>> {
    let id = id.to_owned();
    Task::spawn(ctx, move |_| Ok(files::read_file(&Live { port }, &id, &path, MAX_TEXT_BYTES)))
}

fn spawn_save(ctx: &egui::Context, port: u16, id: &str, job: SaveJob) -> Task<(), SaveOutcome> {
    let id = id.to_owned();
    Task::spawn(ctx, move |_| {
        let write =
            files::write_file(&Live { port }, &id, &job.path, job.base.as_ref(), &job.text, job.create_parents);
        // The restart is asked for only after the file was written, so a failed save never restarts the container.
        let restart = (job.restart && write.is_ok()).then(|| api::container_action(port, &id, ContainerAction::Restart));
        Ok((write, restart))
    })
}

fn spawn_list(ctx: &egui::Context, port: u16, id: &str, dir: String) -> Task<(), Result<Vec<DirEntry>, FileError>> {
    let id = id.to_owned();
    Task::spawn(ctx, move |_| Ok(files::list_dir(&Live { port }, &id, &dir)))
}

fn spawn_follow(ctx: &egui::Context, port: u16, id: &str, path: String) -> Task<(), Result<String, FileError>> {
    let id = id.to_owned();
    Task::spawn(ctx, move |_| Ok(files::follow_symlink(&Live { port }, &id, &path)))
}

fn spawn_export(ctx: &egui::Context, port: u16, id: &str, job: ConfigJob) -> Task<(), Result<(), FileError>> {
    let id = id.to_owned();
    Task::spawn(ctx, move |_| {
        Ok(files::export_new_config(&Live { port }, &id, &job.source, &Live { port }, DOCK_CONTAINER, &job.dest))
    })
}

/// The result of a finished task, or `None` while it still runs (the task then stays in `slot`).
fn take_done<T: Send + 'static>(slot: &mut Option<Task<(), T>>) -> Option<Result<T, String>> {
    let mut task = slot.take()?;
    match task.drain().1 {
        Some(done) => Some(done),
        None => {
            *slot = Some(task);
            None
        }
    }
}

/// A task that failed inside its worker thread is an engine error for the state.
fn flatten<T>(done: Result<Result<T, FileError>, String>) -> Result<T, FileError> {
    done.unwrap_or_else(|message| Err(FileError::Engine(message)))
}

// ----- the window --------------------------------------------------------------------------------

/// One container's file editor window and the state behind it.
pub struct FileEditor {
    id: String,
    port: u16,
    state: FileEditorState,
    context: Option<Task<(), EditorContext>>,
    /// A file to open once the container has been read (a volume row's Open, or a path named on start).
    pending_open: Option<String>,
    /// The file being read, with the path it was asked for.
    load: Option<ReadSlot>,
    /// The folder being listed, with the folder it is for.
    list: Option<ListSlot>,
    save: Option<Task<(), SaveOutcome>>,
    follow: Option<FollowSlot>,
    export: Option<Task<(), Result<(), FileError>>>,
    /// The path the last read was for, so the link it failed on can be followed.
    last_load: Option<String>,
    /// A problem with opening, that is not an unsaved-changes question (which the state keeps itself).
    open_error: Option<OpenError>,
    /// The text in the path bar.
    path_draft: String,
    /// Requests for the other windows, taken by the Docker panel through [`FileEditor::take_requests`].
    outbox: Vec<AppsRequest>,
    /// Whether the window stays open. The window's close button clears it, once nothing is unsaved.
    open: bool,
}

impl FileEditor {
    /// An editor for container `id`, reading the container now. `path` opens that file once the container is read.
    pub fn start(ctx: &egui::Context, port: u16, id: String, name: &str, path: Option<String>) -> Self {
        let context = spawn_context(ctx, port, &id);
        Self {
            state: FileEditorState::new(&id, name),
            id,
            port,
            context: Some(context),
            pending_open: path,
            load: None,
            list: None,
            save: None,
            follow: None,
            export: None,
            last_load: None,
            open_error: None,
            path_draft: String::new(),
            outbox: Vec::new(),
            open: true,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Show the window again.
    pub fn raise(&mut self) {
        self.open = true;
    }

    /// Open `path` in this window. The window is shown, and the file opens once the container has been read.
    pub fn open_request(&mut self, ctx: &egui::Context, path: &str) {
        self.raise();
        if self.state.context().is_some() {
            self.open_text(ctx, path);
        } else {
            self.pending_open = Some(path.to_owned());
        }
    }

    /// The requests this window made (to open another window, or to add a config bind to a container).
    pub fn take_requests(&mut self) -> Vec<AppsRequest> {
        std::mem::take(&mut self.outbox)
    }

    /// Collect finished background work and start what it leads to. Once per frame.
    pub fn poll(&mut self, ctx: &egui::Context) {
        if let Some(done) = take_done(&mut self.context) {
            match done {
                Ok(context) => {
                    self.state.set_context(context);
                    if let Some(path) = self.pending_open.take() {
                        self.open_text(ctx, &path);
                    }
                }
                Err(message) => self.state.context_failed(message),
            }
        }
        if let Some((path, mut task)) = self.load.take() {
            match task.drain().1 {
                None => self.load = Some((path, task)),
                Some(done) => self.state.load_finished(&path, flatten(done)),
            }
        }
        if let Some((dir, mut task)) = self.list.take() {
            match task.drain().1 {
                None => self.list = Some((dir, task)),
                Some(done) => self.state.listing_finished(&dir, flatten(done)),
            }
        }
        if let Some(done) = take_done(&mut self.save) {
            match done {
                Ok((write, restart)) => self.state.save_finished(write, restart),
                Err(message) => self.state.save_finished(Err(FileError::Engine(message)), None),
            }
        }
        if let Some((job, mut task)) = self.follow.take() {
            match task.drain().1 {
                None => self.follow = Some((job, task)),
                Some(done) => {
                    let next = self.state.follow_finished(job, flatten(done));
                    self.apply_next(ctx, next);
                }
            }
        }
        if let Some(done) = take_done(&mut self.export)
            && let Some(bound) = self.state.config_finished(flatten(done))
        {
            self.outbox.push(AppsRequest::ConfigBind {
                container: self.id.clone(),
                name: self.state.container_name().to_owned(),
                source: bound.source,
                target: bound.target,
                read_only: false,
            });
        }
        if self.list.is_none()
            && let Some(dir) = self.state.listing_wanted()
        {
            self.state.listing_started(&dir);
            let task = spawn_list(ctx, self.port, &self.id, dir.clone());
            self.list = Some((dir, task));
        }
    }

    /// Draw the window and its two dialogs.
    pub fn show(&mut self, ctx: &egui::Context) {
        let l = i18n::locale_ctx(ctx);
        let location = match self.state.open_path() {
            Some(path) => path.to_owned(),
            None => l.pick("Files", "檔案").to_owned(),
        };
        let dirty = if self.state.dirty() { " •" } else { "" };
        let title = format!("{} · {location}{dirty}", self.state.container_name());
        let screen = ctx.screen_rect();
        let mut open = self.open;
        egui::Window::new(title)
            .id(egui::Id::new(("myvm-files", self.id.as_str())))
            .open(&mut open)
            .collapsible(false)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(screen.center())
            .default_size([760.0_f32.min(screen.width() - 40.0), 560.0_f32.min(screen.height() - 60.0)])
            .max_width(screen.width() - 40.0)
            .max_height(screen.height() - 60.0)
            .show(ctx, |ui| self.body(ui, ctx, l));
        if !open && self.open {
            self.request_close();
        }
        self.discard_dialog(ctx, l);
        self.config_dialog(ctx, l);
    }

    fn body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        egui::TopBottomPanel::bottom(egui::Id::new(("myvm-files-bottom", self.id.as_str())))
            .show_inside(ui, |ui| self.footer(ui, ctx, l));
        egui::TopBottomPanel::top(egui::Id::new(("myvm-files-top", self.id.as_str())))
            .show_inside(ui, |ui| self.header(ui, ctx, l));
        egui::SidePanel::left(egui::Id::new(("myvm-files-side", self.id.as_str())))
            .default_width(230.0)
            .resizable(true)
            .show_inside(ui, |ui| self.side(ui, ctx, l));
        egui::CentralPanel::default().show_inside(ui, |ui| self.center(ui, ctx, l));
    }

    // ----- starting work ---------------------------------------------------------------------------

    /// The path the window is on: the open file, or else the folder the listing shows.
    fn location(&self) -> String {
        self.state.open_path().unwrap_or(self.state.browse_dir()).to_owned()
    }

    /// Open the file at `text`, or browse it when it is a folder. Asks about unsaved edits first (see the dialog).
    fn open_text(&mut self, ctx: &egui::Context, text: &str) {
        let result = self.state.open(text);
        self.take_open(ctx, result);
    }

    fn take_open(&mut self, ctx: &egui::Context, result: Result<LoadJob, OpenError>) {
        match result {
            Ok(job) => {
                self.open_error = None;
                self.start_load(ctx, job);
            }
            // The unsaved-changes question is the window's own; nothing else to show.
            Err(OpenError::Unsaved) => {}
            Err(error) => self.open_error = Some(error),
        }
    }

    fn start_load(&mut self, ctx: &egui::Context, job: LoadJob) {
        self.last_load = Some(job.path.clone());
        let task = spawn_load(ctx, self.port, &self.id, job.path.clone());
        self.load = Some((job.path, task));
    }

    fn apply_next(&mut self, ctx: &egui::Context, next: Next) {
        match next {
            Next::Load(job) => self.start_load(ctx, job),
            Next::Close => self.open = false,
            Next::Nothing => {}
        }
    }

    fn begin_save(&mut self, ctx: &egui::Context, restart: bool) {
        if let Ok(job) = self.state.save_request(restart) {
            self.save = Some(spawn_save(ctx, self.port, &self.id, job));
        }
    }

    fn begin_follow(&mut self, ctx: &egui::Context, path: &str, purpose: FollowFor) {
        if let Some(job) = self.state.follow_started(path, purpose) {
            let task = spawn_follow(ctx, self.port, &self.id, job.path.clone());
            self.follow = Some((job, task));
        }
    }

    fn begin_config(&mut self, ctx: &egui::Context) {
        if let Ok(job) = self.state.config_start() {
            self.export = Some(spawn_export(ctx, self.port, &self.id, job));
        }
    }

    /// The close button and the window's own close. With unsaved edits the state asks first; a save in progress keeps
    /// the window open until it ends.
    fn request_close(&mut self) {
        if self.save.is_none() && self.state.request_close() {
            self.open = false;
        }
    }

    // ----- the parts of the window ------------------------------------------------------------------

    /// The path bar and the banners.
    fn header(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let location = self.location();
        let busy = self.state.busy();
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 90.0).max(160.0);
            let mut draft = self.path_draft.clone();
            let response = ui.add(
                TextEdit::singleline(&mut draft)
                    .desired_width(width)
                    .font(egui::TextStyle::Monospace)
                    .hint_text(l.pick("/path/in/container", "/容器內/路徑")),
            );
            let submit = response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            self.path_draft = draft;
            let open_clicked = ui.add_enabled(!busy, egui::Button::new(l.pick("Open", "開啟"))).clicked();
            if submit || open_clicked {
                let typed = self.path_draft.clone();
                self.open_text(ctx, &typed);
            } else if !response.has_focus() {
                self.path_draft = location;
            }
        });
        self.banners(ui, ctx, l);
    }

    fn banners(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let pal = theme::palette(ui);
        if let Some(message) = self.state.context_error().map(str::to_owned) {
            ui.horizontal(|ui| {
                ui.colored_label(pal.red, l.pick("The container could not be read.", "無法讀取容器。"));
                ui.label(RichText::new(message).monospace().small());
                if self.context.is_none() && ui.button(l.pick("Try again", "重試")).clicked() {
                    self.context = Some(spawn_context(ctx, self.port, &self.id));
                }
            });
        }
        if let Some(error) = self.open_error.clone() {
            ui.colored_label(pal.red, i18n::open_error_text(l, &error));
        }
        if let Some(error) = self.state.session().last_error.clone() {
            let is_link = matches!(error, FileError::IsSymlink { .. });
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(pal.red, i18n::file_error_text(l, &error));
                if self.state.needs_create() && ui.button(l.pick("Create this file", "建立此檔案")).clicked() {
                    self.state.create_file();
                }
                if is_link
                    && let Some(path) = self.last_load.clone()
                    && ui.button(l.pick("Follow the link", "跟隨連結")).clicked()
                {
                    self.begin_follow(ctx, &path, FollowFor::File);
                }
            });
        }
        if self.state.read_only() {
            ui.colored_label(pal.amber, i18n::file_read_only_text(l));
        }
    }

    /// The places, the folder and its listing, and the "not running" note.
    fn side(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let pal = theme::palette(ui);
        ui.strong(l.pick("Places", "位置"));
        for place in self.state.places() {
            let selected = place.path == self.state.browse_dir();
            let label = i18n::place_label(l, &place);
            if ui.selectable_label(selected, label).on_hover_text(place.path.as_str()).clicked() {
                self.state.go_to(&place.path);
            }
        }
        ui.separator();
        ui.strong(l.pick("Folder", "資料夾"));
        ui.label(RichText::new(self.state.browse_dir()).monospace().small());
        ui.horizontal(|ui| {
            if ui.button(l.pick("Up", "上一層")).clicked() {
                self.state.go_up();
            }
            let can_refresh = self.state.context().is_some();
            if ui.add_enabled(can_refresh, egui::Button::new(l.pick("Refresh", "重新整理"))).clicked() {
                self.state.refresh_listing();
            }
            if self.list.is_some() {
                ui.add(egui::Spinner::new().size(14.0));
            }
        });
        if self.state.context().is_none() && self.state.context_error().is_none() {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(l.pick("Reading the container…", "正在讀取容器…"));
            });
        }
        if self.state.context().is_some() && !self.state.running() {
            ui.label(
                RichText::new(l.pick(
                    "The container is not running. Start it to browse its files. You can still type a path above.",
                    "容器未在執行。啟動後才能瀏覽檔案，但仍可在上方輸入路徑。",
                ))
                .small()
                .color(pal.muted),
            );
            if self.context.is_none() && ui.button(l.pick("Check again", "重新檢查")).clicked() {
                self.context = Some(spawn_context(ctx, self.port, &self.id));
            }
        }
        if let Some(error) = self.state.listing_error().cloned() {
            ui.colored_label(pal.red, i18n::file_error_text(l, &error));
        }

        let dir = self.state.browse_dir().to_owned();
        let entries: Option<Vec<DirEntry>> = self
            .state
            .listing()
            .filter(|listing| listing.dir == dir)
            .map(|listing| listing.entries.clone());
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if dir != "/" && ui.selectable_label(false, "..").clicked() {
                self.state.go_up();
            }
            for entry in entries.unwrap_or_default() {
                let label = if entry.is_dir { format!("{}/", entry.name) } else { entry.name.clone() };
                if ui.selectable_label(false, label).clicked() {
                    if entry.is_dir {
                        self.state.enter(&entry.name);
                    } else {
                        let path = files::join_path(&dir, &entry.name);
                        self.open_text(ctx, &path);
                    }
                }
            }
        });
    }

    /// The text itself, or what stands in for it.
    fn center(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let pal = theme::palette(ui);
        if self.load.is_some() {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(16.0));
                ui.label(l.pick("Reading the file…", "正在讀取檔案…"));
            });
            return;
        }
        if self.state.needs_create() {
            ui.label(
                RichText::new(l.pick(
                    "This file does not exist yet. Create it to edit it here.",
                    "此檔案尚不存在。請先建立，才能在此編輯。",
                ))
                .color(pal.muted),
            );
            return;
        }
        if self.state.open_path().is_none() {
            ui.label(
                RichText::new(l.pick(
                    "Choose a file in the list, or type its path above.",
                    "請在左側列表選擇檔案，或在上方輸入路徑。",
                ))
                .color(pal.muted),
            );
            return;
        }
        if self.state.session().loaded.is_none() && !self.state.is_new_document() {
            // A read that failed: its error is on the banner above.
            return;
        }

        let editable = self.state.editable();
        let mut text = self.state.session().text.clone();
        let mut changed = false;
        let mut focused = false;
        egui::ScrollArea::both().auto_shrink([false, false]).show(ui, |ui| {
            let edit = TextEdit::multiline(&mut text).code_editor().desired_width(f32::INFINITY).desired_rows(30);
            let response = ui.add_enabled(editable, edit);
            changed = response.changed();
            focused = response.has_focus();
        });
        if changed {
            self.state.set_text(text);
        }
        let save_key = ui.input(|input| input.modifiers.command && input.key_pressed(egui::Key::S));
        if focused && save_key && self.state.can_save() {
            self.begin_save(ctx, false);
        }
    }

    /// The status line, and the buttons for the file: revert, keep as a config file, save, save and restart, close.
    fn footer(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let pal = theme::palette(ui);
        ui.horizontal(|ui| {
            if let Some(persistence) = self.state.persistence() {
                let text = i18n::persistence_label(l, &persistence);
                pill(ui, &text, pal.chip_bg, pal.secondary, false);
            }
            if self.state.session().loaded.is_some() || self.state.is_new_document() {
                let stats = i18n::file_stats_text(l, self.state.stats());
                ui.label(RichText::new(stats).small().color(pal.muted));
            }
        });
        if let Some(status) = self.state.status().cloned() {
            let ok = !matches!(status, SaveStatus::RestartFailed(_));
            notice_line(ui, ok, &i18n::save_status_text(l, &status));
        }
        ui.horizontal(|ui| {
            let revert_ok = self.state.dirty() && self.state.editable();
            if ui.add_enabled(revert_ok, egui::Button::new(l.pick("Revert", "還原"))).clicked() {
                self.state.revert();
            }
            let config = self.state.config_block();
            let keep = ui.add_enabled(config.is_none(), egui::Button::new(l.pick("Keep as config file…", "保存為設定檔…")));
            let keep = match &config {
                Some(block) => keep.on_disabled_hover_text(i18n::config_block_text(l, block)),
                None => keep,
            };
            if keep.clicked() {
                let _ = self.state.config_open();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(l.pick("Close", "關閉")).clicked() {
                    self.request_close();
                }
                let can_save = self.state.can_save();
                if self.state.running() {
                    let restart = egui::Button::new(l.pick("Save and restart", "儲存並重新啟動"));
                    if ui.add_enabled(can_save, restart).clicked() {
                        self.begin_save(ctx, true);
                    }
                }
                let save = egui::Button::new(RichText::new(l.pick("Save", "儲存")).strong().color(pal.on_accent))
                    .fill(pal.accent);
                if ui.add_enabled(can_save, save).clicked() {
                    self.begin_save(ctx, false);
                }
            });
        });
    }

    /// The question asked when the window would leave the text with unsaved edits.
    fn discard_dialog(&mut self, ctx: &egui::Context, l: Locale) {
        if self.state.pending().is_none() {
            return;
        }
        let mut discard = false;
        let mut keep = false;
        egui::Window::new(l.pick("Unsaved changes", "未儲存的變更"))
            .id(egui::Id::new(("myvm-files-discard", self.id.as_str())))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(l.pick(
                    "This file has changes that are not saved. Discard them?",
                    "此檔案有未儲存的變更。要捨棄嗎？",
                ));
                ui.horizontal(|ui| {
                    if ui.button(l.pick("Discard changes", "捨棄變更")).clicked() {
                        discard = true;
                    }
                    if ui.button(l.pick("Keep editing", "繼續編輯")).clicked() {
                        keep = true;
                    }
                });
            });
        if discard {
            let next = self.state.discard_and_continue();
            self.apply_next(ctx, next);
        } else if keep {
            self.state.cancel_discard();
        }
    }

    /// The "Keep as config file" dialog: the name in `/srv/myvm`, and the copy.
    fn config_dialog(&mut self, ctx: &egui::Context, l: Locale) {
        let Some(dialog) = self.state.config_dialog().cloned() else { return };
        let problem = self.state.config_problem();
        let mut open = true;
        let mut text = dialog.text.clone();
        let mut edited = false;
        let mut start = false;
        let mut close = false;
        egui::Window::new(l.pick("Keep as config file", "保存為設定檔"))
            .id(egui::Id::new(("myvm-files-config", self.id.as_str())))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                let pal = theme::palette(ui);
                ui.label(RichText::new(i18n::config_copy_intro(l)).color(pal.secondary));
                ui.add_space(6.0);
                ui.label(l.pick("File in /srv/myvm", "/srv/myvm 內的檔案"));
                ui.add_enabled_ui(!dialog.busy, |ui| {
                    if ui.add(TextEdit::singleline(&mut text).desired_width(380.0).font(egui::TextStyle::Monospace)).changed() {
                        edited = true;
                    }
                });
                if let Some(problem) = &problem {
                    ui.colored_label(pal.red, i18n::config_path_problem_text(l, problem));
                }
                if let Some(error) = &dialog.failure {
                    ui.colored_label(pal.red, i18n::file_error_text(l, error));
                }
                ui.horizontal(|ui| {
                    let ready = !dialog.busy && problem.is_none();
                    if ui.add_enabled(ready, egui::Button::new(l.pick("Copy to /srv/myvm", "複製到 /srv/myvm"))).clicked() {
                        start = true;
                    }
                    if ui.add_enabled(!dialog.busy, egui::Button::new(l.pick("Cancel", "取消"))).clicked() {
                        close = true;
                    }
                    if dialog.busy {
                        ui.add(egui::Spinner::new().size(14.0));
                        ui.label(l.pick("Copying…", "正在複製…"));
                    }
                });
            });
        if edited {
            self.state.config_set_text(&text);
        }
        if start {
            self.begin_config(ctx);
        }
        if close || !open {
            self.state.config_close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dockerkit::file_editor_state::{EditorContext, FileEditorState, FollowFor};
    use dockerkit::files::{DirEntry, FileData, FileError, LineEnding, MountInfo, MountKind};

    use crate::theme::Theme;

    fn editor(state: FileEditorState) -> FileEditor {
        FileEditor {
            id: "web1".to_owned(),
            port: 1,
            state,
            context: None,
            pending_open: None,
            load: None,
            list: None,
            save: None,
            follow: None,
            export: None,
            last_load: None,
            open_error: None,
            path_draft: String::new(),
            outbox: Vec::new(),
            open: true,
        }
    }

    fn context(running: bool) -> EditorContext {
        EditorContext {
            running,
            mounts: vec![
                MountInfo {
                    kind: MountKind::Volume,
                    name_or_source: "data".to_owned(),
                    destination: "/data".to_owned(),
                    read_only: false,
                },
                MountInfo {
                    kind: MountKind::Volume,
                    name_or_source: "cache".to_owned(),
                    destination: "/cache".to_owned(),
                    read_only: true,
                },
            ],
            working_dir: "/app".to_owned(),
            dock_running: true,
            dock_has_srv_mount: true,
            srv_in_use: Vec::new(),
        }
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

    /// A window with a file open (or, with `path` empty, nothing open), in the state the tests want to draw.
    fn with_file(running: bool, path: &str, text: &str) -> FileEditorState {
        let mut state = FileEditorState::new("web1", "web");
        state.set_context(context(running));
        if !path.is_empty() {
            state.open(path).expect("a path that reads");
            state.load_finished(path, Ok(file(text)));
        }
        state
    }

    /// Draw the window once in `ctx`. Used to check that every screen renders in every locale and theme.
    fn draw(ctx: &egui::Context, editor: &mut FileEditor) {
        let _ = ctx.run(egui::RawInput::default(), |ctx| editor.show(ctx));
    }

    #[test]
    fn every_screen_renders_in_both_locales_and_themes_without_panicking() {
        let ctx = egui::Context::default();
        for theme in [Theme::Dark, Theme::Light] {
            theme::apply(&ctx, theme);
            for locale in [Locale::EnUs, Locale::ZhTw] {
                i18n::set_locale(&ctx, locale);

                // Before the container is read, with nothing open.
                draw(&ctx, &mut editor(FileEditorState::new("web1", "web")));

                // A stopped container: the browse hint, and a file that opened read-only and one that is editable.
                draw(&ctx, &mut editor(with_file(false, "", "")));
                draw(&ctx, &mut editor(with_file(false, "/data/app.conf", "a=1\nb=2\n")));
                draw(&ctx, &mut editor(with_file(true, "/cache/tmp.txt", "x")));

                // A running container with an open file with edits, then a clean file in the container's own layer
                // with the config dialog open (a volume file is refused, so the layer file is the one that offers it).
                let mut state = with_file(true, "/data/app.conf", "a=1\r\nb=2");
                state.set_text("a=1\r\nb=3".to_owned());
                draw(&ctx, &mut editor(state));
                let mut dialog_editor = editor(with_file(true, "/etc/app.conf", "a=1\r\nb=2"));
                dialog_editor.state.config_open().expect("the dialog opens for a clean file in the container's layer");
                dialog_editor.state.config_set_text("/srv/myvm/web/taken.conf");
                draw(&ctx, &mut dialog_editor);

                // Leaving with unsaved edits asks first.
                let mut leaving = editor(with_file(true, "/data/app.conf", "a=1\n"));
                leaving.state.set_text("changed\n".to_owned());
                let _ = leaving.state.open("/etc/hosts");
                draw(&ctx, &mut leaving);

                // A missing file, to create; a folder in the listing; an error from a read.
                let mut missing = FileEditorState::new("web1", "web");
                missing.set_context(context(true));
                missing.open("/etc/new.conf").expect("a path that reads");
                missing.load_finished("/etc/new.conf", Err(FileError::NotFound));
                draw(&ctx, &mut editor(missing));

                let mut listed = with_file(true, "", "");
                listed.go_to("/etc");
                let dir = listed.listing_wanted().expect("a running container lists the folder");
                listed.listing_started(&dir);
                listed.listing_finished(
                    &dir,
                    Ok(vec![
                        DirEntry { name: "hosts".to_owned(), is_dir: false },
                        DirEntry { name: "nginx".to_owned(), is_dir: true },
                    ]),
                );
                draw(&ctx, &mut editor(listed));

                let mut link = with_file(true, "", "");
                link.open("/data/link").expect("a path that reads");
                link.load_finished("/data/link", Err(FileError::IsSymlink { target: "/data/real".to_owned() }));
                let mut link_editor = editor(link);
                link_editor.last_load = Some("/data/link".to_owned());
                draw(&ctx, &mut link_editor);
                let _ = link_editor.state.follow_started("/data/link", FollowFor::File);
                draw(&ctx, &mut link_editor);

                let mut unreadable = with_file(true, "", "");
                unreadable.open("/data/image.png").expect("a path that reads");
                unreadable.load_finished("/data/image.png", Err(FileError::Binary));
                draw(&ctx, &mut editor(unreadable));
            }
        }
    }

    #[test]
    fn a_window_shows_the_browse_hint_until_the_container_is_read() {
        let ctx = egui::Context::default();
        let mut waiting = editor(FileEditorState::new("web1", "web"));
        draw(&ctx, &mut waiting);
        assert!(waiting.state.context().is_none(), "nothing is read without a task");
        waiting.open_request(&ctx, "/data/app.conf");
        assert!(waiting.is_open());
        assert!(waiting.pending_open.is_some(), "a file asked for before the read waits for it");
    }

    #[test]
    fn requests_are_taken_once() {
        let mut editor = editor(FileEditorState::new("web1", "web"));
        editor.outbox.push(AppsRequest::OpenFiles { container: "web1".to_owned(), name: "web".to_owned(), path: None });
        assert_eq!(editor.take_requests().len(), 1);
        assert!(editor.take_requests().is_empty());
    }
}
