//! The dock's window: a top bar (title, engine status, language switch), the containers table, the images
//! section and the apps gallery. The table, the gallery and the images are the shared `dockui` UI; this
//! module feeds them the engine's state and carries out the requests they record.
//!
//! **Engine polling.** A background thread reads the engine every [`POLL_INTERVAL`] (2 s) and keeps the
//! latest [`Snapshot`] in a shared slot. It asks egui to repaint only when the snapshot differs from the
//! previous one, so an unchanged engine draws nothing. A finished container job and a "Retry" click wake
//! the poller early through a channel. Nothing else repaints on a timer: egui repaints on input, the
//! shared UI's own tasks ask for a repaint when they finish, and an idle dock costs about nothing. The
//! interval stays 2 s whether or not the window has focus.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use eframe::egui::{self, Align2, RichText};

use dockerkit::api::{self, ContainerAction};
use dockerkit::common::DEFAULT_VM_NAME;
use dockerkit::state;
use dockui::docker_apps_ui::{AppsRequest, AppsUi};
use dockui::i18n::{self, Locale};
use dockui::icons::{self, Icon};
use dockui::theme;
use dockui::widgets::notice_line;

use crate::logic::{self, Action, Config, EngineState, Snapshot};

/// How often the poller reads the engine.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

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
    notice: Option<(bool, String)>,
}

impl DockApp {
    /// Start the poller and build the UI. `cache_file` is the Docker Hub catalogue cache.
    pub fn new(ctx: egui::Context, config: Config, cache_file: PathBuf) -> Self {
        let shared: Shared = Arc::new(Mutex::new(Arc::new(Snapshot::default())));
        let (wake, wake_rx) = mpsc::channel();
        spawn_poller(ctx, config.port, Arc::clone(&shared), wake_rx);
        Self {
            config,
            locale: config.locale,
            apps: AppsUi::with_cache_path(cache_file),
            shared,
            wake,
            jobs: Vec::new(),
            pending_remove: None,
            notice: None,
        }
    }

    /// Carry out a request from the shared UI: the dock's own actions, or the shared UI's dispatch.
    fn handle(&mut self, ctx: &egui::Context, request: AppsRequest) {
        match logic::route(request) {
            Action::Container { id, name, action } => self.start_container_job(ctx, id, name, action, Vec::new()),
            Action::AskRemove { id, name, volumes } => {
                self.pending_remove = Some(PendingRemove { id, name, volumes, delete_data: false });
            }
            Action::Dispatch(request) => {
                // `dispatch` hands back only container requests, which `route` never sends here, so this
                // recursion ends after one step.
                if let Some(rest) = self.apps.dispatch(ctx, self.config.port, DEFAULT_VM_NAME, request) {
                    self.handle(ctx, rest);
                }
            }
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
            Err(e) => self.notice = Some((false, format!("cannot start a background task: {e}"))),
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
            self.notice = Some(match result {
                Ok(message) => (true, message),
                Err(error) => (false, error),
            });
        }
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
                    self.locale = self.locale.toggle();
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

    fn body(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot, requests: &mut Vec<AppsRequest>) {
        let pal = theme::palette(ui);
        let l = self.locale;
        let state = snapshot.engine_state();
        if let Some((ok, text)) = self.notice.clone() {
            notice_line(ui, ok, &text);
            ui.add_space(6.0);
        }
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
            match wake.recv_timeout(POLL_INTERVAL) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    });
    if let Err(e) = spawned {
        eprintln!("myvm-dock: cannot start the engine poller: {e}");
    }
}

/// One reading of the engine: whether it answers a ping, and its containers.
fn poll(port: u16) -> Snapshot {
    Snapshot { reachable: api::ping(port), containers: Some(api::all_containers(port)) }
}

impl eframe::App for DockApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        i18n::set_locale(ctx, self.locale);
        self.poll_jobs();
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
