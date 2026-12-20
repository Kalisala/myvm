//! The Docker panel of the manager window: a friendly front end for the engine VM.
//!
//! Everything slow (the image download, provisioning, boot, shutdown, container calls and the
//! `docker` CLI) runs on a background thread that reports through a channel. [`DockerPanel::tick`]
//! drains those channels once per frame, and [`DockerPanel::show`] draws the current state and
//! records clicks. The rules behind the panel (which view to show, the stepper, the setup form)
//! are in [`crate::docker::state`] and are unit-tested there.

use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use dockui::widgets::{notice_line, strip_terminal_codes};
use eframe::egui::{self, Align2, Color32, RichText};
use machine::vm_config::{DockerSettings, TERMINAL_CONSOLE, TERMINAL_FOOT, VmEntry};

use crate::docker::api::{self, ContainerAction, ContainerSummary};
use crate::docker::desktop::{self as desktop, DesktopSetup, DesktopStatus};
use crate::docker::desktop_ui_state::{self, CardStatus, ToggleStep};
use crate::docker::hub;
use crate::docker::keyboard;
use crate::docker::state::{self, EngineView, SetupForm, SetupTracker, StepState, ViewInputs, Work};
use crate::docker::{self, DEFAULT_VM_NAME, DockerProgress};
use crate::docker_apps_ui::{self, AppsRequest, AppsUi};
use crate::i18n::{self, Locale};
use crate::icons::{self, Icon};
use crate::ipc;
use crate::manager::open_in_explorer;
use crate::manager_settings::{self, CloseAction, ManagerSettings};
use crate::theme::{self, Palette};
use crate::tray::TrayStatus;

/// How often the containers table is refreshed while the engine's VM runs.
const WATCH_INTERVAL: Duration = Duration::from_secs(2);
/// After a successful start, the panel treats the VM as running for this long even if the
/// manager's process poll has not caught up yet. This avoids a flash of "Stopped".
const START_GRACE: Duration = Duration::from_secs(5);
/// How often the setup details re-read `provision.log`.
const TAIL_INTERVAL: Duration = Duration::from_secs(1);
/// Lines of `provision.log` shown under the setup details.
const TAIL_LINES: usize = 30;
/// The Docker context MyVM creates for the Windows CLI.
const CONTEXT_NAME: &str = "myvm";

#[derive(Debug, Clone, PartialEq, Eq)]
enum JobKind {
    Work(Work),
    Container { id: String, action: ContainerAction },
    SetDefaultContext,
    /// A task of the Desktop card. It does not count as engine work, so the engine view is unchanged.
    Desktop(DesktopTask),
}

/// The tasks the Desktop card runs in the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesktopTask {
    /// Start the engine if needed, then show the desktop window.
    Open,
    /// The engine answers and the desktop was turned on: make sure its container runs.
    Enable,
    /// The engine answers and the desktop was turned off: remove its container.
    Disable,
}

enum JobEvent {
    Progress(DockerProgress),
    Done(Result<String, String>),
}

struct Job {
    kind: JobKind,
    started: Instant,
    rx: mpsc::Receiver<JobEvent>,
}

fn spawn_job<F>(ctx: &egui::Context, kind: JobKind, work: F) -> Result<Job, String>
where
    F: FnOnce(&mut dyn FnMut(DockerProgress)) -> Result<String, String> + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    thread::Builder::new()
        .name("myvm-docker-job".into())
        .spawn(move || {
            let emit = |event: JobEvent| {
                let _ = tx.send(event);
                ctx.request_repaint();
            };
            let result = work(&mut |progress| emit(JobEvent::Progress(progress)));
            emit(JobEvent::Done(result));
        })
        .map_err(|e| format!("cannot start a background task: {e}"))?;
    Ok(Job { kind, started: Instant::now(), rx })
}

#[derive(Default)]
struct WatchSnapshot {
    version: Option<String>,
    containers: Option<Result<Vec<ContainerSummary>, String>>,
    /// The desktop's status. Read only while the desktop setting is on, so it is `None` otherwise.
    desktop: Option<DesktopStatus>,
}

struct ContainerWatch {
    snapshot: Arc<Mutex<WatchSnapshot>>,
    stop: Arc<AtomicBool>,
}

impl ContainerWatch {
    /// Poll the engine every [`WATCH_INTERVAL`]. `desktop_wanted` is set while the desktop setting is on;
    /// the desktop's status is read in the same poll, so it adds no extra cadence.
    fn spawn(ctx: egui::Context, port: u16, desktop_wanted: Arc<AtomicBool>, desktop_ime: Arc<AtomicBool>) -> Option<Self> {
        let snapshot = Arc::new(Mutex::new(WatchSnapshot::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (snapshot_bg, stop_bg) = (Arc::clone(&snapshot), Arc::clone(&stop));
        thread::Builder::new()
            .name("myvm-docker-watch".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    let version = api::version(port).ok();
                    let containers = api::all_containers(port);
                    let status = desktop_wanted
                        .load(Ordering::Acquire)
                        .then(|| desktop::desktop_status(port, desktop_ime.load(Ordering::Acquire)));
                    {
                        let mut snap = snapshot_bg.lock().unwrap_or_else(PoisonError::into_inner);
                        snap.version = version;
                        snap.containers = Some(containers);
                        snap.desktop = status;
                    }
                    ctx.request_repaint();
                    sleep_unless_stopped(&stop_bg, WATCH_INTERVAL);
                }
            })
            .ok()
            .map(|_| Self { snapshot, stop })
    }
}

impl Drop for ContainerWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn sleep_unless_stopped(stop: &AtomicBool, total: Duration) {
    let slice = Duration::from_millis(100);
    let mut slept = Duration::ZERO;
    while slept < total && !stop.load(Ordering::Acquire) {
        thread::sleep(slice);
        slept += slice;
    }
}

struct PendingRemove {
    id: String,
    name: String,
    volumes: Vec<String>,
    delete_data: bool,
}

/// The Docker panel's state. Owned by the manager window and redrawn every frame.
pub struct DockerPanel {
    vms_dir: PathBuf,
    settings_path: PathBuf,
    start_docker_on_open: bool,
    ask_on_close: bool,
    close_action: CloseAction,
    engine: Option<VmEntry>,
    provisioned: bool,
    vm_running: bool,
    start_grace_until: Option<Instant>,
    jobs: Vec<Job>,
    setup: SetupTracker,
    activity: Option<String>,
    notice: Option<(bool, String)>,
    setup_error: Option<String>,
    start_error: Option<String>,
    context_notice: Option<(bool, String)>,
    form: SetupForm,
    details_open: bool,
    just_set_up: bool,
    start_after_setup: bool,
    docker_cli: bool,
    watch: Option<ContainerWatch>,
    pending_remove: Option<PendingRemove>,
    provision_tail: String,
    tail_read_at: Option<Instant>,
    apps: AppsUi,
    /// The engine's display window, from its last status. `None` when it runs without one.
    display: Option<ipc::DisplayStatus>,
    /// Set while the desktop setting is on; read by the container watcher.
    desktop_wanted: Arc<AtomicBool>,
    /// Set while the Chinese input add-on is on; the watcher checks the desktop image for it.
    desktop_ime: Arc<AtomicBool>,
    /// The last progress line of a Desktop task, shown on the card while it runs.
    desktop_activity: Option<String>,
    /// The outcome of the last Desktop task or desktop setting change.
    desktop_notice: Option<(bool, String)>,
}

impl DockerPanel {
    pub fn new(vms_dir: PathBuf) -> Self {
        let settings_path = manager_settings::settings_path(&vms_dir);
        let settings = ManagerSettings::load(&settings_path);
        let docker_cli = std::env::var_os("PATH").is_some_and(|path| find_in_path("docker", &path));
        let apps = AppsUi::with_cache_path(hub::cache_path(&vms_dir));
        Self {
            vms_dir,
            settings_path,
            start_docker_on_open: settings.start_docker_on_open,
            ask_on_close: settings.ask_on_close,
            close_action: settings.close_action,
            engine: None,
            provisioned: false,
            vm_running: false,
            start_grace_until: None,
            jobs: Vec::new(),
            setup: SetupTracker::default(),
            activity: None,
            notice: None,
            setup_error: None,
            start_error: None,
            context_notice: None,
            form: SetupForm::default(),
            details_open: false,
            just_set_up: false,
            start_after_setup: false,
            docker_cli,
            watch: None,
            pending_remove: None,
            provision_tail: String::new(),
            tail_read_at: None,
            apps,
            display: None,
            desktop_wanted: Arc::new(AtomicBool::new(false)),
            desktop_ime: Arc::new(AtomicBool::new(false)),
            desktop_activity: None,
            desktop_notice: None,
        }
    }

    pub fn set_engine(&mut self, engine: Option<VmEntry>) {
        self.provisioned = engine.as_ref().is_some_and(|e| docker::is_provisioned(&e.dir));
        self.engine = engine;
    }

    pub fn start_on_open(&mut self, ctx: &egui::Context) {
        if self.start_docker_on_open && self.provisioned && !self.vm_running {
            self.request_start(ctx);
        }
    }

    /// Caption and colour for the sidebar's Docker entry.
    pub fn sidebar_status(&self, pal: Palette, l: Locale) -> (Color32, &'static str) {
        let view = self.view();
        (view_color(view, pal), i18n::engine_status_label(l, view))
    }

    /// Whether the Docker engine is currently running or transitioning, so closing the Manager
    /// window should prompt or apply the configured close behavior.
    pub fn is_active_for_close(&self) -> bool {
        matches!(
            self.view(),
            EngineView::Running | EngineView::Starting | EngineView::Stopping | EngineView::SettingUp
        )
    }

    /// True once the Docker engine VM is no longer running and no stop job is in flight.
    pub fn is_stopped_for_exit(&self) -> bool {
        !self.vm_running && self.work().is_none()
    }

    pub fn is_stopping(&self) -> bool {
        self.work() == Some(Work::Stop)
    }

    pub fn stop_elapsed(&self) -> Option<Duration> {
        self.work_elapsed(Work::Stop)
    }

    pub fn last_error(&self) -> Option<&str> {
        match &self.notice {
            Some((false, msg)) => Some(msg.as_str()),
            _ => None,
        }
    }

    pub fn ask_on_close(&self) -> bool {
        self.ask_on_close
    }

    pub fn close_action(&self) -> CloseAction {
        self.close_action
    }

    pub fn set_close_preferences(&mut self, ask_on_close: bool, close_action: CloseAction, l: Locale) {
        self.ask_on_close = ask_on_close;
        self.close_action = close_action;
        let mut settings = ManagerSettings::load(&self.settings_path);
        settings.ask_on_close = ask_on_close;
        settings.close_action = close_action;
        if let Err(e) = settings.save(&self.settings_path) {
            let msg = match l {
                Locale::EnUs => format!("Could not save the setting: {e}"),
                Locale::ZhTw => format!("無法儲存設定：{e}"),
            };
            self.notice = Some((false, msg));
        }
    }

    pub fn trigger_start(&mut self, ctx: &egui::Context) {
        if self.view() == EngineView::Stopped {
            self.request_start(ctx);
        }
    }

    pub fn trigger_stop(&mut self, ctx: &egui::Context) {
        if self.vm_running && self.work() != Some(Work::Stop) {
            self.request_stop(ctx);
        }
    }

    pub fn tray_status(&self, locale: Locale) -> TrayStatus {
        let view = self.view();
        TrayStatus {
            locale,
            docker_running: view == EngineView::Running,
            docker_can_start: view == EngineView::Stopped,
            docker_busy: matches!(
                view,
                EngineView::SettingUp | EngineView::Starting | EngineView::Stopping
            ),
            status_text: i18n::engine_status_label(locale, view).to_owned(),
            desktop_on: self.desktop_on(),
            desktop_can_open: self.desktop_card().open_enabled,
        }
    }

    /// The tray's "Open desktop" entry: the same action as the card's button, when the card allows it.
    pub fn trigger_open_desktop(&mut self, ctx: &egui::Context) {
        if self.desktop_card().open_enabled {
            self.request_open_desktop(ctx);
        }
    }

    /// `display` is the engine's display window from its status, `None` when there is none.
    pub fn tick(&mut self, ctx: &egui::Context, live_running: bool, display: Option<ipc::DisplayStatus>) -> bool {
        let l = i18n::locale_ctx(ctx);
        let reload = self.poll_jobs(l);
        if !self.jobs.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        let now = Instant::now();
        if self.start_grace_until.is_some_and(|until| now >= until) {
            self.start_grace_until = None;
        }
        self.vm_running = live_running || self.start_grace_until.is_some();
        self.display = display;
        self.desktop_wanted.store(self.desktop_on(), Ordering::Release);
        self.desktop_ime.store(self.desktop_ime_on(), Ordering::Release);

        if !self.vm_running {
            self.watch = None;
        } else if self.watch.is_none()
            && let Some(port) = self.api_port()
        {
            self.watch = ContainerWatch::spawn(
                ctx.clone(),
                port,
                Arc::clone(&self.desktop_wanted),
                Arc::clone(&self.desktop_ime),
            );
        }

        self.run_deferred_apps(ctx);
        let port = if self.engine_ready() { self.api_port() } else { None };
        let engine = self.engine_name();
        self.apps.tick(ctx, port, &engine);

        if matches!(self.view(), EngineView::SettingUp | EngineView::SetupFailed)
            && self.tail_read_at.is_none_or(|t| now.duration_since(t) >= TAIL_INTERVAL)
        {
            self.tail_read_at = Some(now);
            let log = fs::read_to_string(self.setup_dir().join(docker::PROVISION_LOG)).unwrap_or_default();
            self.provision_tail = last_lines(&strip_terminal_codes(&log), TAIL_LINES);
        }
        reload
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let view = self.view();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if let Some((ok, text)) = self.notice.clone() {
                notice_line(ui, ok, &text);
                ui.add_space(6.0);
            }
            match view {
                EngineView::NotSetUp => self.show_welcome(ui, &ctx),
                EngineView::SettingUp | EngineView::SetupFailed => self.show_setup(ui, &ctx, view),
                _ => self.show_engine(ui, &ctx, view),
            }
        });
        self.remove_window(&ctx);
        let requests =
            self.apps.show_window(&ctx, self.engine_ready(), self.vm_running || self.work() == Some(Work::Start));
        self.handle_apps(&ctx, requests);
    }

    // ----- state -------------------------------------------------------------------------

    fn view(&self) -> EngineView {
        state::engine_view(ViewInputs {
            has_engine: self.engine.is_some(),
            provisioned: self.provisioned,
            vm_running: self.vm_running,
            work: self.work(),
            setup_failed: self.setup.failed.is_some(),
        })
    }

    fn engine_ready(&self) -> bool {
        self.vm_running && self.work().is_none() && matches!(self.watch_snapshot_clone().1, Some(Ok(_)))
    }

    fn work(&self) -> Option<Work> {
        self.jobs.iter().find_map(|job| match job.kind {
            JobKind::Work(work) => Some(work),
            _ => None,
        })
    }

    fn work_elapsed(&self, work: Work) -> Option<Duration> {
        self.jobs
            .iter()
            .find(|job| job.kind == JobKind::Work(work))
            .map(|job| job.started.elapsed())
    }

    fn api_port(&self) -> Option<u16> {
        self.engine.as_ref().and_then(|e| e.def.docker.as_ref()).map(|d| d.api_port)
    }

    fn setup_dir(&self) -> PathBuf {
        self.engine
            .as_ref()
            .map_or_else(|| self.vms_dir.join(DEFAULT_VM_NAME), |e| e.dir.clone())
    }

    fn watch_snapshot_clone(&self) -> (Option<String>, Option<Result<Vec<ContainerSummary>, String>>) {
        self.watch
            .as_ref()
            .and_then(|w| w.snapshot.lock().ok().map(|s| (s.version.clone(), s.containers.clone())))
            .unwrap_or((None, None))
    }

    fn desktop_snapshot(&self) -> Option<DesktopStatus> {
        self.watch
            .as_ref()
            .and_then(|w| w.snapshot.lock().ok().and_then(|s| s.desktop.clone()))
    }

    /// The desktop setting in the engine's `vm.toml`, as last loaded.
    fn desktop_on(&self) -> bool {
        self.engine.as_ref().and_then(|e| e.def.docker.as_ref()).is_some_and(|d| d.desktop)
    }

    fn desktop_x11(&self) -> bool {
        self.engine.as_ref().and_then(|e| e.def.docker.as_ref()).is_some_and(|d| d.desktop_x11)
    }

    /// The clipboard sync setting. The default is on, as it is in `[docker]` when the key is missing.
    fn desktop_clipboard(&self) -> bool {
        self.docker_settings().is_none_or(|d| d.clipboard_sync)
    }

    /// The engine's `[docker]` settings, as last loaded.
    fn docker_settings(&self) -> Option<DockerSettings> {
        self.engine.as_ref().and_then(|e| e.def.docker.clone())
    }

    /// The keyboard setting: `auto` or an xkb name.
    fn desktop_layout(&self) -> String {
        self.docker_settings().map_or_else(|| "auto".to_owned(), |d| d.xkb_layout)
    }

    fn desktop_ime_on(&self) -> bool {
        self.docker_settings().is_some_and(|d| d.ime)
    }

    /// The desktop's sound setting (`[docker] audio`).
    fn desktop_audio_on(&self) -> bool {
        self.docker_settings().is_some_and(|d| d.audio)
    }

    /// Whether the engine's VM has its audio device, as its `vm.toml` says. The next boot reads it.
    fn engine_sound(&self) -> bool {
        self.engine.as_ref().is_some_and(|e| e.def.audio)
    }

    fn desktop_terminal(&self) -> String {
        self.docker_settings().map_or_else(|| TERMINAL_CONSOLE.to_owned(), |d| d.terminal)
    }

    /// The engine VM's RAM in MiB, as last loaded.
    fn engine_ram_mib(&self) -> Option<u64> {
        self.engine.as_ref().map(|e| e.def.ram_mib)
    }

    fn desktop_busy(&self) -> bool {
        self.jobs.iter().any(|job| matches!(job.kind, JobKind::Desktop(_)))
    }

    /// Whether the card must not start anything else: an engine start or stop, or a desktop task, is running.
    fn card_busy(&self) -> bool {
        self.work().is_some() || self.desktop_busy()
    }

    fn desktop_card(&self) -> desktop_ui_state::CardModel {
        desktop_ui_state::card_model(
            self.view(),
            self.desktop_on(),
            self.desktop_snapshot().as_ref(),
            self.display,
            self.card_busy(),
        )
    }

    // ----- background jobs ---------------------------------------------------------------

    fn poll_jobs(&mut self, l: Locale) -> bool {
        let mut reload = false;
        for job in std::mem::take(&mut self.jobs) {
            let mut outcome = None;
            loop {
                match job.rx.try_recv() {
                    Ok(JobEvent::Progress(event)) => self.on_progress(&job.kind, &event),
                    Ok(JobEvent::Done(result)) => {
                        outcome = Some(result);
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        outcome = Some(Err(l
                            .pick("the background task stopped unexpectedly", "背景作業意外中止")
                            .to_owned()));
                        break;
                    }
                }
            }
            match outcome {
                Some(result) => reload |= self.on_finished(&job.kind, result, l),
                None => self.jobs.push(job),
            }
        }
        reload
    }

    fn on_progress(&mut self, kind: &JobKind, event: &DockerProgress) {
        match kind {
            JobKind::Work(Work::Setup) => self.setup.apply(event),
            JobKind::Work(_) => {
                if let DockerProgress::Info(line) | DockerProgress::Log(line) = event {
                    self.activity = Some(line.clone());
                }
            }
            JobKind::Desktop(_) => {
                if let DockerProgress::Info(line) | DockerProgress::Log(line) = event {
                    self.desktop_activity = Some(line.clone());
                }
            }
            JobKind::Container { .. } | JobKind::SetDefaultContext => {}
        }
    }

    fn on_finished(&mut self, kind: &JobKind, result: Result<String, String>, l: Locale) -> bool {
        match (kind, result) {
            (JobKind::Work(Work::Setup), Ok(_)) => {
                self.just_set_up = true;
                self.start_after_setup = true;
                self.details_open = false;
                self.notice =
                    Some((true, l.pick("Docker is set up. Starting it now…", "Docker 已完成設定，正在啟動…").to_owned()));
                true
            }
            (JobKind::Work(Work::Setup), Err(reason)) => {
                self.setup.fail(reason);
                self.details_open = true;
                true
            }
            (JobKind::Work(Work::Start), Ok(_)) => {
                self.activity = None;
                self.start_grace_until = Some(Instant::now() + START_GRACE);
                self.notice = Some((true, l.pick("Docker engine is running.", "Docker 引擎正在執行。").to_owned()));
                false
            }
            (JobKind::Work(Work::Start), Err(e)) => {
                self.activity = None;
                self.apps.fail_deferred(&e, l);
                self.notice = Some((false, e));
                false
            }
            (JobKind::Work(Work::Stop), Ok(_)) => {
                self.activity = None;
                self.start_grace_until = None;
                self.notice = Some((true, l.pick("Docker engine stopped.", "Docker 引擎已停止。").to_owned()));
                false
            }
            (JobKind::Work(Work::Stop), Err(e)) => {
                self.activity = None;
                self.notice = Some((false, e));
                false
            }
            (JobKind::Container { .. }, Ok(message)) => {
                self.notice = Some((true, message));
                false
            }
            (JobKind::Container { .. }, Err(e)) => {
                self.notice = Some((false, e));
                false
            }
            (JobKind::SetDefaultContext, Ok(message)) => {
                self.context_notice = Some((true, message));
                false
            }
            (JobKind::SetDefaultContext, Err(e)) => {
                self.context_notice = Some((false, e));
                false
            }
            (JobKind::Desktop(task), result) => {
                self.desktop_activity = None;
                self.desktop_notice = Some(match result {
                    Ok(message) => (true, message),
                    Err(e) => (false, e),
                });
                // Enable and Disable change vm.toml's desktop setting or the container; reload the VMs.
                matches!(task, DesktopTask::Enable | DesktopTask::Disable)
            }
        }
    }

    fn spawn<F>(&mut self, ctx: &egui::Context, kind: JobKind, work: F)
    where
        F: FnOnce(&mut dyn FnMut(DockerProgress)) -> Result<String, String> + Send + 'static,
    {
        match spawn_job(ctx, kind.clone(), work) {
            Ok(job) => self.jobs.push(job),
            Err(e) => self.notice = Some((false, e)),
        }
    }

    // ----- actions -----------------------------------------------------------------------

    fn request_setup(&mut self, ctx: &egui::Context) {
        self.setup_error = None;
        self.notice = None;
        if let Err(e) = docker::check_api_port(self.form.api_port) {
            self.setup_error = Some(e);
            return;
        }
        let force = match docker::setup_replaces_existing(&self.vms_dir) {
            Ok(force) => force,
            Err(e) => {
                self.setup_error = Some(e);
                return;
            }
        };
        let opts = self.form.to_opts(force);
        let vms_dir = self.vms_dir.clone();
        self.setup = SetupTracker::default();
        self.details_open = false;
        self.just_set_up = false;
        self.provision_tail.clear();
        self.spawn(ctx, JobKind::Work(Work::Setup), move |progress| {
            docker::create_engine_in(&vms_dir, &opts, progress).map(|_| "Docker engine set up.".to_owned())
        });
    }

    fn request_start(&mut self, ctx: &egui::Context) {
        let Some(engine) = self.engine.clone() else { return };
        let l = i18n::locale_ctx(ctx);
        if self.desktop_busy() {
            // A desktop task may be starting the engine right now; a second start would race it.
            self.desktop_notice = Some((false, i18n::desktop_busy_text(l).to_owned()));
            return;
        }
        self.start_error = None;
        self.notice = None;
        self.just_set_up = false;
        if !self.vm_running {
            let port = engine.def.docker.as_ref().map_or(docker::DEFAULT_API_PORT, |d| d.api_port);
            if let Err(e) = docker::check_api_port(port) {
                self.apps.fail_deferred(&e, l);
                self.start_error = Some(e);
                return;
            }
        }
        self.spawn(ctx, JobKind::Work(Work::Start), move |progress| {
            docker::start_engine(&engine, progress).map(|version| format!("Docker {version}"))
        });
    }

    fn request_stop(&mut self, ctx: &egui::Context) {
        let Some(engine) = self.engine.clone() else { return };
        if self.desktop_busy() {
            // Stopping now would cut a desktop start short.
            let l = i18n::locale_ctx(ctx);
            self.desktop_notice = Some((false, i18n::desktop_busy_text(l).to_owned()));
            return;
        }
        self.notice = None;
        self.spawn(ctx, JobKind::Work(Work::Stop), move |progress| {
            docker::stop_engine(&engine, progress).map(|()| "Docker engine stopped.".to_owned())
        });
    }

    fn request_container(&mut self, ctx: &egui::Context, id: String, name: String, action: ContainerAction) {
        let Some(port) = self.api_port() else { return };
        let l = i18n::locale_ctx(ctx);
        self.notice = None;
        let message = match (l, action) {
            (Locale::EnUs, ContainerAction::Start) => format!("Started '{name}'."),
            (Locale::EnUs, ContainerAction::Stop) => format!("Stopped '{name}'."),
            (Locale::EnUs, ContainerAction::Restart) => format!("Restarted '{name}'."),
            (Locale::EnUs, ContainerAction::Remove) => format!("Removed '{name}'."),
            (Locale::ZhTw, ContainerAction::Start) => format!("已啟動「{name}」。"),
            (Locale::ZhTw, ContainerAction::Stop) => format!("已停止「{name}」。"),
            (Locale::ZhTw, ContainerAction::Restart) => format!("已重新啟動「{name}」。"),
            (Locale::ZhTw, ContainerAction::Remove) => format!("已移除「{name}」。"),
        };
        let job_id = id.clone();
        self.spawn(ctx, JobKind::Container { id: job_id, action }, move |_| {
            api::container_action(port, &id, action).map(|()| message)
        });
    }

    fn request_remove(&mut self, ctx: &egui::Context, remove: PendingRemove) {
        if !remove.delete_data {
            return self.request_container(ctx, remove.id, remove.name, ContainerAction::Remove);
        }
        let Some(port) = self.api_port() else { return };
        let l = i18n::locale_ctx(ctx);
        self.notice = None;
        let kind = JobKind::Container { id: remove.id.clone(), action: ContainerAction::Remove };
        self.spawn(ctx, kind, move |_| {
            let name = &remove.name;
            api::container_action(port, &remove.id, ContainerAction::Remove)?;
            for volume in &remove.volumes {
                api::remove_volume(port, volume).map_err(|e| match l {
                    Locale::EnUs => format!("Removed '{name}', but its saved data '{volume}' is still there: {e}"),
                    Locale::ZhTw => format!("已移除「{name}」，但保存資料「{volume}」未能刪除：{e}"),
                })?;
            }
            Ok(match l {
                Locale::EnUs => format!("Removed '{name}' and its saved data."),
                Locale::ZhTw => format!("已移除「{name}」及其保存資料。"),
            })
        });
    }

    fn request_default_context(&mut self, ctx: &egui::Context) {
        let Some(port) = self.api_port() else { return };
        let l = i18n::locale_ctx(ctx);
        self.context_notice = None;
        self.spawn(ctx, JobKind::SetDefaultContext, move |_| set_default_context(port, l));
    }

    fn engine_name(&self) -> String {
        self.engine
            .as_ref()
            .and_then(|e| e.dir.file_name())
            .map_or_else(|| DEFAULT_VM_NAME.to_owned(), |name| name.to_string_lossy().into_owned())
    }

    fn handle_apps(&mut self, ctx: &egui::Context, requests: Vec<AppsRequest>) {
        for request in requests {
            match request {
                AppsRequest::ContainerAction { id, name, action } => self.request_container(ctx, id, name, action),
                AppsRequest::AskRemove { id, name, volumes } => {
                    self.pending_remove = Some(PendingRemove { id, name, volumes, delete_data: false });
                }
                other => self.apps_dispatch(ctx, other),
            }
        }
    }

    fn apps_dispatch(&mut self, ctx: &egui::Context, request: AppsRequest) {
        match self.api_port() {
            Some(port) if self.engine_ready() => {
                let engine = self.engine_name();
                if let Some(rest) = self.apps.dispatch(ctx, port, &engine, request) {
                    self.handle_apps(ctx, vec![rest]);
                }
            }
            _ => {
                self.apps.defer(request);
                self.run_deferred_apps(ctx);
            }
        }
    }

    fn run_deferred_apps(&mut self, ctx: &egui::Context) {
        if !self.apps.has_deferred() {
            return;
        }
        let l = i18n::locale_ctx(ctx);
        if self.vm_running {
            if self.engine_ready() && self.api_port().is_some() {
                for request in self.apps.take_deferred() {
                    self.apps_dispatch(ctx, request);
                }
            }
        } else if let Some(error) = self.start_error.clone() {
            self.apps.fail_deferred(&error, l);
        } else if self.work().is_none() && !self.desktop_busy() && self.provisioned && self.engine.is_some() {
            self.request_start(ctx);
        }
    }

    /// Open the desktop window. Starts the engine first when it is stopped (`open_desktop` does that).
    fn request_open_desktop(&mut self, ctx: &egui::Context) {
        let Some(engine) = self.engine.clone() else { return };
        let l = i18n::locale_ctx(ctx);
        self.desktop_notice = None;
        if !self.vm_running {
            let port = engine.def.docker.as_ref().map_or(docker::DEFAULT_API_PORT, |d| d.api_port);
            if let Err(e) = docker::check_api_port(port) {
                self.desktop_notice = Some((false, e));
                return;
            }
        }
        self.spawn(ctx, JobKind::Desktop(DesktopTask::Open), move |progress| {
            docker::open_desktop(&engine, progress).map(|()| i18n::desktop_opened(l).to_owned())
        });
    }

    /// Save the desktop checkbox. With the engine answering, also make the container match it, in a job.
    fn set_desktop_on(&mut self, ctx: &egui::Context, on: bool) {
        let l = i18n::locale_ctx(ctx);
        self.desktop_notice = None;
        let Some(engine) = self.engine.as_mut() else { return };
        if let Err(e) = docker::set_desktop(engine, on) {
            self.desktop_notice = Some((false, e));
            return;
        }
        if let Some(settings) = engine.def.docker.as_mut() {
            settings.desktop = on;
        }
        let answering = self.engine_ready();
        match desktop_ui_state::toggle_step(on, answering) {
            ToggleStep::Save => {
                let text = if on { i18n::desktop_turned_on_later(l) } else { i18n::desktop_turned_off(l) };
                self.desktop_notice = Some((true, text.to_owned()));
            }
            ToggleStep::SaveAndEnsure => {
                let Some(port) = self.api_port() else { return };
                let Some(settings) = self.docker_settings() else { return };
                let vm_audio = self.engine_sound();
                self.spawn(ctx, JobKind::Desktop(DesktopTask::Enable), move |progress| {
                    desktop::ensure_desktop(port, &DesktopSetup::from_settings(&settings, vm_audio), progress)?;
                    // The dock is a bonus: without its binary or image the desktop is still ready.
                    if let Err(e) = crate::docker::dock::ensure_dock(port, settings.ime, settings.agent_port, progress) {
                        progress(DockerProgress::Log(format!("warning: the dock did not start: {e}")));
                    }
                    Ok(i18n::desktop_on_and_ready(l).to_owned())
                });
            }
            ToggleStep::SaveAndRemove => {
                let Some(port) = self.api_port() else { return };
                self.spawn(ctx, JobKind::Desktop(DesktopTask::Disable), move |_| {
                    desktop::remove_desktop(port).map(|()| i18n::desktop_turned_off(l).to_owned())
                });
            }
        }
    }

    /// Save the keyboard dropdown. The desktop takes it the next time it starts.
    fn set_desktop_layout(&mut self, l: Locale, layout: String) {
        self.desktop_notice = None;
        let Some(engine) = self.engine.as_mut() else { return };
        match docker::set_desktop_layout(engine, &layout) {
            Ok(()) => {
                if let Some(settings) = engine.def.docker.as_mut() {
                    settings.xkb_layout = layout;
                    settings.xkb_variant.clear();
                }
                self.desktop_notice = Some((true, i18n::desktop_layout_saved(l).to_owned()));
            }
            Err(e) => self.desktop_notice = Some((false, e)),
        }
    }

    /// Save the Chinese input checkbox. The desktop image changes with it, so a running desktop restarts now, in
    /// a job, and a stopped one takes it at its next start.
    fn set_desktop_ime(&mut self, ctx: &egui::Context, on: bool) {
        let l = i18n::locale_ctx(ctx);
        self.desktop_notice = None;
        let saved = match self.engine.as_mut() {
            Some(engine) => docker::set_desktop_ime(engine, on).map(|()| {
                if let Some(settings) = engine.def.docker.as_mut() {
                    settings.ime = on;
                }
            }),
            None => return,
        };
        if let Err(e) = saved {
            self.desktop_notice = Some((false, e));
            return;
        }
        if let (true, true, Some(port), Some(settings)) =
            (self.desktop_on(), self.engine_ready(), self.api_port(), self.docker_settings())
        {
            let vm_audio = self.engine_sound();
            self.spawn(ctx, JobKind::Desktop(DesktopTask::Enable), move |progress| {
                desktop::ensure_desktop(port, &DesktopSetup::from_settings(&settings, vm_audio), progress)?;
                if let Err(e) = crate::docker::dock::ensure_dock(port, settings.ime, settings.agent_port, progress) {
                    progress(DockerProgress::Log(format!("warning: the dock did not start: {e}")));
                }
                Ok(i18n::desktop_on_and_ready(l).to_owned())
            });
            return;
        }
        self.desktop_notice = Some((true, i18n::desktop_ime_saved(l).to_owned()));
    }

    /// Save which terminal the Terminal buttons open.
    fn set_desktop_terminal(&mut self, l: Locale, terminal: String) {
        self.desktop_notice = None;
        let Some(engine) = self.engine.as_mut() else { return };
        match docker::set_terminal(engine, &terminal) {
            Ok(()) => {
                if let Some(settings) = engine.def.docker.as_mut() {
                    settings.terminal = terminal;
                }
                self.desktop_notice = Some((true, i18n::desktop_terminal_saved(l).to_owned()));
            }
            Err(e) => self.desktop_notice = Some((false, e)),
        }
    }

    /// The "Set to 6 GiB" button: write the engine's RAM to `vm.toml`. The engine uses it after its next restart,
    /// which this does not do.
    fn set_engine_ram(&mut self, l: Locale, ram_mib: u64) {
        self.desktop_notice = None;
        let Some(engine) = self.engine.as_mut() else { return };
        match docker::set_engine_ram(engine, ram_mib) {
            Ok(()) => {
                engine.def.ram_mib = ram_mib;
                self.desktop_notice = Some((true, i18n::desktop_ram_saved(l).to_owned()));
            }
            Err(e) => self.desktop_notice = Some((false, e)),
        }
    }

    /// Save the X11 checkbox. The container picks it up the next time the desktop starts.
    /// Save the sound checkbox. A running desktop is brought up to date now (it is recreated only if its device changed, so
    /// turning sound off takes effect at once). Turning it on needs the engine's next boot when its VM has no audio yet, and
    /// the notice says so.
    fn set_desktop_audio(&mut self, ctx: &egui::Context, on: bool) {
        let l = i18n::locale_ctx(ctx);
        self.desktop_notice = None;
        let saved = match self.engine.as_mut() {
            Some(engine) => docker::set_desktop_audio(engine, on).map(|()| {
                if let Some(settings) = engine.def.docker.as_mut() {
                    settings.audio = on;
                }
            }),
            None => return,
        };
        if let Err(e) = saved {
            self.desktop_notice = Some((false, e));
            return;
        }
        // Sound on, while the engine's VM was booted without audio: only its next boot has the device.
        if on && self.desktop_on() && !self.engine_sound() {
            self.desktop_notice = Some((true, i18n::desktop_audio_restart(l).to_owned()));
            return;
        }
        if let (true, true, Some(port), Some(settings)) =
            (self.desktop_on(), self.engine_ready(), self.api_port(), self.docker_settings())
        {
            let vm_audio = self.engine_sound();
            self.spawn(ctx, JobKind::Desktop(DesktopTask::Enable), move |progress| {
                desktop::ensure_desktop(port, &DesktopSetup::from_settings(&settings, vm_audio), progress)?;
                Ok(i18n::desktop_on_and_ready(l).to_owned())
            });
            return;
        }
        self.desktop_notice = Some((true, i18n::desktop_audio_saved(l).to_owned()));
    }

    fn set_desktop_x11(&mut self, l: Locale, on: bool) {
        self.desktop_notice = None;
        let Some(engine) = self.engine.as_mut() else { return };
        match docker::set_desktop_x11(engine, on) {
            Ok(()) => {
                if let Some(settings) = engine.def.docker.as_mut() {
                    settings.desktop_x11 = on;
                }
                self.desktop_notice = Some((true, i18n::desktop_x11_saved(l).to_owned()));
            }
            Err(e) => self.desktop_notice = Some((false, e)),
        }
    }

    /// Save the clipboard sync checkbox. The VM process picks it up within a few seconds, while the window is open.
    fn set_desktop_clipboard(&mut self, l: Locale, on: bool) {
        self.desktop_notice = None;
        let Some(engine) = self.engine.as_mut() else { return };
        match docker::set_desktop_clipboard(engine, on) {
            Ok(()) => {
                if let Some(settings) = engine.def.docker.as_mut() {
                    settings.clipboard_sync = on;
                }
                self.desktop_notice = Some((true, i18n::desktop_clipboard_saved(l).to_owned()));
            }
            Err(e) => self.desktop_notice = Some((false, e)),
        }
    }

    fn set_autostart(&mut self, enabled: bool, l: Locale) {
        self.start_docker_on_open = enabled;
        // Reload before saving so theme/locale updated by the manager are preserved.
        let mut settings = ManagerSettings::load(&self.settings_path);
        settings.start_docker_on_open = enabled;
        if let Err(e) = settings.save(&self.settings_path) {
            let msg = match l {
                Locale::EnUs => format!("Could not save the setting: {e}"),
                Locale::ZhTw => format!("無法儲存設定：{e}"),
            };
            self.notice = Some((false, msg));
        }
    }

    // ----- views -------------------------------------------------------------------------

    fn show_welcome(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        ui.add_space(20.0);
        ui.vertical_centered(|ui| {
            icons::inline(ui, Icon::Container, 56.0, pal.accent);
            ui.add_space(8.0);
            ui.heading(l.pick("Run containers with Docker", "使用 Docker 執行容器"));
            ui.add_space(4.0);
            ui.label(
                RichText::new(l.pick(
                    "MyVM runs a small Linux VM with the Docker engine, so docker commands on Windows just work.",
                    "MyVM 會執行內建 Docker 引擎的輕量 Linux 虛擬機，讓 Windows 上的 docker 指令與一鍵應用隨開即用。",
                ))
                .color(pal.secondary),
            );
            ui.add_space(14.0);
            let setup = egui::Button::new(
                RichText::new(l.pick("Set up Docker", "設定 Docker")).size(17.0).strong().color(pal.on_accent),
            )
            .fill(pal.accent)
            .min_size(egui::vec2(170.0, 40.0));
            if ui.add(setup).clicked() {
                self.request_setup(ctx);
            }
            if let Some(err) = &self.setup_error {
                ui.add_space(8.0);
                ui.colored_label(pal.red, err);
            }
            ui.add_space(20.0);
        });
        egui::CollapsingHeader::new(l.pick("Advanced", "進階設定")).default_open(false).show(ui, |ui| {
            egui::Grid::new("docker_setup_form").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                ui.label(l.pick("Disk size", "磁碟大小"));
                ui.add(egui::DragValue::new(&mut self.form.disk_gib).range(8..=256).suffix(" GiB"));
                ui.end_row();
                ui.label(l.pick("Memory", "記憶體"));
                ui.add(egui::DragValue::new(&mut self.form.ram_gib).range(1..=16).suffix(" GiB"));
                ui.end_row();
                ui.label(l.pick("CPUs", "CPU 核心數"));
                ui.add(egui::DragValue::new(&mut self.form.vcpus).range(1..=16));
                ui.end_row();
                ui.label(l.pick("API port", "API 連接埠"));
                ui.add(egui::DragValue::new(&mut self.form.api_port).range(1..=65535));
                ui.end_row();
            });
            ui.label(
                RichText::new(l.pick(
                    "The Docker API is reached at 127.0.0.1 on this port. Docker Desktop also uses 2375 by default.",
                    "Docker API 會透過 127.0.0.1 的此連接埠提供服務（Docker Desktop 預設也使用 2375）。",
                ))
                .small()
                .color(pal.secondary),
            );
        });
    }

    fn show_setup(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, view: EngineView) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        ui.horizontal(|ui| {
            icons::dot(ui, view_color(view, pal));
            let title = if view == EngineView::SetupFailed {
                l.pick("Docker engine — Setup failed", "Docker 引擎 — 設定失敗")
            } else {
                l.pick("Docker engine — Setting up", "Docker 引擎 — 設定中")
            };
            ui.heading(title);
        });
        ui.add_space(8.0);

        if let Some(reason) = self.setup.failed.clone() {
            let first = reason.lines().next().unwrap_or_else(|| l.pick("Setup did not finish.", "設定未能完成。"));
            notice_line(ui, false, first);
            ui.add_space(4.0);
            if icons::icon_button(ui, Icon::Reset, l.pick("Try again", "重試"), pal.accent).clicked() {
                self.request_setup(ctx);
            }
            if let Some(err) = &self.setup_error {
                ui.colored_label(pal.red, err);
            }
            ui.add_space(8.0);
        }

        self.stepper(ui, self.setup.steps(), self.work_elapsed(Work::Setup));
        ui.add_space(8.0);
        ui.add(egui::ProgressBar::new(self.setup.fraction()).show_percentage().desired_width(420.0));
        ui.add_space(6.0);

        let label = if self.details_open {
            l.pick("Hide details", "隱藏詳細資訊")
        } else {
            l.pick("Show details", "顯示詳細資訊")
        };
        if ui.small_button(label).clicked() {
            self.details_open = !self.details_open;
        }
        if self.details_open {
            self.log_view(ui);
        }
    }

    fn stepper(&self, ui: &mut egui::Ui, steps: [StepState; 4], elapsed: Option<Duration>) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        for (i, state) in steps.into_iter().enumerate() {
            let label = i18n::setup_step_label(l, i);
            ui.horizontal(|ui| {
                match state {
                    StepState::Done => {
                        icons::inline(ui, Icon::Check, 16.0, pal.green);
                    }
                    StepState::Failed => {
                        icons::inline(ui, Icon::Close, 16.0, pal.red);
                    }
                    StepState::Active => {
                        ui.add(egui::Spinner::new().size(16.0));
                    }
                    StepState::Pending => {
                        icons::status_dot(ui, false);
                    }
                }
                let caption = match state {
                    StepState::Active => RichText::new(format!("{}. {label}", i + 1)).strong(),
                    StepState::Pending => RichText::new(format!("{}. {label}", i + 1)).color(pal.muted),
                    _ => RichText::new(format!("{}. {label}", i + 1)),
                };
                ui.label(caption);
                if let Some(detail) = self.step_detail(i, state, elapsed, l) {
                    ui.label(RichText::new(detail).color(pal.secondary));
                }
            });
        }
    }

    fn step_detail(&self, index: usize, state: StepState, elapsed: Option<Duration>, l: Locale) -> Option<String> {
        if state != StepState::Active {
            return None;
        }
        match (index, self.setup.download, elapsed) {
            (0, Some((done, Some(total))), _) if total > 0 => Some(format!(
                "{}%  ({})",
                done * 100 / total,
                i18n::size_progress(l, done, total)
            )),
            (0, Some((done, None)), _) => Some(format!("{} MiB", done >> 20)),
            (2, _, Some(elapsed)) => Some(match l {
                Locale::EnUs => format!("about 1–2 minutes · {}s", elapsed.as_secs()),
                Locale::ZhTw => format!("約需 1–2 分鐘 · {} 秒", elapsed.as_secs()),
            }),
            _ => None,
        }
    }

    fn log_view(&self, ui: &mut egui::Ui) {
        let l = i18n::locale(ui);
        let mut text = self.setup.lines.join("\n");
        match &self.setup.failed {
            Some(reason) => {
                text.push_str("\n\n");
                text.push_str(reason);
            }
            None if !self.provision_tail.is_empty() => {
                text.push_str("\n\n--- provision.log ---\n");
                text.push_str(&self.provision_tail);
            }
            None => {}
        }
        if text.trim().is_empty() {
            text = l.pick("No output yet.", "尚無輸出。").to_owned();
        }
        egui::Frame::group(ui.style()).show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("docker_setup_log")
                .max_height(200.0)
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    ui.label(RichText::new(text).monospace().small());
                });
        });
    }

    fn show_engine(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, view: EngineView) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        if self.start_after_setup && view == EngineView::Stopped {
            self.start_after_setup = false;
            self.request_start(ctx);
        }
        let version = self.watch_snapshot_clone().0;
        ui.horizontal(|ui| {
            icons::dot(ui, view_color(view, pal));
            ui.heading(i18n::engine_header_title(l, view, version.as_deref()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if view == EngineView::Stopped {
                    let start = egui::Button::new(
                        RichText::new(l.pick("Start", "啟動")).size(16.0).strong().color(pal.on_green),
                    )
                    .fill(pal.green)
                    .min_size(egui::vec2(110.0, 36.0));
                    if ui.add(start).clicked() {
                        self.request_start(ctx);
                    }
                }
                if view == EngineView::Running
                    && icons::icon_button(ui, Icon::Stop, l.pick("Stop", "停止"), pal.red).clicked()
                {
                    self.request_stop(ctx);
                }
            });
        });
        ui.add_space(8.0);
        self.show_desktop_card(ui, ctx);
        ui.add_space(10.0);

        match view {
            EngineView::Stopped => {
                if self.just_set_up {
                    self.stepper(
                        ui,
                        SetupTracker { stage: Some(docker::Stage::Ready), ..Default::default() }.steps(),
                        None,
                    );
                    ui.add_space(6.0);
                    ui.label(l.pick("Press Start to run it.", "請按下「啟動」開始執行。"));
                } else {
                    ui.label(
                        RichText::new(l.pick(
                            "The engine is stopped. Press Start to run containers.",
                            "引擎已停止。請按下「啟動」或直接執行容器。",
                        ))
                        .color(pal.secondary),
                    );
                }
                if let Some(err) = &self.start_error {
                    ui.add_space(6.0);
                    ui.colored_label(pal.red, err);
                }
                ui.add_space(10.0);
                if docker_apps_ui::run_button(ui) {
                    self.apps.open_window();
                    if self.work().is_none() {
                        self.request_start(ctx);
                    }
                }
            }
            EngineView::Starting | EngineView::Stopping => {
                let (work, text) = if view == EngineView::Starting {
                    (
                        Work::Start,
                        l.pick("Starting the engine. This usually takes about 30 seconds.", "正在啟動引擎，通常約需 30 秒。"),
                    )
                } else {
                    (Work::Stop, l.pick("Shutting the engine down cleanly.", "正在安全關閉引擎。"))
                };
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new());
                    let secs = self.work_elapsed(work).map_or(0, |d| d.as_secs());
                    let suffix = match l {
                        Locale::EnUs => format!("{secs}s"),
                        Locale::ZhTw => format!("{secs} 秒"),
                    };
                    ui.label(format!("{text}  {suffix}"));
                });
                if let Some(activity) = &self.activity {
                    ui.label(RichText::new(activity).color(pal.secondary));
                }
            }
            EngineView::Running => {
                if let Some(port) = self.api_port() {
                    self.show_connect(ui, ctx, port);
                    ui.add_space(12.0);
                    self.show_containers(ui, ctx);
                    ui.add_space(12.0);
                    let requests = self.apps.show_images(ui, true);
                    self.handle_apps(ctx, requests);
                }
            }
            _ => {}
        }

        ui.add_space(14.0);
        ui.separator();
        let mut autostart = self.start_docker_on_open;
        if ui
            .checkbox(
                &mut autostart,
                l.pick("Start automatically when MyVM opens", "開啟 MyVM 時自動啟動 Docker"),
            )
            .changed()
        {
            self.set_autostart(autostart, l);
        }
        let mut ask_on_close = self.ask_on_close;
        if ui
            .checkbox(
                &mut ask_on_close,
                l.pick(
                    "Ask before closing while Docker is running",
                    "Docker 執行中關閉視窗時先詢問",
                ),
            )
            .changed()
        {
            self.set_close_preferences(ask_on_close, self.close_action, l);
        }
        if !self.ask_on_close {
            ui.horizontal(|ui| {
                ui.add_space(20.0);
                ui.label(
                    RichText::new(l.pick("When closing:", "關閉時動作：")).small().color(pal.secondary),
                );
                let mut action = self.close_action;
                let mut changed = false;
                if ui
                    .selectable_label(
                        action == CloseAction::MinimizeToTray,
                        l.pick("Minimize to tray", "縮小至系統匣"),
                    )
                    .clicked()
                {
                    action = CloseAction::MinimizeToTray;
                    changed = true;
                }
                if ui
                    .selectable_label(
                        action == CloseAction::StopAndQuit,
                        l.pick("Stop Docker & quit", "停止 Docker 並結束"),
                    )
                    .clicked()
                {
                    action = CloseAction::StopAndQuit;
                    changed = true;
                }
                if changed {
                    self.set_close_preferences(false, action, l);
                }
            });
        }
        self.show_footer(ui);
    }

    /// The Desktop card: status, the "Open desktop" button, the desktop settings (keyboard, Chinese input,
    /// terminal, X11), and the engine RAM hint. Drawn only for an engine that is set up (see `show_engine`).
    fn show_desktop_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        let model = self.desktop_card();
        let busy = self.card_busy();
        let activity = self.desktop_activity.clone();
        let notice = self.desktop_notice.clone();
        let desktop_on = self.desktop_on();
        let ram_mib = self.engine_ram_mib();
        let mut turn_on = desktop_on;
        let mut x11 = self.desktop_x11();
        let mut clipboard = self.desktop_clipboard();
        let before_layout = self.desktop_layout();
        let mut layout = before_layout.clone();
        let mut ime = self.desktop_ime_on();
        let mut audio = self.desktop_audio_on();
        let before_terminal = self.desktop_terminal();
        let mut terminal = before_terminal.clone();
        let mut open_clicked = false;
        let mut ram_clicked = false;

        let (turn_changed, x11_changed, clipboard_changed, ime_changed, audio_changed) = egui::Frame::group(ui.style())
            .show(ui, |ui| {
                icons::section_header(ui, Icon::Monitor, i18n::desktop_card_title(l));
                let status_color = match model.status {
                    CardStatus::Failed(_) => pal.red,
                    CardStatus::Ready | CardStatus::WindowOpen => pal.green,
                    CardStatus::Off => pal.muted,
                    _ => pal.secondary,
                };
                ui.label(RichText::new(i18n::desktop_status_line(l, &model.status)).color(status_color));
                if let Some(hint) = model.hint {
                    ui.label(RichText::new(i18n::desktop_hint(l, hint)).small().color(pal.amber));
                }
                if let Some(activity) = &activity {
                    ui.label(RichText::new(activity).small().color(pal.secondary));
                }
                if let Some((ok, text)) = &notice {
                    notice_line(ui, *ok, text);
                }
                if desktop_on && ram_mib.is_some_and(|ram| desktop::ram_below_recommendation(ram, true)) {
                    let ram = ram_mib.unwrap_or_default();
                    ui.label(RichText::new(i18n::desktop_ram_hint(l, ram)).small().color(pal.amber));
                    if ui
                        .add_enabled(!busy, egui::Button::new(i18n::desktop_ram_button(l)))
                        .clicked()
                    {
                        ram_clicked = true;
                    }
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let label = i18n::desktop_open_label(l, model.open_label);
                    let enabled = model.open_enabled;
                    open_clicked = ui
                        .add_enabled_ui(enabled, |ui| icons::icon_button(ui, Icon::Play, label, pal.accent).clicked())
                        .inner;
                });
                ui.add_space(4.0);
                ui.add_enabled_ui(!busy, |ui| {
                    let turn = ui.checkbox(&mut turn_on, i18n::desktop_turn_on_label(l)).changed();
                    let x11_changed = ui
                        .checkbox(&mut x11, i18n::desktop_x11_label(l))
                        .on_hover_text(i18n::desktop_x11_tooltip(l))
                        .changed();
                    let clipboard_changed = ui
                        .checkbox(&mut clipboard, i18n::desktop_clipboard_label(l))
                        .on_hover_text(i18n::desktop_clipboard_tooltip(l))
                        .changed();
                    ui.horizontal(|ui| {
                        ui.label(i18n::desktop_keyboard_label(l));
                        egui::ComboBox::from_id_salt("myvm-desktop-keyboard")
                            .selected_text(i18n::keyboard_layout_label(l, &layout))
                            .show_ui(ui, |ui| {
                                for code in keyboard::LAYOUTS {
                                    ui.selectable_value(&mut layout, code.to_owned(), i18n::keyboard_layout_label(l, code));
                                }
                            });
                    });
                    let ime_changed = ui
                        .checkbox(&mut ime, i18n::desktop_ime_label(l, desktop::IME_ADDON_MB))
                        .on_hover_text(i18n::desktop_ime_tooltip(l))
                        .changed();
                    let audio_changed = ui
                        .checkbox(&mut audio, i18n::desktop_audio_label(l))
                        .on_hover_text(i18n::desktop_audio_tooltip(l))
                        .changed();
                    ui.horizontal(|ui| {
                        ui.label(i18n::desktop_terminal_label(l));
                        egui::ComboBox::from_id_salt("myvm-desktop-terminal")
                            .selected_text(i18n::terminal_choice_label(l, &terminal))
                            .show_ui(ui, |ui| {
                                for choice in [TERMINAL_CONSOLE, TERMINAL_FOOT] {
                                    ui.selectable_value(
                                        &mut terminal,
                                        choice.to_owned(),
                                        i18n::terminal_choice_label(l, choice),
                                    );
                                }
                            });
                    });
                    (turn, x11_changed, clipboard_changed, ime_changed, audio_changed)
                })
                .inner
            })
            .inner;

        if open_clicked {
            self.request_open_desktop(ctx);
        }
        if turn_changed {
            self.set_desktop_on(ctx, turn_on);
        }
        if x11_changed {
            self.set_desktop_x11(l, x11);
        }
        if clipboard_changed {
            self.set_desktop_clipboard(l, clipboard);
        }
        if layout != before_layout {
            self.set_desktop_layout(l, layout);
        }
        if ime_changed {
            self.set_desktop_ime(ctx, ime);
        }
        if audio_changed {
            self.set_desktop_audio(ctx, audio);
        }
        if terminal != before_terminal {
            self.set_desktop_terminal(l, terminal);
        }
        if ram_clicked {
            self.set_engine_ram(l, desktop::recommended_ram_mib(true));
        }
    }

    fn show_connect(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, port: u16) {
        let l = i18n::locale(ui);
        egui::CollapsingHeader::new(l.pick("Connect from Windows (for terminal users)", "從 Windows 終端機連線"))
            .id_salt("docker_connect")
            .default_open(false)
            .show(ui, |ui| self.connect_body(ui, ctx, port));
    }

    fn connect_body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, port: u16) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        ui.label(l.pick("Point the Windows docker command at this engine:", "將 Windows 的 docker 指令指向此引擎："));
        copy_row(ui, ctx, "PowerShell", &format!("$env:DOCKER_HOST=\"tcp://127.0.0.1:{port}\""));
        copy_row(ui, ctx, "cmd", &format!("set DOCKER_HOST=tcp://127.0.0.1:{port}"));
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let enabled = self.docker_cli;
            let clicked = ui
                .add_enabled_ui(enabled, |ui| {
                    icons::icon_button(
                        ui,
                        Icon::Check,
                        l.pick("Set as default for docker", "設為 docker 預設環境"),
                        pal.accent,
                    )
                    .clicked()
                })
                .inner;
            if clicked {
                self.request_default_context(ctx);
            }
            if !enabled {
                ui.label(
                    RichText::new(l.pick(
                        "The docker command is not on this PC's PATH, so MyVM cannot set it up.",
                        "系統 PATH 中找不到 docker 指令，因此無法自動設定。",
                    ))
                    .small()
                    .color(pal.secondary),
                );
            }
        });
        if let Some((ok, text)) = self.context_notice.clone() {
            notice_line(ui, ok, &text);
        }
    }

    fn show_containers(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let pal = theme::palette(ui);
        let l = i18n::locale(ui);
        icons::section_header(ui, Icon::Layers, l.pick("Containers", "容器"));
        self.apps.show_containers_top(ui);
        match self.watch_snapshot_clone().1 {
            None => {
                ui.label(RichText::new(l.pick("Checking the engine…", "正在檢查引擎狀態…")).color(pal.secondary));
            }
            Some(Err(e)) => {
                ui.colored_label(
                    pal.amber,
                    l.pick("The engine is not answering yet.", "引擎尚未回應。"),
                );
                ui.label(RichText::new(e).small().color(pal.secondary));
            }
            Some(Ok(mut list)) => {
                state::sort_for_table(&mut list);
                let busy: Vec<String> = self
                    .jobs
                    .iter()
                    .filter_map(|job| match &job.kind {
                        JobKind::Container { id, .. } => Some(id.clone()),
                        _ => None,
                    })
                    .collect();
                let requests = self.apps.show_container_list(ui, &list, &busy);
                self.handle_apps(ctx, requests);
            }
        }
    }

    fn remove_window(&mut self, ctx: &egui::Context) {
        let Some(mut pending) = self.pending_remove.take() else { return };
        let mut confirm = false;
        let mut cancel = false;
        let pal = theme::palette_ctx(ctx);
        let l = i18n::locale_ctx(ctx);
        let text_color = ctx.style().visuals.text_color();
        let _ = egui::Window::new(l.pick("Remove container?", "確定移除容器？"))
            .id(egui::Id::new("myvm_remove_container_dialog"))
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
            self.request_remove(ctx, pending);
        } else if !cancel {
            self.pending_remove = Some(pending);
        }
    }

    fn show_footer(&mut self, ui: &mut egui::Ui) {
        let Some(engine) = self.engine.clone() else { return };
        let l = i18n::locale(ui);
        let text_color = ui.visuals().text_color();
        let log = ipc::vm_log_path(&engine);
        let has_log = log.exists();
        ui.horizontal(|ui| {
            ui.add_enabled_ui(has_log, |ui| {
                if icons::small_icon_button(ui, Icon::File, l.pick("Open VM log", "開啟 VM 紀錄"), text_color)
                    .clicked()
                {
                    open_in_explorer(&log);
                }
            });
            if icons::small_icon_button(ui, Icon::FolderOpen, l.pick("Open VM folder", "開啟 VM 資料夾"), text_color)
                .clicked()
            {
                open_in_explorer(&engine.dir);
            }
        });
    }
}

fn copy_row(ui: &mut egui::Ui, ctx: &egui::Context, label: &str, text: &str) {
    let pal = theme::palette(ui);
    let l = i18n::locale(ui);
    ui.horizontal(|ui| {
        ui.add_sized([72.0, 18.0], egui::Label::new(RichText::new(label).color(pal.secondary)));
        ui.monospace(text);
        if ui.small_button(l.pick("Copy", "複製")).clicked() {
            ctx.copy_text(text.to_owned());
        }
    });
}

fn view_color(view: EngineView, pal: Palette) -> Color32 {
    match view {
        EngineView::Running => pal.green,
        EngineView::SettingUp | EngineView::Starting | EngineView::Stopping => pal.amber,
        EngineView::SetupFailed => pal.red,
        EngineView::NotSetUp | EngineView::Stopped => pal.muted,
    }
}

fn last_lines(text: &str, n: usize) -> String {
    let mut lines: Vec<&str> = text.lines().rev().take(n).collect();
    lines.reverse();
    lines.join("\n")
}

fn find_in_path(name: &str, path_var: &OsStr) -> bool {
    std::env::split_paths(path_var).any(|dir| dir.join(name).is_file() || dir.join(format!("{name}.exe")).is_file())
}

fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

fn docker_cli(args: &[&str]) -> Result<Output, String> {
    let mut cmd = Command::new("docker");
    cmd.args(args);
    no_window(&mut cmd);
    cmd.output().map_err(|e| format!("cannot run docker: {e}"))
}

fn check_output(output: &Output, what: &str) -> Result<(), String> {
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("{what}: {}", String::from_utf8_lossy(&output.stderr).trim()))
    }
}

fn set_default_context(port: u16, l: Locale) -> Result<String, String> {
    let host = format!("host=tcp://127.0.0.1:{port}");
    let created = docker_cli(&["context", "create", CONTEXT_NAME, "--docker", host.as_str()])?;
    if !created.status.success() {
        let stderr = String::from_utf8_lossy(&created.stderr).into_owned();
        if !stderr.contains("already exists") {
            return Err(format!("docker context create: {}", stderr.trim()));
        }
        let updated = docker_cli(&["context", "update", CONTEXT_NAME, "--docker", host.as_str()])?;
        check_output(&updated, "docker context update")?;
    }
    check_output(&docker_cli(&["context", "use", CONTEXT_NAME])?, "docker context use")?;
    Ok(match l {
        Locale::EnUs => format!("Docker commands now use the '{CONTEXT_NAME}' context (tcp://127.0.0.1:{port})."),
        Locale::ZhTw => format!("docker 指令已切換至「{CONTEXT_NAME}」環境（tcp://127.0.0.1:{port}）。"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_in_path_finds_docker_exe_in_a_listed_folder() {
        let root = std::env::temp_dir().join(format!("myvm-docker-path-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let with_cli = root.join("bin");
        let without = root.join("empty");
        fs::create_dir_all(&with_cli).unwrap();
        fs::create_dir_all(&without).unwrap();
        fs::write(with_cli.join("docker.exe"), b"").unwrap();

        let path = std::env::join_paths([&without, &with_cli]).unwrap();
        assert!(find_in_path("docker", &path));
        assert!(!find_in_path("docker", without.as_os_str()));
        assert!(!find_in_path("podman", &path));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn last_lines_keeps_the_tail_in_order() {
        let text = (1..=40).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let tail = last_lines(&text, TAIL_LINES);
        assert_eq!(tail.lines().count(), TAIL_LINES);
        assert!(tail.starts_with("line 11\n"));
        assert!(tail.ends_with("line 40"));
        assert_eq!(last_lines("", 5), "");
    }

    #[test]
    fn header_titles_and_colors_follow_the_view_and_theme() {
        assert_eq!(i18n::engine_header_title(Locale::EnUs, EngineView::Stopped, None), "Docker engine — Stopped");
        assert_eq!(
            i18n::engine_header_title(Locale::EnUs, EngineView::Running, Some("29.10.2")),
            "Docker engine — Running · Docker 29.10.2"
        );
        assert_eq!(
            i18n::engine_header_title(Locale::ZhTw, EngineView::Running, None),
            "Docker 引擎 — 執行中"
        );
        assert_eq!(view_color(EngineView::Running, theme::DARK), theme::DARK.green);
        assert_eq!(view_color(EngineView::Starting, theme::LIGHT), theme::LIGHT.amber);
        assert_eq!(view_color(EngineView::SetupFailed, theme::DARK), theme::DARK.red);
        assert_eq!(view_color(EngineView::Stopped, theme::LIGHT), theme::LIGHT.muted);
    }
}
