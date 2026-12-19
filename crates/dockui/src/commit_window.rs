//! The commit window (doc section 3.9, phase 2b slice C2): one window per container that turns its changes into an image.
//! It shows the changes the container has, the commit form, and the instructions the image gets; after a commit it offers
//! to run a new container from the image or to replace the container with it. The rules are in
//! [`dockerkit::commit_window_state`] and [`dockerkit::commit_flow`]; this module draws them and runs the engine calls on
//! background tasks.

use eframe::egui::{self, RichText, TextEdit};

use dockerkit::api::{self, Change, ChangeKind, CommitSpec, ImageSummary};
use dockerkit::commit_flow::{self, CommitEngine, CommitField};
use dockerkit::commit_window_state::{Buttons, CommitWindow as State, INSTRUCTIONS, Instruction, Phase};
use dockerkit::recreate::{self, RecreateError, RecreateOutcome, RecreateStep};

use crate::docker_apps_ui::{AppsRequest, Task, accent_button};
use crate::i18n::{self, Locale};
use crate::icons::{self, Icon};
use crate::theme;

/// How many changes the list shows before "N more hidden".
const CHANGES_SHOWN: usize = 60;

/// The recreate steps in the order the window lists them while it replaces the container.
const REPLACE_STEPS: [RecreateStep; 6] = [
    RecreateStep::Stopping,
    RecreateStep::Renaming,
    RecreateStep::Creating,
    RecreateStep::Starting,
    RecreateStep::WaitingRunning,
    RecreateStep::RemovingOld,
];

type ChangesTask = Task<(), Result<Vec<Change>, String>>;
type ImagesTask = Task<(), Result<Vec<String>, String>>;
type CommitTask = Task<(), Result<String, String>>;
type ReplaceTask = Task<RecreateStep, Result<RecreateOutcome, RecreateError>>;

fn spawn_changes(ctx: &egui::Context, port: u16, id: &str) -> ChangesTask {
    let id = id.to_owned();
    Task::spawn(ctx, move |_| Ok(api::container_changes(port, &id)))
}

fn spawn_images(ctx: &egui::Context, port: u16) -> ImagesTask {
    Task::spawn(ctx, move |_| {
        Ok(api::list_images(port).map(|images: Vec<ImageSummary>| {
            images.into_iter().flat_map(|image| image.tags).collect::<Vec<String>>()
        }))
    })
}

fn spawn_commit(ctx: &egui::Context, port: u16, id: &str, spec: CommitSpec) -> CommitTask {
    let id = id.to_owned();
    Task::spawn(ctx, move |_| Ok(commit_flow::Live { port }.commit(&id, &spec)))
}

fn spawn_replace(ctx: &egui::Context, port: u16, id: &str, image: String) -> ReplaceTask {
    let id = id.to_owned();
    Task::spawn(ctx, move |progress| {
        let inspect = |name: &str| api::inspect_image_raw(port, name);
        Ok(commit_flow::replace_container_image(
            &recreate::Live { port },
            &inspect,
            &id,
            &image,
            &mut |step| progress(step),
        ))
    })
}

/// The label of a quick-insert button.
fn instruction_label(kind: Instruction) -> &'static str {
    match kind {
        Instruction::Cmd => "CMD",
        Instruction::Env => "ENV",
        Instruction::Expose => "EXPOSE",
        Instruction::Workdir => "WORKDIR",
        Instruction::Label => "LABEL",
    }
}

/// The two hints of the quick-insert fields for `kind`: the first field, then the second.
fn instruction_hints(kind: Instruction) -> (&'static str, &'static str) {
    match kind {
        Instruction::Cmd => ("nginx -g \"daemon off;\"", ""),
        Instruction::Env => ("NAME", "value"),
        Instruction::Expose => ("80", "tcp or udp"),
        Instruction::Workdir => ("/app", ""),
        Instruction::Label => ("key", "value"),
    }
}

/// One container's commit window and the state behind it.
pub struct CommitWindow {
    id: String,
    name: String,
    port: u16,
    state: State,
    changes: Option<ChangesTask>,
    images: Option<ImagesTask>,
    commit: Option<CommitTask>,
    replace: Option<ReplaceTask>,
    /// Whether the "Replace this container" confirm line is open.
    confirm_replace: bool,
    quick: Instruction,
    quick_a: String,
    quick_b: String,
    quick_problem: Option<String>,
    /// Whether the window stays open. The close button clears it, except while a commit or a replacement runs.
    open: bool,
    /// Requests for the other windows, taken by the Docker panel through [`CommitWindow::take_requests`].
    outbox: Vec<AppsRequest>,
}

impl CommitWindow {
    /// A window for container `id` (called `name`), reading its changes and the existing images now.
    pub fn start(ctx: &egui::Context, port: u16, id: String, name: &str, now_unix: u64) -> Self {
        let changes = spawn_changes(ctx, port, &id);
        let images = spawn_images(ctx, port);
        Self {
            state: State::new(&id, name, now_unix),
            id,
            name: name.to_owned(),
            port,
            changes: Some(changes),
            images: Some(images),
            commit: None,
            replace: None,
            confirm_replace: false,
            quick: Instruction::Cmd,
            quick_a: String::new(),
            quick_b: String::new(),
            quick_problem: None,
            open: true,
            outbox: Vec::new(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Show the window again, when it was closed.
    pub fn raise(&mut self) {
        self.open = true;
    }

    /// The requests this window made (to run a new container from the image, for instance).
    pub fn take_requests(&mut self) -> Vec<AppsRequest> {
        std::mem::take(&mut self.outbox)
    }

    /// Collect the finished reads, commit and replacement, once per frame.
    pub fn poll(&mut self) {
        if let Some(mut task) = self.changes.take() {
            match task.drain().1 {
                None => self.changes = Some(task),
                Some(done) => self.state.set_changes(done.unwrap_or_else(Err)),
            }
        }
        if let Some(mut task) = self.images.take() {
            match task.drain().1 {
                None => self.images = Some(task),
                Some(done) => self.state.set_images(done.ok().and_then(Result::ok)),
            }
        }
        if let Some(mut task) = self.commit.take() {
            match task.drain().1 {
                None => self.commit = Some(task),
                Some(done) => self.state.commit_finished(done.unwrap_or_else(Err)),
            }
        }
        if let Some(mut task) = self.replace.take() {
            let (steps, done) = task.drain();
            for step in steps {
                self.state.replace_progress(step);
            }
            match done {
                None => self.replace = Some(task),
                Some(done) => {
                    let result = done.unwrap_or_else(|message| {
                        // The worker thread died. Its last step is the best guess of where it stopped.
                        let step = match self.state.phase() {
                            Phase::Replacing { step: Some(step), .. } => *step,
                            _ => RecreateStep::Stopping,
                        };
                        Err(RecreateError { step, message, rolled_back: false, old_kept_as: None })
                    });
                    self.state.replace_finished(result);
                }
            }
        }
    }

    fn start_commit(&mut self, ctx: &egui::Context) {
        if let Some(spec) = self.state.start_commit() {
            self.commit = Some(spawn_commit(ctx, self.port, &self.id, spec));
        }
    }

    /// Start the replacement of the container with `image`. The state has already moved to `Replacing`.
    fn begin_replace(&mut self, ctx: &egui::Context, image: String) {
        self.replace = Some(spawn_replace(ctx, self.port, &self.id, image));
    }

    /// Draw the window. It stays open while a commit or a replacement runs, even if its close button is clicked.
    pub fn show(&mut self, ctx: &egui::Context) {
        let l = i18n::locale_ctx(ctx);
        let title = match l {
            Locale::EnUs => format!("Commit {} as image", self.name),
            Locale::ZhTw => format!("將 {} 提交為映像檔", self.name),
        };
        let screen = ctx.screen_rect();
        let busy = matches!(self.state.phase(), Phase::Committing | Phase::Replacing { .. });
        let mut open = self.open;
        egui::Window::new(title)
            .id(egui::Id::new(("myvm-commit", self.id.as_str())))
            .open(&mut open)
            .collapsible(false)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(screen.center())
            .default_size([700.0_f32.min(screen.width() - 40.0), 620.0_f32.min(screen.height() - 60.0)])
            .max_width(screen.width() - 40.0)
            .max_height(screen.height() - 60.0)
            .show(ctx, |ui| self.body(ui, ctx, l));
        self.open = (open && self.open) || busy;
    }

    fn body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale) {
        let buttons = self.state.buttons();
        let phase = self.state.phase().clone();
        let editable = matches!(phase, Phase::Editing { .. });
        let height = (ui.available_height() - 52.0).max(160.0);
        egui::ScrollArea::vertical().max_height(height).auto_shrink([false, false]).show(ui, |ui| {
            match &phase {
                Phase::Replacing { step, .. } => self.replacing_body(ui, l, *step),
                Phase::Replaced { outcome, .. } => self.replaced_body(ui, l, outcome),
                Phase::ReplaceFailed { image, error } => self.replace_failed_body(ui, ctx, l, image, error),
                Phase::Committed { image } => {
                    self.committed_body(ui, ctx, l, image, buttons);
                    ui.separator();
                    self.form_body(ui, l, false);
                }
                Phase::Committing | Phase::Editing { .. } => self.form_body(ui, l, editable),
            }
        });
        ui.separator();
        self.footer(ui, ctx, l, &phase, buttons);
    }

    fn footer(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale, phase: &Phase, buttons: Buttons) {
        let pal = theme::palette(ui);
        ui.horizontal(|ui| {
            match phase {
                Phase::Committing => {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(l.pick("Committing…", "正在提交…"));
                }
                Phase::Editing { error: Some(message) } => {
                    let text = format!("{}: {message}", l.pick("The commit failed", "提交失敗"));
                    ui.colored_label(pal.red, text);
                }
                _ => {}
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(buttons.close, egui::Button::new(l.pick("Close", "關閉"))).clicked() {
                    self.open = false;
                }
                if matches!(phase, Phase::Editing { .. } | Phase::Committing) {
                    let commit = egui::Button::new(RichText::new(l.pick("Commit", "提交")).strong().color(pal.on_accent))
                        .fill(pal.accent);
                    if ui.add_enabled(buttons.commit, commit).clicked() {
                        self.start_commit(ctx);
                    }
                }
            });
        });
    }

    /// The changes, the commit form, and the advanced instructions. `editable` says whether they can be changed.
    fn form_body(&mut self, ui: &mut egui::Ui, l: Locale, editable: bool) {
        self.changes_section(ui, l);
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(4.0);
        ui.add_enabled_ui(editable, |ui| self.form_section(ui, l, editable));
        ui.add_space(6.0);
        self.advanced_section(ui, l, editable);
    }

    fn changes_section(&mut self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        ui.strong(l.pick("Changes in the container", "容器中的變更"));
        if let Some(message) = self.state.changes_error() {
            ui.colored_label(pal.red, l.pick("The changes could not be read.", "無法讀取變更。"));
            ui.label(RichText::new(message).monospace().small());
            return;
        }
        // Copy what the list needs, so the window's state can change while it is shown.
        let Some(view) = self.state.changes() else {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(l.pick("Reading the changes…", "正在讀取變更…"));
            });
            return;
        };
        let counts = view.counts();
        let shown: Vec<(&'static str, String)> = view
            .first_n(CHANGES_SHOWN)
            .into_iter()
            .map(|change| (kind_mark(change.kind), change.path.clone()))
            .collect();
        let hidden = view.hidden_count(CHANGES_SHOWN);
        let noise = view.noise_count();
        let mut show_noise = view.show_noise();
        ui.label(i18n::changes_counts_text(l, counts));
        if shown.is_empty() && hidden == 0 {
            ui.label(RichText::new(l.pick("No changes since the image was made.", "自映像檔建立後沒有變更。")).color(pal.secondary));
        }
        egui::ScrollArea::vertical().max_height(150.0).id_salt(("myvm-commit-changes", self.id.as_str())).show(
            ui,
            |ui| {
                for (mark, path) in &shown {
                    ui.label(RichText::new(format!("{mark} {path}")).monospace().small());
                }
            },
        );
        if hidden > 0 {
            ui.label(RichText::new(i18n::changes_hidden_text(l, hidden)).small().color(pal.muted));
        }
        if noise > 0 && ui.checkbox(&mut show_noise, l.pick("Show system paths", "顯示系統路徑")).changed() {
            self.state.set_show_noise(show_noise);
        }
    }

    fn form_section(&mut self, ui: &mut egui::Ui, l: Locale, editable: bool) {
        let pal = theme::palette(ui);
        let problems = self.state.problems();
        let problem_for = |field: CommitField| problems.iter().find(|(f, _)| *f == field).map(|(_, p)| *p);
        egui::Grid::new(("myvm-commit-form", self.id.as_str())).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            let form = self.state.form().clone();
            let fields: [(CommitField, String); 4] = [
                (CommitField::Repo, form.repo.clone()),
                (CommitField::Tag, form.tag.clone()),
                (CommitField::Comment, form.comment.clone()),
                (CommitField::Author, form.author.clone()),
            ];
            for (field, value) in fields {
                ui.label(i18n::commit_field_label(l, field));
                let mut text = value;
                let hint = if field == CommitField::Tag { "latest" } else { "" };
                if ui.add_enabled(editable, TextEdit::singleline(&mut text).hint_text(hint).desired_width(320.0)).changed() {
                    self.state.edit_form(|f| match field {
                        CommitField::Repo => f.repo = text,
                        CommitField::Tag => f.tag = text,
                        CommitField::Comment => f.comment = text,
                        CommitField::Author => f.author = text,
                    });
                }
                ui.end_row();
                if let Some(problem) = problem_for(field) {
                    ui.label("");
                    let text = i18n::commit_problem_text(l, problem);
                    if problem.is_warning() {
                        ui.colored_label(pal.amber, text);
                    } else {
                        ui.colored_label(pal.red, text);
                    }
                    ui.end_row();
                }
            }
            ui.label("");
            let mut pause = form.pause;
            if ui.add_enabled(editable, egui::Checkbox::new(&mut pause, l.pick("Pause the container while committing", "提交時暫停容器"))).changed() {
                self.state.edit_form(|f| f.pause = pause);
            }
            ui.end_row();
        });
    }

    fn advanced_section(&mut self, ui: &mut egui::Ui, l: Locale, editable: bool) {
        let pal = theme::palette(ui);
        egui::CollapsingHeader::new(l.pick("Advanced: instructions for the image", "進階：映像檔指令"))
            .id_salt(("myvm-commit-advanced", self.id.as_str()))
            .default_open(false)
            .show(ui, |ui| {
                ui.add_enabled_ui(editable, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for kind in INSTRUCTIONS {
                            ui.selectable_value(&mut self.quick, kind, instruction_label(kind));
                        }
                    });
                    let (hint_a, hint_b) = instruction_hints(self.quick);
                    ui.horizontal(|ui| {
                        ui.add(TextEdit::singleline(&mut self.quick_a).hint_text(hint_a).desired_width(220.0));
                        ui.add(TextEdit::singleline(&mut self.quick_b).hint_text(hint_b).desired_width(120.0));
                        if ui.button(l.pick("Add line", "加入一行")).clicked() {
                            match self.state.add_instruction(self.quick, &self.quick_a, &self.quick_b) {
                                Ok(()) => self.quick_problem = None,
                                Err(problem) => self.quick_problem = Some(i18n::instruction_problem_text(l, &problem)),
                            }
                        }
                    });
                    if let Some(text) = &self.quick_problem {
                        ui.colored_label(pal.red, text);
                    }
                    ui.label(
                        RichText::new(l.pick(
                            "One instruction per line, passed to the commit as written. The engine checks each line.",
                            "每行一條指令，會照原樣傳給提交；引擎會檢查每一行。",
                        ))
                        .small()
                        .color(pal.muted),
                    );
                    let mut text = self.state.advanced().to_owned();
                    if ui
                        .add(TextEdit::multiline(&mut text).code_editor().desired_rows(5).desired_width(f32::INFINITY))
                        .changed()
                    {
                        self.state.set_advanced(&text);
                    }
                    if let Some(problem) = self.state.change_problem() {
                        ui.colored_label(pal.red, i18n::change_line_problem_text(l, &problem));
                    }
                });
            });
    }

    /// The success line and the three actions after a commit. The replacement asks first.
    fn committed_body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, l: Locale, image: &str, buttons: Buttons) {
        let pal = theme::palette(ui);
        ui.horizontal(|ui| {
            icons::inline(ui, Icon::Check, 16.0, pal.green);
            ui.strong(i18n::commit_done_text(l, image));
        });
        ui.horizontal(|ui| {
            let run = egui::Button::new(l.pick("Run a new container from it", "以它執行新容器"));
            if ui.add_enabled(buttons.run_new, run).clicked() {
                self.outbox.push(AppsRequest::RunPrefilled { image: image.to_owned() });
            }
            let replace = egui::Button::new(l.pick("Replace this container", "以它取代此容器"));
            if ui.add_enabled(buttons.replace, replace).clicked() {
                self.confirm_replace = true;
            }
            if ui.add_enabled(buttons.edit_again, egui::Button::new(l.pick("Change and commit again", "修改後再次提交"))).clicked() {
                self.state.edit_again();
                self.confirm_replace = false;
            }
        });
        if self.confirm_replace {
            ui.add_space(4.0);
            ui.label(RichText::new(i18n::replace_confirm_text(l, image)).color(pal.secondary));
            ui.horizontal(|ui| {
                if accent_button(ui, l.pick("Replace now", "立即取代")).clicked() {
                    self.confirm_replace = false;
                    if let Some(image) = self.state.start_replace() {
                        self.begin_replace(ctx, image);
                    }
                }
                if ui.button(l.pick("Back", "返回")).clicked() {
                    self.confirm_replace = false;
                }
            });
        }
    }

    fn replacing_body(&mut self, ui: &mut egui::Ui, l: Locale, step: Option<RecreateStep>) {
        let pal = theme::palette(ui);
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new().size(16.0));
            ui.strong(l.pick("Replacing the container…", "正在取代容器…"));
        });
        ui.label(
            RichText::new(l.pick("This window stays open until the replacement is finished.", "完成前此視窗會保持開啟。"))
                .small()
                .color(pal.muted),
        );
        ui.add_space(6.0);
        step_list(ui, l, &REPLACE_STEPS, step);
    }

    fn replaced_body(&mut self, ui: &mut egui::Ui, l: Locale, outcome: &RecreateOutcome) {
        let pal = theme::palette(ui);
        ui.horizontal(|ui| {
            icons::inline(ui, Icon::Check, 16.0, pal.green);
            ui.strong(l.pick(
                "The container was recreated from the image.",
                "容器已改用此映像檔重新建立。",
            ));
        });
        if let Some(kept) = &outcome.old_kept_as {
            ui.add_space(6.0);
            ui.colored_label(
                pal.red,
                l.pick("The old container could not be removed. It is kept under this name:", "無法移除舊容器，它保留的名稱為："),
            );
            ui.label(RichText::new(kept).monospace().strong().color(pal.red));
            if let Some(error) = &outcome.old_remove_error {
                ui.label(RichText::new(error).monospace().small());
            }
        }
    }

    fn replace_failed_body(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        l: Locale,
        image: &str,
        error: &RecreateError,
    ) {
        let pal = theme::palette(ui);
        ui.colored_label(
            pal.red,
            format!(
                "{} {}",
                l.pick("The replacement failed at:", "取代失敗，停在："),
                i18n::recreate_step_label(l, error.step)
            ),
        );
        ui.label(RichText::new(&error.message).monospace().small());
        ui.add_space(4.0);
        if error.rolled_back {
            ui.label(l.pick("The old container is back under its name.", "舊容器已還原為原名。"));
        } else if let Some(name) = &error.old_kept_as {
            ui.colored_label(
                pal.red,
                l.pick("The old container could not be put back. It is now called:", "無法還原舊容器，它目前的名稱是："),
            );
            ui.label(RichText::new(name).monospace().strong().color(pal.red));
        } else {
            ui.colored_label(
                pal.red,
                l.pick(
                    "The old container's state is unknown. Check the container list before doing anything else.",
                    "舊容器的狀態不明，請先檢查容器列表再進行其他操作。",
                ),
            );
        }
        ui.label(RichText::new(i18n::replace_image_kept_text(l, image)).color(pal.secondary));
        ui.add_space(6.0);
        if error.rolled_back
            && ui.button(l.pick("Try again", "重試")).clicked()
            && let Some(retry) = self.state.retry_replace()
        {
            self.begin_replace(ctx, retry);
        }
    }
}

/// The sign that marks a kind of change in the list.
fn kind_mark(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Added => "+",
        ChangeKind::Modified => "~",
        ChangeKind::Deleted => "−",
    }
}

/// The recreate steps as a list: a tick for the done ones, a spinner for the current one, a dot for the rest.
fn step_list(ui: &mut egui::Ui, l: Locale, steps: &[RecreateStep], current: Option<RecreateStep>) {
    let pal = theme::palette(ui);
    let now = current.and_then(|s| steps.iter().position(|known| *known == s));
    for (index, step) in steps.iter().enumerate() {
        ui.horizontal(|ui| {
            match now {
                Some(now) if index < now => {
                    icons::inline(ui, Icon::Check, 16.0, pal.green);
                }
                Some(now) if index == now => {
                    ui.add(egui::Spinner::new().size(14.0));
                }
                _ => {
                    ui.label(RichText::new("·").color(pal.muted));
                }
            }
            let text = i18n::recreate_step_label(l, *step);
            let label = if Some(index) == now {
                RichText::new(text).strong().color(pal.text)
            } else {
                RichText::new(text).color(pal.secondary)
            };
            ui.label(label);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Theme;

    const NOW: u64 = 1_800_000_000;
    const OWN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn window(state: State) -> CommitWindow {
        CommitWindow {
            id: OWN.to_owned(),
            name: "web".to_owned(),
            port: 1,
            state,
            changes: None,
            images: None,
            commit: None,
            replace: None,
            confirm_replace: false,
            quick: Instruction::Cmd,
            quick_a: String::new(),
            quick_b: String::new(),
            quick_problem: None,
            open: true,
            outbox: Vec::new(),
        }
    }

    /// A fresh window with changes and the image list read.
    fn loaded() -> State {
        let mut state = State::new(OWN, "web", NOW);
        state.set_changes(Ok(vec![
            Change { path: "/etc/nginx/nginx.conf".into(), kind: ChangeKind::Modified },
            Change { path: "/var/log/app.log".into(), kind: ChangeKind::Added },
            Change { path: "/old.txt".into(), kind: ChangeKind::Deleted },
            Change { path: "/proc/1/status".into(), kind: ChangeKind::Modified },
        ]));
        state.set_images(Some(vec!["myvm/web:t0".to_owned()]));
        state
    }

    fn draw(ctx: &egui::Context, w: &mut CommitWindow) {
        let _ = ctx.run(egui::RawInput::default(), |ctx| w.show(ctx));
    }

    fn committed_state() -> State {
        let mut state = loaded();
        state.edit_form(|f| f.repo = "myvm/web".into());
        state.start_commit().expect("a commit");
        state.commit_finished(Ok("sha256:c".into()));
        state
    }

    fn replace_error(rolled_back: bool) -> RecreateError {
        RecreateError { step: RecreateStep::Creating, message: "conflict".into(), rolled_back, old_kept_as: None }
    }

    #[test]
    fn every_screen_renders_in_both_locales_and_themes_without_panicking() {
        let ctx = egui::Context::default();
        for theme in [Theme::Dark, Theme::Light] {
            theme::apply(&ctx, theme);
            for locale in [Locale::EnUs, Locale::ZhTw] {
                i18n::set_locale(&ctx, locale);
                // Reading, then the form with a warning, a failed commit, a bad advanced line and each quick field.
                let mut w = window(State::new(OWN, "web", NOW));
                draw(&ctx, &mut w);
                let mut state = loaded();
                state.set_changes(Err("gone".into()));
                let mut w = window(state);
                draw(&ctx, &mut w);
                let mut state = loaded();
                state.edit_form(|f| f.tag = "t0".into());
                state.edit_form(|f| f.repo = "myvm/web".into());
                state.set_advanced("RUN apk add curl\n");
                state.set_show_noise(true);
                let mut w = window(state);
                w.quick_problem = Some("The port must be a number from 1 to 65535.".to_owned());
                w.quick = Instruction::Expose;
                draw(&ctx, &mut w);
                let mut state = loaded();
                state.edit_form(|f| f.repo = "myvm/web".into());
                state.start_commit();
                let mut w = window(state);
                draw(&ctx, &mut w);
                let mut state = loaded();
                state.edit_form(|f| f.repo = "myvm/web".into());
                state.start_commit();
                state.commit_finished(Err("Docker said: no space".into()));
                let mut w = window(state);
                draw(&ctx, &mut w);
                // Committed, with the replacement confirm open, replacing, replaced, and each failure.
                let mut w = window(committed_state());
                draw(&ctx, &mut w);
                w.confirm_replace = true;
                draw(&ctx, &mut w);
                let mut state = committed_state();
                state.start_replace();
                state.replace_progress(RecreateStep::Creating);
                let mut w = window(state);
                draw(&ctx, &mut w);
                let mut state = committed_state();
                state.start_replace();
                state.replace_finished(Ok(RecreateOutcome {
                    new_id: "n".repeat(64),
                    old_removed: false,
                    old_kept_as: Some("web-old-1".into()),
                    old_remove_error: Some("conflict".into()),
                }));
                let mut w = window(state);
                draw(&ctx, &mut w);
                let mut state = committed_state();
                state.start_replace();
                state.replace_finished(Err(replace_error(true)));
                let mut w = window(state);
                draw(&ctx, &mut w);
                let mut state = committed_state();
                state.start_replace();
                state.replace_finished(Err(replace_error(false)));
                let mut w = window(state);
                draw(&ctx, &mut w);
            }
        }
    }

    #[test]
    fn the_window_stays_open_while_it_commits_or_replaces() {
        let ctx = egui::Context::default();
        let mut state = loaded();
        state.edit_form(|f| f.repo = "myvm/web".into());
        state.start_commit();
        let mut w = window(state);
        w.open = false;
        draw(&ctx, &mut w);
        assert!(w.is_open(), "a commit in progress keeps the window open");

        let mut state = committed_state();
        state.start_replace();
        let mut w = window(state);
        w.open = false;
        draw(&ctx, &mut w);
        assert!(w.is_open(), "a replacement in progress keeps the window open");
    }

    #[test]
    fn a_closed_window_that_has_finished_can_be_closed_and_raised_again() {
        let ctx = egui::Context::default();
        let mut w = window(committed_state());
        w.open = false;
        draw(&ctx, &mut w);
        assert!(!w.is_open(), "a committed window may close");
        w.raise();
        assert!(w.is_open());
    }

    #[test]
    fn the_changes_marks_and_the_quick_hints_are_plain_text() {
        assert_eq!(kind_mark(ChangeKind::Added), "+");
        assert_eq!(kind_mark(ChangeKind::Modified), "~");
        assert_eq!(kind_mark(ChangeKind::Deleted), "−");
        assert_eq!(instruction_label(Instruction::Expose), "EXPOSE");
        assert_eq!(instruction_hints(Instruction::Expose), ("80", "tcp or udp"));
        assert_eq!(i18n::commit_field_label(Locale::EnUs, CommitField::Repo), "Repository");
    }
}
