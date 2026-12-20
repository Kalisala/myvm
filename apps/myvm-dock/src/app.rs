//! The dock's window: a top bar (title, engine status, settings and language), the containers table, the images
//! section and the apps gallery. The table, the gallery and the images are the shared `dockui` UI; this module feeds
//! them the engine's state and carries out the requests they record.
//!
//! **Engine polling.** A background thread reads the engine every [`POLL_INTERVAL`] (2 s) and keeps the
//! latest [`Snapshot`] in a shared slot. It asks egui to repaint only when the snapshot differs from the
//! previous one, so an unchanged engine draws nothing. A finished container job and a "Retry" click wake
//! the poller early through a channel. Nothing else repaints on a timer: egui repaints on input, the
//! shared UI's own tasks ask for a repaint when they finish, and an idle dock costs about nothing. The
//! interval stays 2 s whether or not the window has focus.
//!
//! **Settings.** The UI scale, the theme and the language are read from the dock's settings file at start and saved
//! on each change (`dockerkit::dock_settings`). A save that fails is shown once as a notice.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, RichText};

use dockerkit::api::{self, ContainerAction};
use dockerkit::audio::{AudioChange, SinkState};
use dockerkit::common::DEFAULT_VM_NAME;
use dockerkit::desktop_view_state::{self, DesktopView, Reading, ViewError};
use dockerkit::dock_settings::{self, DockSettings};
use dockerkit::open_link::{self, OpenPlan};
use dockerkit::state;
use dockui::audio_popover;
use dockui::desktop_popover::{self, Picture};
use dockui::docker_apps_ui::{AppsRequest, AppsUi};
use dockui::i18n::{self, DockLabel, Locale};
use dockui::icons::{self, Icon};
use dockui::settings_popover::{self, SettingsChange};
use dockui::theme;
use dockui::widgets::notice_line;

use crate::desktop_read::{self, Outcome};
use crate::logic::{self, Action, Config, EngineState, Snapshot};
use crate::sound::{self, SoundEvent};

/// How often the poller reads the engine while it does not answer.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// How often the poller reads the engine while it answers. Container events wake it sooner; this only catches a missed one.
const SAFETY_POLL_INTERVAL: Duration = Duration::from_secs(30);
/// How long the event watcher waits after an event for more of them before it wakes the poller.
const EVENT_SETTLE: Duration = Duration::from_millis(300);
/// How long the event watcher waits before it connects again.
const EVENT_RECONNECT: Duration = Duration::from_secs(2);
/// How often the dock tries to read the desktop's sound again while no read has worked.
const SOUND_RETRY: Duration = Duration::from_secs(5);

/// The latest snapshot, shared between the poller (writer) and the UI (reader).
type Shared = Arc<Mutex<Arc<Snapshot>>>;

/// A container start, stop or removal running on a background thread.
struct Job {
    /// The container's id, so its row can show that it is busy.
    container: String,
    /// The result, sent once when the job ends.
    rx: mpsc::Receiver<Result<String, String>>,
}

/// A removal waiting for the user's confirmation.
struct PendingRemove {
    id: String,
    name: String,
    volumes: Vec<String>,
    delete_data: bool,
}

/// The line under the top bar: an outcome, and optionally a button that takes the next step.
#[derive(Clone)]
struct Notice {
    ok: bool,
    text: String,
    action: Option<NoticeAction>,
}

/// The step a notice's button takes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NoticeAction {
    /// Open the Run window on the Firefox quick app, so the user can start Firefox.
    OpenFirefoxApp,
}

/// The app state, owned by the window and drawn every time egui repaints.
pub struct DockApp {
    config: Config,
    locale: Locale,
    apps: AppsUi,
    shared: Shared,
    /// Wakes the poller: a retry, or a job that changed the engine.
    wake: mpsc::Sender<()>,
    jobs: Vec<Job>,
    pending_remove: Option<PendingRemove>,
    notice: Option<Notice>,
    /// The dock's settings: the UI scale, the theme and the language.
    settings: DockSettings,
    /// The settings file, in the dock's data volume.
    settings_path: PathBuf,
    /// The sound button (phase 5a). `sound_available` is `None` until the start-up check answers, and the button shows
    /// only when it is `Some(true)`. `sound_state` is the last state read from the desktop, and `sound_draft` the volume
    /// the slider is moved to, until the next state arrives.
    sound_events: mpsc::Receiver<SoundEvent>,
    sound_sender: mpsc::Sender<SoundEvent>,
    sound_available: Option<bool>,
    sound_state: Option<SinkState>,
    sound_draft: Option<u8>,
    /// When the next state read may start while none has succeeded yet (the sound server can come up after the dock).
    sound_next_read: Instant,
    /// Whether a failed read was already shown as a notice, so the retries do not repeat it.
    sound_failure_shown: bool,
    /// The Desktop popover's state: the windows and the picture, read while the popover is open.
    desktop: DesktopView,
    /// The picture as a texture, decoded again when a read brings a new one.
    picture: Picture,
    /// The results of the desktop reads, sent by their worker threads.
    desktop_tx: mpsc::Sender<Outcome>,
    desktop_rx: mpsc::Receiver<Outcome>,
    /// The agent's token, kept between reads (see `desktop_read`). `None` until a read fetches it.
    desktop_token: Option<String>,
    /// When the dock started: the reads are timed from it.
    started: Instant,
}

impl DockApp {
    /// Start the poller and build the UI. `cache_file` is the Docker Hub catalogue cache. `settings_path` is the
    /// dock's settings file: it is read here, and the theme and the language it holds are applied before the first frame.
    pub fn new(ctx: egui::Context, config: Config, cache_file: PathBuf, settings_path: PathBuf) -> Self {
        let shared: Shared = Arc::new(Mutex::new(Arc::new(Snapshot::default())));
        let (wake, wake_rx) = mpsc::channel();
        spawn_poller(ctx.clone(), config.port, Arc::clone(&shared), wake_rx);
        spawn_event_watcher(config.port, wake.clone());
        let (settings, read_problem) = load_settings(&settings_path);
        let locale = logic::start_locale(settings.language.as_deref(), config.locale);
        theme::apply(&ctx, theme::Theme::from(settings.theme));
        let notice = read_problem.map(|error| Notice {
            ok: false,
            text: i18n::settings_read_failed_text(locale, &settings_path.display().to_string(), &error),
            action: None,
        });
        // The sound check runs once, in the background: the desktop may still be starting its sound server.
        let (sound_sender, sound_events) = mpsc::channel();
        let repaint = ctx.clone();
        sound::spawn_check(config.port, sound_sender.clone(), move || repaint.request_repaint());
        let (desktop_tx, desktop_rx) = mpsc::channel();
        Self {
            config,
            locale,
            apps: AppsUi::for_dock(cache_file),
            shared,
            wake,
            jobs: Vec::new(),
            pending_remove: None,
            notice,
            settings,
            settings_path,
            sound_events,
            sound_sender,
            sound_available: None,
            sound_state: None,
            sound_draft: None,
            sound_next_read: Instant::now() + SOUND_RETRY,
            sound_failure_shown: false,
            desktop: DesktopView::new(),
            picture: Picture::default(),
            desktop_tx,
            desktop_rx,
            desktop_token: None,
            started: Instant::now(),
        }
    }

    /// Take the finished desktop read, and start the next one when the popover is open and one is due. Nothing runs
    /// when the agent is off (`agent_port` 0), and nothing runs while the popover is closed.
    fn poll_desktop(&mut self, ctx: &egui::Context) {
        if self.config.agent_port == 0 {
            return;
        }
        while let Ok(outcome) = self.desktop_rx.try_recv() {
            self.desktop.finish_read(outcome.reading);
            self.desktop_token = outcome.token;
        }
        let now = self.started.elapsed();
        if self.desktop.read_due(now) {
            self.desktop.start_read(now);
            let token = self.desktop_token.take();
            let spawned = desktop_read::spawn_read(
                ctx.clone(),
                self.desktop_tx.clone(),
                self.config.port,
                self.config.agent_port,
                token,
            );
            if let Err(error) = spawned {
                eprintln!("myvm-dock: the desktop read did not start: {error}");
                let error = ViewError::Other;
                self.desktop.finish_read(Reading { windows: Err(error), thumbnail: Err(error) });
            }
        }
        if self.desktop.is_open() {
            ctx.request_repaint_after(desktop_view_state::REFRESH);
        }
    }

    /// Collect the sound events: the start-up check, and the states read after a change. A failed read or change is a
    /// notice, and it ends the slider's drag.
    fn poll_sound(&mut self) {
        let l = self.locale;
        while let Ok(event) = self.sound_events.try_recv() {
            match event {
                SoundEvent::Available(available) => self.sound_available = Some(available),
                SoundEvent::State(Ok(state)) => {
                    self.sound_state = Some(state);
                    self.sound_draft = None;
                    self.sound_failure_shown = false;
                }
                SoundEvent::State(Err(error)) => {
                    self.sound_draft = None;
                    self.sound_next_read = Instant::now() + SOUND_RETRY;
                    // The retries below run on their own, so the notice is shown once, not at every try.
                    if !self.sound_failure_shown {
                        self.sound_failure_shown = true;
                        self.notify(false, format!("{} {error}", i18n::dock_label(l, DockLabel::SoundFailed)));
                    }
                }
            }
        }
    }

    /// While the desktop has sound but no state has been read, try again every few seconds: the sound server may have
    /// started after the dock's first tries ran out, or been restarted.
    fn retry_sound_read(&mut self, ctx: &egui::Context) {
        if self.sound_available != Some(true) || self.sound_state.is_some() {
            return;
        }
        if Instant::now() < self.sound_next_read {
            ctx.request_repaint_after(SOUND_RETRY);
            return;
        }
        // Wait a whole period for the answer before the next try, so one slow read is never doubled.
        self.sound_next_read = Instant::now() + SOUND_RETRY;
        let port = self.config.port;
        let repaint = ctx.clone();
        sound::spawn_state_job(move || sound::read_state(port), self.sound_sender.clone(), move || {
            repaint.request_repaint()
        });
    }

    /// Make a sound change in the desktop on a thread, and read the state back. The result arrives as a sound event.
    fn sound_change(&mut self, ctx: &egui::Context, change: AudioChange) {
        let port = self.config.port;
        let repaint = ctx.clone();
        sound::spawn_state_job(move || sound::apply(port, change), self.sound_sender.clone(), move || {
            repaint.request_repaint()
        });
    }

    /// Carry out a request from the shared UI: the dock's own actions, or the shared UI's dispatch.
    fn handle(&mut self, ctx: &egui::Context, request: AppsRequest) {
        match logic::route(request) {
            Action::Container { id, name, action } => self.start_container_job(ctx, id, name, action, Vec::new()),
            Action::AskRemove { id, name, volumes } => {
                self.pending_remove = Some(PendingRemove { id, name, volumes, delete_data: false });
            }
            Action::OpenLink { url } => self.open_link(ctx, url),
            Action::Dispatch(request) => {
                // `dispatch` hands back only container requests, which `route` never sends here, so this
                // recursion ends after one step.
                if let Some(rest) = self.apps.dispatch(ctx, self.config.port, DEFAULT_VM_NAME, request) {
                    self.handle(ctx, rest);
                }
            }
        }
    }

    /// Show a plain notice, with no button.
    fn notify(&mut self, ok: bool, text: String) {
        self.notice = Some(Notice { ok, text, action: None });
    }

    /// Open a web link in Firefox, the desktop app in the engine. The plan comes from the last reading of the engine's
    /// containers (`dockerkit::open_link`). Opening runs on a job, and its outcome becomes the notice. With no Firefox
    /// app running, the notice says so and offers to open the Firefox app.
    fn open_link(&mut self, ctx: &egui::Context, url: String) {
        let l = self.locale;
        let port = self.config.port;
        let snapshot = self.shared.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let plan = match (snapshot.engine_state(), &snapshot.containers) {
            (EngineState::Reachable, Some(Ok(list))) => open_link::plan_open(&url, list),
            _ => {
                let text = i18n::dock_label(l, DockLabel::EngineNotAnswering).to_owned();
                self.notify(false, text);
                return;
            }
        };
        match plan {
            OpenPlan::Run { container, argv } => {
                self.notice = None;
                let opened = url.clone();
                // No container row is busy for this: the job's container id is empty and matches none.
                self.spawn_job(ctx, String::new(), move || {
                    api::exec_start_detached(port, &container, &argv, &[])
                        .map(|_| i18n::opened_link_text(l, &opened))
                        .map_err(|error| i18n::link_failed_text(l, &error))
                });
            }
            OpenPlan::NoBrowser => {
                self.notice = Some(Notice {
                    ok: false,
                    text: i18n::dock_label(l, DockLabel::NoBrowser).to_owned(),
                    action: Some(NoticeAction::OpenFirefoxApp),
                });
            }
            OpenPlan::Refused(problem) => self.notify(false, i18n::link_problem_text(l, problem).to_owned()),
        }
    }

    /// Run a container start, stop or removal in the background. `volumes` are deleted after a removal;
    /// an empty list keeps the saved data.
    fn start_container_job(
        &mut self,
        ctx: &egui::Context,
        id: String,
        name: String,
        action: ContainerAction,
        volumes: Vec<String>,
    ) {
        let l = self.locale;
        let port = self.config.port;
        self.notice = None;
        let message = logic::done_message(l, &name, action, !volumes.is_empty());
        let container = id.clone();
        self.spawn_job(ctx, container, move || -> Result<String, String> {
            api::container_action(port, &id, action)?;
            for volume in &volumes {
                api::remove_volume(port, volume).map_err(|e| logic::volume_error(l, &name, volume, &e))?;
            }
            Ok(message)
        });
    }

    /// Run `work` on a thread and keep its result as a job. The job wakes the poller and asks for a repaint
    /// when it ends, so the table and the notice update at once.
    fn spawn_job<F>(&mut self, ctx: &egui::Context, container: String, work: F)
    where
        F: FnOnce() -> Result<String, String> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let wake = self.wake.clone();
        let spawned = thread::Builder::new().name("myvm-dock-job".into()).spawn(move || {
            let _ = tx.send(work());
            let _ = wake.send(());
            ctx.request_repaint();
        });
        match spawned {
            Ok(_) => self.jobs.push(Job { container, rx }),
            Err(e) => self.notify(false, format!("cannot start a background task: {e}")),
        }
    }

    /// Collect the finished jobs and show their outcome.
    fn poll_jobs(&mut self) {
        let l = self.locale;
        let mut finished = Vec::new();
        self.jobs.retain(|job| match job.rx.try_recv() {
            Ok(result) => {
                finished.push(result);
                false
            }
            Err(mpsc::TryRecvError::Empty) => true,
            Err(mpsc::TryRecvError::Disconnected) => {
                finished.push(Err(
                    l.pick("the background task stopped unexpectedly", "背景作業意外中止").to_owned(),
                ));
                false
            }
        });
        for result in finished {
            match result {
                Ok(message) => self.notify(true, message),
                Err(error) => self.notify(false, error),
            }
        }
    }

    /// Write the settings to the data volume. A failure becomes a notice, which stays until the next notice replaces it;
    /// the next change saves again.
    fn save_settings(&mut self) {
        let text = self.settings.to_text();
        if let Err(error) = dock_settings::write_atomic(&self.settings_path, &text) {
            let path = self.settings_path.display().to_string();
            let message = i18n::settings_save_failed_text(self.locale, &path, &error.to_string());
            self.notify(false, message);
        }
    }

    /// Apply a choice from the settings popover and save it. A theme is applied to the window at once; the scale is
    /// applied on the next frame (see `update`).
    fn change_setting(&mut self, ctx: &egui::Context, change: SettingsChange) {
        if !settings_popover::apply_change(&mut self.settings, change) {
            return;
        }
        if let SettingsChange::Theme(_) = change {
            theme::apply(ctx, theme::Theme::from(self.settings.theme));
        }
        self.save_settings();
    }

    /// Switch the language, and remember the choice.
    fn switch_language(&mut self) {
        self.locale = self.locale.toggle();
        self.settings.language = Some(self.locale.code().to_owned());
        self.save_settings();
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, state: EngineState) {
        let pal = theme::palette(ui);
        let l = self.locale;
        ui.horizontal(|ui| {
            ui.heading("MyVM Docker");
            ui.add_space(10.0);
            icons::status_dot(ui, state == EngineState::Reachable);
            ui.label(RichText::new(logic::status_text(l, state)).color(pal.secondary));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let tip = match l {
                    Locale::EnUs => format!("Language: {} (click to switch to zh-TW)", l.code()),
                    Locale::ZhTw => format!("目前語言：{}（點選切換至 en-US）", l.code()),
                };
                if icons::small_icon_button(ui, Icon::Globe, self.locale.native_name(), pal.accent)
                    .on_hover_text(tip)
                    .clicked()
                {
                    self.switch_language();
                }
                // The settings sit beside the language button, to its left.
                if let Some(change) = settings_popover::show(ui, l, &self.settings) {
                    self.change_setting(ui.ctx(), change);
                }
                // The sound button sits to the left of the settings, and shows only when the desktop has sound.
                if self.sound_available == Some(true)
                    && let Some(change) = audio_popover::show(ui, l, self.sound_state, &mut self.sound_draft)
                {
                    self.sound_change(ui.ctx(), change);
                }
                // The Desktop button sits to the left of Settings, and only when the desktop agent is on.
                if self.config.agent_port != 0 {
                    desktop_popover::show(ui, l, &mut self.desktop, &mut self.picture);
                }
            });
        });
        ui.add_space(4.0);
    }

    /// The banner shown while the engine does not answer, with a retry that polls at once.
    fn banner(&mut self, ui: &mut egui::Ui) {
        let pal = theme::palette(ui);
        let l = self.locale;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.colored_label(pal.amber, logic::unreachable_text(l, self.config.port));
                if ui.button(l.pick("Retry", "重試")).clicked() {
                    let _ = self.wake.send(());
                }
            });
        });
    }

    /// The notice line, and its button when it has one.
    fn notice_row(&mut self, ui: &mut egui::Ui) {
        let Some(notice) = self.notice.clone() else { return };
        notice_line(ui, notice.ok, &notice.text);
        if let Some(action) = notice.action {
            let label = match action {
                NoticeAction::OpenFirefoxApp => i18n::dock_label(self.locale, DockLabel::OpenFirefoxApp),
            };
            if ui.button(label).clicked() {
                self.run_notice_action(action);
            }
        }
        ui.add_space(6.0);
    }

    fn run_notice_action(&mut self, action: NoticeAction) {
        match action {
            NoticeAction::OpenFirefoxApp => {
                self.apps.open_quick_app(open_link::BROWSER_APP);
                self.notice = None;
            }
        }
    }

    fn body(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot, requests: &mut Vec<AppsRequest>) {
        let pal = theme::palette(ui);
        let l = self.locale;
        let state = snapshot.engine_state();
        self.notice_row(ui);
        match state {
            EngineState::Checking => {
                ui.label(RichText::new(logic::status_text(l, state)).color(pal.secondary));
            }
            EngineState::Unreachable => self.banner(ui),
            EngineState::Reachable => {}
        }
        ui.add_space(8.0);

        icons::section_header(ui, Icon::Layers, l.pick("Containers", "容器"));
        self.apps.show_containers_top(ui);
        if state == EngineState::Reachable {
            match &snapshot.containers {
                Some(Ok(list)) => {
                    let mut list = list.clone();
                    state::sort_for_table(&mut list);
                    let busy: Vec<String> = self.jobs.iter().map(|job| job.container.clone()).collect();
                    requests.extend(self.apps.show_container_list(ui, &list, &busy));
                }
                Some(Err(error)) => {
                    ui.colored_label(pal.amber, l.pick("The engine is not answering yet.", "引擎尚未回應。"));
                    ui.label(RichText::new(error).small().color(pal.secondary));
                }
                None => {}
            }
        }
        ui.add_space(12.0);
        requests.extend(self.apps.show_images(ui, state == EngineState::Reachable));
    }

    /// The confirmation before a removal, with the option to delete the container's saved volumes.
    fn remove_window(&mut self, ctx: &egui::Context) {
        let Some(mut pending) = self.pending_remove.take() else { return };
        let mut confirm = false;
        let mut cancel = false;
        let pal = theme::palette_ctx(ctx);
        let l = self.locale;
        let text_color = ctx.style().visuals.text_color();
        let _ = egui::Window::new(l.pick("Remove container?", "確定移除容器？"))
            .id(egui::Id::new("myvm_dock_remove_dialog"))
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                let prompt = match l {
                    Locale::EnUs => format!(
                        "Remove '{}'? A running container is stopped first, and anything it kept only inside \
                         the container is lost.",
                        pending.name
                    ),
                    Locale::ZhTw => format!(
                        "確定要移除「{}」嗎？執行中的容器會先停止，僅存在容器內部的資料將會遺失。",
                        pending.name
                    ),
                };
                ui.label(prompt);
                if !pending.volumes.is_empty() {
                    ui.add_space(4.0);
                    ui.checkbox(&mut pending.delete_data, l.pick("Also delete its saved data", "同時刪除保存的資料"));
                    ui.label(
                        RichText::new(if pending.delete_data {
                            l.pick(
                                "Databases and files it saved are deleted for good.",
                                "此容器保存的資料庫與檔案將永久刪除。",
                            )
                        } else {
                            l.pick(
                                "Its saved data is kept, and is used again the next time you run this app.",
                                "保存的資料將會保留，下次執行此應用時可繼續使用。",
                            )
                        })
                        .small()
                        .color(pal.secondary),
                    );
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if icons::icon_button(ui, Icon::Trash, l.pick("Remove", "移除"), pal.red).clicked() {
                        confirm = true;
                    }
                    if icons::icon_button(ui, Icon::Close, l.pick("Cancel", "取消"), text_color).clicked() {
                        cancel = true;
                    }
                });
            });
        if confirm {
            let volumes = if pending.delete_data { pending.volumes } else { Vec::new() };
            self.start_container_job(ctx, pending.id, pending.name, ContainerAction::Remove, volumes);
        } else if !cancel {
            self.pending_remove = Some(pending);
        }
    }
}

/// Read the dock's settings file. A missing file means the defaults. A file that cannot be read gives the defaults and
/// the error text, which the window shows once.
fn load_settings(path: &Path) -> (DockSettings, Option<String>) {
    match dock_settings::read_file(path) {
        Ok(Some(text)) => (DockSettings::load(&text), None),
        Ok(None) => (DockSettings::default(), None),
        Err(error) => (DockSettings::default(), Some(error.to_string())),
    }
}

/// Start the poller. It reads the engine, publishes the snapshot when it changed, and waits for the next
/// tick or a wake-up. It stops when the app is dropped, which disconnects `wake`.
fn spawn_poller(ctx: egui::Context, port: u16, shared: Shared, wake: mpsc::Receiver<()>) {
    let spawned = thread::Builder::new().name("myvm-dock-poll".into()).spawn(move || {
        let mut current = Arc::new(Snapshot::default());
        loop {
            if let Some(fresh) = logic::changed(&current, poll(port)) {
                let fresh = Arc::new(fresh);
                *shared.lock().unwrap_or_else(PoisonError::into_inner) = Arc::clone(&fresh);
                current = fresh;
                ctx.request_repaint();
            }
            // While the engine answers, its container events wake this thread, so a slow check is only a safety net.
            // While it does not, look again soon to notice that it is back. Every look at the engine wakes its
            // processes several times, which is a real cost on a VM with a few percent of a core to spare.
            let interval = if current.reachable { SAFETY_POLL_INTERVAL } else { POLL_INTERVAL };
            match wake.recv_timeout(interval) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    if let Err(e) = spawned {
        eprintln!("myvm-dock: cannot start the engine poller: {e}");
    }
}

/// Watch the engine's container events and wake the poller after each burst of them. When the connection ends (the engine
/// stopped or restarted) it wakes the poller too, so the loss shows at once, and connects again after a pause. It stops
/// when the poller is gone.
fn spawn_event_watcher(port: u16, wake: mpsc::Sender<()>) {
    let spawned = thread::Builder::new().name("myvm-dock-events".into()).spawn(move || {
        loop {
            let mut poller_gone = false;
            let _ = api::watch_container_events(port, EVENT_SETTLE, &mut || {
                poller_gone = wake.send(()).is_err();
                !poller_gone
            });
            if poller_gone || wake.send(()).is_err() {
                return;
            }
            thread::sleep(EVENT_RECONNECT);
        }
    });
    if let Err(e) = spawned {
        eprintln!("myvm-dock: cannot start the engine event watcher: {e}");
    }
}

/// One reading of the engine: whether it answers a ping, and its containers.
fn poll(port: u16) -> Snapshot {
    Snapshot { reachable: api::ping(port), containers: Some(api::all_containers(port)) }
}

impl eframe::App for DockApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        i18n::set_locale(ctx, self.locale);
        // The UI scale is the host's own ratio times the chosen percent. It is set every frame, and the call does
        // nothing when the value is already in place.
        if let Some(native) = ctx.native_pixels_per_point() {
            ctx.set_pixels_per_point(dock_settings::pixels_per_point(native, self.settings.ui_scale_percent));
        }
        // F11 switches between fullscreen and a window. The state is read from the window, so a change made by the
        // compositor is followed.
        if ctx.input(|input| input.key_pressed(egui::Key::F11)) {
            let fullscreen = ctx.input(|input| input.viewport().fullscreen).unwrap_or(false);
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        }
        self.poll_jobs();
        self.poll_sound();
        self.retry_sound_read(ctx);
        self.poll_desktop(ctx);
        let snapshot: Arc<Snapshot> = self.shared.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let state = snapshot.engine_state();
        let reachable = state == EngineState::Reachable;
        self.apps.tick(ctx, reachable.then_some(self.config.port), DEFAULT_VM_NAME);

        egui::TopBottomPanel::top("myvm_dock_top").show(ctx, |ui| self.top_bar(ui, state));
        let mut requests = Vec::new();
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                self.body(ui, &snapshot, &mut requests);
            });
        });
        self.remove_window(ctx);
        requests.extend(self.apps.show_window(ctx, reachable, false));
        for request in requests {
            self.handle(ctx, request);
        }
    }
}
