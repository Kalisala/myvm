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

use eframe::egui::{self, Align2, Color32, RichText};
use machine::vm_config::VmEntry;

use crate::docker::api::{self, ContainerAction, ContainerSummary};
use crate::docker::state::{self, EngineView, STEP_LABELS, SetupForm, SetupTracker, StepState, ViewInputs, Work};
use crate::docker::{self, DEFAULT_VM_NAME, DockerProgress};
use crate::icons::{self, Icon, palette};
use crate::ipc;
use crate::manager::{open_in_explorer, open_url};
use crate::manager_settings::{self, ManagerSettings};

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
/// A first container to try, shown when the engine has none.
const FIRST_CONTAINER: &str = "docker run -d -p 8080:80 nginx";

/// What a background job does. Used to route its progress and result.
#[derive(Debug, Clone, PartialEq, Eq)]
enum JobKind {
    Work(Work),
    Container { id: String, action: ContainerAction },
    SetDefaultContext,
}

/// One message from a background job.
enum JobEvent {
    Progress(DockerProgress),
    Done(Result<String, String>),
}

/// A background task in flight: its channel and when it started.
struct Job {
    kind: JobKind,
    started: Instant,
    rx: mpsc::Receiver<JobEvent>,
}

/// Run `work` on its own thread. Each progress event and the final result come back through the
/// job's channel, and each one asks egui to repaint, so the panel updates without polling.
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
                // The receiver is gone only if the manager has closed; nothing to report then.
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
    /// The engine's version while it answers.
    version: Option<String>,
    /// The latest container list, or why it could not be read.
    containers: Option<Result<Vec<ContainerSummary>, String>>,
}

/// Polls the engine's containers every [`WATCH_INTERVAL`] while the engine's VM runs. Dropping it
/// asks the thread to stop; the thread exits within a tenth of a second and nothing waits for it.
struct ContainerWatch {
    snapshot: Arc<Mutex<WatchSnapshot>>,
    stop: Arc<AtomicBool>,
}

impl ContainerWatch {
    fn spawn(ctx: egui::Context, port: u16) -> Option<Self> {
        let snapshot = Arc::new(Mutex::new(WatchSnapshot::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let (snapshot_bg, stop_bg) = (Arc::clone(&snapshot), Arc::clone(&stop));
        thread::Builder::new()
            .name("myvm-docker-watch".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    let version = api::version(port).ok();
                    let containers = api::all_containers(port);
                    {
                        let mut snap = snapshot_bg.lock().unwrap_or_else(PoisonError::into_inner);
                        snap.version = version;
                        snap.containers = Some(containers);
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

/// The Docker panel's state. Owned by the manager window and redrawn every frame.
pub struct DockerPanel {
    vms_dir: PathBuf,
    settings_path: PathBuf,
    settings: ManagerSettings,
    /// The engine VM, when one exists (a VM whose `vm.toml` has a `[docker]` table).
    engine: Option<VmEntry>,
    /// The engine's first boot reported Docker ready.
    provisioned: bool,
    /// The engine's VM process is running (live status, or a start that just succeeded).
    vm_running: bool,
    start_grace_until: Option<Instant>,
    jobs: Vec<Job>,
    /// Progress of the current or last setup run.
    setup: SetupTracker,
    /// Latest status line of a start or stop.
    activity: Option<String>,
    /// Result of the last action, shown at the top of the panel.
    notice: Option<(bool, String)>,
    /// Inline error on the setup card (port in use, a folder conflict).
    setup_error: Option<String>,
    /// Inline error next to Start.
    start_error: Option<String>,
    /// Result of "Set as default for docker".
    context_notice: Option<(bool, String)>,
    form: SetupForm,
    details_open: bool,
    /// Setup has just finished, so the Stopped view keeps the completed stepper.
    just_set_up: bool,
    /// Set when setup finishes: the engine is started on the next frame, so setup flows straight into Running.
    start_after_setup: bool,
    /// `docker` is on the PATH, so the Windows CLI can be pointed at the engine.
    docker_cli: bool,
    watch: Option<ContainerWatch>,
    /// A container waiting for confirmation before it is removed: (id, name).
    pending_remove: Option<(String, String)>,
    provision_tail: String,
    tail_read_at: Option<Instant>,
}

impl DockerPanel {
    /// A panel for the VM folder `vms_dir`. Reads the manager settings file; the engine itself is
    /// supplied later through [`set_engine`](Self::set_engine).
    pub fn new(vms_dir: PathBuf) -> Self {
        let settings_path = manager_settings::settings_path(&vms_dir);
        let settings = ManagerSettings::load(&settings_path);
        let docker_cli = std::env::var_os("PATH").is_some_and(|path| find_in_path("docker", &path));
        Self {
            vms_dir,
            settings_path,
            settings,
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
        }
    }

    /// Give the panel the engine VM as the manager last read it (`None` when there is none).
    pub fn set_engine(&mut self, engine: Option<VmEntry>) {
        self.provisioned = engine.as_ref().is_some_and(|e| docker::is_provisioned(&e.dir));
        self.engine = engine;
    }

    /// Start the engine when the manager opens, if the user asked for that and it is set up.
    pub fn start_on_open(&mut self, ctx: &egui::Context) {
        if self.settings.start_docker_on_open && self.provisioned && !self.vm_running {
            self.request_start(ctx);
        }
    }

    /// Caption and colour for the sidebar's Docker entry.
    pub fn sidebar_status(&self) -> (Color32, &'static str) {
        let view = self.view();
        (view_color(view), state::status_label(view))
    }

    /// Once per frame, whether or not the panel is visible. Finishes background work, keeps the
    /// container watch in step with the VM, and reads `provision.log` while setup runs. Returns
    /// `true` when the VM list must be reloaded (setup created or replaced the engine).
    pub fn tick(&mut self, ctx: &egui::Context, live_running: bool) -> bool {
        let reload = self.poll_jobs();
        if !self.jobs.is_empty() {
            // Elapsed times and spinners move while work is in flight; the idle repaint is 1 s.
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        let now = Instant::now();
        if self.start_grace_until.is_some_and(|until| now >= until) {
            self.start_grace_until = None;
        }
        self.vm_running = live_running || self.start_grace_until.is_some();

        if !self.vm_running {
            self.watch = None;
        } else if self.watch.is_none()
            && let Some(port) = self.api_port()
        {
            self.watch = ContainerWatch::spawn(ctx.clone(), port);
        }

        if matches!(self.view(), EngineView::SettingUp | EngineView::SetupFailed)
            && self.tail_read_at.is_none_or(|t| now.duration_since(t) >= TAIL_INTERVAL)
        {
            self.tail_read_at = Some(now);
            let log = fs::read_to_string(self.setup_dir().join(docker::PROVISION_LOG)).unwrap_or_default();
            self.provision_tail = last_lines(&strip_terminal_codes(&log), TAIL_LINES);
        }
        reload
    }

    /// Draw the panel. Called inside the central area when the Docker entry is selected.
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

    /// The background work in progress (start, stop or setup), if any.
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

    /// Where the engine VM lives, or where setup will create it.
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

    // ----- background jobs ---------------------------------------------------------------

    /// Drain every job's channel. Returns `true` when setup finished, so the VM list must reload.
    fn poll_jobs(&mut self) -> bool {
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
                        outcome = Some(Err("the background task stopped unexpectedly".to_owned()));
                        break;
                    }
                }
            }
            match outcome {
                Some(result) => reload |= self.on_finished(&job.kind, result),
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
            JobKind::Container { .. } | JobKind::SetDefaultContext => {}
        }
    }

    /// Record a finished job's result. Returns `true` when the VM list must reload.
    fn on_finished(&mut self, kind: &JobKind, result: Result<String, String>) -> bool {
        match (kind, result) {
            (JobKind::Work(Work::Setup), Ok(_)) => {
                self.just_set_up = true;
                self.start_after_setup = true;
                self.details_open = false;
                self.notice = Some((true, "Docker is set up. Starting it now…".to_owned()));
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
                self.notice = Some((true, "Docker engine is running.".to_owned()));
                false
            }
            (JobKind::Work(Work::Start), Err(e)) => {
                self.activity = None;
                self.notice = Some((false, e));
                false
            }
            (JobKind::Work(Work::Stop), Ok(_)) => {
                self.activity = None;
                self.start_grace_until = None;
                self.notice = Some((true, "Docker engine stopped.".to_owned()));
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

    /// "Set up Docker" and "Try again". Checks the port and the VM folder on the UI thread, since
    /// both are instant, so their errors appear next to the button.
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
        self.start_error = None;
        self.notice = None;
        self.just_set_up = false;
        if !self.vm_running {
            // A busy port would let the wait succeed against some other engine (Docker Desktop, say).
            let port = engine.def.docker.as_ref().map_or(docker::DEFAULT_API_PORT, |d| d.api_port);
            if let Err(e) = docker::check_api_port(port) {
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
        self.notice = None;
        self.spawn(ctx, JobKind::Work(Work::Stop), move |progress| {
            docker::stop_engine(&engine, progress).map(|()| "Docker engine stopped.".to_owned())
        });
    }

    fn request_container(&mut self, ctx: &egui::Context, id: String, name: String, action: ContainerAction) {
        let Some(port) = self.api_port() else { return };
        self.notice = None;
        let message = match action {
            ContainerAction::Start => format!("Started '{name}'."),
            ContainerAction::Stop => format!("Stopped '{name}'."),
            ContainerAction::Remove => format!("Removed '{name}'."),
        };
        let job_id = id.clone();
        self.spawn(ctx, JobKind::Container { id: job_id, action }, move |_| {
            api::container_action(port, &id, action).map(|()| message)
        });
    }

    fn request_default_context(&mut self, ctx: &egui::Context) {
        let Some(port) = self.api_port() else { return };
        self.context_notice = None;
        self.spawn(ctx, JobKind::SetDefaultContext, move |_| set_default_context(port));
    }

    fn set_autostart(&mut self, enabled: bool) {
        self.settings.start_docker_on_open = enabled;
        if let Err(e) = self.settings.save(&self.settings_path) {
            self.notice = Some((false, format!("Could not save the setting: {e}")));
        }
    }

    // ----- views -------------------------------------------------------------------------

    fn show_welcome(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.add_space(20.0);
        ui.vertical_centered(|ui| {
            icons::inline(ui, Icon::Container, 56.0, palette::ACCENT);
            ui.add_space(8.0);
            ui.heading("Run containers with Docker");
            ui.add_space(4.0);
            ui.label("MyVM runs a small Linux VM with the Docker engine, so docker commands on Windows just work.");
            ui.add_space(14.0);
            let setup = egui::Button::new(
                RichText::new("Set up Docker").size(18.0).strong().color(Color32::from_rgb(0x1a, 0x1b, 0x26)),
            )
            .fill(palette::ACCENT)
            .min_size(egui::vec2(170.0, 40.0));
            if ui.add(setup).clicked() {
                self.request_setup(ctx);
            }
            if let Some(err) = &self.setup_error {
                ui.add_space(8.0);
                ui.colored_label(palette::RED, err);
            }
            ui.add_space(20.0);
        });
        egui::CollapsingHeader::new("Advanced").default_open(false).show(ui, |ui| {
            egui::Grid::new("docker_setup_form").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
                ui.label("Disk size");
                ui.add(egui::DragValue::new(&mut self.form.disk_gib).range(8..=256).suffix(" GiB"));
                ui.end_row();
                ui.label("Memory");
                ui.add(egui::DragValue::new(&mut self.form.ram_gib).range(1..=16).suffix(" GiB"));
                ui.end_row();
                ui.label("CPUs");
                ui.add(egui::DragValue::new(&mut self.form.vcpus).range(1..=16));
                ui.end_row();
                ui.label("API port");
                ui.add(egui::DragValue::new(&mut self.form.api_port).range(1..=65535));
                ui.end_row();
            });
            ui.weak("The Docker API is reached at 127.0.0.1 on this port. Docker Desktop also uses 2375 by default.");
        });
    }

    fn show_setup(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, view: EngineView) {
        ui.horizontal(|ui| {
            icons::dot(ui, view_color(view));
            let title = if view == EngineView::SetupFailed {
                "Docker engine — Setup failed"
            } else {
                "Docker engine — Setting up"
            };
            ui.heading(title);
        });
        ui.add_space(8.0);

        if let Some(reason) = self.setup.failed.clone() {
            let first = reason.lines().next().unwrap_or("Setup did not finish.");
            notice_line(ui, false, first);
            ui.add_space(4.0);
            if icons::icon_button(ui, Icon::Reset, "Try again", palette::ACCENT).clicked() {
                self.request_setup(ctx);
            }
            if let Some(err) = &self.setup_error {
                ui.colored_label(palette::RED, err);
            }
            ui.add_space(8.0);
        }

        self.stepper(ui, self.setup.steps(), self.work_elapsed(Work::Setup));
        ui.add_space(8.0);
        ui.add(egui::ProgressBar::new(self.setup.fraction()).show_percentage().desired_width(420.0));
        ui.add_space(6.0);

        let label = if self.details_open { "Hide details" } else { "Show details" };
        if ui.small_button(label).clicked() {
            self.details_open = !self.details_open;
        }
        if self.details_open {
            self.log_view(ui);
        }
    }

    fn stepper(&self, ui: &mut egui::Ui, steps: [StepState; 4], elapsed: Option<Duration>) {
        for (i, (state, label)) in steps.into_iter().zip(STEP_LABELS).enumerate() {
            ui.horizontal(|ui| {
                match state {
                    StepState::Done => {
                        icons::inline(ui, Icon::Check, 16.0, palette::GREEN);
                    }
                    StepState::Failed => {
                        icons::inline(ui, Icon::Close, 16.0, palette::RED);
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
                    StepState::Pending => RichText::new(format!("{}. {label}", i + 1)).weak(),
                    _ => RichText::new(format!("{}. {label}", i + 1)),
                };
                ui.label(caption);
                if let Some(detail) = self.step_detail(i, state, elapsed) {
                    ui.weak(detail);
                }
            });
        }
    }

    fn step_detail(&self, index: usize, state: StepState, elapsed: Option<Duration>) -> Option<String> {
        if state != StepState::Active {
            return None;
        }
        match (index, self.setup.download, elapsed) {
            (0, Some((done, Some(total))), _) if total > 0 => {
                Some(format!("{}%  ({} of {} MiB)", done * 100 / total, done >> 20, total >> 20))
            }
            (0, Some((done, None)), _) => Some(format!("{} MiB", done >> 20)),
            (2, _, Some(elapsed)) => Some(format!("about 1–2 minutes · {}s", elapsed.as_secs())),
            _ => None,
        }
    }

    fn log_view(&self, ui: &mut egui::Ui) {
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
            text = "No output yet.".to_owned();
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
        if self.start_after_setup && view == EngineView::Stopped {
            self.start_after_setup = false;
            self.request_start(ctx);
        }
        let version = self.watch_snapshot_clone().0;
        ui.horizontal(|ui| {
            icons::dot(ui, view_color(view));
            ui.heading(header_title(view, version.as_deref()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if view == EngineView::Stopped {
                    let start = egui::Button::new(
                        RichText::new("Start").size(18.0).strong().color(Color32::from_rgb(0x1a, 0x1b, 0x26)),
                    )
                    .fill(palette::GREEN)
                    .min_size(egui::vec2(120.0, 40.0));
                    if ui.add(start).clicked() {
                        self.request_start(ctx);
                    }
                }
                if view == EngineView::Running && icons::icon_button(ui, Icon::Stop, "Stop", palette::RED).clicked() {
                    self.request_stop(ctx);
                }
            });
        });
        ui.add_space(8.0);

        match view {
            EngineView::Stopped => {
                if self.just_set_up {
                    self.stepper(ui, SetupTracker { stage: Some(docker::Stage::Ready), ..Default::default() }.steps(), None);
                    ui.add_space(6.0);
                    ui.label("Press Start to run it.");
                } else {
                    ui.label("The engine is stopped. Press Start to run containers.");
                }
                if let Some(err) = &self.start_error {
                    ui.add_space(6.0);
                    ui.colored_label(palette::RED, err);
                }
            }
            EngineView::Starting | EngineView::Stopping => {
                let (work, text) = if view == EngineView::Starting {
                    (Work::Start, "Starting the engine. This usually takes about 30 seconds.")
                } else {
                    (Work::Stop, "Shutting the engine down cleanly.")
                };
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new());
                    let secs = self.work_elapsed(work).map_or(0, |d| d.as_secs());
                    ui.label(format!("{text}  {secs}s"));
                });
                if let Some(activity) = &self.activity {
                    ui.weak(activity);
                }
            }
            EngineView::Running => {
                if let Some(port) = self.api_port() {
                    self.show_connect(ui, ctx, port);
                    ui.add_space(12.0);
                    self.show_containers(ui, ctx);
                }
            }
            _ => {}
        }

        ui.add_space(14.0);
        ui.separator();
        let mut autostart = self.settings.start_docker_on_open;
        if ui.checkbox(&mut autostart, "Start automatically when MyVM opens").changed() {
            self.set_autostart(autostart);
        }
        self.show_footer(ui);
    }

    fn show_connect(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, port: u16) {
        icons::section_header(ui, Icon::Network, "Connect from Windows");
        ui.label("Point the Windows docker command at this engine:");
        copy_row(ui, ctx, "PowerShell", &format!("$env:DOCKER_HOST=\"tcp://127.0.0.1:{port}\""));
        copy_row(ui, ctx, "cmd", &format!("set DOCKER_HOST=tcp://127.0.0.1:{port}"));
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let enabled = self.docker_cli;
            let clicked = ui
                .add_enabled_ui(enabled, |ui| {
                    icons::icon_button(ui, Icon::Check, "Set as default for docker", palette::ACCENT).clicked()
                })
                .inner;
            if clicked {
                self.request_default_context(ctx);
            }
            if !enabled {
                ui.weak("The docker command is not on this PC's PATH, so MyVM cannot set it up.");
            }
        });
        if let Some((ok, text)) = self.context_notice.clone() {
            notice_line(ui, ok, &text);
        }
    }

    fn show_containers(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        icons::section_header(ui, Icon::Layers, "Containers");
        match self.watch_snapshot_clone().1 {
            None => {
                ui.weak("Checking the engine…");
            }
            Some(Err(e)) => {
                ui.colored_label(palette::AMBER, "The engine is not answering yet.");
                ui.weak(e);
            }
            Some(Ok(list)) if list.is_empty() => {
                ui.label("No containers yet. Try:");
                ui.horizontal(|ui| {
                    ui.monospace(FIRST_CONTAINER);
                    if ui.small_button("Copy").clicked() {
                        ctx.copy_text(FIRST_CONTAINER.to_owned());
                    }
                });
            }
            Some(Ok(mut list)) => {
                state::sort_for_table(&mut list);
                self.container_table(ui, ctx, &list);
            }
        }
    }

    fn container_table(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, list: &[ContainerSummary]) {
        let busy: Vec<String> = self
            .jobs
            .iter()
            .filter_map(|job| match &job.kind {
                JobKind::Container { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        let mut actions: Vec<(String, String, ContainerAction)> = Vec::new();
        let mut removes: Vec<(String, String)> = Vec::new();
        let mut links: Vec<u16> = Vec::new();

        egui::Grid::new("docker_containers")
            .num_columns(6)
            .spacing([14.0, 8.0])
            .striped(true)
            .show(ui, |ui| {
                ui.label("");
                ui.strong("Name");
                ui.strong("Image");
                ui.strong("Status");
                ui.strong("Ports");
                ui.label("");
                ui.end_row();

                for container in list {
                    let running = state::is_running(container);
                    let name = state::display_name(container);
                    let is_busy = busy.contains(&container.id);
                    icons::status_dot(ui, running);
                    ui.strong(&name);
                    ui.label(&container.image);
                    ui.label(&container.status);
                    ui.horizontal(|ui| {
                        let ports = state::published_tcp_ports(container);
                        if ports.is_empty() {
                            ui.weak("—");
                        }
                        for p in ports {
                            if ui.link(format!("localhost:{p}")).clicked() {
                                links.push(p);
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.add_enabled_ui(!is_busy, |ui| {
                            if running {
                                if icons::small_icon_button(ui, Icon::Stop, "Stop", palette::RED).clicked() {
                                    actions.push((container.id.clone(), name.clone(), ContainerAction::Stop));
                                }
                            } else if icons::small_icon_button(ui, Icon::Play, "Start", palette::GREEN).clicked() {
                                actions.push((container.id.clone(), name.clone(), ContainerAction::Start));
                            }
                            if icons::small_icon_button(ui, Icon::Trash, "Remove", palette::RED).clicked() {
                                removes.push((container.id.clone(), name.clone()));
                            }
                        });
                        if is_busy {
                            ui.spinner();
                        }
                    });
                    ui.end_row();
                }
            });

        for (id, name, action) in actions {
            self.request_container(ctx, id, name, action);
        }
        for (id, name) in removes {
            self.pending_remove = Some((id, name));
        }
        for p in links {
            open_url(&format!("http://localhost:{p}"));
        }
    }

    /// Confirmation before a container is removed.
    fn remove_window(&mut self, ctx: &egui::Context) {
        let Some((id, name)) = self.pending_remove.clone() else { return };
        let mut confirm = false;
        let mut cancel = false;
        let text_color = ctx.style().visuals.text_color();
        let _ = egui::Window::new("Remove container?")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(format!(
                    "Remove '{name}'? A running container is stopped first, and anything it kept only inside \
                     the container is lost."
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if icons::icon_button(ui, Icon::Trash, "Remove", palette::RED).clicked() {
                        confirm = true;
                    }
                    if icons::icon_button(ui, Icon::Close, "Cancel", text_color).clicked() {
                        cancel = true;
                    }
                });
            });
        if confirm {
            self.pending_remove = None;
            self.request_container(ctx, id, name, ContainerAction::Remove);
        } else if cancel {
            self.pending_remove = None;
        }
    }

    fn show_footer(&mut self, ui: &mut egui::Ui) {
        let Some(engine) = self.engine.clone() else { return };
        let text_color = ui.visuals().text_color();
        let log = ipc::vm_log_path(&engine);
        let has_log = log.exists();
        ui.horizontal(|ui| {
            ui.add_enabled_ui(has_log, |ui| {
                if icons::small_icon_button(ui, Icon::File, "Open VM log", text_color).clicked() {
                    open_in_explorer(&log);
                }
            });
            if icons::small_icon_button(ui, Icon::FolderOpen, "Open VM folder", text_color).clicked() {
                open_in_explorer(&engine.dir);
            }
        });
    }
}

/// A status line: a green tick for success, a red warning for a failure.
fn notice_line(ui: &mut egui::Ui, ok: bool, text: &str) {
    let (icon, color) = if ok {
        (Icon::Check, palette::GREEN)
    } else {
        (Icon::Warning, palette::RED)
    };
    ui.horizontal_wrapped(|ui| {
        icons::inline(ui, icon, 16.0, color);
        ui.colored_label(color, text);
    });
}

/// One labelled, read-only command with a Copy button.
fn copy_row(ui: &mut egui::Ui, ctx: &egui::Context, label: &str, text: &str) {
    ui.horizontal(|ui| {
        ui.add_sized([72.0, 18.0], egui::Label::new(RichText::new(label).weak()));
        ui.monospace(text);
        if ui.small_button("Copy").clicked() {
            ctx.copy_text(text.to_owned());
        }
    });
}

fn view_color(view: EngineView) -> Color32 {
    match view {
        EngineView::Running => palette::GREEN,
        EngineView::SettingUp | EngineView::Starting | EngineView::Stopping => palette::AMBER,
        EngineView::SetupFailed => palette::RED,
        EngineView::NotSetUp | EngineView::Stopped => palette::MUTED,
    }
}

fn header_title(view: EngineView, version: Option<&str>) -> String {
    match (view, version) {
        (EngineView::Running, Some(v)) => format!("Docker engine — Running · Docker {v}"),
        (EngineView::Running, None) => "Docker engine — Running".to_owned(),
        (EngineView::Starting, _) => "Docker engine — Starting…".to_owned(),
        (EngineView::Stopping, _) => "Docker engine — Stopping…".to_owned(),
        (EngineView::SetupFailed, _) => "Docker engine — Setup failed".to_owned(),
        (EngineView::SettingUp, _) => "Docker engine — Setting up".to_owned(),
        (EngineView::NotSetUp, _) => "Docker engine — Not set up".to_owned(),
        (EngineView::Stopped, _) => "Docker engine — Stopped".to_owned(),
    }
}

/// The last `n` lines of `text`.
fn last_lines(text: &str, n: usize) -> String {
    let mut lines: Vec<&str> = text.lines().rev().take(n).collect();
    lines.reverse();
    lines.join("\n")
}

/// Remove ANSI/VT escape sequences (colours, cursor moves) and other control characters
/// that the guest's serial console writes, keeping newlines and tabs.
fn strip_terminal_codes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.peek() {
                // CSI: ESC [ params... final byte in 0x40..=0x7E.
                Some('[') => {
                    chars.next();
                    for d in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&d) {
                            break;
                        }
                    }
                }
                // Two-byte escapes such as ESC 7 / ESC 8 (save/restore cursor).
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Whether `name` exists in one of the folders listed in `path_var` (with `.exe` on Windows).
fn find_in_path(name: &str, path_var: &OsStr) -> bool {
    std::env::split_paths(path_var).any(|dir| dir.join(name).is_file() || dir.join(format!("{name}.exe")).is_file())
}

/// Make a console program started by the manager run without opening a console window.
fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// `CREATE_NO_WINDOW`.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Run the Windows `docker` CLI with `args`, capturing its output.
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

/// Create the `myvm` Docker context pointing at `port` (or repoint it if it exists), then make it
/// the default. Runs the Windows `docker` CLI, so it is called from a background thread.
fn set_default_context(port: u16) -> Result<String, String> {
    let host = format!("host=tcp://127.0.0.1:{port}");
    let created = docker_cli(&["context", "create", CONTEXT_NAME, "--docker", host.as_str()])?;
    if !created.status.success() {
        let stderr = String::from_utf8_lossy(&created.stderr).into_owned();
        if !stderr.contains("already exists") {
            return Err(format!("docker context create: {}", stderr.trim()));
        }
        // Left over from an earlier engine, possibly on another port: point it at this one.
        let updated = docker_cli(&["context", "update", CONTEXT_NAME, "--docker", host.as_str()])?;
        check_output(&updated, "docker context update")?;
    }
    check_output(&docker_cli(&["context", "use", CONTEXT_NAME])?, "docker context use")?;
    Ok(format!("Docker commands now use the '{CONTEXT_NAME}' context (tcp://127.0.0.1:{port})."))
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
    fn terminal_codes_are_stripped_from_the_setup_log() {
        let raw = "\u{1b}[1m\u{1b}[32m*\u{1b}[m service docker added\u{1b}[K\r\n\u{1b}7 42%\u{1b}8 ok\tdone";
        assert_eq!(strip_terminal_codes(raw), "* service docker added\n 42% ok\tdone");
        assert_eq!(strip_terminal_codes("plain\nlines"), "plain\nlines");
    }

    #[test]
    fn header_titles_follow_the_view() {
        assert_eq!(header_title(EngineView::Stopped, None), "Docker engine — Stopped");
        assert_eq!(header_title(EngineView::Running, Some("29.10.2")), "Docker engine — Running · Docker 29.10.2");
        assert_eq!(header_title(EngineView::Running, None), "Docker engine — Running");
        assert_eq!(view_color(EngineView::Running), palette::GREEN);
        assert_eq!(view_color(EngineView::Starting), palette::AMBER);
        assert_eq!(view_color(EngineView::SetupFailed), palette::RED);
        assert_eq!(view_color(EngineView::Stopped), palette::MUTED);
    }
}
