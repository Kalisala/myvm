//! The point-and-click side of the Docker panel: the "Run a container" window (a compact curated
//! app list enriched with live Docker Hub metadata, plus a live Docker Hub browser/search & image
//! configurator), run progress cards, the container list, logs windows, and the Images section.
//!
//! Every engine or Docker Hub call runs on a background thread through [`Task`]. This module draws
//! the screens, records clicks as [`AppsRequest`]s and applies results as they arrive. The rules
//! are in [`dockerkit::ui_state`] and are unit-tested there.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Sense, Stroke};

use dockerkit::api::{self, ContainerAction, ContainerSummary, ImageSummary};
use dockerkit::editor_state::is_on_desktop;
use dockerkit::hub::{
    self, DEFAULT_CATALOG_LIMIT, HubCatalogCache, HubRepo, HubTag, format_compact_count, format_mb, now_unix,
    official_repo_key, short_date,
};
use dockerkit::run::{self, RunProgress, RunResult};
use dockerkit::state;
use dockerkit::templates::{self, AppLaunch, AppTemplate, CATALOGUE};
use dockerkit::ui_state::{
    CATEGORIES, EnvRow, ImageDraft, LOGS_TAIL, LogsRegistry, OpenAction, PortRow, QUICK_PICKS, RunStage, RunState,
    SearchDebounce, check_env_rows, check_port_rows, delete_target, image_label, logs_refresh_due, resolve_open,
    size_mib,
};
use crate::cleanup_window::CleanupWindow;
use crate::commit_window::CommitWindow;
use crate::compose_window::ComposeWindow;
use crate::container_editor::ContainerEditor;
use crate::dockerfile_window::DockerfileWindow;
use crate::file_editor::FileEditor;
use crate::install_window::InstallWindow;
use crate::host;
use crate::i18n::{self, CleanupLabel, ComposeLabel, Locale};
use crate::icons::{self, Icon};
use crate::theme::{self, Palette};
use crate::widgets::{notice_line, strip_terminal_codes};

// ----- background tasks --------------------------------------------------------------------------

enum TaskMsg<P, T> {
    Progress(P),
    Done(Result<T, String>),
}

/// A background job that reports progress items of type `P` and one result of type `T`. Each
/// message asks egui to repaint, and [`drain`](Task::drain) collects them on the UI thread.
pub(crate) struct Task<P, T> {
    rx: mpsc::Receiver<TaskMsg<P, T>>,
}

impl<P: Send + 'static, T: Send + 'static> Task<P, T> {
    pub(crate) fn spawn<F>(ctx: &egui::Context, work: F) -> Self
    where
        F: FnOnce(&mut dyn FnMut(P)) -> Result<T, String> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let _ = thread::Builder::new().name("myvm-docker-apps".into()).spawn(move || {
            let result = work(&mut |progress| {
                let _ = tx.send(TaskMsg::Progress(progress));
                ctx.request_repaint();
            });
            let _ = tx.send(TaskMsg::Done(result));
            ctx.request_repaint();
        });
        Self { rx }
    }

    pub(crate) fn drain(&mut self) -> (Vec<P>, Option<Result<T, String>>) {
        let mut progress = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(TaskMsg::Progress(p)) => progress.push(p),
                Ok(TaskMsg::Done(result)) => return (progress, Some(result)),
                Err(mpsc::TryRecvError::Empty) => return (progress, None),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return (progress, Some(Err("the background task stopped unexpectedly".to_owned())));
                }
            }
        }
    }
}

// ----- requests to the Docker panel --------------------------------------------------------------

/// Something the user asked for. The Docker panel carries it out, starting the engine first when
/// it is stopped (see [`AppsUi::dispatch`] and `DockerPanel::apps_dispatch`).
pub enum AppsRequest {
    /// Run a catalogue app with these typed values (prompted variables, by name).
    RunTemplate { id: &'static str, inputs: BTreeMap<String, String> },
    /// Run an image from the Docker Hub / Configure form.
    RunImage(Box<ImageDraft>),
    /// Read an image (pull it if needed) to work out its ports and environment.
    DetectImage(String),
    /// The Open button of a container.
    Open { name: String, action: OpenAction },
    /// A terminal in a container.
    Terminal { name: String },
    /// Open a link in the browser (a published port).
    OpenUrl(String),
    /// Open (or raise) the logs window of a container.
    Logs { id: String, name: String },
    /// Open the edit window of a container. The window does the work itself (see `container_editor`).
    Edit { id: String, name: String },
    /// Open the edit window of a container with the desktop settings applied: it goes straight to the confirm step.
    RecreateWithDesktop { id: String, name: String },
    /// Open the file editor of a container: on `path` (a file or a folder), or on its places when `path` is `None`.
    OpenFiles { container: String, name: String, path: Option<String> },
    /// A config file was copied into `/srv/myvm`: the container's edit window adds it as a bind mount at `target`
    /// (see `ContainerEditor::config_bind`). The bind is applied there, on the review step.
    ConfigBind { container: String, name: String, source: String, target: String, read_only: bool },
    /// Delete an image, after the user confirmed.
    DeleteImage { target: String, label: String },
    /// Start, stop or the like for a container. The panel handles it directly.
    ContainerAction { id: String, name: String, action: ContainerAction },
    /// Ask for confirmation before removing a container. The panel shows the dialog.
    AskRemove { id: String, name: String, volumes: Vec<String> },
    /// Open the install-packages window of a running container (see `install_window`).
    InstallPackages { id: String, name: String },
    /// Open the commit window of a container: its changes become an image (see `commit_window`).
    CommitContainer { id: String, name: String },
    /// Open the Dockerfile window: write a Dockerfile and build it into an image (see `dockerfile_window`).
    BuildImage,
    /// Open the image cleanup window: remove the MyVM images that are superseded and used by no container
    /// (see `cleanup_window`).
    OpenImageCleanup,
    /// Run a new container from `image`, with the Docker Hub run form prefilled with it and its ports and environment read.
    RunPrefilled { image: String },
    /// Open the Compose window: the projects in the dock, their files, and their up, down and logs (see `compose_window`).
    OpenCompose,
}

// ----- state -------------------------------------------------------------------------------------

#[derive(Clone)]
struct RunOutcome {
    result: RunResult,
    secret: Option<(String, String)>,
    kept: Option<String>,
}

struct RunJob {
    title: String,
    state: RunState,
    task: Option<Task<RunProgress, RunOutcome>>,
    outcome: Option<RunOutcome>,
    note: Option<(bool, String)>,
    dismissed: bool,
    details_open: bool,
}

struct Detect {
    image: String,
    state: RunState,
    task: Task<RunProgress, AppLaunch>,
    details_open: bool,
}

#[derive(Default)]
struct TemplateForm {
    values: BTreeMap<String, String>,
    show_secrets: bool,
}

impl TemplateForm {
    fn for_template(t: &AppTemplate) -> Self {
        let values = t
            .env
            .iter()
            .filter(|v| v.prompt.is_some())
            .map(|v| {
                let value = if v.default.is_empty() && v.random { templates::random_secret() } else { v.default.to_owned() };
                (v.name.to_owned(), value)
            })
            .collect();
        Self { values, show_secrets: false }
    }
}

struct LogsView {
    id: String,
    name: String,
    text: String,
    error: Option<String>,
    follow: bool,
    last_read: Option<Instant>,
    task: Option<Task<(), String>>,
    open: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Apps,
    DockerHub,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum HubSort {
    #[default]
    Popular,
    RecentlyUpdated,
}

#[derive(Default)]
struct HubSearchState {
    latest: Option<String>,
    hits: Vec<HubRepo>,
    error: Option<String>,
    loading: bool,
}

impl HubSearchState {
    fn start(&mut self, term: &str) {
        self.latest = Some(term.to_owned());
        self.loading = true;
        self.error = None;
    }

    fn finish(&mut self, term: &str, reply: Result<Vec<HubRepo>, String>) {
        if self.latest.as_deref() != Some(term) {
            return;
        }
        self.loading = false;
        match reply {
            Ok(hits) => {
                self.hits = hits;
                self.error = None;
            }
            Err(e) => {
                self.hits.clear();
                self.error = Some(e);
            }
        }
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Everything the Docker panel shows for apps: the Run window, runs, the container table's actions,
/// the logs windows and the Images section.
#[derive(Default)]
pub struct AppsUi {
    window_open: bool,
    tab: Tab,
    /// Instant text filter on the curated Apps list.
    app_filter: String,
    /// Selected category pill on the Apps list (`None` = All).
    app_category: Option<&'static str>,
    forms: BTreeMap<&'static str, TemplateForm>,

    /// Disk path for `docker-hub-cache.json`.
    hub_cache_path: Option<PathBuf>,
    hub_cache: Option<HubCatalogCache>,
    hub_sync_task: Option<Task<(), HubCatalogCache>>,
    hub_sync_error: Option<String>,
    hub_auto_checked: bool,
    hub_sort: HubSort,

    /// Text in the Docker Hub search box.
    search_text: String,
    debounce: SearchDebounce,
    hub_search: HubSearchState,
    search_task: Option<(String, Task<(), Vec<HubRepo>>)>,

    /// Live tags fetched from Docker Hub for the image currently in `draft`.
    tags_repo: Option<String>,
    image_tags: Vec<HubTag>,
    tags_loading: bool,
    tags_task: Option<(String, Task<(), Vec<HubTag>>)>,

    /// The image being configured in the Docker Hub tab.
    draft: Option<ImageDraft>,
    detect: Option<Detect>,
    image_error: Option<String>,
    runs: Vec<RunJob>,
    deferred: Vec<AppsRequest>,
    notice: Option<(bool, String)>,
    images_open: bool,
    images: Option<Vec<ImageSummary>>,
    images_task: Option<Task<(), Vec<ImageSummary>>>,
    images_notice: Option<(bool, String)>,
    delete_pending: Option<(String, String)>,
    delete_task: Option<(String, Task<(), ()>)>,
    logs: LogsRegistry,
    log_views: Vec<LogsView>,
    editors: Vec<ContainerEditor>,
    file_editors: Vec<FileEditor>,
    /// One install-packages window per container.
    installs: Vec<InstallWindow>,
    /// One commit window per container.
    commits: Vec<CommitWindow>,
    /// The Dockerfile window, at most one.
    dockerfile: Option<DockerfileWindow>,
    /// The image cleanup window, at most one.
    cleanup: Option<CleanupWindow>,
    /// The Compose window, at most one.
    compose: Option<ComposeWindow>,
    /// Set in the dock, which runs inside the engine: the gallery then says the engine is not answering, not that
    /// Docker is stopped (see `i18n::gallery_stopped_text`). The Windows manager leaves it off.
    inside_engine: bool,
}

fn category_icon(category: &str) -> Icon {
    match category {
        "Desktop" => Icon::Monitor,
        "Web" => Icon::Globe,
        "Programming" => Icon::Code,
        "Databases" => Icon::Database,
        "Tools" => Icon::Wrench,
        _ => Icon::Terminal,
    }
}

fn secret_of(launch: &AppLaunch, template: &AppTemplate) -> Option<(String, String)> {
    template.env.iter().find(|v| v.secret && v.prompt.is_some()).and_then(|var| {
        let prefix = format!("{}=", var.name);
        launch
            .container
            .env
            .iter()
            .find_map(|entry| entry.strip_prefix(&prefix))
            .map(|value| (var.prompt.unwrap_or(var.name).to_owned(), value.to_owned()))
    })
}

fn open_note(result: &RunResult, engine: &str, l: Locale) -> Option<(bool, String)> {
    if let Some(url) = &result.open_url {
        host::open_url(url);
        let msg = match l {
            Locale::EnUs => format!("Opened {url} in your browser."),
            Locale::ZhTw => format!("已在瀏覽器中開啟 {url}。"),
        };
        return Some((true, msg));
    }
    if result.shell_cmd.is_some() {
        return Some(
            match host::open_shell(engine, &result.name, result.shell_cmd.as_deref(), &result.name) {
                Ok(()) => (
                    true,
                    match l {
                        Locale::EnUs => format!("Opened a terminal in {}.", result.name),
                        Locale::ZhTw => format!("已在 {} 中開啟終端機。", result.name),
                    },
                ),
                Err(e) => (
                    false,
                    match l {
                        Locale::EnUs => format!("The app is running, but its terminal did not open: {e}"),
                        Locale::ZhTw => format!("容器已啟動，但終端機無法開啟：{e}"),
                    },
                ),
            },
        );
    }
    None
}

fn short(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// The main accent button of the Docker panel.
pub fn run_button(ui: &mut egui::Ui) -> bool {
    let pal = theme::palette(ui);
    let l = i18n::locale(ui);
    let button = egui::Button::new(
        RichText::new(l.pick("Run a container", "執行容器")).size(16.0).strong().color(pal.on_accent),
    )
    .fill(pal.accent);
    ui.add_sized([190.0, 38.0], button).clicked()
}

fn needs_attention(job: &RunJob) -> bool {
    let details = job.outcome.as_ref().is_some_and(|o| o.result.hint.is_some() || o.secret.is_some());
    let problem = job.note.as_ref().is_some_and(|(ok, _)| !ok);
    job.state.is_active() || job.state.stage == RunStage::Failed || details || problem
}

pub(crate) fn accent_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let pal = theme::palette(ui);
    ui.add(
        egui::Button::new(RichText::new(text).strong().color(pal.on_accent))
            .fill(pal.accent)
            .corner_radius(CornerRadius::same(5)),
    )
}

fn compact_accent_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let pal = theme::palette(ui);
    ui.add(
        egui::Button::new(RichText::new(text).size(12.5).strong().color(pal.on_accent))
            .fill(pal.accent)
            .min_size(egui::vec2(52.0, 24.0))
            .corner_radius(CornerRadius::same(5)),
    )
}

/// Draw a subtle rounded tag / badge pill.
pub(crate) fn pill(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32, monospace: bool) {
    let rt = if monospace {
        RichText::new(text).size(11.0).monospace().color(fg)
    } else {
        RichText::new(text).size(11.0).color(fg)
    };
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(rt);
        });
}

/// Draw a compact filter pill button (selected gets accent wash).
fn filter_pill(ui: &mut egui::Ui, text: &str, selected: bool, pal: Palette) -> egui::Response {
    let (fill, stroke, fg) = if selected {
        (pal.accent_wash, Stroke::new(1.0_f32, pal.accent.gamma_multiply(0.6)), pal.accent)
    } else {
        (Color32::TRANSPARENT, Stroke::new(1.0_f32, pal.divider), pal.secondary)
    };
    ui.add(
        egui::Button::new(RichText::new(text).size(12.0).color(fg))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(12)),
    )
}

/// Draw a subtle horizontal hairline between compact list rows.
fn row_divider(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0_f32, color));
    }
}

/// Draw a compact list row with a subtle hover highlight and hairline divider underneath.
fn compact_list_row<R>(ui: &mut egui::Ui, pal: Palette, add: impl FnOnce(&mut egui::Ui) -> R) -> (R, egui::Response) {
    let frame = egui::Frame::NONE
        .inner_margin(Margin::symmetric(8, 6))
        .corner_radius(CornerRadius::same(6));
    let mut prepared = frame.begin(ui);
    prepared.content_ui.set_width((ui.available_width() - 16.0).max(120.0));
    let inner = add(&mut prepared.content_ui);
    let response = prepared.allocate_space(ui);
    if response.hovered() {
        prepared.frame.fill = pal.row_hover;
    }
    prepared.paint(ui);
    row_divider(ui, pal.divider);
    (inner, response)
}

/// Match a template against a search query across English, localized text, category, and image name.
pub(crate) fn template_matches(t: &AppTemplate, l: Locale, query: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    let haystacks = [
        t.id.to_ascii_lowercase(),
        t.title.to_ascii_lowercase(),
        t.description.to_ascii_lowercase(),
        t.image.to_ascii_lowercase(),
        t.category.to_ascii_lowercase(),
        i18n::template_title(l, t).to_lowercase(),
        i18n::template_description(l, t).to_lowercase(),
        i18n::category_label(l, t.category).to_lowercase(),
    ];
    haystacks.iter().any(|h| h.contains(&q))
}

/// Replace the tag part of an image reference while keeping registry/repo intact.
pub(crate) fn replace_image_tag(image: &str, new_tag: &str) -> String {
    let trimmed = image.trim();
    let without_digest = trimmed.split('@').next().unwrap_or(trimmed);
    let base = match without_digest.rsplit_once(':') {
        Some((before, after)) if !after.contains('/') => before,
        _ => without_digest,
    };
    format!("{base}:{new_tag}")
}

/// One container: its name and state on the left, its buttons on the right, details underneath.
fn container_row(ui: &mut egui::Ui, c: &ContainerSummary, is_busy: bool, requests: &mut Vec<AppsRequest>) {
    let pal = theme::palette(ui);
    let l = i18n::locale(ui);
    let running = state::is_running(c);
    let name = state::display_name(c);
    let action = resolve_open(&c.labels, &c.ports);
    ui.horizontal(|ui| {
        icons::status_dot(ui, running);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            container_buttons(ui, c, &name, &action, running, is_busy, requests);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(&name).strong()).truncate());
            });
        });
    });
    ui.horizontal_wrapped(|ui| {
        let small = |text: &str| RichText::new(text).small().color(pal.secondary);
        let subtitle = c
            .labels
            .get(dockerkit::ui_state::LABEL_APP)
            .and_then(|id| templates::find(id))
            .map(|t| i18n::template_title(l, t))
            .unwrap_or(&c.image);
        ui.label(small(subtitle));
        ui.label(small("·"));
        ui.label(small(&c.status));
        let web = match &action {
            OpenAction::Browser(url) => Some(url),
            _ => None,
        };
        for port in state::published_tcp_ports(c) {
            let address = format!("localhost:{port}");
            ui.label(small("·"));
            match web.filter(|url| url.contains(&format!("{address}/"))) {
                Some(url) => {
                    if ui.link(RichText::new(address).small()).clicked() {
                        requests.push(AppsRequest::OpenUrl(url.clone()));
                    }
                }
                None => {
                    ui.label(small(&address));
                }
            }
        }
    });
}

fn container_buttons(
    ui: &mut egui::Ui,
    c: &ContainerSummary,
    name: &str,
    action: &OpenAction,
    running: bool,
    is_busy: bool,
    requests: &mut Vec<AppsRequest>,
) {
    let pal = theme::palette(ui);
    let l = i18n::locale(ui);
    let button = |ui: &mut egui::Ui, enabled: bool, icon, text: &str, tint| {
        ui.add_enabled_ui(enabled, |ui| icons::small_icon_button(ui, icon, text, tint)).inner
    };
    let name = name.to_owned();
    if button(ui, !is_busy, Icon::Trash, l.pick("Remove", "移除"), pal.red).clicked() {
        requests.push(AppsRequest::AskRemove { id: c.id.clone(), name: name.clone(), volumes: state::data_volumes(c) });
    }
    let (icon, text, tint, toggle) = if running {
        (Icon::Stop, l.pick("Stop", "停止"), pal.red, ContainerAction::Stop)
    } else {
        (Icon::Play, l.pick("Start", "啟動"), pal.green, ContainerAction::Start)
    };
    if button(ui, !is_busy, icon, text, tint).clicked() {
        requests.push(AppsRequest::ContainerAction { id: c.id.clone(), name: name.clone(), action: toggle });
    }
    // Edit sits between Stop and Terminal. Its icon-only neighbour (recreate with desktop) is offered only when
    // the desktop can take the container, which keeps the row short at 1000 px.
    if button(ui, !is_busy, Icon::Sliders, l.pick("Edit", "編輯"), pal.accent).clicked() {
        requests.push(AppsRequest::Edit { id: c.id.clone(), name: name.clone() });
    }
    if host::desktop_available() && !is_on_desktop(&c.labels) {
        let tooltip = l.pick("Recreate with desktop", "以桌面重建");
        let clicked = ui
            .add_enabled_ui(!is_busy, |ui| icons::ghost_button(ui, Icon::Monitor, 14.0, tooltip))
            .inner
            .clicked();
        if clicked {
            requests.push(AppsRequest::RecreateWithDesktop { id: c.id.clone(), name: name.clone() });
        }
    }
    if button(ui, running && !is_busy, Icon::Terminal, l.pick("Terminal", "終端機"), pal.accent).clicked() {
        requests.push(AppsRequest::Terminal { name: name.clone() });
    }
    // Files browses and edits the container's text files. A stopped container can still be browsed by typing a path.
    if button(ui, true, Icon::FolderOpen, l.pick("Files", "檔案"), pal.accent).clicked() {
        requests.push(AppsRequest::OpenFiles { container: c.id.clone(), name: name.clone(), path: None });
    }
    if button(ui, true, Icon::File, l.pick("Logs", "紀錄"), pal.muted).clicked() {
        requests.push(AppsRequest::Logs { id: c.id.clone(), name: name.clone() });
    }
    // The ⋯ menu holds the less common actions: installing packages (running containers only) and committing the changes.
    ui.menu_button("…", |ui| {
        if running
            && ui.add_enabled(!is_busy, egui::Button::new(l.pick("Install packages…", "安裝套件…"))).clicked()
        {
            requests.push(AppsRequest::InstallPackages { id: c.id.clone(), name: name.clone() });
            ui.close_menu();
        }
        if ui.add_enabled(!is_busy, egui::Button::new(l.pick("Commit as image…", "提交為映像檔…"))).clicked() {
            requests.push(AppsRequest::CommitContainer { id: c.id.clone(), name: name.clone() });
            ui.close_menu();
        }
    })
    .response
    .on_hover_text(l.pick("More actions", "更多操作"));
    let hint = if !running {
        Some(l.pick("Start the app first.", "請先啟動容器。"))
    } else if let OpenAction::Unavailable(text) = action {
        Some(text.as_str())
    } else {
        None
    };
    let (icon, text) = match action {
        OpenAction::Copy(_) => (Icon::File, l.pick("Copy address", "複製位址")),
        _ => (Icon::External, l.pick("Open", "開啟")),
    };
    let open = button(ui, hint.is_none() && !is_busy, icon, text, pal.accent);
    if open.clicked() {
        requests.push(AppsRequest::Open { name, action: action.clone() });
    }
    if let Some(hint) = hint {
        let _ = open.on_disabled_hover_text(hint);
    }
    if is_busy {
        ui.spinner();
    }
}

/// One run: its stage, and once it is ready, the details to copy. Returns `true` when dismissed.
fn run_card(ui: &mut egui::Ui, job: &mut RunJob) -> bool {
    let pal = theme::palette(ui);
    let l = i18n::locale(ui);
    let mut dismiss = false;
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal(|ui| {
            if job.state.is_active() {
                ui.add(egui::Spinner::new().size(16.0));
            } else if job.state.stage == RunStage::Failed {
                icons::inline(ui, Icon::Warning, 16.0, pal.red);
            } else {
                icons::inline(ui, Icon::Check, 16.0, pal.green);
            }
            ui.strong(&job.title);
            ui.label(RichText::new(i18n::run_stage_label(l, job.state.stage)).color(pal.secondary));
            if job.state.stage == RunStage::Downloading && job.state.bytes.1 > 0 {
                ui.label(
                    RichText::new(i18n::size_progress(l, job.state.bytes.0, job.state.bytes.1)).color(pal.muted),
                );
            }
            if !job.state.is_active() && ui.small_button(l.pick("Dismiss", "關閉")).clicked() {
                dismiss = true;
            }
        });
        if job.state.stage == RunStage::Downloading
            && let Some(fraction) = job.state.fraction
        {
            ui.add(egui::ProgressBar::new(fraction).show_percentage().desired_width(360.0));
        }
        if let Some(error) = job.state.error.clone() {
            let first = error.lines().next().unwrap_or_else(|| l.pick("The app could not start.", "無法啟動容器。"));
            ui.colored_label(pal.red, first);
            let label = if job.details_open {
                l.pick("Hide details", "隱藏詳細資訊")
            } else {
                l.pick("Show details", "顯示詳細資訊")
            };
            if ui.small_button(label).clicked() {
                job.details_open = !job.details_open;
            }
            if job.details_open {
                ui.label(RichText::new(error).monospace().small());
            }
        }
        if let Some((ok, note)) = job.note.clone() {
            notice_line(ui, ok, &note);
        }
        if let Some(outcome) = job.outcome.clone() {
            if let Some(kept) = &outcome.kept {
                ui.label(kept);
            }
            if let Some(hint) = outcome.result.hint.as_ref().filter(|_| outcome.result.open_url.is_some()) {
                ui.label(hint);
            } else if let Some(hint) = &outcome.result.hint {
                ui.label(RichText::new(l.pick("Connection details", "連線資訊")).color(pal.secondary));
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(hint).monospace());
                    if ui.small_button(l.pick("Copy", "複製")).clicked() {
                        ui.ctx().copy_text(hint.clone());
                    }
                });
            }
            if let Some((label, value)) = &outcome.secret {
                ui.horizontal(|ui| {
                    ui.label(format!("{label}:"));
                    ui.label(RichText::new(value).monospace());
                    if ui.small_button(l.pick("Copy", "複製")).clicked() {
                        ui.ctx().copy_text(value.clone());
                    }
                });
            }
            if let Some(url) = &outcome.result.open_url
                && ui.small_button(l.pick("Open again", "再次開啟")).clicked()
            {
                host::open_url(url);
            }
        }
    });
    dismiss
}

impl AppsUi {
    /// Create the apps UI with a Docker Hub cache file at `hub_cache_path`.
    pub fn with_cache_path(hub_cache_path: PathBuf) -> Self {
        let hub_cache = HubCatalogCache::load(&hub_cache_path);
        Self { hub_cache_path: Some(hub_cache_path), hub_cache, ..Self::default() }
    }

    /// [`with_cache_path`](Self::with_cache_path) for the dock, which runs inside the engine: the gallery's wording
    /// follows (see `inside_engine`).
    pub fn for_dock(hub_cache_path: PathBuf) -> Self {
        Self { inside_engine: true, ..Self::with_cache_path(hub_cache_path) }
    }

    pub fn open_window(&mut self) {
        self.window_open = true;
    }

    /// Open the Run window on the quick app `template_id`: the Quick Apps tab, filtered to that app, so the user sees
    /// its card and its Run button. Unknown ids just open the window.
    pub fn open_quick_app(&mut self, template_id: &str) {
        self.window_open = true;
        self.tab = Tab::Apps;
        self.app_category = None;
        self.app_filter = templates::find(template_id).map(|t| t.title.to_owned()).unwrap_or_default();
    }

    pub fn defer(&mut self, request: AppsRequest) {
        self.deferred.push(request);
    }

    pub fn has_deferred(&self) -> bool {
        !self.deferred.is_empty()
    }

    pub fn take_deferred(&mut self) -> Vec<AppsRequest> {
        std::mem::take(&mut self.deferred)
    }

    pub fn fail_deferred(&mut self, reason: &str, l: Locale) {
        if !self.deferred.is_empty() {
            self.deferred.clear();
            let msg = match l {
                Locale::EnUs => format!("Docker did not start, so the app was not run. {reason}"),
                Locale::ZhTw => format!("Docker 尚未啟動，因此未執行容器。{reason}"),
            };
            self.notice = Some((false, msg));
        }
    }

    /// Trigger a background sync of Docker Hub's official catalogue.
    fn trigger_hub_sync(&mut self, ctx: &egui::Context) {
        if self.hub_sync_task.is_some() {
            return;
        }
        self.hub_sync_error = None;
        let cache_path = self.hub_cache_path.clone();
        self.hub_sync_task = Some(Task::spawn(ctx, move |_| {
            let catalog = hub::fetch_official_catalog(DEFAULT_CATALOG_LIMIT)?;
            if let Some(path) = cache_path {
                let _ = catalog.save(&path);
            }
            Ok(catalog)
        }));
    }

    /// Trigger a background fetch of Docker Hub tags for `image`.
    fn trigger_tags_fetch(&mut self, ctx: &egui::Context, image: &str) {
        let repo_key = hub::docker_hub_repo(image).map(|(ns, repo)| format!("{ns}/{repo}"));
        let Some(key) = repo_key else {
            self.tags_repo = None;
            self.image_tags.clear();
            self.tags_loading = false;
            return;
        };
        if self.tags_repo.as_deref() == Some(key.as_str()) {
            return;
        }
        self.tags_repo = Some(key.clone());
        self.image_tags.clear();
        self.tags_loading = true;
        let image_owned = image.to_owned();
        self.tags_task = Some((key, Task::spawn(ctx, move |_| hub::fetch_repo_tags(&image_owned, 12))));
    }

    /// Once per frame: collect finished background work, refresh Docker Hub catalogue/search/tags,
    /// and open finished apps.
    pub fn tick(&mut self, ctx: &egui::Context, port: Option<u16>, engine: &str) {
        let l = i18n::locale_ctx(ctx);
        self.runs.retain(|job| !job.dismissed);
        self.poll_runs(engine, l);
        self.poll_detect();
        self.poll_hub_sync(ctx);
        self.poll_search(ctx, port);
        self.poll_tags();
        self.poll_images(ctx, port, l);
        self.poll_delete(l);
        self.poll_logs(ctx, port);
        for editor in &mut self.editors {
            editor.poll(ctx);
        }
        for editor in &mut self.file_editors {
            editor.poll(ctx);
        }
        for window in &mut self.installs {
            window.poll();
        }
        for window in &mut self.commits {
            window.poll();
        }
        if let Some(window) = &mut self.dockerfile {
            window.poll();
        }
        if let Some(window) = &mut self.cleanup {
            window.poll();
            if window.take_images_changed() {
                self.images = None;
            }
        }
        if let Some(window) = &mut self.compose {
            window.poll(ctx);
        }
        if let Some(wake) = self.debounce.wake_in(Instant::now()) {
            ctx.request_repaint_after(wake.max(Duration::from_millis(20)));
        }
        if !self.log_views.is_empty() {
            ctx.request_repaint_after(Duration::from_secs(2));
        }
    }

    pub fn dispatch(
        &mut self,
        ctx: &egui::Context,
        port: u16,
        engine: &str,
        request: AppsRequest,
    ) -> Option<AppsRequest> {
        let l = i18n::locale_ctx(ctx);
        match request {
            AppsRequest::RunTemplate { id, inputs } => {
                if let Some(template) = templates::find(id) {
                    let on_desktop = matches!(template.open, templates::OpenSpec::Desktop { .. });
                    let task = Task::spawn(ctx, move |progress| {
                        if on_desktop {
                            // A GUI app's image is built on the desktop image, so the desktop must be up first.
                            progress(RunProgress::Info("Preparing the desktop".to_owned()));
                            host::prepare_desktop(port)?;
                        }
                        let taken = templates::taken_resources(port)?;
                        let (launch, kept) = templates::launch_from_template(port, template, &inputs, &taken)?;
                        let result = run::run_app(port, &launch, progress)?;
                        if result.show_desktop {
                            host::show_desktop();
                        }
                        Ok(RunOutcome { secret: secret_of(&launch, template), result, kept })
                    });
                    self.start_run(i18n::template_title(l, template).to_owned(), task);
                }
            }
            AppsRequest::RunImage(draft) => match draft.to_launch() {
                Err(e) => self.image_error = Some(e),
                Ok(launch) => {
                    self.image_error = None;
                    let title = draft.image.trim().to_owned();
                    let on_desktop = draft.desktop;
                    let task = Task::spawn(ctx, move |progress| {
                        if on_desktop {
                            // The windows draw on the desktop, so it must be up before the container starts.
                            progress(RunProgress::Info("Preparing the desktop".to_owned()));
                            host::prepare_desktop(port)?;
                        }
                        let result = run::run_app(port, &launch, progress)?;
                        // `run_app` returns once the container runs, so a failed start shows no window.
                        if on_desktop {
                            host::show_desktop();
                        }
                        Ok(RunOutcome { result, secret: None, kept: None })
                    });
                    self.start_run(title, task);
                }
            },
            AppsRequest::DetectImage(image) => {
                let for_task = image.clone();
                let task = Task::spawn(ctx, move |progress| {
                    run::ensure_image(port, &for_task, progress)?;
                    let info = api::inspect_image(port, &for_task)?;
                    let taken = templates::taken_resources(port)?;
                    Ok(templates::custom_spec(&for_task, &info, &taken))
                });
                self.detect = Some(Detect { image, state: RunState::default(), task, details_open: false });
            }
            AppsRequest::Open { name, action } => match action {
                OpenAction::Browser(url) => host::open_url(&url),
                OpenAction::Shell(cmd) => self.open_terminal(engine, &name, cmd.as_deref(), l),
                OpenAction::Desktop => host::show_desktop(),
                OpenAction::Copy(address) => {
                    ctx.copy_text(address);
                    let msg = match l {
                        Locale::EnUs => format!("Copied the address of {name}. Paste it into the program that connects to it."),
                        Locale::ZhTw => format!("已複製 {name} 的連線位址，請貼上至連線工具。"),
                    };
                    self.notice = Some((true, msg));
                }
                OpenAction::Unavailable(text) => self.notice = Some((false, text)),
            },
            AppsRequest::Terminal { name } => self.open_terminal(engine, &name, None, l),
            AppsRequest::OpenUrl(url) => host::open_url(&url),
            AppsRequest::Logs { id, name } => {
                if self.logs.open(&id, &name) {
                    self.log_views.push(LogsView {
                        id,
                        name,
                        text: String::new(),
                        error: None,
                        follow: true,
                        last_read: None,
                        task: None,
                        open: true,
                    });
                } else if let Some(view) = self.log_views.iter_mut().find(|v| v.id == id) {
                    view.open = true;
                }
            }
            AppsRequest::DeleteImage { target, label } => {
                let task = Task::spawn(ctx, move |_| api::remove_image(port, &target, false));
                self.delete_task = Some((label, task));
            }
            AppsRequest::Edit { id, name } => self.open_editor(ctx, port, id, &name, false),
            AppsRequest::RecreateWithDesktop { id, name } => self.open_editor(ctx, port, id, &name, true),
            AppsRequest::OpenFiles { container, name, path } => {
                self.open_file_editor(ctx, port, container, &name, path);
            }
            AppsRequest::ConfigBind { container, name, source, target, read_only } => {
                self.open_editor(ctx, port, container.clone(), &name, false);
                if let Some(editor) = self.editors.iter_mut().find(|editor| editor.id() == container) {
                    editor.config_bind(source, target, read_only);
                }
            }
            AppsRequest::InstallPackages { id, name } => match self.installs.iter_mut().find(|w| w.id() == id) {
                Some(window) => window.raise(),
                None => self.installs.push(InstallWindow::start(ctx, port, id, &name)),
            },
            AppsRequest::CommitContainer { id, name } => match self.commits.iter_mut().find(|w| w.id() == id) {
                Some(window) => window.raise(),
                None => {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |elapsed| elapsed.as_secs());
                    self.commits.push(CommitWindow::start(ctx, port, id, &name, now));
                }
            },
            AppsRequest::OpenCompose => match &mut self.compose {
                Some(window) => window.raise(),
                None => self.compose = Some(ComposeWindow::start(ctx, port)),
            },
            AppsRequest::BuildImage => match &mut self.dockerfile {
                Some(window) => window.raise(),
                None => self.dockerfile = Some(DockerfileWindow::start(ctx, port)),
            },
            AppsRequest::OpenImageCleanup => match &mut self.cleanup {
                Some(window) => window.raise(),
                None => self.cleanup = Some(CleanupWindow::start(ctx, port)),
            },
            AppsRequest::RunPrefilled { image } => {
                self.window_open = true;
                self.tab = Tab::DockerHub;
                // The image is known to exist (it was just built or committed), so its details are read now.
                if let Some(detect) = self.select_image(ctx, &image, true) {
                    let _ = self.dispatch(ctx, port, engine, detect);
                }
            }
            other @ (AppsRequest::ContainerAction { .. } | AppsRequest::AskRemove { .. }) => return Some(other),
        }
        None
    }

    /// Open the edit window of container `id`, or show the one already open. A window that is already open
    /// keeps its edits, so a second request does not reset them.
    fn open_editor(&mut self, ctx: &egui::Context, port: u16, id: String, name: &str, desktop: bool) {
        match self.editors.iter_mut().find(|editor| editor.id() == id) {
            Some(editor) => editor.raise(),
            None => self.editors.push(ContainerEditor::start(ctx, port, id, name, desktop)),
        }
    }

    /// Open the file editor of container `id` (on `path` when one is given), or show the one already open.
    fn open_file_editor(&mut self, ctx: &egui::Context, port: u16, id: String, name: &str, path: Option<String>) {
        match self.file_editors.iter_mut().find(|editor| editor.id() == id) {
            Some(editor) => match path {
                Some(path) => editor.open_request(ctx, &path),
                None => editor.raise(),
            },
            None => self.file_editors.push(FileEditor::start(ctx, port, id, name, path)),
        }
    }

    fn start_run(&mut self, title: String, task: Task<RunProgress, RunOutcome>) {
        self.runs.push(RunJob {
            title,
            state: RunState::default(),
            task: Some(task),
            outcome: None,
            note: None,
            dismissed: false,
            details_open: false,
        });
    }

    fn open_terminal(&mut self, engine: &str, name: &str, cmd: Option<&[String]>, l: Locale) {
        if let Err(e) = host::open_shell(engine, name, cmd, name) {
            let msg = match l {
                Locale::EnUs => format!("Could not open a terminal: {e}"),
                Locale::ZhTw => format!("無法開啟終端機：{e}"),
            };
            self.notice = Some((false, msg));
        }
    }

    /// Select an image for configuration, optionally starting `DetectImage` when the engine is ready.
    fn select_image(&mut self, ctx: &egui::Context, image: &str, detect_now: bool) -> Option<AppsRequest> {
        let trimmed = image.trim().to_owned();
        let mut draft = ImageDraft::pending(&trimmed);
        // Windows of an image show on the desktop by default, whenever the desktop is available.
        draft.desktop = host::desktop_available();
        self.draft = Some(draft);
        self.image_error = None;
        self.detect = None;
        self.tags_repo = None;
        self.trigger_tags_fetch(ctx, &trimmed);
        detect_now.then_some(AppsRequest::DetectImage(trimmed))
    }

    // ----- polling -------------------------------------------------------------------------------

    fn poll_runs(&mut self, engine: &str, l: Locale) {
        for job in &mut self.runs {
            let Some(mut task) = job.task.take() else { continue };
            let (progress, done) = task.drain();
            for event in &progress {
                job.state.apply(event);
            }
            match done {
                None => job.task = Some(task),
                Some(Ok(outcome)) => {
                    job.state.finish_ok();
                    job.note = open_note(&outcome.result, engine, l);
                    job.outcome = Some(outcome);
                }
                Some(Err(e)) => job.state.finish_err(e),
            }
        }
    }

    fn poll_detect(&mut self) {
        let Some(mut detect) = self.detect.take() else { return };
        let (progress, done) = detect.task.drain();
        for event in progress.iter().filter(|e| matches!(e, RunProgress::Pull(_))) {
            detect.state.apply(event);
        }
        match done {
            None => self.detect = Some(detect),
            Some(Ok(launch)) => {
                detect.state.finish_ok();
                if let Some(draft) = self.draft.as_mut().filter(|d| d.image == detect.image) {
                    draft.apply_detection(launch);
                }
            }
            Some(Err(e)) => {
                detect.state.finish_err(e);
                self.detect = Some(detect);
            }
        }
    }

    fn poll_hub_sync(&mut self, ctx: &egui::Context) {
        if let Some(mut task) = self.hub_sync_task.take() {
            let (_, done) = task.drain();
            match done {
                None => self.hub_sync_task = Some(task),
                Some(Ok(catalog)) => {
                    self.hub_cache = Some(catalog);
                    self.hub_sync_error = None;
                }
                Some(Err(e)) => {
                    self.hub_sync_error = Some(e);
                }
            }
        }
        if self.window_open && !self.hub_auto_checked {
            self.hub_auto_checked = true;
            let stale = self.hub_cache.as_ref().is_none_or(|c| c.is_stale(now_unix()));
            if stale {
                self.trigger_hub_sync(ctx);
            }
        }
    }

    fn poll_search(&mut self, ctx: &egui::Context, port: Option<u16>) {
        if let Some((term, mut task)) = self.search_task.take() {
            let (_, done) = task.drain();
            match done {
                None => self.search_task = Some((term, task)),
                Some(reply) => self.hub_search.finish(&term, reply),
            }
        }
        if let Some(term) = self.debounce.due(Instant::now()) {
            self.hub_search.start(&term);
            let for_task = term.clone();
            let task = Task::spawn(ctx, move |_| {
                match hub::search_hub(&for_task, 25) {
                    Ok(hits) => Ok(hits),
                    Err(hub_err) => {
                        // Fall back to the local Docker engine's `/images/search` when running
                        // (for example behind a daemon proxy or mirror).
                        let Some(port) = port else { return Err(hub_err) };
                        api::search_images(port, &for_task, 25).map(|list| {
                            list.into_iter()
                                .map(|r| HubRepo {
                                    name: r.name,
                                    description: r.description,
                                    stars: r.stars,
                                    pulls: 0,
                                    official: r.official,
                                    last_updated: String::new(),
                                    category: "Tools".to_owned(),
                                })
                                .collect()
                        })
                    }
                }
            });
            self.search_task = Some((term, task));
        }
    }

    fn poll_tags(&mut self) {
        if let Some((key, mut task)) = self.tags_task.take() {
            let (_, done) = task.drain();
            match done {
                None => self.tags_task = Some((key, task)),
                Some(reply) => {
                    if self.tags_repo.as_deref() == Some(key.as_str()) {
                        self.tags_loading = false;
                        if let Ok(tags) = reply {
                            self.image_tags = tags;
                        }
                    }
                }
            }
        }
    }

    fn poll_images(&mut self, ctx: &egui::Context, port: Option<u16>, l: Locale) {
        if let Some(mut task) = self.images_task.take() {
            let (_, done) = task.drain();
            match done {
                None => self.images_task = Some(task),
                Some(Ok(list)) => self.images = Some(list),
                Some(Err(e)) => {
                    let msg = match l {
                        Locale::EnUs => format!("Could not list the images: {e}"),
                        Locale::ZhTw => format!("無法列出映像檔：{e}"),
                    };
                    self.images_notice = Some((false, msg));
                    self.images = Some(Vec::new());
                }
            }
        }
        if self.images_open
            && self.images.is_none()
            && self.images_task.is_none()
            && let Some(port) = port
        {
            self.images_task = Some(Task::spawn(ctx, move |_| api::list_images(port)));
        }
    }

    fn poll_delete(&mut self, l: Locale) {
        if let Some((label, mut task)) = self.delete_task.take() {
            let (_, done) = task.drain();
            match done {
                None => self.delete_task = Some((label, task)),
                Some(Ok(())) => {
                    let msg = match l {
                        Locale::EnUs => format!("Deleted {label}."),
                        Locale::ZhTw => format!("已刪除 {label}。"),
                    };
                    self.images_notice = Some((true, msg));
                    self.images = None;
                }
                Some(Err(e)) => {
                    let msg = match l {
                        Locale::EnUs => format!("Could not delete {label}: {e}"),
                        Locale::ZhTw => format!("無法刪除 {label}：{e}"),
                    };
                    self.images_notice = Some((false, msg));
                }
            }
        }
    }

    fn poll_logs(&mut self, ctx: &egui::Context, port: Option<u16>) {
        let now = Instant::now();
        for view in &mut self.log_views {
            if let Some(mut task) = view.task.take() {
                let (_, done) = task.drain();
                match done {
                    None => view.task = Some(task),
                    Some(Ok(text)) => {
                        view.text = strip_terminal_codes(&text);
                        view.error = None;
                    }
                    Some(Err(e)) => view.error = Some(e),
                }
            }
            if let Some(port) = port
                && view.task.is_none()
                && logs_refresh_due(view.last_read, now)
            {
                view.last_read = Some(now);
                let id = view.id.clone();
                view.task = Some(Task::spawn(ctx, move |_| api::container_logs(port, &id, LOGS_TAIL, false)));
            }
        }
    }

    // ----- the Run window ------------------------------------------------------------------------

    pub fn show_window(&mut self, ctx: &egui::Context, ready: bool, starting: bool) -> Vec<AppsRequest> {
        let mut requests = Vec::new();
        let l = i18n::locale_ctx(ctx);
        if self.window_open {
            let mut open = true;
            let screen = ctx.screen_rect();
            egui::Window::new(l.pick("Run a container", "執行容器"))
                .id(egui::Id::new("myvm_run_container_window"))
                .open(&mut open)
                .collapsible(false)
                .pivot(egui::Align2::CENTER_CENTER)
                .default_pos(screen.center())
                .default_size([740.0_f32.min(screen.width() - 40.0), 560.0_f32.min(screen.height() - 60.0)])
                .max_width(screen.width() - 40.0)
                .max_height(screen.height() - 60.0)
                .show(ctx, |ui| self.window_body(ui, ready, starting, &mut requests));
            self.window_open = open;
        }
        self.show_logs(ctx);
        requests.extend(self.show_editors(ctx));
        requests
    }

    /// Draw the edit and file windows, drop the ones the user closed, and return what they asked for.
    fn show_editors(&mut self, ctx: &egui::Context) -> Vec<AppsRequest> {
        let mut requests = Vec::new();
        for editor in &mut self.editors {
            editor.show(ctx);
            requests.extend(editor.take_requests());
        }
        self.editors.retain(ContainerEditor::is_open);
        for editor in &mut self.file_editors {
            editor.show(ctx);
            requests.extend(editor.take_requests());
        }
        self.file_editors.retain(FileEditor::is_open);
        for window in &mut self.installs {
            window.show(ctx);
            requests.extend(window.take_requests());
        }
        self.installs.retain(InstallWindow::is_open);
        for window in &mut self.commits {
            window.show(ctx);
            requests.extend(window.take_requests());
        }
        self.commits.retain(CommitWindow::is_open);
        if let Some(window) = &mut self.dockerfile {
            window.show(ctx);
            requests.extend(window.take_requests());
        }
        if let Some(window) = &mut self.compose {
            window.show(ctx);
            requests.extend(window.take_requests());
        }
        if self.compose.as_ref().is_some_and(|window| !window.is_open()) {
            self.compose = None;
        }
        if let Some(window) = &mut self.cleanup {
            window.show(ctx);
        }
        if self.cleanup.as_ref().is_some_and(|window| !window.is_open()) {
            self.cleanup = None;
        }
        if self.dockerfile.as_ref().is_some_and(|window| !window.is_open()) {
            self.dockerfile = None;
        }
        requests
    }

    fn window_body(&mut self, ui: &mut egui::Ui, ready: bool, starting: bool, requests: &mut Vec<AppsRequest>) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);

        if !ready && starting {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(
                    RichText::new(if self.has_deferred() {
                        l.pick(
                            "Docker is starting. Your app runs as soon as it is ready.",
                            "Docker 正在啟動，就緒後將自動執行容器。",
                        )
                    } else {
                        l.pick(
                            "Docker is starting. You can already pick an app.",
                            "Docker 正在啟動，您現在就可以先挑選應用程式。",
                        )
                    })
                    .color(pal.secondary),
                );
            });
        } else if !ready {
            ui.label(RichText::new(i18n::gallery_stopped_text(l, self.inside_engine)).small().color(pal.muted));
        }

        if let Some((ok, text)) = self.notice.clone() {
            notice_line(ui, ok, &text);
        }
        if let Some(job) = self.runs.iter_mut().rev().find(|job| !job.dismissed)
            && run_card(ui, job)
        {
            job.dismissed = true;
        }

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if icons::tab_button(ui, Icon::Layers, l.pick("Quick Apps", "精選應用"), self.tab == Tab::Apps).clicked()
            {
                self.tab = Tab::Apps;
            }
            if icons::tab_button(ui, Icon::Search, "Docker Hub", self.tab == Tab::DockerHub).clicked() {
                self.tab = Tab::DockerHub;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.hub_sync_status_bar(ui);
            });
        });
        ui.separator();

        match self.tab {
            Tab::Apps => self.apps_tab(ui, requests),
            Tab::DockerHub => self.docker_hub_tab(ui, ready, requests),
        }
    }

    /// Compact right-aligned Docker Hub sync indicator + Refresh button.
    fn hub_sync_status_bar(&mut self, ui: &mut egui::Ui) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        let ctx = ui.ctx().clone();
        let syncing = self.hub_sync_task.is_some();
        let tooltip = l.pick("Refresh catalogue from Docker Hub", "從 Docker Hub 重新同步清單");
        if ui
            .add_enabled_ui(!syncing, |ui| icons::ghost_button(ui, Icon::Refresh, 14.0, tooltip))
            .inner
            .clicked()
        {
            self.trigger_hub_sync(&ctx);
        }
        if syncing {
            ui.label(RichText::new(l.pick("Syncing Docker Hub…", "正在同步 Docker Hub…")).small().color(pal.muted));
            ui.add(egui::Spinner::new().size(13.0));
        } else if let Some(cache) = &self.hub_cache {
            let age = i18n::relative_age(l, cache.age_secs(now_unix()));
            let label = match l {
                Locale::EnUs => format!("Docker Hub · {age}"),
                Locale::ZhTw => format!("Docker Hub · {age}更新"),
            };
            let resp = ui.label(RichText::new(label).small().color(pal.muted));
            if let Some(err) = &self.hub_sync_error {
                let _ = resp.on_hover_text(err);
            }
        } else if let Some(err) = &self.hub_sync_error {
            let resp = ui.label(
                RichText::new(l.pick("Offline (built-in list)", "離線（內建清單）")).small().color(pal.amber),
            );
            let _ = resp.on_hover_text(err);
        }
    }

    /// Tab 1: Clean, compact, searchable list of curated one-click apps enriched with live Docker Hub info.
    fn apps_tab(&mut self, ui: &mut egui::Ui, requests: &mut Vec<AppsRequest>) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);

        // Compact search + category filter strip.
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.app_filter)
                    .hint_text(l.pick("Filter quick apps…", "篩選精選應用…"))
                    .desired_width(210.0),
            );
            if !self.app_filter.is_empty()
                && icons::ghost_button(ui, Icon::Close, 12.0, l.pick("Clear filter", "清除篩選")).clicked()
            {
                self.app_filter.clear();
            }
            ui.add_space(4.0);
            if filter_pill(ui, i18n::category_label(l, "All"), self.app_category.is_none(), pal).clicked() {
                self.app_category = None;
            }
            for &cat in CATEGORIES {
                let selected = self.app_category == Some(cat);
                if filter_pill(ui, i18n::category_label(l, cat), selected, pal).clicked() {
                    self.app_category = if selected { None } else { Some(cat) };
                }
            }
        });
        ui.add_space(4.0);

        let filter = self.app_filter.clone();
        let selected_cat = self.app_category;
        let filtered: Vec<&AppTemplate> = CATALOGUE
            .iter()
            .filter(|t| selected_cat.is_none_or(|cat| t.category == cat))
            .filter(|t| template_matches(t, l, &filter))
            .collect();

        let mut jump_to_hub: Option<String> = None;

        egui::ScrollArea::vertical().id_salt("docker_app_list").auto_shrink([false, false]).show(ui, |ui| {
            if filtered.is_empty() {
                ui.add_space(16.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new(l.pick("No matching quick apps.", "找不到符合的精選應用。")).color(pal.secondary),
                    );
                    if !filter.trim().is_empty() {
                        ui.add_space(8.0);
                        let btn_text = match l {
                            Locale::EnUs => format!("Search \"{}\" on Docker Hub", filter.trim()),
                            Locale::ZhTw => format!("在 Docker Hub 搜尋「{}」", filter.trim()),
                        };
                        if accent_button(ui, &btn_text).clicked() {
                            jump_to_hub = Some(filter.trim().to_owned());
                        }
                    }
                });
                return;
            }

            let show_headers = selected_cat.is_none() && filter.trim().is_empty();
            let mut last_category: Option<&str> = None;

            for &template in &filtered {
                if show_headers && last_category != Some(template.category) {
                    if last_category.is_some() {
                        ui.add_space(8.0);
                    }
                    last_category = Some(template.category);
                    ui.horizontal(|ui| {
                        icons::inline(ui, category_icon(template.category), 14.0, pal.accent);
                        ui.label(
                            RichText::new(i18n::category_label(l, template.category))
                                .size(12.0)
                                .strong()
                                .color(pal.muted),
                        );
                    });
                    ui.add_space(2.0);
                }
                self.app_row(ui, template, requests);
            }

            if !filter.trim().is_empty() {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(l.pick("Want something else?", "想找其他映像檔嗎？")).small().color(pal.muted),
                    );
                    let link_text = match l {
                        Locale::EnUs => format!("Search \"{}\" on Docker Hub →", filter.trim()),
                        Locale::ZhTw => format!("前往 Docker Hub 搜尋「{}」→", filter.trim()),
                    };
                    if ui.link(RichText::new(link_text).small()).clicked() {
                        jump_to_hub = Some(filter.trim().to_owned());
                    }
                });
            }
        });

        if let Some(query) = jump_to_hub {
            self.tab = Tab::DockerHub;
            self.draft = None;
            self.search_text = query.clone();
            self.debounce.edit(&query, Instant::now());
        }
    }

    /// One compact, high-contrast curated app row.
    fn app_row(&mut self, ui: &mut egui::Ui, t: &AppTemplate, requests: &mut Vec<AppsRequest>) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        let hub_meta = official_repo_key(t.image)
            .and_then(|key| self.hub_cache.as_ref().and_then(|c| c.find(&key)))
            .cloned();
        let form_open = self.forms.contains_key(t.id);

        let _ = compact_list_row(ui, pal, |ui| {
            ui.horizontal(|ui| {
                // Right-aligned size + Run button first so the left content wraps cleanly without
                // pushing controls off screen.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !form_open && compact_accent_button(ui, l.pick("Run", "執行")).clicked() {
                        if t.env.iter().any(|v| v.prompt.is_some()) {
                            self.forms.insert(t.id, TemplateForm::for_template(t));
                        } else {
                            requests.push(AppsRequest::RunTemplate { id: t.id, inputs: BTreeMap::new() });
                        }
                    }
                    ui.label(RichText::new(format!("~{} MB", t.approx_download_mb)).size(11.5).color(pal.muted));

                    // Left side: icon + title/badges + readable description.
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        icons::inline(ui, category_icon(t.category), 18.0, pal.accent);
                        ui.add_space(2.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(
                                    RichText::new(i18n::template_title(l, t)).size(13.5).strong().color(pal.text),
                                );
                                pill(ui, t.image, pal.chip_bg, pal.secondary, true);
                                if let Some(badge) = i18n::open_badge(l, t) {
                                    pill(ui, badge, pal.accent_wash, pal.accent, false);
                                }
                                if let Some(meta) = &hub_meta {
                                    let mut info = format!("★ {}", format_compact_count(meta.stars));
                                    if let Some(date) = short_date(&meta.last_updated) {
                                        info.push_str(" · ");
                                        info.push_str(date);
                                    }
                                    ui.label(RichText::new(info).size(11.0).color(pal.muted));
                                }
                            });
                            ui.label(
                                RichText::new(i18n::template_description(l, t)).size(12.5).color(pal.secondary),
                            );
                        });
                    });
                });
            });

            if form_open {
                self.template_form(ui, t, requests);
            }
        });
    }

    /// Compact inline configuration bar when a curated app prompts for a password.
    fn template_form(&mut self, ui: &mut egui::Ui, t: &AppTemplate, requests: &mut Vec<AppsRequest>) {
        let l = i18n::locale(ui);
        let pal = theme::palette(ui);
        let mut close = false;
        if let Some(form) = self.forms.get_mut(t.id) {
            ui.add_space(4.0);
            egui::Frame::NONE
                .fill(pal.chip_bg)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for var in t.env.iter().filter(|v| v.prompt.is_some()) {
                            let label = i18n::template_env_prompt(l, var.name, var.prompt.unwrap_or(var.name));
                            ui.label(RichText::new(format!("{label}:")).size(12.5).color(pal.text));
                            let value = form.values.entry(var.name.to_owned()).or_default();
                            let masked = var.secret && !form.show_secrets;
                            ui.add(egui::TextEdit::singleline(value).password(masked).desired_width(180.0));
                        }
                        if t.env.iter().any(|v| v.secret) {
                            ui.checkbox(&mut form.show_secrets, l.pick("Show", "顯示"));
                        }
                        if compact_accent_button(ui, l.pick("Run", "執行")).clicked() {
                            requests.push(AppsRequest::RunTemplate { id: t.id, inputs: form.values.clone() });
                            close = true;
                        }
                        if ui.small_button(l.pick("Cancel", "取消")).clicked() {
                            close = true;
                        }
                    });
                });
        }
        if close {
            self.forms.remove(t.id);
        }
    }

    /// Tab 2: Live Docker Hub browser (Official Images + live HTTPS search) and image configurator.
    fn docker_hub_tab(&mut self, ui: &mut egui::Ui, ready: bool, requests: &mut Vec<AppsRequest>) {
        if let Some(mut draft) = self.draft.take() {
            let mut back = false;
            self.configure_view(ui, &mut draft, ready, &mut back, requests);
            if !back {
                self.draft = Some(draft);
            }
            return;
        }
        self.hub_browse_view(ui, ready, requests);
    }

    fn hub_browse_view(&mut self, ui: &mut egui::Ui, ready: bool, requests: &mut Vec<AppsRequest>) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        let ctx = ui.ctx().clone();

        // Search / direct image reference bar.
        ui.horizontal(|ui| {
            let enter_width = (ui.available_width() - 96.0).max(160.0);
            let search = ui.add(
                egui::TextEdit::singleline(&mut self.search_text)
                    .hint_text(l.pick(
                        "Search Docker Hub or enter image:tag (e.g. nginx:alpine)…",
                        "搜尋 Docker Hub 或輸入 image:tag（例如 nginx:alpine）…",
                    ))
                    .desired_width(enter_width),
            );
            if search.changed() {
                self.debounce.edit(&self.search_text, Instant::now());
                if self.search_text.trim().is_empty() {
                    self.hub_search.clear();
                    self.search_task = None;
                }
            }
            let enter = search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let typed = self.search_text.trim().to_owned();
            let clicked = ui
                .add_enabled(!typed.is_empty(), egui::Button::new(l.pick("Configure", "設定")))
                .clicked();
            if (enter || clicked)
                && !typed.is_empty()
                && let Some(req) = self.select_image(&ctx, &typed, ready)
            {
                requests.push(req);
            }
        });

        let query = self.search_text.trim().to_owned();
        ui.add_space(4.0);

        if !query.is_empty() {
            if self.hub_search.loading {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0));
                    ui.label(RichText::new(l.pick("Searching Docker Hub…", "正在搜尋 Docker Hub…")).color(pal.secondary));
                });
            }
            if let Some(err) = self.hub_search.error.clone() {
                ui.colored_label(pal.red, err);
            }
            let hits = self.hub_search.hits.clone();
            egui::ScrollArea::vertical().id_salt("docker_hub_search").auto_shrink([false, false]).show(ui, |ui| {
                if !self.hub_search.loading && hits.is_empty() && self.hub_search.error.is_none() {
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new(l.pick(
                            "No repositories found. Press Enter or click Configure to use the exact image name.",
                            "找不到相符的映像檔，可按 Enter 或點選「設定」直接使用輸入的映像檔名稱。",
                        ))
                        .color(pal.secondary),
                    );
                    return;
                }
                for repo in &hits {
                    self.hub_repo_row(ui, &ctx, repo, ready, requests);
                }
            });
            return;
        }

        // Empty query: show live Official Images synced from Docker Hub.
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(l.pick("Official images on Docker Hub", "Docker Hub 官方熱門映像檔"))
                    .size(12.5)
                    .strong()
                    .color(pal.secondary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if filter_pill(
                    ui,
                    l.pick("Recently updated", "最近更新"),
                    self.hub_sort == HubSort::RecentlyUpdated,
                    pal,
                )
                .clicked()
                {
                    self.hub_sort = HubSort::RecentlyUpdated;
                }
                if filter_pill(ui, l.pick("Most popular", "最熱門"), self.hub_sort == HubSort::Popular, pal).clicked() {
                    self.hub_sort = HubSort::Popular;
                }
            });
        });
        ui.add_space(4.0);

        let mut repos = self.hub_cache.as_ref().map(|c| c.official.clone()).unwrap_or_default();
        if self.hub_sort == HubSort::RecentlyUpdated {
            repos.sort_by(|a, b| b.last_updated.cmp(&a.last_updated));
        }

        egui::ScrollArea::vertical().id_salt("docker_hub_official").auto_shrink([false, false]).show(ui, |ui| {
            if repos.is_empty() {
                ui.add_space(18.0);
                ui.vertical_centered(|ui| {
                    if self.hub_sync_task.is_some() {
                        ui.add(egui::Spinner::new());
                        ui.label(
                            RichText::new(l.pick(
                                "Loading official images from Docker Hub…",
                                "正在從 Docker Hub 載入官方映像檔清單…",
                            ))
                            .color(pal.secondary),
                        );
                    } else {
                        ui.label(
                            RichText::new(l.pick(
                                "Could not reach Docker Hub yet.",
                                "目前無法連線至 Docker Hub。",
                            ))
                            .color(pal.secondary),
                        );
                        if let Some(err) = &self.hub_sync_error {
                            ui.label(RichText::new(err).small().color(pal.muted));
                        }
                        ui.add_space(6.0);
                        if accent_button(ui, l.pick("Retry", "重試")).clicked() {
                            self.trigger_hub_sync(&ctx);
                        }
                    }
                });
                return;
            }
            for repo in &repos {
                self.hub_repo_row(ui, &ctx, repo, ready, requests);
            }
        });
    }

    fn hub_repo_row(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        repo: &HubRepo,
        ready: bool,
        requests: &mut Vec<AppsRequest>,
    ) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        let mut selected = false;
        let _ = compact_list_row(ui, pal, |ui| {
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if compact_accent_button(ui, l.pick("Select", "選擇")).clicked() {
                        selected = true;
                    }
                    if let Some(date) = short_date(&repo.last_updated) {
                        ui.label(RichText::new(date).size(11.0).color(pal.muted));
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        icons::inline(ui, category_icon(&repo.category), 17.0, pal.accent);
                        ui.add_space(2.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(RichText::new(&repo.name).size(13.5).strong().color(pal.text));
                                if repo.official {
                                    pill(
                                        ui,
                                        l.pick("Official", "官方"),
                                        pal.green.gamma_multiply(0.18),
                                        pal.green,
                                        false,
                                    );
                                }
                                let mut stats = format!("★ {}", format_compact_count(repo.stars));
                                if repo.pulls > 0 {
                                    stats.push_str(&format!(" · ↓ {}", format_compact_count(repo.pulls)));
                                }
                                ui.label(RichText::new(stats).size(11.5).color(pal.muted));
                            });
                            if !repo.description.is_empty() {
                                ui.label(RichText::new(short(&repo.description, 120)).size(12.5).color(pal.secondary));
                            }
                        });
                    });
                });
            });
        });
        if selected && let Some(req) = self.select_image(ctx, &repo.name, ready) {
            requests.push(req);
        }
    }

    /// The Configure screen for any chosen Docker Hub or custom image, including live tag selection.
    fn configure_view(
        &mut self,
        ui: &mut egui::Ui,
        draft: &mut ImageDraft,
        ready: bool,
        back: &mut bool,
        requests: &mut Vec<AppsRequest>,
    ) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        let ctx = ui.ctx().clone();

        ui.horizontal(|ui| {
            if ui.small_button(l.pick("← Back to Docker Hub", "← 返回 Docker Hub")).clicked() {
                *back = true;
            }
            ui.label(RichText::new(l.pick("Configure container", "設定容器")).strong().color(pal.text));
        });
        ui.separator();

        egui::ScrollArea::vertical().id_salt("docker_configure_image").auto_shrink([false, false]).show(ui, |ui| {
            let detecting = self.detect.as_ref().is_some_and(|d| d.state.is_active());
            let mut touched = false;

            ui.horizontal(|ui| {
                ui.label(l.pick("Image", "映像檔"));
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut draft.image)
                        .desired_width(260.0)
                        .hint_text("name:tag"),
                );
                if resp.lost_focus() {
                    self.trigger_tags_fetch(&ctx, &draft.image);
                }
                if ui.add_enabled(!detecting, egui::Button::new(l.pick("Detect ports", "偵測連接埠"))).clicked() {
                    requests.push(AppsRequest::DetectImage(draft.image.trim().to_owned()));
                }
            });

            // Live tags from Docker Hub.
            if self.tags_loading {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(13.0));
                    ui.label(
                        RichText::new(l.pick("Loading latest tags from Docker Hub…", "正在從 Docker Hub 載入最新標籤…"))
                            .small()
                            .color(pal.muted),
                    );
                });
            } else if !self.image_tags.is_empty() {
                let tags = self.image_tags.clone();
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(l.pick("Recent tags:", "最新標籤：")).small().color(pal.muted));
                    for tag in tags.iter().take(10) {
                        let size_str = format_mb(tag.size_bytes);
                        let caption = if size_str.is_empty() {
                            tag.name.clone()
                        } else {
                            format!("{} ({})", tag.name, size_str)
                        };
                        let current_tag = draft.image.rsplit_once(':').map(|(_, t)| t);
                        let selected = current_tag == Some(tag.name.as_str());
                        if filter_pill(ui, &caption, selected, pal).clicked() {
                            draft.image = replace_image_tag(&draft.image, &tag.name);
                            if ready && !detecting {
                                requests.push(AppsRequest::DetectImage(draft.image.clone()));
                            }
                        }
                    }
                });
            }

            if let Some(detect) = &mut self.detect {
                if detect.state.is_active() {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(14.0));
                        ui.label(RichText::new(l.pick("Reading the image…", "正在讀取映像檔資訊…")).color(pal.secondary));
                        if detect.state.stage == RunStage::Downloading && detect.state.bytes.1 > 0 {
                            ui.label(
                                RichText::new(i18n::size_progress(l, detect.state.bytes.0, detect.state.bytes.1))
                                    .color(pal.muted),
                            );
                        }
                    });
                    if let Some(fraction) = detect.state.fraction {
                        ui.add(egui::ProgressBar::new(fraction).show_percentage().desired_width(360.0));
                    }
                } else if let Some(error) = detect.state.error.clone() {
                    let first = error.lines().next().unwrap_or_else(|| l.pick("The image could not be read.", "無法讀取映像檔。"));
                    let msg = match l {
                        Locale::EnUs => format!("Could not read this image: {first}"),
                        Locale::ZhTw => format!("無法讀取此映像檔：{first}"),
                    };
                    ui.colored_label(pal.red, msg);
                    let btn = if detect.details_open {
                        l.pick("Hide details", "隱藏詳細資訊")
                    } else {
                        l.pick("Show details", "顯示詳細資訊")
                    };
                    if ui.small_button(btn).clicked() {
                        detect.details_open = !detect.details_open;
                    }
                    if detect.details_open {
                        ui.label(RichText::new(error).monospace().small());
                    }
                }
            }

            ui.horizontal(|ui| {
                ui.label(l.pick("Container name", "容器名稱"));
                touched |= ui.add(egui::TextEdit::singleline(&mut draft.name).desired_width(220.0)).changed();
            });

            ui.add_space(6.0);
            ui.strong(l.pick("Ports", "連接埠"));
            ui.label(
                RichText::new(l.pick(
                    "Port on this PC, then the port inside the container",
                    "本機連接埠對應至容器內部連接埠",
                ))
                .small()
                .color(pal.secondary),
            );
            if !draft.is_detected() && detecting {
                ui.label(
                    RichText::new(l.pick("Detecting ports after download…", "下載完成後將自動偵測連接埠…"))
                        .small()
                        .color(pal.muted),
                );
            }
            let problems = check_port_rows(&draft.ports);
            let mut remove_port = None;
            for (i, row) in draft.ports.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    touched |= ui.add(egui::TextEdit::singleline(&mut row.host).desired_width(70.0).hint_text("8080")).changed();
                    ui.label(l.pick("to", "→"));
                    touched |= ui
                        .add(egui::TextEdit::singleline(&mut row.container).desired_width(70.0).hint_text("80"))
                        .changed();
                    if icons::small_icon_button(ui, Icon::Close, l.pick("Remove", "移除"), pal.muted).clicked() {
                        remove_port = Some(i);
                    }
                });
                if let Some(Some(problem)) = problems.get(i) {
                    ui.colored_label(pal.red, problem);
                }
            }
            if let Some(i) = remove_port {
                draft.ports.remove(i);
                touched = true;
            }
            if ui.small_button(l.pick("+ Add port", "+ 新增連接埠")).clicked() {
                draft.ports.push(PortRow::default());
                touched = true;
            }

            ui.add_space(6.0);
            ui.strong(l.pick("Environment", "環境變數"));
            ui.label(
                RichText::new(l.pick("Settings the app reads, such as TZ=UTC", "容器讀取的設定，例如 TZ=UTC"))
                    .small()
                    .color(pal.secondary),
            );
            let env_problems = check_env_rows(&draft.env);
            let mut remove_env = None;
            for (i, row) in draft.env.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    touched |= ui
                        .add(egui::TextEdit::singleline(&mut row.key).desired_width(150.0).hint_text("NAME"))
                        .changed();
                    ui.label("=");
                    touched |= ui
                        .add(egui::TextEdit::singleline(&mut row.value).desired_width(200.0).hint_text("value"))
                        .changed();
                    if icons::small_icon_button(ui, Icon::Close, l.pick("Remove", "移除"), pal.muted).clicked() {
                        remove_env = Some(i);
                    }
                });
                if let Some(Some(problem)) = env_problems.get(i) {
                    ui.colored_label(pal.red, problem);
                }
            }
            if let Some(i) = remove_env {
                draft.env.remove(i);
                touched = true;
            }
            if ui.small_button(l.pick("+ Add variable", "+ 新增變數")).clicked() {
                draft.env.push(EnvRow::default());
                touched = true;
            }

            ui.add_space(4.0);
            touched |= ui
                .checkbox(
                    &mut draft.keep_running,
                    l.pick(
                        "Keep running (for images that just start a shell)",
                        "保持執行（適用於互動式終端映像檔）",
                    ),
                )
                .changed();
            if host::desktop_available() {
                touched |= ui.checkbox(&mut draft.desktop, i18n::desktop_show_windows_label(l)).changed();
            }
            draft.touched |= touched;

            ui.add_space(8.0);
            if let Some(error) = self.image_error.clone() {
                ui.colored_label(pal.red, error);
            }
            if accent_button(ui, l.pick("Run container", "啟動容器")).clicked() {
                match draft.to_launch() {
                    Err(e) => self.image_error = Some(e),
                    Ok(_) => {
                        self.image_error = None;
                        requests.push(AppsRequest::RunImage(Box::new(draft.clone())));
                    }
                }
            }
        });
    }

    // ----- the containers section ----------------------------------------------------------------

    pub fn show_containers_top(&mut self, ui: &mut egui::Ui) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        ui.horizontal(|ui| {
            if run_button(ui) {
                self.window_open = true;
            }
            ui.label(
                RichText::new(l.pick(
                    "Pick a quick app, or browse and run images from Docker Hub.",
                    "挑選精選應用，或從 Docker Hub 瀏覽並執行任意映像檔。",
                ))
                .color(pal.secondary),
            );
        });
        if let Some((ok, text)) = self.notice.clone() {
            notice_line(ui, ok, &text);
        }
        if !self.window_open {
            for job in self.runs.iter_mut().filter(|job| !job.dismissed && needs_attention(job)) {
                if run_card(ui, job) {
                    job.dismissed = true;
                }
            }
        }
        ui.add_space(6.0);
    }

    pub fn show_container_list(
        &mut self,
        ui: &mut egui::Ui,
        list: &[ContainerSummary],
        busy: &[String],
    ) -> Vec<AppsRequest> {
        let mut requests = Vec::new();
        if list.is_empty() {
            self.empty_state(ui, &mut requests);
            return requests;
        }
        for c in list {
            let is_busy = busy.contains(&c.id);
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                container_row(ui, c, is_busy, &mut requests);
            });
        }
        requests
    }

    fn empty_state(&mut self, ui: &mut egui::Ui, requests: &mut Vec<AppsRequest>) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        ui.add_space(6.0);
        ui.label(
            RichText::new(l.pick("No containers yet. Quick-start one of these:", "尚無容器，可快速啟動以下常用應用："))
                .strong()
                .color(pal.text),
        );
        ui.add_space(4.0);
        for &(id, caption) in QUICK_PICKS {
            let Some(template) = templates::find(id) else { continue };
            let _ = compact_list_row(ui, pal, |ui| {
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if compact_accent_button(ui, l.pick("Run", "執行")).clicked() {
                            requests.push(AppsRequest::RunTemplate { id, inputs: BTreeMap::new() });
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            icons::inline(ui, category_icon(template.category), 16.0, pal.accent);
                            ui.strong(i18n::quick_pick_caption(l, id, caption));
                            pill(ui, template.image, pal.chip_bg, pal.secondary, true);
                            if let Some(badge) = i18n::open_badge(l, template) {
                                ui.label(RichText::new(badge).small().color(pal.muted));
                            }
                        });
                    });
                });
            });
        }
    }

    // ----- logs windows --------------------------------------------------------------------------

    fn show_logs(&mut self, ctx: &egui::Context) {
        let l = i18n::locale_ctx(ctx);
        for view in &mut self.log_views {
            let mut open = true;
            let mut close = false;
            let title = match l {
                Locale::EnUs => format!("Logs · {}", view.name),
                Locale::ZhTw => format!("紀錄 · {}", view.name),
            };
            egui::Window::new(title)
                .id(egui::Id::new(("myvm-logs", view.id.as_str())))
                .open(&mut open)
                .default_size([640.0, 360.0])
                .show(ctx, |ui| log_body(ui, view, &mut close));
            view.open = open && !close;
        }
        let logs = &mut self.logs;
        self.log_views.retain(|view| {
            if !view.open {
                logs.close(&view.id);
            }
            view.open
        });
    }

    // ----- images --------------------------------------------------------------------------------

    pub fn show_images(&mut self, ui: &mut egui::Ui, running: bool) -> Vec<AppsRequest> {
        let l = i18n::locale(ui);
        let header = egui::CollapsingHeader::new(l.pick("Images", "映像檔"))
            .id_salt("docker_images_section")
            .default_open(false)
            .show(ui, |ui| {
                let mut requests = Vec::new();
                self.images_body(ui, running, &mut requests);
                requests
            });
        self.images_open = header.body_returned.is_some();
        header.body_returned.unwrap_or_default()
    }

    fn images_body(&mut self, ui: &mut egui::Ui, running: bool, requests: &mut Vec<AppsRequest>) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        let ctx = ui.ctx().clone();

        ui.horizontal(|ui| {
            if ui.small_button(l.pick("Refresh", "重新整理")).clicked() {
                self.images = None;
            }
            let compose = ui.add_enabled(running, egui::Button::new(i18n::compose_label(l, ComposeLabel::OpenWindow)));
            let compose = if running {
                compose
            } else {
                compose.on_disabled_hover_text(i18n::compose_label(l, ComposeLabel::NeedsEngine))
            };
            if compose.clicked() {
                requests.push(AppsRequest::OpenCompose);
            }
            if ui.add_enabled(running, egui::Button::new(l.pick("Build image…", "建置映像檔…"))).clicked() {
                requests.push(AppsRequest::BuildImage);
            }
            if ui.add_enabled(running, egui::Button::new(i18n::cleanup_label(l, CleanupLabel::Open))).clicked() {
                requests.push(AppsRequest::OpenImageCleanup);
            }
            if self.images_task.is_some() {
                ui.spinner();
            }
        });
        if let Some((ok, text)) = self.images_notice.clone() {
            notice_line(ui, ok, &text);
        }
        if let Some((target, label)) = self.delete_pending.clone() {
            ui.horizontal(|ui| {
                let prompt = match l {
                    Locale::EnUs => format!("Delete {label}?"),
                    Locale::ZhTw => format!("確定刪除 {label}？"),
                };
                ui.colored_label(pal.red, prompt);
                ui.label(
                    RichText::new(l.pick(
                        "The engine refuses while a container still uses it.",
                        "若有容器仍在使用此映像檔，引擎將拒絕刪除。",
                    ))
                    .small()
                    .color(pal.secondary),
                );
                if icons::icon_button(ui, Icon::Trash, l.pick("Delete", "刪除"), pal.red).clicked() {
                    requests.push(AppsRequest::DeleteImage { target, label });
                    self.delete_pending = None;
                }
                if ui.small_button(l.pick("Cancel", "取消")).clicked() {
                    self.delete_pending = None;
                }
            });
        }
        if !running {
            ui.label(
                RichText::new(l.pick("Start Docker to see its images.", "請先啟動 Docker 以檢視映像檔。"))
                    .color(pal.secondary),
            );
            return;
        }
        let Some(list) = self.images.clone() else {
            ui.label(RichText::new(l.pick("Loading the images…", "正在載入映像檔…")).color(pal.secondary));
            return;
        };
        if list.is_empty() {
            ui.label(
                RichText::new(l.pick(
                    "No images yet. Run one from the Docker Hub tab.",
                    "尚無本地映像檔，請從 Docker Hub 分頁執行。",
                ))
                .color(pal.secondary),
            );
            return;
        }
        let mut run_pick = None;
        egui::Grid::new("docker_images").num_columns(4).spacing([14.0, 6.0]).striped(true).show(ui, |ui| {
            ui.strong(l.pick("Image", "映像檔"));
            ui.strong(l.pick("Size", "大小"));
            ui.strong("");
            ui.strong("");
            ui.end_row();
            for image in &list {
                let label = image_label(&image.tags, &image.id);
                let has_tag = !image.tags.is_empty();
                ui.label(&label);
                ui.label(size_mib(image.size));
                if ui.add_enabled(has_tag, egui::Button::new(l.pick("Run", "執行"))).clicked() {
                    run_pick = Some(label.clone());
                }
                if ui.small_button(l.pick("Delete", "刪除")).clicked() {
                    self.delete_pending = Some((delete_target(&image.tags, &image.id), label));
                }
                ui.end_row();
            }
        });
        if let Some(tag) = run_pick {
            self.window_open = true;
            self.tab = Tab::DockerHub;
            if let Some(req) = self.select_image(&ctx, &tag, running) {
                requests.push(req);
            }
        }
    }
}

fn log_body(ui: &mut egui::Ui, view: &mut LogsView, close: &mut bool) {
    let pal = theme::palette(ui);
    let l = i18n::locale(ui);
    ui.horizontal(|ui| {
        ui.checkbox(&mut view.follow, l.pick("Follow", "自動捲動"));
        if ui.small_button(l.pick("Copy all", "全部複製")).clicked() {
            ui.ctx().copy_text(view.text.clone());
        }
        if view.task.is_some() {
            ui.spinner();
        }
    });
    if let Some(error) = &view.error {
        ui.colored_label(pal.red, error);
    }
    ui.separator();
    let text = if view.text.trim().is_empty() {
        l.pick("No output yet.", "尚無輸出。")
    } else {
        view.text.as_str()
    };
    egui::ScrollArea::vertical()
        .id_salt(("myvm-logs-scroll", view.id.as_str()))
        .auto_shrink([false, false])
        .stick_to_bottom(view.follow)
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(text).monospace()).selectable(true));
        });
    ui.horizontal(|ui| {
        if ui.button(l.pick("Close", "關閉")).clicked() {
            *close = true;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{AppsUi, HubCatalogCache, HubRepo, Tab, replace_image_tag, template_matches};
    use dockerkit::templates;
    use crate::i18n::{self, Locale};
    use crate::theme::{self, Theme};
    use eframe::egui;

    #[test]
    fn the_dock_says_the_engine_is_not_answering_and_the_manager_keeps_its_own_wording() {
        let path = std::path::PathBuf::from("/nonexistent/docker-hub-cache.json");
        assert!(AppsUi::for_dock(path.clone()).inside_engine);
        assert!(!AppsUi::with_cache_path(path).inside_engine, "the Windows manager does not run inside the engine");
    }

    #[test]
    fn open_quick_app_opens_the_run_window_on_that_app_only() {
        let mut apps = AppsUi::with_cache_path(std::path::PathBuf::from("/nonexistent/docker-hub-cache.json"));
        apps.open_quick_app("firefox");
        assert!(apps.window_open);
        assert!(apps.tab == Tab::Apps, "the Quick Apps tab is the one shown");
        assert_eq!(apps.app_filter, "Firefox", "the filter is the app's title, so its card is the one shown");
        apps.open_quick_app("no-such-app");
        assert_eq!(apps.app_filter, "", "an unknown id just opens the window");
    }

    #[test]
    fn template_filter_matches_english_and_zh_tw_terms() {
        let pg = templates::find("postgres").unwrap();
        assert!(template_matches(pg, Locale::EnUs, "database"));
        assert!(template_matches(pg, Locale::ZhTw, "資料庫"));
        assert!(template_matches(pg, Locale::ZhTw, "postgres"));
        assert!(!template_matches(pg, Locale::ZhTw, "redis"));
    }

    #[test]
    fn replace_image_tag_keeps_registry_and_repo() {
        assert_eq!(replace_image_tag("nginx", "alpine"), "nginx:alpine");
        assert_eq!(replace_image_tag("nginx:latest", "1.27-alpine"), "nginx:1.27-alpine");
        assert_eq!(
            replace_image_tag("localhost:5000/my/app:v1", "v2"),
            "localhost:5000/my/app:v2"
        );
        assert_eq!(
            replace_image_tag("localhost:5000/my/app", "v2"),
            "localhost:5000/my/app:v2"
        );
    }

    #[test]
    fn container_menu_renders_in_all_themes_locales_and_tabs_without_panicking() {
        let mut ui_state = AppsUi::default();
        ui_state.open_window();
        ui_state.hub_auto_checked = true;
        ui_state.hub_cache = Some(HubCatalogCache {
            fetched_at: 1_700_000_000,
            official: vec![HubRepo {
                name: "nginx".into(),
                description: "Official build of Nginx.".into(),
                stars: 21_449,
                pulls: 13_735_729_588,
                official: true,
                last_updated: "2026-12-14T19:52:22Z".into(),
                category: "Web".into(),
            }],
        });

        let ctx = egui::Context::default();
        for theme in [Theme::Dark, Theme::Light] {
            theme::apply(&ctx, theme);
            for locale in [Locale::EnUs, Locale::ZhTw] {
                i18n::set_locale(&ctx, locale);
                for tab in [Tab::Apps, Tab::DockerHub] {
                    ui_state.tab = tab;
                    let _ = ctx.run(egui::RawInput::default(), |ctx| {
                        let _ = ui_state.show_window(ctx, true, false);
                    });
                }
            }
        }
    }
}
