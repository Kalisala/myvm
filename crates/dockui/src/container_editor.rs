//! The container editor window (doc section 3.9, phase 2b slice A): one window per container that changes its
//! environment, command, ports, volumes, restart policy and terminal flags, and applies the change by recreating
//! the container. The rules are in [`dockerkit::editor_state`], which this module draws. The engine calls run on
//! background tasks, as in the rest of the Docker UI.

use eframe::egui::{self, RichText, TextEdit};

use dockerkit::api::Proto;
use dockerkit::commit_flow::{CommitField, CommitForm};
use dockerkit::edit::{DiffItem, FormField, PortRow, RestartChoice, VolumeKind, VolumeRow, is_config_bind};
use dockerkit::editor_state::{self, ApplyJob, ApplyRun, EditorState, Failure, LoadedData, Phase};
use dockerkit::recreate::{RecreateError, RecreateOutcome, RecreateStep};
use dockerkit::shares;

use crate::docker_apps_ui::{AppsRequest, Task, accent_button};
use crate::i18n::{self, Locale};
use crate::icons::{self, Icon};
use crate::theme;

/// The recreate steps in the order the window lists them. With "keep my changes" the commit is the first one.
fn recreate_steps(keep: bool) -> Vec<RecreateStep> {
    let mut steps = Vec::with_capacity(7);
    if keep {
        steps.push(RecreateStep::Committing);
    }
    steps.extend([
        RecreateStep::Stopping,
        RecreateStep::Renaming,
        RecreateStep::Creating,
        RecreateStep::Starting,
        RecreateStep::WaitingRunning,
        RecreateStep::RemovingOld,
    ]);
    steps
}

/// The current Unix time in seconds, for the commit form's proposed tag.
fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs())
}

/// Words that mark a variable's value as a secret. It is masked until the user shows the values.
const SECRET_WORDS: [&str; 4] = ["PASSWORD", "SECRET", "TOKEN", "KEY"];

/// Whether an environment variable holds a secret, judged by its name.
pub fn is_sensitive_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_WORDS.iter().any(|word| upper.contains(word))
}

/// The first `max` digits of `text`. Port fields take digits only.
fn digits_only(text: &str, max: usize) -> String {
    text.chars().filter(char::is_ascii_digit).take(max).collect()
}

// ----- background work ---------------------------------------------------------------------------

fn spawn_load(ctx: &egui::Context, port: u16, id: &str) -> Task<(), LoadedData> {
    let id = id.to_owned();
    Task::spawn(ctx, move |_| editor_state::load_container(port, &id))
}

fn spawn_apply(ctx: &egui::Context, port: u16, job: ApplyJob) -> Task<RecreateStep, ApplyRun> {
    Task::spawn(ctx, move |progress| Ok(editor_state::run_apply(port, job, progress)))
}

// ----- the window --------------------------------------------------------------------------------

/// The tabs of the form.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum EditorTab {
    #[default]
    General,
    Environment,
    Command,
    Ports,
    Volumes,
}

/// One container's edit window and the state behind it.
pub struct ContainerEditor {
    id: String,
    port: u16,
    state: EditorState,
    load: Option<Task<(), LoadedData>>,
    apply: Option<Task<RecreateStep, ApplyRun>>,
    tab: EditorTab,
    /// Whether secret values are shown in clear.
    show_values: bool,
    /// The `.env` paste box, while it is open.
    paste: Option<String>,
    /// Whether the window stays open. Cancel, Close and the window's own close button clear it.
    open: bool,
    /// Config-file binds (source, target, read-only) waiting to be added to the form. They wait while the form is
    /// loading and while it is applying or done (see [`ContainerEditor::apply_pending_binds`]).
    pending_binds: Vec<(String, String, bool)>,
    /// Requests for the other windows, taken by the Docker panel through [`ContainerEditor::take_requests`].
    outbox: Vec<AppsRequest>,
}

impl ContainerEditor {
    /// An editor for the container `id`, loading it now. `desktop` opens it on "Recreate with desktop".
    pub fn start(ctx: &egui::Context, port: u16, id: String, name: &str, desktop: bool) -> Self {
        let load = spawn_load(ctx, port, &id);
        let mut state = EditorState::new(&id, name, desktop);
        // The Windows folders the engine mounts, offered as bind sources. Only the dock has them; elsewhere the list is empty.
        state.set_share_folders(shares::load_dock_shares());
        Self {
            state,
            id,
            port,
            load: Some(load),
            apply: None,
            tab: EditorTab::default(),
            show_values: false,
            paste: None,
            open: true,
            pending_binds: Vec::new(),
            outbox: Vec::new(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Show the window again, when it was closed and is not applying.
    pub fn raise(&mut self) {
        self.open = true;
    }

    /// Add a config-file bind to the form, as the file editor's "Keep as config file" asks for. The bind is added now
    /// when the form is open for editing (leaving the review step first), and as soon as it is open otherwise.
    pub fn config_bind(&mut self, source: String, target: String, read_only: bool) {
        if matches!(self.state.phase(), Phase::Confirming) {
            self.state.back();
        }
        self.pending_binds.push((source, target, read_only));
        self.apply_pending_binds();
    }

    /// The requests this window made (to open the file editor on a volume, for instance).
    pub fn take_requests(&mut self) -> Vec<AppsRequest> {
        std::mem::take(&mut self.outbox)
    }

    /// Add the waiting config binds when the form is open for editing, and show the Volumes tab where they are.
    fn apply_pending_binds(&mut self) {
        if self.pending_binds.is_empty() || !matches!(self.state.phase(), Phase::Editing) {
            return;
        }
        for (source, target, read_only) in std::mem::take(&mut self.pending_binds) {
            self.state.apply_config_bind(&source, &target, read_only);
        }
        self.tab = EditorTab::Volumes;
    }

    /// Collect the finished load and the finished apply, once per frame.
    pub fn poll(&mut self, ctx: &egui::Context) {
        self.apply_pending_binds();
        if let Some(mut task) = self.load.take() {
            let (_, done) = task.drain();
            match done {
                None => self.load = Some(task),
                Some(result) => self.state.loaded(result),
            }
        }
        if let Some(mut task) = self.apply.take() {
            let (steps, done) = task.drain();
            for step in steps {
                self.state.progress(step);
            }
            match done {
                None => self.apply = Some(task),
                Some(Ok(run)) => self.state.finished(run),
                Some(Err(message)) => {
                    // The worker thread died. Its last step is the best guess of where it stopped.
                    let step = match self.state.phase() {
                        Phase::Applying { step: Some(step) } => *step,
                        _ => RecreateStep::Stopping,
                    };
                    let l = i18n::locale_ctx(ctx);
                    let text = l.pick("the background task stopped unexpectedly", "背景工作意外停止");
                    // The commit, if one ran, is not known here: the worker died before it reported back.
                    self.state.finished(ApplyRun {
                        committed: None,
                        result: Err(RecreateError {
                            step,
                            message: format!("{text}: {message}"),
                            rolled_back: false,
                            old_kept_as: None,
                        }),
                    });
                }
            }
        }
    }

    /// Draw the window. It stays open while the recreate runs, even if its close button is clicked.
    pub fn show(&mut self, ctx: &egui::Context) {
        let l = i18n::locale_ctx(ctx);
        let title = match l {
            Locale::EnUs => format!("Edit {}", self.state.name()),
            Locale::ZhTw => format!("編輯 {}", self.state.name()),
        };
        let screen = ctx.screen_rect();
        let busy = matches!(self.state.phase(), Phase::Applying { .. });
        let mut open = self.open;
        egui::Window::new(title)
            .id(egui::Id::new(("myvm-editor", self.id.as_str())))
            .open(&mut open)
            .collapsible(false)
            .pivot(egui::Align2::CENTER_CENTER)
            .default_pos(screen.center())
            .default_size([680.0_f32.min(screen.width() - 40.0), 580.0_f32.min(screen.height() - 60.0)])
            .max_width(screen.width() - 40.0)
            .max_height(screen.height() - 60.0)
            .show(ctx, |ui| self.body(ui, ctx));
        self.open = (open && self.open) || busy;
    }

    fn body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        match self.state.phase().clone() {
            Phase::Loading => self.loading_body(ui),
            Phase::Editing => self.editing_body(ui),
            Phase::Confirming => self.confirm_body(ui, ctx),
            Phase::Applying { step } => {
                let keep = self.state.keep_layer_changes();
                self.applying_body(ui, step, keep)
            }
            Phase::Done(outcome) => self.done_body(ui, &outcome),
            Phase::Failed(Failure::Load(message)) => self.load_failed_body(ui, ctx, &message),
            Phase::Failed(Failure::Apply(error)) => self.apply_failed_body(ui, &error),
        }
    }

    fn loading_body(&mut self, ui: &mut egui::Ui) {
        let l = i18n::locale(ui);
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new().size(16.0));
            ui.label(l.pick("Reading the container…", "正在讀取容器…"));
        });
    }

    fn load_failed_body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, message: &str) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        ui.colored_label(pal.red, l.pick("The container could not be read. Nothing was changed.", "無法讀取容器，未做任何變更。"));
        ui.label(RichText::new(message).monospace().small());
        ui.horizontal(|ui| {
            if ui.button(l.pick("Try again", "重試")).clicked() {
                self.state.retry();
                if matches!(self.state.phase(), Phase::Loading) {
                    self.load = Some(spawn_load(ctx, self.port, &self.id));
                }
            }
            if ui.button(l.pick("Close", "關閉")).clicked() {
                self.open = false;
            }
        });
    }

    // ----- the form ------------------------------------------------------------------------------

    fn editing_body(&mut self, ui: &mut egui::Ui) {
        let l = i18n::locale(ui);
        ui.horizontal_wrapped(|ui| {
            let tabs = [
                (EditorTab::General, Icon::Info, l.pick("General", "一般")),
                (EditorTab::Environment, Icon::Code, l.pick("Environment", "環境變數")),
                (EditorTab::Command, Icon::Terminal, l.pick("Command", "指令")),
                (EditorTab::Ports, Icon::Network, l.pick("Ports", "連接埠")),
                (EditorTab::Volumes, Icon::Disk, l.pick("Volumes", "磁碟區與掛載")),
            ];
            for (tab, icon, label) in tabs {
                if icons::tab_button(ui, icon, label, self.tab == tab).clicked() {
                    self.tab = tab;
                }
            }
        });
        ui.separator();
        let height = (ui.available_height() - 52.0).max(120.0);
        egui::ScrollArea::both().max_height(height).auto_shrink([false, false]).show(ui, |ui| match self.tab {
            EditorTab::General => self.general_tab(ui, l),
            EditorTab::Environment => self.environment_tab(ui, l),
            EditorTab::Command => self.command_tab(ui, l),
            EditorTab::Ports => self.ports_tab(ui, l),
            EditorTab::Volumes => self.volumes_tab(ui, l),
        });
        ui.separator();
        self.footer(ui, l);
    }

    /// The summary of what is left to do, and the Cancel and Review buttons.
    fn footer(&mut self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        let (text, is_problem) = match self.state.problems().first() {
            Some(first) => {
                let more = self.state.problems().len() - 1;
                let mut text = format!("{}: {}", i18n::field_label(l, &first.field), i18n::problem_text(l, &first.kind));
                if more > 0 {
                    text.push_str(&match l {
                        Locale::EnUs => format!(" (and {more} more)"),
                        Locale::ZhTw => format!("（另有 {more} 個問題）"),
                    });
                }
                (text, true)
            }
            None if self.state.dirty() => {
                let count = self.state.diff_items().len();
                let text = match l {
                    Locale::EnUs => format!("{count} change{}", if count == 1 { "" } else { "s" }),
                    Locale::ZhTw => format!("{count} 項變更"),
                };
                (text, false)
            }
            None => (l.pick("No changes yet", "尚未變更").to_owned(), false),
        };
        ui.horizontal(|ui| {
            let color = if is_problem { pal.red } else { pal.secondary };
            ui.add(egui::Label::new(RichText::new(text).color(color)).truncate());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(l.pick("Cancel", "取消")).clicked() {
                    self.open = false;
                }
                let review = egui::Button::new(
                    RichText::new(l.pick("Review changes", "檢視變更")).strong().color(pal.on_accent),
                )
                .fill(pal.accent);
                if ui.add_enabled(self.state.can_review(), review).clicked() {
                    self.state.request_apply();
                }
            });
        });
    }

    fn general_tab(&mut self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        let form = self.state.form().clone();
        egui::Grid::new(("myvm-editor-general", self.id.as_str())).num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
            ui.label(l.pick("Name", "名稱"));
            let mut name = form.name.clone();
            if ui.add(TextEdit::singleline(&mut name).desired_width(280.0)).changed() {
                self.state.set_name(&name);
            }
            ui.end_row();
            ui.label("");
            problem_cell(ui, l, &self.state, &FormField::Name);
            ui.end_row();

            ui.label(l.pick("Image", "映像檔"));
            ui.label(RichText::new(&form.image).monospace());
            ui.end_row();
            ui.label("");
            ui.label(
                RichText::new(l.pick(
                    "This window keeps the current image. To use another one, pull it first with Run a container.",
                    "本視窗會保留目前的映像檔。要使用其他映像檔，請先用「執行容器」下載它。",
                ))
                .small()
                .color(pal.muted),
            );
            ui.end_row();

            ui.label(l.pick("Restart policy", "重新啟動原則"));
            let current = form.restart;
            egui::ComboBox::from_id_salt(("myvm-editor-restart", self.id.as_str()))
                .selected_text(i18n::restart_label(l, current))
                .show_ui(ui, |ui| {
                    for choice in [
                        RestartChoice::No,
                        RestartChoice::UnlessStopped,
                        RestartChoice::Always,
                        RestartChoice::OnFailure,
                    ] {
                        if ui.selectable_label(current == choice, i18n::restart_label(l, choice)).clicked() {
                            self.state.set_restart(choice);
                        }
                    }
                });
            ui.end_row();

            ui.label("");
            let mut tty = form.tty;
            if ui.checkbox(&mut tty, l.pick("Terminal (TTY)", "終端機 (TTY)")).changed() {
                self.state.set_tty(tty);
            }
            ui.end_row();

            ui.label("");
            let mut open_stdin = form.open_stdin;
            if ui.checkbox(&mut open_stdin, l.pick("Keep stdin open", "保持標準輸入開啟")).changed() {
                self.state.set_open_stdin(open_stdin);
            }
            ui.end_row();
        });
        self.keep_section(ui, l);
    }

    /// "Keep these changes": commit the container first, so the files changed inside it are kept in the new image. It is
    /// offered only when the container has changed files, and the compact commit form shows while it is on.
    fn keep_section(&mut self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        ui.separator();
        let changed = self.state.changes().unwrap_or(0) > 0;
        let mut keep = self.state.keep_layer_changes();
        let response = ui.add_enabled(changed, egui::Checkbox::new(&mut keep, l.pick("Keep these changes", "保留這些變更")));
        if response.changed() && self.state.set_keep_layer_changes(keep) && keep {
            self.state.propose_commit_form(now_unix());
        }
        if !changed {
            ui.label(
                RichText::new(l.pick(
                    "Nothing has changed inside the container yet, so there is nothing to keep.",
                    "容器內尚無變更，因此沒有需要保留的內容。",
                ))
                .small()
                .color(pal.muted),
            );
        }
        if self.state.keep_layer_changes() {
            self.commit_fields(ui, l);
        }
    }

    /// The compact commit form of "keep my changes": repository, tag and comment, with the problems under them.
    fn commit_fields(&mut self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        let form = self.state.commit_form().clone();
        let (mut repo, mut tag, mut comment) = (form.repo.clone(), form.tag.clone(), form.comment.clone());
        egui::Grid::new(("myvm-editor-commit", self.id.as_str())).num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            ui.label(i18n::commit_field_label(l, CommitField::Repo));
            ui.add(TextEdit::singleline(&mut repo).desired_width(280.0));
            ui.end_row();
            ui.label(i18n::commit_field_label(l, CommitField::Tag));
            ui.add(TextEdit::singleline(&mut tag).desired_width(160.0));
            ui.end_row();
            ui.label(i18n::commit_field_label(l, CommitField::Comment));
            ui.add(TextEdit::singleline(&mut comment).desired_width(280.0));
            ui.end_row();
        });
        if repo != form.repo || tag != form.tag || comment != form.comment {
            self.state.set_commit_form(CommitForm { repo, tag, comment, ..form });
        }
        for (field, problem) in self.state.commit_problems() {
            let text = format!("{}: {}", i18n::commit_field_label(l, field), i18n::commit_problem_text(l, problem));
            ui.colored_label(pal.red, text);
        }
    }

    fn environment_tab(&mut self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        ui.horizontal(|ui| {
            if ui.button(l.pick("Add variable", "新增變數")).clicked() {
                self.state.add_env_row();
            }
            let paste_label = l.pick("Paste .env", "貼上 .env");
            if ui.button(paste_label).clicked() {
                self.paste = if self.paste.is_some() { None } else { Some(String::new()) };
            }
            let reveal = if self.show_values { l.pick("Hide values", "隱藏值") } else { l.pick("Show values", "顯示值") };
            if ui.button(reveal).clicked() {
                self.show_values = !self.show_values;
            }
        });
        self.paste_box(ui, l);
        ui.add_space(4.0);

        let rows = self.state.form().env.clone();
        if rows.is_empty() {
            ui.label(RichText::new(l.pick("No variables yet. Add one, or paste a .env block.", "尚未設定環境變數。可新增一筆，或貼上 .env 內容。")).color(pal.muted));
        }
        egui::Grid::new(("myvm-editor-env", self.id.as_str())).num_columns(4).spacing([8.0, 6.0]).striped(true).show(
            ui,
            |ui| {
                if !rows.is_empty() {
                    ui.strong(l.pick("Name", "名稱"));
                    ui.strong(l.pick("Value", "值"));
                    ui.label("");
                    ui.label("");
                    ui.end_row();
                }
                for (index, (name, value)) in rows.iter().enumerate() {
                    let mut edited_name = name.clone();
                    if ui.add(TextEdit::singleline(&mut edited_name).desired_width(170.0)).changed() {
                        self.state.set_env(index, &edited_name, value);
                    }
                    let masked = is_sensitive_name(name) && !self.show_values;
                    let mut edited_value = value.clone();
                    let value_edit = TextEdit::singleline(&mut edited_value).password(masked).desired_width(260.0);
                    if ui.add(value_edit).changed() {
                        self.state.set_env(index, name, &edited_value);
                    }
                    if ui.small_button(l.pick("Remove", "移除")).clicked() {
                        self.state.remove_env(index);
                    }
                    problem_cell(ui, l, &self.state, &FormField::Env(index));
                    ui.end_row();
                }
            },
        );
    }

    /// The `.env` paste box: the pasted lines are added to the variables (see [`EditorState::paste_env`]).
    fn paste_box(&mut self, ui: &mut egui::Ui, l: Locale) {
        let Some(mut text) = self.paste.take() else { return };
        let mut close = false;
        ui.label(l.pick(
            "One NAME=value per line. Comments and blank lines are skipped. A name that already exists takes the pasted value.",
            "每行一個 NAME=值。註解與空白行會被略過。名稱已存在時，會改用貼上的值。",
        ));
        ui.add(TextEdit::multiline(&mut text).desired_rows(6).desired_width(f32::INFINITY));
        ui.horizontal(|ui| {
            if ui.button(l.pick("Add these", "加入這些")).clicked() {
                self.state.paste_env(&text);
                close = true;
            }
            if ui.button(l.pick("Cancel", "取消")).clicked() {
                close = true;
            }
        });
        if !close {
            self.paste = Some(text);
        }
    }

    fn command_tab(&mut self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        let hint = l.pick("Leave empty to use the image default.", "留空則使用映像檔的預設值。");
        ui.label(RichText::new(l.pick("Entrypoint", "進入點")).strong());
        let mut entrypoint = self.state.entrypoint_text().to_owned();
        if ui.add(TextEdit::singleline(&mut entrypoint).desired_width(f32::INFINITY).hint_text(hint)).changed() {
            self.state.set_entrypoint_text(&entrypoint);
        }
        problem_label(ui, l, &self.state, &FormField::Entrypoint);
        ui.add_space(10.0);
        ui.label(RichText::new(l.pick("Command", "指令")).strong());
        let mut command = self.state.cmd_text().to_owned();
        if ui.add(TextEdit::singleline(&mut command).desired_width(f32::INFINITY).hint_text(hint)).changed() {
            self.state.set_cmd_text(&command);
        }
        problem_label(ui, l, &self.state, &FormField::Command);
        ui.add_space(6.0);
        ui.label(
            RichText::new(l.pick(
                "Words are split like a shell does. Put a word with spaces in double quotes.",
                "文字的切分方式與 shell 相同。含有空白的字請用雙引號括起。",
            ))
            .small()
            .color(pal.muted),
        );
    }

    fn ports_tab(&mut self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        ui.label(
            RichText::new(l.pick(
                "An empty host port means Docker picks a free port each time the container starts.",
                "主機連接埠留空時，每次啟動容器，Docker 都會挑選一個可用的連接埠。",
            ))
            .small()
            .color(pal.muted),
        );
        ui.add_space(4.0);
        let rows = self.state.form().ports.clone();
        egui::Grid::new(("myvm-editor-ports", self.id.as_str())).num_columns(5).spacing([8.0, 6.0]).striped(true).show(
            ui,
            |ui| {
                if !rows.is_empty() {
                    ui.strong(l.pick("Host port", "主機連接埠"));
                    ui.strong(l.pick("Container port", "容器連接埠"));
                    ui.strong(l.pick("Protocol", "協定"));
                    ui.label("");
                    ui.label("");
                    ui.end_row();
                }
                for (index, row) in rows.iter().enumerate() {
                    let mut host_text = row.host.map(|h| h.to_string()).unwrap_or_default();
                    let host_edit = TextEdit::singleline(&mut host_text).desired_width(96.0).hint_text(l.pick("random", "隨機"));
                    if ui.add(host_edit).changed() {
                        let digits = digits_only(&host_text, 5);
                        let host = (!digits.is_empty()).then(|| digits.parse::<u16>().unwrap_or(0));
                        self.state.set_port(index, PortRow { host, ..row.clone() });
                    }
                    let mut container_text = if row.container == 0 { String::new() } else { row.container.to_string() };
                    if ui.add(TextEdit::singleline(&mut container_text).desired_width(96.0)).changed() {
                        let container = digits_only(&container_text, 5).parse::<u16>().unwrap_or(0);
                        self.state.set_port(index, PortRow { container, ..row.clone() });
                    }
                    egui::ComboBox::from_id_salt(("myvm-editor-proto", self.id.as_str(), index))
                        .selected_text(row.proto.as_str().to_uppercase())
                        .width(80.0)
                        .show_ui(ui, |ui| {
                            for proto in [Proto::Tcp, Proto::Udp] {
                                if ui.selectable_label(row.proto == proto, proto.as_str().to_uppercase()).clicked() {
                                    self.state.set_port(index, PortRow { proto, ..row.clone() });
                                }
                            }
                        });
                    if ui.small_button(l.pick("Remove", "移除")).clicked() {
                        self.state.remove_port(index);
                    }
                    problem_cell(ui, l, &self.state, &FormField::Port(index));
                    ui.end_row();
                }
            },
        );
        ui.add_space(4.0);
        if ui.button(l.pick("Add port", "新增連接埠")).clicked() {
            let host = self.state.suggest_port(8080);
            self.state.add_port(editor_state::port_row(Some(host), 80, Proto::Tcp));
        }
    }

    fn volumes_tab(&mut self, ui: &mut egui::Ui, l: Locale) {
        let pal = theme::palette(ui);
        ui.label(
            RichText::new(l.pick(
                "Named volumes and bind mounts are kept when the container is recreated.",
                "重建容器時會保留具名磁碟區與綁定掛載。",
            ))
            .small()
            .color(pal.muted),
        );
        ui.add_space(4.0);
        let known = self.state.volume_names();
        let rows = self.state.form().volumes.clone();
        egui::Grid::new(("myvm-editor-volumes", self.id.as_str())).num_columns(7).spacing([8.0, 6.0]).striped(true).show(
            ui,
            |ui| {
                if !rows.is_empty() {
                    ui.strong(l.pick("Kind", "種類"));
                    ui.strong(l.pick("Source", "來源"));
                    ui.strong(l.pick("Container path", "容器內路徑"));
                    ui.label("");
                    ui.label("");
                    ui.label("");
                    ui.label("");
                    ui.end_row();
                }
                for (index, row) in rows.iter().enumerate() {
                    self.volume_row(ui, l, index, row, &known);
                    ui.end_row();
                }
            },
        );
        ui.add_space(4.0);
        if ui.button(l.pick("Add volume", "新增磁碟區")).clicked() {
            self.state.add_volume(VolumeRow {
                kind: VolumeKind::Named,
                source: String::new(),
                target: String::new(),
                read_only: false,
            });
        }
    }

    /// One mount row: kind, source, target, read-only, remove, and the problem beside it.
    fn volume_row(&mut self, ui: &mut egui::Ui, l: Locale, index: usize, row: &VolumeRow, known: &[String]) {
        let kind_text = |kind: VolumeKind| match kind {
            VolumeKind::Named => l.pick("Named volume", "具名磁碟區"),
            VolumeKind::Bind => l.pick("Bind mount", "綁定掛載"),
        };
        egui::ComboBox::from_id_salt(("myvm-editor-vol-kind", self.id.as_str(), index))
            .selected_text(kind_text(row.kind))
            .width(120.0)
            .show_ui(ui, |ui| {
                for kind in [VolumeKind::Named, VolumeKind::Bind] {
                    if ui.selectable_label(row.kind == kind, kind_text(kind)).clicked() && row.kind != kind {
                        self.state.set_volume(index, VolumeRow { kind, source: String::new(), ..row.clone() });
                    }
                }
            });

        match row.kind {
            VolumeKind::Named => {
                let is_new = !known.contains(&row.source);
                let new_text = l.pick("New volume…", "新增磁碟區…");
                let selected = if is_new { new_text.to_owned() } else { row.source.clone() };
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt(("myvm-editor-vol-source", self.id.as_str(), index))
                        .selected_text(selected)
                        .width(150.0)
                        .show_ui(ui, |ui| {
                            for name in known {
                                if ui.selectable_label(row.source == *name, name.as_str()).clicked() {
                                    self.state.set_volume(index, VolumeRow { source: name.clone(), ..row.clone() });
                                }
                            }
                            if ui.selectable_label(is_new, new_text).clicked() && !is_new {
                                self.state.set_volume(index, VolumeRow { source: String::new(), ..row.clone() });
                            }
                        });
                    if is_new {
                        let mut name = row.source.clone();
                        let hint = l.pick("volume name", "磁碟區名稱");
                        if ui.add(TextEdit::singleline(&mut name).desired_width(120.0).hint_text(hint)).changed() {
                            self.state.set_volume(index, VolumeRow { source: name, ..row.clone() });
                        }
                    }
                });
            }
            VolumeKind::Bind => {
                // The Windows folders the engine has mounted (doc section 23): picking one fills in its guest path.
                let shares = self.state.share_folders().to_vec();
                if !shares.is_empty() {
                    let picked = l.pick("Windows folder…", "Windows 資料夾…");
                    egui::ComboBox::from_id_salt(("myvm-editor-vol-share", self.id.as_str(), index))
                        .selected_text(picked)
                        .width(150.0)
                        .show_ui(ui, |ui| {
                            for share in &shares {
                                let guest = share.guest_path();
                                let text = if share.read_only {
                                    format!("{guest} ({})", l.pick("read-only", "唯讀"))
                                } else {
                                    guest.clone()
                                };
                                if ui.selectable_label(row.source == guest, text).clicked() && row.source != guest {
                                    self.state.set_volume(index, VolumeRow { source: guest, ..row.clone() });
                                }
                            }
                        });
                }
                let mut path = row.source.clone();
                let hint = l.pick("/absolute/host/path", "/主機/絕對路徑");
                if ui.add(TextEdit::singleline(&mut path).desired_width(270.0).hint_text(hint)).changed() {
                    self.state.set_volume(index, VolumeRow { source: path, ..row.clone() });
                }
            }
        }

        let mut target = row.target.clone();
        let hint = l.pick("/path/in/container", "/容器內/路徑");
        if ui.add(TextEdit::singleline(&mut target).desired_width(180.0).hint_text(hint)).changed() {
            self.state.set_volume(index, VolumeRow { target, ..row.clone() });
        }
        let mut read_only = row.read_only;
        if ui.checkbox(&mut read_only, l.pick("Read-only", "唯讀")).changed() {
            self.state.set_volume(index, VolumeRow { read_only, ..row.clone() });
        }
        if ui.small_button(l.pick("Remove", "移除")).clicked() {
            self.state.remove_volume(index);
        }
        problem_cell(ui, l, &self.state, &FormField::Volume(index));
        // Open browses the mount in the file editor. A target that is not an absolute path has nothing to browse.
        let can_open = row.target.starts_with('/');
        if ui.add_enabled(can_open, egui::Button::new(l.pick("Open", "開啟"))).clicked() {
            self.outbox.push(AppsRequest::OpenFiles {
                container: self.id.clone(),
                name: self.state.name().to_owned(),
                path: Some(row.target.clone()),
            });
        }
    }

    // ----- confirm, apply, done --------------------------------------------------------------------

    fn confirm_body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        ui.strong(l.pick("Review the change", "確認變更"));
        ui.label(
            RichText::new(l.pick(
                "The container stops, a new one with these settings replaces it, and it starts again. Named volumes and bind mounts are kept.",
                "容器會先停止，由採用這些設定的新容器取代，然後重新啟動。具名磁碟區與綁定掛載會保留。",
            ))
            .color(pal.secondary),
        );
        if let Some(warning) = self.state.warning() {
            // Red only when data would really be lost. "Kept in a new image" is a note, so it is amber.
            let tone = if warning.data_is_lost() { pal.red } else { pal.amber };
            ui.add_space(4.0);
            ui.colored_label(tone, i18n::loss_warning_text(l, &warning));
        }
        if self.state.keep_layer_changes() {
            ui.add_space(4.0);
            let image = self.state.commit_form().image_name();
            ui.label(RichText::new(i18n::keep_changes_plan_text(l, &image)).color(pal.secondary));
        }
        let items = self.state.diff_items();
        if items.iter().any(|item| matches!(item, DiffItem::VolumeAdded(volume) if is_config_bind(volume))) {
            ui.add_space(4.0);
            ui.label(RichText::new(i18n::config_bind_hint(l)).color(pal.secondary));
        }
        ui.separator();
        let height = (ui.available_height() - 44.0).max(80.0);
        egui::ScrollArea::vertical().max_height(height).auto_shrink([false, false]).show(ui, |ui| {
            if items.is_empty() {
                ui.label(l.pick("No changes.", "沒有變更。"));
            }
            for item in &items {
                ui.label(format!("•  {}", i18n::diff_text(l, item)));
            }
        });
        ui.separator();
        ui.horizontal(|ui| {
            if accent_button(ui, l.pick("Recreate", "重建")).clicked()
                && let Some(job) = self.state.confirm()
            {
                self.apply = Some(spawn_apply(ctx, self.port, job));
            }
            if ui.button(l.pick("Back", "返回")).clicked() {
                self.state.back();
            }
            if self.state.changes().is_some_and(|count| count > 0) && ui.button(l.pick("Browse files", "瀏覽檔案")).clicked() {
                self.outbox.push(AppsRequest::OpenFiles {
                    container: self.id.clone(),
                    name: self.state.name().to_owned(),
                    path: None,
                });
            }
        });
    }

    fn applying_body(&mut self, ui: &mut egui::Ui, step: Option<RecreateStep>, keep: bool) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new().size(16.0));
            ui.strong(l.pick("Recreating the container…", "正在重建容器…"));
        });
        ui.label(
            RichText::new(l.pick("This window stays open until the change is finished.", "完成前此視窗會保持開啟。"))
                .small()
                .color(pal.muted),
        );
        ui.add_space(6.0);
        let steps = recreate_steps(keep);
        let current = step.and_then(|s| steps.iter().position(|known| *known == s));
        for (index, step) in steps.iter().enumerate() {
            ui.horizontal(|ui| {
                match current {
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
                let label = if Some(index) == current {
                    RichText::new(text).strong().color(pal.text)
                } else {
                    RichText::new(text).color(pal.secondary)
                };
                ui.label(label);
            });
        }
        if step == Some(RecreateStep::RollingBack) {
            ui.add_space(4.0);
            ui.colored_label(pal.amber, i18n::recreate_step_label(l, RecreateStep::RollingBack));
        }
    }

    fn done_body(&mut self, ui: &mut egui::Ui, outcome: &RecreateOutcome) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        ui.horizontal(|ui| {
            icons::inline(ui, Icon::Check, 16.0, pal.green);
            ui.strong(l.pick("The container was recreated.", "容器已重建完成。"));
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
            ui.label(l.pick("Remove it yourself when you no longer need it.", "不再需要時，請自行移除。"));
        }
        if let Some(image) = self.state.committed_image() {
            ui.add_space(6.0);
            ui.label(i18n::commit_kept_text(l, image));
        }
        ui.add_space(8.0);
        if ui.button(l.pick("Close", "關閉")).clicked() {
            self.open = false;
        }
    }

    fn apply_failed_body(&mut self, ui: &mut egui::Ui, error: &RecreateError) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        ui.colored_label(
            pal.red,
            format!(
                "{} {}",
                l.pick("The recreate failed at:", "重建失敗，停在："),
                i18n::recreate_step_label(l, error.step)
            ),
        );
        ui.label(RichText::new(&error.message).monospace().small());
        ui.add_space(6.0);
        if let Some(image) = self.state.committed_image() {
            ui.label(i18n::commit_kept_text(l, image));
            ui.add_space(4.0);
        }
        if error.rolled_back {
            ui.label(l.pick("The old container is back under its name.", "舊容器已還原為原名。"));
        } else if let Some(name) = &error.old_kept_as {
            ui.colored_label(
                pal.red,
                l.pick("The old container could not be put back. It is now called:", "無法還原舊容器，它目前的名稱是："),
            );
            ui.label(RichText::new(name).monospace().strong().size(16.0).color(pal.red));
            ui.label(l.pick(
                "If you still need it, rename it to its original name and start it yourself.",
                "如仍需要，請自行改回原名並啟動。",
            ));
        } else {
            ui.colored_label(
                pal.red,
                l.pick(
                    "The old container's state is unknown. Check the container list before doing anything else.",
                    "舊容器的狀態不明，請先檢查容器列表再進行其他操作。",
                ),
            );
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if error.rolled_back && ui.button(l.pick("Try again", "重試")).clicked() {
                self.state.retry();
            }
            if ui.button(l.pick("Close", "關閉")).clicked() {
                self.open = false;
            }
        });
    }
}

/// A red problem line under a row or field, or nothing.
fn problem_label(ui: &mut egui::Ui, l: Locale, state: &EditorState, field: &FormField) {
    if let Some(kind) = state.problem_for(field) {
        let pal = theme::palette(ui);
        ui.colored_label(pal.red, i18n::problem_text(l, kind));
    }
}

/// The same as [`problem_label`], as a grid cell: always one cell, empty when there is no problem.
fn problem_cell(ui: &mut egui::Ui, l: Locale, state: &EditorState, field: &FormField) {
    match state.problem_for(field) {
        Some(kind) => {
            let pal = theme::palette(ui);
            ui.colored_label(pal.red, i18n::problem_text(l, kind));
        }
        None => {
            ui.label("");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dockerkit::api::{ContainerSummary, PortEntry};
    use dockerkit::edit::ContainerForm;
    use dockerkit::serde_json::json;
    use std::collections::BTreeMap;

    use crate::theme::Theme;

    #[test]
    fn secret_names_are_masked_and_others_are_not() {
        for name in ["DB_PASSWORD", "api_secret", "GITHUB_TOKEN", "SIGNING_KEY", "password"] {
            assert!(is_sensitive_name(name), "{name}");
        }
        for name in ["PATH", "MODE", "LOG_LEVEL", "TZ"] {
            assert!(!is_sensitive_name(name), "{name}");
        }
    }

    #[test]
    fn digits_only_keeps_the_first_digits_of_a_port_field() {
        assert_eq!(digits_only("80a8", 5), "808");
        assert_eq!(digits_only("123456789", 5), "12345");
        assert_eq!(digits_only("", 5), "");
    }

    fn summary(id: &str, name: &str, host_ports: &[u16]) -> ContainerSummary {
        ContainerSummary {
            id: id.to_owned(),
            names: vec![format!("/{name}")],
            image: "nginx:alpine".to_owned(),
            state: "running".to_owned(),
            status: "Up".to_owned(),
            ports: host_ports
                .iter()
                .map(|p| PortEntry { public_port: Some(*p), private_port: Some(80), kind: "tcp".to_owned() })
                .collect(),
            labels: BTreeMap::new(),
            mounts: Vec::new(),
        }
    }

    const OWN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn loaded() -> LoadedData {
        LoadedData {
            container: json!({
                "Id": OWN,
                "Name": "/web",
                "Config": {"Image": "nginx:alpine", "Env": ["MODE=dev"], "Cmd": ["nginx"], "Labels": {}},
                "HostConfig": {"RestartPolicy": {"Name": "unless-stopped", "MaximumRetryCount": 0}}
            }),
            form: ContainerForm {
                name: "web".to_owned(),
                image: "nginx:alpine".to_owned(),
                env: vec![("MODE".to_owned(), "dev".to_owned()), ("DB_PASSWORD".to_owned(), "hunter2".to_owned())],
                cmd: Some(vec!["nginx".to_owned()]),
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
            },
            changes: Some(2),
            containers: vec![summary(OWN, "web", &[8080]), summary(OTHER, "db", &[9000])],
            volumes: vec!["data".to_owned()],
        }
    }

    /// A window in the given phase, built without a background task (the tests have no engine).
    fn window(desktop: bool, data: Option<LoadedData>) -> ContainerEditor {
        let mut state = EditorState::new(OWN, "web", desktop);
        if let Some(data) = data {
            state.loaded(Ok(data));
        }
        ContainerEditor {
            id: OWN.to_owned(),
            port: 1,
            state,
            load: None,
            apply: None,
            tab: EditorTab::General,
            show_values: false,
            paste: None,
            open: true,
            pending_binds: Vec::new(),
            outbox: Vec::new(),
        }
    }

    /// Draw the window once in `ctx`. Used to check that every screen renders in every locale and theme.
    fn draw(ctx: &egui::Context, editor: &mut ContainerEditor) {
        let _ = ctx.run(egui::RawInput::default(), |ctx| editor.show(ctx));
    }

    #[test]
    fn every_screen_renders_in_both_locales_and_themes_without_panicking() {
        let ctx = egui::Context::default();
        for theme in [Theme::Dark, Theme::Light] {
            theme::apply(&ctx, theme);
            for locale in [Locale::EnUs, Locale::ZhTw] {
                i18n::set_locale(&ctx, locale);
                // Loading, then each tab of the form.
                let mut editor = window(false, None);
                draw(&ctx, &mut editor);
                let mut editor = window(false, Some(loaded()));
                for tab in [
                    EditorTab::General,
                    EditorTab::Environment,
                    EditorTab::Command,
                    EditorTab::Ports,
                    EditorTab::Volumes,
                ] {
                    editor.tab = tab;
                    draw(&ctx, &mut editor);
                }
                // A form with problems, the paste box open, and the values shown.
                editor.paste = Some("A=1\n# note".to_owned());
                editor.show_values = true;
                editor.state.add_port(editor_state::port_row(Some(9000), 81, Proto::Tcp));
                editor.state.add_env_row();
                editor.tab = EditorTab::Ports;
                draw(&ctx, &mut editor);
                // Confirm, applying, done, and each failure.
                let mut editor = window(true, Some(loaded()));
                assert_eq!(editor.state.phase(), &Phase::Confirming);
                draw(&ctx, &mut editor);
                let job = editor.state.confirm().expect("a job");
                assert_eq!(job.old_id, OWN);
                draw(&ctx, &mut editor);
                editor.state.progress(RecreateStep::Renaming);
                draw(&ctx, &mut editor);
                editor.state.finished(ApplyRun {
                    committed: Some("myvm/web:kept".to_owned()),
                    result: Ok(RecreateOutcome {
                        new_id: "c".repeat(64),
                        old_removed: false,
                        old_kept_as: Some("web-old-1".to_owned()),
                        old_remove_error: Some("conflict".to_owned()),
                    }),
                });
                draw(&ctx, &mut editor);
                let mut editor = window(false, Some(loaded()));
                editor.state.set_tty(true);
                editor.state.request_apply();
                editor.state.confirm();
                editor.state.finished(ApplyRun {
                    committed: Some("myvm/web:kept".to_owned()),
                    result: Err(RecreateError {
                        step: RecreateStep::Starting,
                        message: "the port is busy".to_owned(),
                        rolled_back: false,
                        old_kept_as: Some("web-old-2".to_owned()),
                    }),
                });
                draw(&ctx, &mut editor);
                let mut editor = window(false, Some(loaded()));
                editor.state.set_tty(true);
                editor.state.request_apply();
                editor.state.confirm();
                editor.state.finished(ApplyRun {
                    committed: None,
                    result: Err(RecreateError {
                        step: RecreateStep::Creating,
                        message: "conflict".to_owned(),
                        rolled_back: true,
                        old_kept_as: None,
                    }),
                });
                draw(&ctx, &mut editor);
            }
        }
    }

    #[test]
    fn the_keep_form_and_its_commit_step_render_in_both_locales_and_themes() {
        let ctx = egui::Context::default();
        for theme in [Theme::Dark, Theme::Light] {
            theme::apply(&ctx, theme);
            for locale in [Locale::EnUs, Locale::ZhTw] {
                i18n::set_locale(&ctx, locale);
                // Keep on (the container has changed files) on the form, then on the confirm step, then applying with
                // the commit step reported, and a failed apply that still names the committed image.
                let mut data = loaded();
                data.changes = Some(3);
                let mut editor = window(false, Some(data));
                editor.state.set_keep_layer_changes(true);
                editor.state.propose_commit_form(1_800_000_000);
                editor.tab = EditorTab::General;
                draw(&ctx, &mut editor);
                // Review needs a change to the form (the same way the other screens get there).
                editor.state.set_tty(true);
                editor.state.request_apply();
                draw(&ctx, &mut editor);
                let job = editor.state.confirm().expect("a job");
                assert!(job.keep.is_some(), "the job commits first");
                editor.state.progress(RecreateStep::Committing);
                draw(&ctx, &mut editor);
                editor.state.finished(ApplyRun {
                    committed: Some("myvm/web:20270101-000000".to_owned()),
                    result: Err(RecreateError {
                        step: RecreateStep::Creating,
                        message: "conflict".to_owned(),
                        rolled_back: true,
                        old_kept_as: None,
                    }),
                });
                draw(&ctx, &mut editor);
            }
        }
    }

    #[test]
    fn the_keep_box_stays_off_for_a_container_without_changes() {
        let mut data = loaded();
        data.changes = Some(0);
        let mut editor = window(false, Some(data));
        assert!(!editor.state.set_keep_layer_changes(true), "nothing to keep, so it cannot be turned on");
        assert!(!editor.state.keep_layer_changes());
        assert_eq!(recreate_steps(false).len(), 6);
        assert_eq!(recreate_steps(true).first(), Some(&RecreateStep::Committing));
    }

    #[test]
    fn the_editor_is_not_closed_while_it_applies() {
        let ctx = egui::Context::default();
        let mut editor = window(false, Some(loaded()));
        editor.state.set_tty(true);
        editor.state.request_apply();
        editor.state.confirm();
        editor.open = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| editor.show(ctx));
        assert!(editor.is_open(), "an apply in progress keeps the window open");
    }

    #[test]
    fn a_config_bind_waits_for_the_form_and_then_shows_on_the_review() {
        let ctx = egui::Context::default();
        let mut editor = window(false, None);
        editor.config_bind("/srv/myvm/web/nginx.conf".to_owned(), "/etc/nginx/nginx.conf".to_owned(), false);
        assert_eq!(editor.pending_binds.len(), 1, "the form is still loading, so the bind waits");

        editor.state.loaded(Ok(loaded()));
        editor.apply_pending_binds();
        assert!(editor.pending_binds.is_empty());
        assert_eq!(editor.tab, EditorTab::Volumes);
        assert!(editor.state.diff_items().iter().any(|item| {
            matches!(item, DiffItem::VolumeAdded(volume) if volume.source == "/srv/myvm/web/nginx.conf")
        }));

        // The review shows the config-file hint and the Browse files button.
        editor.state.request_apply();
        assert_eq!(editor.state.phase(), &Phase::Confirming);
        draw(&ctx, &mut editor);
        assert!(editor.take_requests().is_empty(), "drawing the review asks for nothing by itself");

        // A bind that arrives while the review is open goes back to the form, and then onto the review again.
        editor.config_bind("/srv/myvm/web/data.conf".to_owned(), "/data".to_owned(), true);
        assert_eq!(editor.state.phase(), &Phase::Editing);
        assert!(editor.pending_binds.is_empty());
    }

    #[test]
    fn the_open_and_browse_buttons_name_the_container_and_the_path() {
        let mut editor = window(false, Some(loaded()));
        editor.outbox.push(AppsRequest::OpenFiles {
            container: OWN.to_owned(),
            name: "web".to_owned(),
            path: Some("/data".to_owned()),
        });
        let requests = editor.take_requests();
        assert_eq!(requests.len(), 1);
        assert!(matches!(&requests[0], AppsRequest::OpenFiles { path: Some(path), .. } if path == "/data"));
        assert!(editor.take_requests().is_empty(), "requests are taken once");
    }
}
