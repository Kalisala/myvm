//! The Dockerfile window (doc section 3.9, phase 2b slice C2): write a Dockerfile, keep it as a project in the dock, and build
//! it into an image. Opened from "Build image…" in the Images header. The rules are in
//! [`dockerkit::dockerfile_window_state`] and [`dockerkit::dockerfile`]; this module draws them and runs the reads, saves,
//! deletes and builds on background tasks.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui::{self, RichText, TextEdit};

use dockerkit::dockerfile::{self, BuildFailure, BuildForm, BuildPhase, DockerfileProject, LintKind, ProjectError};
use dockerkit::dockerfile_window_state::{Buttons, DockerfileWindow as State, Storage, UnsavedReason};
use dockerkit::files;

use crate::docker_apps_ui::{AppsRequest, Task};
use crate::i18n::{self, Locale};
use crate::theme;

/// The name a new project proposes before the user types one.
const NEW_PROJECT_BASE: &str = "app";

type StorageTask = Task<(), Result<Vec<String>, UnsavedReason>>;
type LoadTask = Task<(), Result<DockerfileProject, ProjectError>>;
type FileTask = Task<(), Result<(), ProjectError>>;
type BuildTask = Task<String, Result<String, BuildFailure>>;

/// A failure the window shows until the user dismisses it.
enum Notice {
    Project(ProjectError),
    Build(BuildFailure),
}

fn spawn_storage(ctx: &egui::Context, port: u16) -> StorageTask {
    Task::spawn(ctx, move |_| Ok(dockerkit::dockerfile_window_state::load_storage(&files::Live { port })))
}

fn spawn_load(ctx: &egui::Context, port: u16, name: String) -> LoadTask {
    Task::spawn(ctx, move |_| Ok(dockerfile::load_project(&files::Live { port }, &name)))
}

fn spawn_save(ctx: &egui::Context, port: u16, name: &str, text: &str) -> FileTask {
    let (name, text) = (name.to_owned(), text.to_owned());
    Task::spawn(ctx, move |_| Ok(dockerfile::save_project(&files::Live { port }, &name, &text)))
}

fn spawn_delete(ctx: &egui::Context, port: u16, name: &str) -> FileTask {
    let name = name.to_owned();
    Task::spawn(ctx, move |_| Ok(dockerfile::delete_project(&dockerfile::RootLive { port }, &name)))
}

fn spawn_build(ctx: &egui::Context, port: u16, form: BuildForm, cancel: Arc<AtomicBool>) -> BuildTask {
    Task::spawn(ctx, move |progress| {
        let stop = || cancel.load(Ordering::Relaxed);
        Ok(dockerfile::run_build(port, &form, &mut |line| progress(line), &stop))
    })
}

/// The projects-folder result as the state takes it: the names, or the reason the window works unsaved. A worker that
/// died counts as an engine failure.
fn storage_from(done: Result<Result<Vec<String>, UnsavedReason>, String>) -> (Storage, Vec<String>) {
    match done {
        Ok(Ok(projects)) => (Storage::Saved, projects),
        Ok(Err(reason)) => (Storage::Unsaved(reason), Vec::new()),
        Err(message) => (Storage::Unsaved(UnsavedReason::Unavailable(ProjectError::Engine(message))), Vec::new()),
    }
}

/// The character index of the cursor as a byte offset into `text`, clamped to the end.
fn char_to_byte(text: &str, index: usize) -> usize {
    text.char_indices().nth(index).map_or(text.len(), |(byte, _)| byte)
}

/// One Dockerfile window and the state behind it.
pub struct DockerfileWindow {
    port: u16,
    state: State,
    storage: Option<StorageTask>,
    load: Option<LoadTask>,
    /// A save in progress, with the project name and text it writes.
    save: Option<(String, String, FileTask)>,
    /// A delete in progress, with the project name it removes.
    delete: Option<(String, FileTask)>,
    build: Option<BuildTask>,
    cancel: Arc<AtomicBool>,
    /// The project to open once the user agrees to drop the unsaved text.
    pending_open: Option<String>,
    confirm_delete: bool,
    /// The name typed in the New dialog, while it is open.
    new_name: Option<String>,
    notice: Option<Notice>,
    /// The byte offset of the text cursor, as the editor last reported it (for template insertion).
    cursor: Option<usize>,
    /// Whether the window stays open. Clearing it closes the window, except while a build runs.
    open: bool,
    /// Requests for the other windows, taken by the Docker panel through [`DockerfileWindow::take_requests`].
    outbox: Vec<AppsRequest>,
}

impl DockerfileWindow {
    /// A window that reads the projects in the dock now. Until the read finishes the window shows no projects.
    pub fn start(ctx: &egui::Context, port: u16) -> Self {
        Self {
            port,
            state: State::new(Storage::Saved, Vec::new()),
            storage: Some(spawn_storage(ctx, port)),
            load: None,
            save: None,
            delete: None,
            build: None,
            cancel: Arc::new(AtomicBool::new(false)),
            pending_open: None,
            confirm_delete: false,
            new_name: None,
            notice: None,
            cursor: None,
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

    /// The requests this window made (to run a new container from the built image, for instance).
    pub fn take_requests(&mut self) -> Vec<AppsRequest> {
        std::mem::take(&mut self.outbox)
    }

    /// Collect the finished reads, saves, deletes and builds, once per frame.
    pub fn poll(&mut self) {
        if let Some(mut task) = self.storage.take() {
            match task.drain().1 {
                None => self.storage = Some(task),
                Some(done) => {
                    let (storage, projects) = storage_from(done);
                    self.state.set_storage(storage, projects);
                }
            }
        }
        if let Some(mut task) = self.load.take() {
            match task.drain().1 {
                None => self.load = Some(task),
                Some(done) => match done.unwrap_or_else(|message| Err(ProjectError::Engine(message))) {
                    Ok(project) => {
                        self.state.open_project(project);
                    }
                    Err(error) => self.notice = Some(Notice::Project(error)),
                },
            }
        }
        if let Some((name, text, mut task)) = self.save.take() {
            match task.drain().1 {
                None => self.save = Some((name, text, task)),
                Some(done) => {
                    let result = done.unwrap_or_else(|message| Err(ProjectError::Engine(message)));
                    if let Err(error) = &result {
                        self.notice = Some(Notice::Project(error.clone()));
                    }
                    self.state.save_finished(&name, &text, result);
                }
            }
        }
        if let Some((name, mut task)) = self.delete.take() {
            match task.drain().1 {
                None => self.delete = Some((name, task)),
                Some(done) => {
                    let result = done.unwrap_or_else(|message| Err(ProjectError::Engine(message)));
                    if let Err(error) = &result {
                        self.notice = Some(Notice::Project(error.clone()));
                    }
                    self.state.delete_finished(&name, result);
                }
            }
        }
        if let Some(mut task) = self.build.take() {
            let (lines, done) = task.drain();
            for line in lines {
                self.state.build_line(line);
            }
            match done {
                None => self.build = Some(task),
                Some(done) => self.state.build_finished(done.unwrap_or_else(|message| Err(BuildFailure::Engine(message)))),
            }
        }
    }

    fn start_open(&mut self, ctx: &egui::Context, name: String) {
        self.load = Some(spawn_load(ctx, self.port, name));
    }

    fn start_save(&mut self, ctx: &egui::Context) {
        if let Some((name, text)) = self.state.save_request() {
            let task = spawn_save(ctx, self.port, &name, &text);
            self.save = Some((name, text, task));
        }
    }

    fn start_build(&mut self, ctx: &egui::Context) {
        match self.state.start_build() {
            Ok(form) => {
                self.cancel = Arc::new(AtomicBool::new(false));
                self.build = Some(spawn_build(ctx, self.port, form, self.cancel.clone()));
                self.notice = None;
            }
            Err(failure) => self.notice = Some(Notice::Build(failure)),
        }
    }

    /// Draw the window. It stays open while a build runs, even if its close button is clicked.
    pub fn show(&mut self, ctx: &egui::Context) {
        let l = i18n::locale_ctx(ctx);
        let title = l.pick("Build an image from a Dockerfile", "從 Dockerfile 建立映像檔");
        let screen = ctx.screen_rect();
        let busy = self.build.is_some();
        let mut open = self.open;
        egui::Window::new(title)
            .id(egui::Id::new("myvm-dockerfile"))
            .open(&mut open)
            .collapsible(false)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(screen.center())
            .default_size([880.0_f32.min(screen.width() - 40.0), 640.0_f32.min(screen.height() - 60.0)])
            .max_width(screen.width() - 40.0)
            .max_height(screen.height() - 60.0)
            .show(ctx, |ui| self.body(ui, ctx, l));
        self.open = open || busy;
    }

    fn body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let buttons = self.state.buttons();
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(200.0);
                self.projects_section(ui, ctx, l, buttons);
            });
            ui.separator();
            ui.vertical(|ui| self.editor_section(ui, ctx, l, buttons));
        });
    }

    fn projects_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale, buttons: Buttons) {
        let pal = theme::palette(ui);
        ui.strong(l.pick("Projects", "專案"));
        if self.storage.is_some() {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(l.pick("Reading projects…", "正在讀取專案…"));
            });
        }
        match self.state.storage().clone() {
            Storage::Unsaved(reason) => {
                ui.colored_label(pal.amber, i18n::unsaved_reason_text(l, &reason));
            }
            Storage::Saved => {
                let projects = self.state.projects().to_vec();
                if projects.is_empty() && self.storage.is_none() {
                    ui.label(RichText::new(l.pick("No saved projects yet.", "尚無已儲存的專案。")).color(pal.secondary));
                }
                let selected = self.state.selected().map(str::to_owned);
                for name in projects {
                    let is_selected = selected.as_deref() == Some(name.as_str());
                    let enabled = !self.state.building();
                    if ui.add_enabled(enabled, egui::SelectableLabel::new(is_selected, name.as_str())).clicked()
                        && !is_selected
                    {
                        if self.state.may_switch() {
                            self.start_open(ctx, name);
                        } else {
                            self.pending_open = Some(name);
                        }
                    }
                }
            }
        }
        ui.add_space(4.0);
        if let Some(name) = &self.pending_open {
            ui.colored_label(pal.amber, l.pick("Discard the unsaved changes?", "捨棄尚未儲存的變更？"));
            ui.label(RichText::new(name).monospace().small());
            ui.horizontal(|ui| {
                if ui.button(l.pick("Discard and open", "捨棄並開啟")).clicked()
                    && let Some(name) = self.pending_open.take()
                {
                    self.start_open(ctx, name);
                }
                if ui.button(l.pick("Keep editing", "繼續編輯")).clicked() {
                    self.pending_open = None;
                }
            });
            ui.add_space(4.0);
        }
        self.new_project_section(ui, ctx, l, buttons);
        ui.add_space(4.0);
        self.delete_section(ui, ctx, l, buttons);
        if let Some(notice) = &self.notice {
            ui.add_space(6.0);
            let text = match notice {
                Notice::Project(error) => i18n::project_error_text(l, error),
                Notice::Build(failure) => i18n::build_failure_text(l, failure),
            };
            ui.colored_label(pal.red, text);
            if ui.small_button(l.pick("Dismiss", "關閉訊息")).clicked() {
                self.notice = None;
            }
        }
    }

    fn new_project_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale, buttons: Buttons) {
        let pal = theme::palette(ui);
        if self.new_name.is_none() {
            let enabled = buttons.new_project;
            if ui.add_enabled(enabled, egui::Button::new(l.pick("New project…", "新增專案…"))).clicked() {
                self.new_name = Some(self.state.unique_name(NEW_PROJECT_BASE));
            }
            return;
        }
        let Some(mut name) = self.new_name.clone() else {
            return;
        };
        ui.add(TextEdit::singleline(&mut name).hint_text(l.pick("project name", "專案名稱")).desired_width(180.0));
        self.new_name = Some(name.clone());
        let problem = self.state.name_problem(&name);
        if let Some(problem) = &problem {
            ui.colored_label(pal.red, i18n::name_problem_text(l, problem));
        }
        let has_text = !self.state.text().trim().is_empty();
        ui.horizontal(|ui| {
            // The button is off while the name is refused, so `create_project` only fails when the window cannot
            // create a project right now (for example while a build runs); then the dialog stays open.
            let create_ok = problem.is_none() && has_text && buttons.new_project;
            if ui.add_enabled(create_ok, egui::Button::new(l.pick("Create", "建立"))).clicked()
                && self.state.create_project(&name).is_ok()
            {
                self.new_name = None;
                self.start_save(ctx);
            }
            if ui.button(l.pick("Cancel", "取消")).clicked() {
                self.new_name = None;
            }
        });
    }

    fn delete_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale, buttons: Buttons) {
        let pal = theme::palette(ui);
        if !self.confirm_delete {
            if ui.add_enabled(buttons.delete, egui::Button::new(l.pick("Delete project…", "刪除專案…"))).clicked() {
                self.confirm_delete = true;
            }
            return;
        }
        let name = self.state.selected().unwrap_or_default().to_owned();
        ui.colored_label(pal.red, l.pick("Delete this project and its files?", "要刪除此專案及其檔案嗎？"));
        ui.label(RichText::new(&name).monospace().small());
        ui.horizontal(|ui| {
            if ui.button(l.pick("Delete now", "立即刪除")).clicked() {
                self.confirm_delete = false;
                if let Some(name) = self.state.delete_request() {
                    let task = spawn_delete(ctx, self.port, &name);
                    self.delete = Some((name, task));
                }
            }
            if ui.button(l.pick("Back", "返回")).clicked() {
                self.confirm_delete = false;
            }
        });
    }

    fn editor_section(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale, buttons: Buttons) {
        let pal = theme::palette(ui);
        ui.horizontal(|ui| {
            ui.strong(l.pick("Dockerfile", "Dockerfile"));
            if let Some(name) = self.state.selected() {
                ui.label(RichText::new(name).monospace().small().color(pal.secondary));
            } else {
                ui.label(RichText::new(l.pick("(not saved)", "（未儲存）")).small().color(pal.muted));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut inserted: Option<String> = None;
                ui.add_enabled_ui(buttons.editable, |ui| {
                    ui.menu_button(l.pick("Insert template", "插入範本"), |ui| {
                        for template in dockerfile::templates() {
                            if ui.button(i18n::dockerfile_template_title(l, template.id)).clicked() {
                                inserted = Some(template.text.clone());
                                ui.close_menu();
                            }
                        }
                    });
                });
                if let Some(text) = inserted {
                    self.state.insert_template(&text, self.cursor);
                }
            });
        });

        let mut text = self.state.text().to_owned();
        let output = TextEdit::multiline(&mut text)
            .code_editor()
            .desired_rows(14)
            .desired_width(f32::INFINITY)
            .interactive(buttons.editable)
            .show(ui);
        if let Some(range) = output.cursor_range {
            self.cursor = Some(char_to_byte(&text, range.primary.ccursor.index));
        }
        if output.response.changed() {
            self.state.set_text(text);
        }

        let issues = self.state.lint();
        for issue in &issues {
            let message = i18n::lint_text(l, &issue.kind);
            let line = match l {
                Locale::EnUs => format!("Line {}: {message}", issue.line),
                Locale::ZhTw => format!("第 {} 行：{message}", issue.line),
            };
            let color = if matches!(issue.kind, LintKind::CopyNeedsContext) { pal.amber } else { pal.red };
            ui.colored_label(color, line);
        }
        let bases = self.state.base_images();
        if !bases.is_empty() {
            let text = format!("{} {}", l.pick("Base images:", "基底映像檔："), bases.join(", "));
            ui.label(RichText::new(text).small().color(pal.muted));
        }

        ui.add_space(4.0);
        self.build_bar(ui, ctx, l, buttons);
        self.build_status(ui, l);
        self.build_log(ui, l);
    }

    fn build_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale, buttons: Buttons) {
        let pal = theme::palette(ui);
        ui.horizontal_wrapped(|ui| {
            ui.label(l.pick("Tag", "標籤"));
            let mut tag = self.state.tag().to_owned();
            let tag_edit = TextEdit::singleline(&mut tag).desired_width(220.0).interactive(buttons.editable);
            if ui.add(tag_edit).changed() {
                self.state.set_tag(tag);
            }
            if !self.state.tag_valid() {
                ui.colored_label(pal.red, i18n::build_failure_text(l, &BuildFailure::InvalidTag));
            }

            let mut no_cache = self.state.no_cache();
            if ui
                .add_enabled(buttons.editable, egui::Checkbox::new(&mut no_cache, l.pick("No cache", "不使用快取")))
                .changed()
            {
                self.state.set_no_cache(no_cache);
            }
            let mut pull = self.state.pull();
            if ui.add_enabled(buttons.editable, egui::Checkbox::new(&mut pull, l.pick("Pull", "拉取最新基底"))).changed() {
                self.state.set_pull(pull);
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(buttons.save, egui::Button::new(l.pick("Save", "儲存"))).clicked() {
                self.start_save(ctx);
            }
            let ended = matches!(self.state.phase(), BuildPhase::Done { .. } | BuildPhase::Failed(_));
            let build_label = if ended { l.pick("Build again", "重新建置") } else { l.pick("Build", "建置") };
            if ui.add_enabled(buttons.build, egui::Button::new(RichText::new(build_label).strong())).clicked() {
                self.start_build(ctx);
            }
            if ui.add_enabled(buttons.cancel_build, egui::Button::new(l.pick("Cancel build", "取消建置"))).clicked() {
                self.cancel.store(true, Ordering::Relaxed);
            }
            if ui.add_enabled(buttons.run_it, egui::Button::new(l.pick("Run it", "執行"))).clicked()
                && let BuildPhase::Done { tag, .. } = self.state.phase()
            {
                self.outbox.push(AppsRequest::RunPrefilled { image: tag.clone() });
            }
            if ui.button(l.pick("Close", "關閉")).clicked() && !self.state.building() {
                self.open = false;
            }
        });
    }

    fn build_status(&self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        match self.state.phase() {
            BuildPhase::Editing => {}
            BuildPhase::Building => {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(l.pick("Building…", "正在建置…"));
                });
            }
            BuildPhase::Done { tag, .. } => {
                ui.colored_label(pal.green, i18n::build_done_text(l, tag));
            }
            BuildPhase::Failed(failure) => {
                ui.colored_label(pal.red, i18n::build_failure_text(l, failure));
            }
        }
    }

    fn build_log(&self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        let log = self.state.log();
        if log.is_empty() {
            return;
        }
        egui::ScrollArea::vertical()
            .max_height(200.0)
            .id_salt("myvm-dockerfile-log")
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for line in log.iter() {
                    ui.label(RichText::new(line).monospace().small());
                }
                if log.dropped() > 0 {
                    ui.label(RichText::new(i18n::log_dropped_text(l, log.dropped())).small().color(pal.muted));
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;

    fn window(state: State) -> DockerfileWindow {
        DockerfileWindow {
            port: 1,
            state,
            storage: None,
            load: None,
            save: None,
            delete: None,
            build: None,
            cancel: Arc::new(AtomicBool::new(false)),
            pending_open: None,
            confirm_delete: false,
            new_name: None,
            notice: None,
            cursor: None,
            open: true,
            outbox: Vec::new(),
        }
    }

    fn draw(ctx: &egui::Context, w: &mut DockerfileWindow) {
        let _ = ctx.run(egui::RawInput::default(), |ctx| w.show(ctx));
    }

    fn saved_state() -> State {
        State::new(Storage::Saved, vec!["alpha".to_owned(), "beta".to_owned()])
    }

    #[test]
    fn every_screen_renders_in_both_locales_and_themes_without_panicking() {
        let ctx = egui::Context::default();
        for theme in [Theme::Dark, Theme::Light] {
            theme::apply(&ctx, theme);
            for locale in [Locale::EnUs, Locale::ZhTw] {
                i18n::set_locale(&ctx, locale);
                // Reading the projects, saved with a selection and a dirty text, unsaved for two reasons.
                let mut w = window(State::new(Storage::Saved, Vec::new()));
                draw(&ctx, &mut w);
                let mut state = saved_state();
                state.open_project(DockerfileProject { name: "alpha".into(), text: "FROM alpine\n".into() });
                state.set_text("FROM alpine\nCOPY . /x\n".into());
                let mut w = window(state);
                w.pending_open = Some("beta".into());
                draw(&ctx, &mut w);
                let mut w = window(saved_state());
                w.new_name = Some("bad name".into());
                draw(&ctx, &mut w);
                let mut state = saved_state();
                state.open_project(DockerfileProject { name: "alpha".into(), text: "FROM alpine\n".into() });
                let mut w = window(state);
                w.confirm_delete = true;
                draw(&ctx, &mut w);
                let mut w = window(State::new(Storage::Unsaved(UnsavedReason::DockStopped), Vec::new()));
                draw(&ctx, &mut w);
                let mut w = window(State::new(
                    Storage::Unsaved(UnsavedReason::Unavailable(ProjectError::Engine("no".into()))),
                    Vec::new(),
                ));
                w.notice = Some(Notice::Project(ProjectError::NotFound));
                draw(&ctx, &mut w);
                // The build: running with a log, finished (Run it enabled), failed, and the bad tag and empty text.
                let mut state = saved_state();
                state.set_tag("bad tag!".into());
                let mut w = window(state);
                draw(&ctx, &mut w);
                let mut state = saved_state();
                state.set_text("FROM alpine\n".into());
                state.start_build().expect("a build starts");
                state.build_line("Step 1/1 : FROM alpine".into());
                let mut w = window(state);
                w.build = Some(Task::spawn(&ctx, |_| Ok(Ok(String::new()))));
                w.cancel = Arc::new(AtomicBool::new(false));
                draw(&ctx, &mut w);
                let mut state = saved_state();
                state.set_text("FROM alpine\n".into());
                state.start_build().expect("a build starts");
                state.build_finished(Ok("sha256:abc".into()));
                let mut w = window(state);
                draw(&ctx, &mut w);
                let mut state = saved_state();
                state.set_text("FROM alpine\n".into());
                state.start_build().expect("a build starts");
                state.build_finished(Err(BuildFailure::Engine("boom".into())));
                let mut w = window(state);
                w.notice = Some(Notice::Build(BuildFailure::NoImageId));
                draw(&ctx, &mut w);
            }
        }
    }

    #[test]
    fn the_window_stays_open_while_a_build_runs_and_closes_otherwise() {
        let ctx = egui::Context::default();
        let mut state = saved_state();
        state.set_text("FROM alpine\n".into());
        state.start_build().expect("a build starts");
        let mut w = window(state);
        w.build = Some(Task::spawn(&ctx, |_| Ok(Ok(String::new()))));
        w.open = false;
        draw(&ctx, &mut w);
        assert!(w.is_open(), "a running build keeps the window open");

        let mut w = window(saved_state());
        w.open = false;
        draw(&ctx, &mut w);
        assert!(!w.is_open(), "an idle window may close");
        w.raise();
        assert!(w.is_open());
    }

    #[test]
    fn char_offsets_become_byte_offsets_and_clamp_at_the_end() {
        assert_eq!(char_to_byte("héllo", 0), 0);
        assert_eq!(char_to_byte("héllo", 2), 3);
        assert_eq!(char_to_byte("héllo", 99), "héllo".len());
    }

    #[test]
    fn storage_results_map_to_saved_or_unsaved_with_the_reason() {
        assert_eq!(storage_from(Ok(Ok(vec!["a".into()]))), (Storage::Saved, vec!["a".to_owned()]));
        assert_eq!(
            storage_from(Ok(Err(UnsavedReason::DockStopped))),
            (Storage::Unsaved(UnsavedReason::DockStopped), Vec::new())
        );
        assert_eq!(
            storage_from(Err("gone".into())),
            (Storage::Unsaved(UnsavedReason::Unavailable(ProjectError::Engine("gone".into()))), Vec::new())
        );
    }
}
