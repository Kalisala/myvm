//! Desktop VM Manager & New-VM Wizard built with `eframe` / `egui`.
//!
//! Each VM runs in its own isolated child process (`myvm boot --gui --ipc-state ...`).
//! Live status polling runs on a dedicated background thread so the manager UI
//! never blocks even if a guest hangs (`PLAN.md` §2). Native file dialogs are
//! likewise blocking, so each one runs on its own thread and is polled per frame.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use eframe::egui;
use machine::vm_config::{
    CreateVmParams, GuestPreset, VmEntry, create_vm_in, default_vms_dir, delete_vm_dir,
    detect_firmware_dir, list_vms_in,
};
use storage::{DiskFormat, SnapshotEntry, create_snapshot, delete_snapshot, list_snapshots, restore_snapshot};

use crate::docker::state::{find_engine, normal_vm_indices};
use crate::docker_panel::DockerPanel;
use crate::i18n::{self, Locale};
use crate::icons::{self, Icon};
use crate::ipc::{IpcRequest, IpcResponse, VmLiveStatus, query_status, send_request, spawn_vm_process, vm_log_path};
use crate::manager_settings::{self, CloseAction, ManagerSettings};
use crate::theme::{self, Theme};
use crate::tray::{self, TrayEvent, TrayHandle};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DetailTab {
    Overview,
    Settings,
    Snapshots,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DialogTarget {
    OverviewIso,
    WizardIso,
    WizardFirmware,
}

impl DialogTarget {
    fn picks_folder(self) -> bool {
        self == Self::WizardFirmware
    }
}

struct PendingDialog {
    target: DialogTarget,
    rx: mpsc::Receiver<Option<PathBuf>>,
}

impl PendingDialog {
    fn spawn(target: DialogTarget, start_dir: Option<PathBuf>, l: Locale) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let disc_filter = l.pick("Disc images", "光碟映像檔");
        let all_filter = l.pick("All files", "所有檔案");
        thread::Builder::new()
            .name("myvm-dialog".into())
            .spawn(move || {
                let mut dialog = rfd::FileDialog::new();
                if let Some(dir) = start_dir {
                    dialog = dialog.set_directory(dir);
                }
                let picked = if target.picks_folder() {
                    dialog.pick_folder()
                } else {
                    dialog
                        .add_filter(disc_filter, &["iso"])
                        .add_filter(all_filter, &["*"])
                        .pick_file()
                };
                let _ = tx.send(picked);
            })
            .map(|_| Self { target, rx })
    }
}

fn downloads_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .map(|home| PathBuf::from(home).join("Downloads"))
        .filter(|dir| dir.is_dir())
}

fn iso_start_dir(current: &str) -> Option<PathBuf> {
    Path::new(current.trim())
        .parent()
        .filter(|dir| dir.is_dir())
        .map(Path::to_path_buf)
        .or_else(downloads_dir)
}

fn firmware_start_dir(current: &str) -> Option<PathBuf> {
    let path = Path::new(current.trim());
    path.is_dir().then(|| path.to_path_buf())
}

struct WizardState {
    open: bool,
    name: String,
    preset: GuestPreset,
    vcpus: u32,
    ram_mib: u64,
    disk_gib: u64,
    disk_format: DiskFormat,
    iso: String,
    firmware: String,
    firmware_missing: bool,
    net: bool,
    audio: bool,
    hyperv: bool,
    tpm: bool,
    error: Option<String>,
}

impl WizardState {
    fn new() -> Self {
        Self {
            open: false,
            name: String::new(),
            preset: GuestPreset::Linux,
            vcpus: 2,
            ram_mib: 4096,
            disk_gib: 16,
            disk_format: DiskFormat::Qcow2,
            iso: String::new(),
            firmware: detect_firmware_dir().display().to_string(),
            firmware_missing: false,
            net: true,
            audio: true,
            hyperv: true,
            tpm: false,
            error: None,
        }
    }

    fn apply_preset(&mut self, preset: GuestPreset) {
        self.preset = preset;
        match preset {
            GuestPreset::Linux => {
                self.vcpus = 2;
                self.ram_mib = 4096;
                self.disk_gib = 16;
                self.disk_format = DiskFormat::Qcow2;
                self.tpm = false;
            }
            GuestPreset::Windows11 => {
                self.vcpus = 4;
                self.ram_mib = 4096;
                self.disk_gib = 64;
                self.disk_format = DiskFormat::Vhdx;
                self.tpm = true;
                self.hyperv = true;
            }
            GuestPreset::Custom => {}
        }
    }
}

struct ManagerApp {
    vms_dir: PathBuf,
    settings_path: PathBuf,
    theme: Theme,
    locale: Locale,
    vms: Vec<VmEntry>,
    selected: Option<usize>,
    tab: DetailTab,
    status_banner: Option<(bool, String)>,

    live_states: Arc<Mutex<HashMap<PathBuf, VmLiveStatus>>>,
    poll_paths: Arc<Mutex<Vec<PathBuf>>>,
    poll_stop: Arc<AtomicBool>,
    poll_thread: Option<JoinHandle<()>>,

    host_usb: Vec<usb::HostUsbInfo>,
    host_serial: Vec<devices::HostSerialInfo>,

    iso_input: String,
    snap_name: String,
    snap_desc: String,
    snapshots: Vec<SnapshotEntry>,
    com2_input: String,
    forward_inputs: Vec<String>,

    wizard: WizardState,
    dialog: Option<PendingDialog>,

    docker: DockerPanel,
    docker_selected: bool,
    docker_autostart_checked: bool,

    tray: Option<TrayHandle>,
    hidden_in_tray: bool,
    close_prompt_open: bool,
    close_prompt_remember: bool,
    stopping_to_quit: bool,
    allow_close: bool,
}

impl ManagerApp {
    fn new(vms_dir: PathBuf) -> Self {
        let settings_path = manager_settings::settings_path(&vms_dir);
        let settings = ManagerSettings::load(&settings_path);
        let vms = list_vms_in(&vms_dir).unwrap_or_default();
        let mut docker = DockerPanel::new(vms_dir.clone());
        docker.set_engine(find_engine(&vms).map(|i| vms[i].clone()));
        let initial_paths: Vec<PathBuf> = vms.iter().map(VmEntry::run_state_path).collect();
        let live_states = Arc::new(Mutex::new(HashMap::new()));
        let poll_paths = Arc::new(Mutex::new(initial_paths));
        let poll_stop = Arc::new(AtomicBool::new(false));

        let states_bg = Arc::clone(&live_states);
        let paths_bg = Arc::clone(&poll_paths);
        let stop_bg = Arc::clone(&poll_stop);
        let poll_thread = thread::Builder::new()
            .name("myvm-mgr-poll".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    let paths = paths_bg.lock().unwrap().clone();
                    let mut fresh = HashMap::new();
                    for p in paths {
                        if let Some(st) = query_status(&p) {
                            fresh.insert(p, st);
                        }
                    }
                    *states_bg.lock().unwrap() = fresh;
                    for _ in 0..10 {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            })
            .ok();

        let host_usb = usb::list_host_devices().unwrap_or_default();
        let host_serial = devices::list_host_serial_ports().unwrap_or_default();

        let mut app = Self {
            vms_dir,
            settings_path,
            theme: settings.theme,
            locale: settings.locale,
            vms,
            selected: None,
            tab: DetailTab::Overview,
            status_banner: None,
            live_states,
            poll_paths,
            poll_stop,
            poll_thread,
            host_usb,
            host_serial,
            iso_input: String::new(),
            snap_name: String::new(),
            snap_desc: String::new(),
            snapshots: Vec::new(),
            com2_input: String::new(),
            forward_inputs: Vec::new(),
            wizard: WizardState::new(),
            dialog: None,
            docker,
            docker_selected: true,
            docker_autostart_checked: false,
            tray: None,
            hidden_in_tray: false,
            close_prompt_open: false,
            close_prompt_remember: false,
            stopping_to_quit: false,
            allow_close: false,
        };
        if let Some(first) = normal_vm_indices(&app.vms).first().copied() {
            app.select_vm(first);
        }
        app.docker_selected = true;
        app
    }

    fn save_appearance(&mut self) {
        let mut settings = ManagerSettings::load(&self.settings_path);
        settings.theme = self.theme;
        settings.locale = self.locale;
        if let Err(e) = settings.save(&self.settings_path) {
            let msg = match self.locale {
                Locale::EnUs => format!("Could not save preferences: {e}"),
                Locale::ZhTw => format!("無法儲存偏好設定：{e}"),
            };
            self.set_err(msg);
        }
    }

    fn reload_vms(&mut self) {
        let prev_name = self
            .selected
            .and_then(|i| self.vms.get(i))
            .map(|v| v.def.name.clone());
        self.vms = list_vms_in(&self.vms_dir).unwrap_or_default();
        *self.poll_paths.lock().unwrap() = self.vms.iter().map(VmEntry::run_state_path).collect();
        self.docker.set_engine(find_engine(&self.vms).map(|i| self.vms[i].clone()));
        if self.docker_selected {
            return;
        }
        let normal = normal_vm_indices(&self.vms);
        let new_idx = prev_name
            .and_then(|name| normal.iter().copied().find(|&i| self.vms[i].def.name == name))
            .or_else(|| normal.first().copied());
        match new_idx {
            Some(i) => self.select_vm(i),
            None => {
                self.selected = None;
                self.snapshots.clear();
                self.docker_selected = true;
            }
        }
    }

    fn select_vm(&mut self, index: usize) {
        self.docker_selected = false;
        self.selected = Some(index);
        if let Some(entry) = self.vms.get(index) {
            self.iso_input = entry
                .def
                .iso
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            self.com2_input = entry.def.com2.clone().unwrap_or_default();
            self.forward_inputs = entry.def.forwards.clone();
            self.snapshots = list_snapshots(&entry.snapshots_dir()).unwrap_or_default();
        }
    }

    fn set_ok(&mut self, msg: impl Into<String>) {
        self.status_banner = Some((true, msg.into()));
    }

    fn set_err(&mut self, msg: impl Into<String>) {
        self.status_banner = Some((false, msg.into()));
    }

    fn live_status_for(&self, entry: &VmEntry) -> Option<VmLiveStatus> {
        self.live_states
            .lock()
            .unwrap()
            .get(&entry.run_state_path())
            .cloned()
    }

    fn open_dialog(&mut self, target: DialogTarget) {
        if self.dialog.is_some() {
            return;
        }
        let start = match target {
            DialogTarget::OverviewIso => iso_start_dir(&self.iso_input),
            DialogTarget::WizardIso => iso_start_dir(&self.wizard.iso),
            DialogTarget::WizardFirmware => firmware_start_dir(&self.wizard.firmware),
        };
        match PendingDialog::spawn(target, start, self.locale) {
            Ok(dialog) => self.dialog = Some(dialog),
            Err(e) => {
                let msg = match self.locale {
                    Locale::EnUs => format!("Could not open file dialog: {e}"),
                    Locale::ZhTw => format!("無法開啟檔案對話框：{e}"),
                };
                self.set_err(msg);
            }
        }
    }

    fn apply_dialog_pick(&mut self, target: DialogTarget, path: PathBuf) {
        let text = path.display().to_string();
        match target {
            DialogTarget::OverviewIso => self.iso_input = text,
            DialogTarget::WizardIso => self.wizard.iso = text,
            DialogTarget::WizardFirmware => {
                self.wizard.firmware_missing = !path.join("code.fd").is_file();
                self.wizard.firmware = text;
            }
        }
    }

    fn poll_dialog(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.dialog.as_ref() else {
            return;
        };
        match pending.rx.try_recv() {
            Ok(picked) => {
                let target = pending.target;
                self.dialog = None;
                if let Some(path) = picked {
                    self.apply_dialog_pick(target, path);
                }
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            Err(mpsc::TryRecvError::Disconnected) => self.dialog = None,
        }
    }

    fn handle_tray_events(&mut self, ctx: &egui::Context) {
        let events = match &self.tray {
            Some(tray) => tray.poll_events(),
            None => return,
        };
        for ev in events {
            match ev {
                TrayEvent::Show => {
                    self.hidden_in_tray = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayEvent::StartDocker => {
                    self.hidden_in_tray = false;
                    self.docker_selected = true;
                    self.docker.trigger_start(ctx);
                }
                TrayEvent::StopDocker => {
                    self.hidden_in_tray = false;
                    self.docker_selected = true;
                    self.docker.trigger_stop(ctx);
                }
                TrayEvent::StopDockerAndQuit => {
                    self.hidden_in_tray = false;
                    self.docker_selected = true;
                    self.begin_stop_and_quit(ctx);
                }
                TrayEvent::QuitKeepDocker => {
                    self.allow_close = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                TrayEvent::OpenDesktop => {
                    self.hidden_in_tray = false;
                    self.docker_selected = true;
                    self.docker.trigger_open_desktop(ctx);
                }
            }
        }
    }

    fn minimize_to_tray(&mut self, ctx: &egui::Context) {
        self.close_prompt_open = false;
        if let Some(tray) = &self.tray
            && tray.has_main_hwnd()
        {
            self.hidden_in_tray = true;
            tray.hide_main_window();
        } else {
            self.allow_close = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn begin_stop_and_quit(&mut self, ctx: &egui::Context) {
        self.close_prompt_open = false;
        self.stopping_to_quit = true;
        self.docker.trigger_stop(ctx);
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if self.stopping_to_quit && self.docker.is_stopped_for_exit() {
            self.allow_close = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if !ctx.input(|i| i.viewport().close_requested()) || self.allow_close {
            return;
        }
        if self.stopping_to_quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            return;
        }
        if !self.docker.is_active_for_close() {
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        if self.docker.ask_on_close() {
            self.close_prompt_open = true;
            self.close_prompt_remember = false;
        } else {
            match self.docker.close_action() {
                CloseAction::MinimizeToTray => self.minimize_to_tray(ctx),
                CloseAction::StopAndQuit => self.begin_stop_and_quit(ctx),
            }
        }
    }

    fn show_close_prompt(&mut self, ctx: &egui::Context) {
        if !self.close_prompt_open {
            return;
        }
        let l = self.locale;
        let pal = theme::palette_for(self.theme);
        let text_color = ctx.style().visuals.text_color();
        let has_tray = self.tray.as_ref().is_some_and(TrayHandle::has_main_hwnd);
        let mut stop_quit = false;
        let mut keep_bg = false;
        let mut cancel = false;

        egui::Window::new(l.pick("Docker engine is running", "Docker 引擎正在執行"))
            .id(egui::Id::new("myvm_close_prompt"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size([430.0, 0.0])
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new(if has_tray {
                        l.pick(
                            "The Docker engine VM is still running in the background. You can cleanly stop it now to free memory, or minimize MyVM to the system tray.",
                            "Docker 引擎虛擬機仍在背景執行。您可以立即安全停止引擎以釋放記憶體，或將 MyVM 縮小至系統匣繼續執行。",
                        )
                    } else {
                        l.pick(
                            "The Docker engine VM is still running in the background. You can cleanly stop it now to free memory, or exit the manager while Docker keeps running.",
                            "Docker 引擎虛擬機仍在背景執行。您可以立即安全停止引擎以釋放記憶體，或僅關閉管理員並保留 Docker 執行。",
                        )
                    })
                    .color(pal.secondary),
                );
                ui.add_space(8.0);
                ui.checkbox(
                    &mut self.close_prompt_remember,
                    l.pick("Remember my choice (don't ask again)", "記住我的選擇（不再詢問）"),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if icons::icon_button(ui, Icon::Power, l.pick("Stop Docker & Quit", "停止 Docker 並結束"), pal.red)
                        .clicked()
                    {
                        stop_quit = true;
                    }
                    let bg_label = if has_tray {
                        l.pick("Minimize to tray", "縮小至系統匣")
                    } else {
                        l.pick("Keep running", "保留於背景")
                    };
                    if icons::icon_button(ui, Icon::Container, bg_label, pal.accent).clicked() {
                        keep_bg = true;
                    }
                    if icons::icon_button(ui, Icon::Close, l.pick("Cancel", "取消"), text_color).clicked() {
                        cancel = true;
                    }
                });
            });

        if stop_quit {
            if self.close_prompt_remember {
                self.docker.set_close_preferences(false, CloseAction::StopAndQuit, l);
            }
            self.begin_stop_and_quit(ctx);
        } else if keep_bg {
            if self.close_prompt_remember {
                self.docker.set_close_preferences(false, CloseAction::MinimizeToTray, l);
            }
            self.minimize_to_tray(ctx);
        } else if cancel {
            self.close_prompt_open = false;
        }
    }

    fn show_stopping_modal(&mut self, ctx: &egui::Context) {
        if !self.stopping_to_quit {
            return;
        }
        let l = self.locale;
        let pal = theme::palette_for(self.theme);
        let text_color = ctx.style().visuals.text_color();
        let stopping = self.docker.is_stopping();
        let elapsed = self.docker.stop_elapsed().map_or(0, |d| d.as_secs());
        let err = (!stopping).then(|| self.docker.last_error().map(str::to_owned)).flatten();

        let mut retry = false;
        let mut exit_anyway = false;
        let mut cancel = false;

        egui::Window::new(l.pick("Stopping Docker…", "正在停止 Docker…"))
            .id(egui::Id::new("myvm_stopping_to_quit"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size([400.0, 0.0])
            .show(ctx, |ui| {
                if stopping || err.is_none() {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new());
                        let text = match l {
                            Locale::EnUs => format!("Shutting down the Docker engine cleanly… {elapsed}s"),
                            Locale::ZhTw => format!("正在安全關閉 Docker 引擎… {elapsed} 秒"),
                        };
                        ui.label(text);
                    });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.small_button(l.pick("Exit without waiting", "直接結束（不等待）")).clicked() {
                            exit_anyway = true;
                        }
                        if ui.small_button(l.pick("Cancel", "取消")).clicked() {
                            cancel = true;
                        }
                    });
                } else if let Some(error) = &err {
                    ui.colored_label(pal.red, error);
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if icons::icon_button(ui, Icon::Reset, l.pick("Try again", "重試"), pal.accent).clicked() {
                            retry = true;
                        }
                        if icons::icon_button(ui, Icon::Close, l.pick("Exit anyway", "仍然結束"), pal.red).clicked() {
                            exit_anyway = true;
                        }
                        if icons::icon_button(ui, Icon::Close, l.pick("Cancel", "取消"), text_color).clicked() {
                            cancel = true;
                        }
                    });
                }
            });

        if retry {
            self.docker.trigger_stop(ctx);
        } else if exit_anyway {
            self.allow_close = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if cancel {
            self.stopping_to_quit = false;
        }
    }
}

impl Drop for ManagerApp {
    fn drop(&mut self) {
        self.poll_stop.store(true, Ordering::Release);
        if let Some(h) = self.poll_thread.take() {
            let _ = h.join();
        }
    }
}

pub(crate) fn open_in_explorer(path: &Path) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
    #[cfg(not(windows))]
    let _ = path;
}

pub(crate) fn open_url(url: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(url).spawn();
    }
    #[cfg(not(windows))]
    let _ = url;
}

fn icon_label(ui: &mut egui::Ui, icon: Icon, text: &str) {
    let muted = theme::palette(ui).muted;
    ui.horizontal(|ui| {
        icons::inline(ui, icon, 14.0, muted);
        ui.label(text);
    });
}

impl eframe::App for ManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_secs(1));
        i18n::set_locale(ctx, self.locale);
        self.poll_dialog(ctx);

        if let Some(tray) = &self.tray
            && !tray.has_main_hwnd()
            && !self.hidden_in_tray
        {
            let hwnd = tray::capture_current_thread_window();
            if hwnd != 0 {
                tray.set_main_hwnd(hwnd);
            }
        }
        self.handle_tray_events(ctx);

        let l = self.locale;
        let pal = theme::palette_for(self.theme);

        let engine_live = find_engine(&self.vms).and_then(|i| self.live_status_for(&self.vms[i]));
        let engine_running = engine_live.is_some();
        let display = engine_live.and_then(|live| live.display);
        if self.docker.tick(ctx, engine_running, display) {
            self.reload_vms();
        }
        if !self.docker_autostart_checked {
            self.docker_autostart_checked = true;
            self.docker.start_on_open(ctx);
        }
        if let Some(tray) = &self.tray {
            tray.update_status(self.docker.tray_status(self.locale));
        }
        self.handle_close_request(ctx);

        egui::SidePanel::left("vm_sidebar")
            .resizable(true)
            .default_width(260.0)
            .show(ctx, |ui| {
                // Pinned bottom bar for Theme (Light/Dark) and Language (en-US / zh-TW).
                egui::TopBottomPanel::bottom("sidebar_appearance_footer")
                    .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(0, 4)))
                    .show_inside(ui, |ui| {
                        ui.separator();
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let (theme_icon, theme_label, theme_tint) = if self.theme.is_dark() {
                                (Icon::Sun, l.pick("Light", "淺色"), pal.amber)
                            } else {
                                (Icon::Moon, l.pick("Dark", "深色"), pal.accent)
                            };
                            let theme_tip = l.pick("Switch Light / Dark theme", "切換淺色 / 深色主題");
                            if icons::small_icon_button(ui, theme_icon, theme_label, theme_tint)
                                .on_hover_text(theme_tip)
                                .clicked()
                            {
                                self.theme = self.theme.toggle();
                                theme::apply(ctx, self.theme);
                                self.save_appearance();
                            }

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let lang_tip = match l {
                                    Locale::EnUs => format!("Language: {} (click to switch to zh-TW)", l.code()),
                                    Locale::ZhTw => format!("目前語言：{}（點選切換至 en-US）", l.code()),
                                };
                                if icons::small_icon_button(ui, Icon::Globe, self.locale.native_name(), pal.accent)
                                    .on_hover_text(lang_tip)
                                    .clicked()
                                {
                                    self.locale = self.locale.toggle();
                                    i18n::set_locale(ctx, self.locale);
                                    self.save_appearance();
                                }
                            });
                        });
                    });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    icons::logo(ui, 28.0);
                    ui.label(egui::RichText::new("MyVM").strong().size(20.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icons::ghost_button(ui, Icon::Refresh, 16.0, l.pick("Refresh VMs", "重新整理虛擬機"))
                            .clicked()
                        {
                            self.reload_vms();
                        }
                        if icons::icon_button(ui, Icon::Plus, l.pick("New VM", "新增 VM"), pal.accent).clicked() {
                            self.wizard = WizardState::new();
                            self.wizard.open = true;
                        }
                    });
                });
                ui.label(
                    egui::RichText::new(self.vms_dir.display().to_string())
                        .small()
                        .color(pal.muted),
                );
                ui.separator();

                let (docker_color, docker_caption) = self.docker.sidebar_status(pal, l);
                let mut docker_clicked = false;
                ui.horizontal(|ui| {
                    icons::dot(ui, docker_color);
                    icons::inline(ui, Icon::Container, 16.0, pal.accent);
                    let mut job = egui::text::LayoutJob::default();
                    job.append(
                        "Docker",
                        0.0,
                        egui::TextFormat::simple(
                            egui::FontId::proportional(14.0),
                            ui.visuals().strong_text_color(),
                        ),
                    );
                    job.append(
                        &format!("\n{docker_caption}"),
                        0.0,
                        egui::TextFormat::simple(egui::FontId::proportional(11.0), pal.muted),
                    );
                    if ui.selectable_label(self.docker_selected, job).clicked() {
                        docker_clicked = true;
                    }
                });
                if docker_clicked {
                    self.docker_selected = true;
                }
                ui.separator();

                let mut clicked = None;
                egui::ScrollArea::vertical().show(ui, |ui| {
                    let normal = normal_vm_indices(&self.vms);
                    if normal.is_empty() {
                        ui.add_space(16.0);
                        ui.label(
                            egui::RichText::new(l.pick(
                                "No VMs yet. Click 'New VM' to create one.",
                                "尚無虛擬機。點選「新增 VM」建立一台。",
                            ))
                            .color(pal.secondary),
                        );
                    }
                    for idx in normal {
                        let entry = &self.vms[idx];
                        let running = self.live_status_for(entry).is_some();
                        let is_selected = !self.docker_selected && self.selected == Some(idx);
                        ui.horizontal(|ui| {
                            icons::status_dot(ui, running);
                            icons::inline(ui, Icon::Monitor, 16.0, pal.accent);
                            let mut job = egui::text::LayoutJob::default();
                            job.append(
                                &entry.def.name,
                                0.0,
                                egui::TextFormat::simple(
                                    egui::FontId::proportional(14.0),
                                    ui.visuals().strong_text_color(),
                                ),
                            );
                            job.append(
                                &format!("\n{} vCPU · {} MiB", entry.def.vcpus, entry.def.ram_mib),
                                0.0,
                                egui::TextFormat::simple(
                                    egui::FontId::proportional(11.0),
                                    pal.muted,
                                ),
                            );
                            if ui.selectable_label(is_selected, job).clicked() {
                                clicked = Some(idx);
                            }
                        });
                    }
                });
                if let Some(i) = clicked {
                    self.select_vm(i);
                }
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some((ok, msg)) = self.status_banner.clone() {
                let (icon, color) = if ok {
                    (Icon::Check, pal.green)
                } else {
                    (Icon::Warning, pal.red)
                };
                ui.horizontal(|ui| {
                    icons::inline(ui, icon, 16.0, color);
                    ui.colored_label(color, &msg);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icons::ghost_button(ui, Icon::Close, 12.0, l.pick("Close", "關閉")).clicked() {
                            self.status_banner = None;
                        }
                    });
                });
                ui.separator();
            }

            if self.docker_selected {
                self.docker.show(ui);
                return;
            }

            let Some(sel) = self.selected else {
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        icons::logo(ui, 96.0);
                        ui.add_space(12.0);
                        ui.heading(l.pick("Welcome to MyVM", "歡迎使用 MyVM"));
                        ui.add_space(8.0);
                        ui.label(
                            egui::RichText::new(l.pick(
                                "Create a virtual machine or select one from the sidebar.",
                                "請建立新的虛擬機，或從左側欄選擇一台。",
                            ))
                            .color(pal.secondary),
                        );
                        ui.add_space(12.0);
                        if icons::icon_button(ui, Icon::Plus, l.pick("Create New VM", "建立新虛擬機"), pal.accent)
                            .clicked()
                        {
                            self.wizard = WizardState::new();
                            self.wizard.open = true;
                        }
                    });
                });
                return;
            };

            if sel >= self.vms.len() {
                self.selected = None;
                return;
            }

            let entry = self.vms[sel].clone();
            let live = self.live_status_for(&entry);
            let running = live.is_some();

            let text_color = ui.visuals().text_color();
            ui.horizontal(|ui| {
                ui.heading(&entry.def.name);
                icons::status_dot(ui, running);
                if running {
                    ui.colored_label(pal.green, l.pick("Running", "執行中"));
                } else {
                    ui.colored_label(pal.muted, l.pick("Stopped", "已停止"));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !running
                        && icons::icon_button(ui, Icon::Trash, l.pick("Delete", "刪除"), pal.red).clicked()
                    {
                        match delete_vm_dir(&entry) {
                            Ok(()) => {
                                let msg = match l {
                                    Locale::EnUs => format!("Deleted VM '{}'", entry.def.name),
                                    Locale::ZhTw => format!("已刪除虛擬機「{}」", entry.def.name),
                                };
                                self.set_ok(msg);
                                self.reload_vms();
                                return;
                            }
                            Err(e) => {
                                let msg = match l {
                                    Locale::EnUs => format!("Delete failed: {e}"),
                                    Locale::ZhTw => format!("刪除失敗：{e}"),
                                };
                                self.set_err(msg);
                            }
                        }
                    }
                    if running {
                        if icons::icon_button(ui, Icon::Stop, l.pick("Stop", "停止"), pal.red).clicked() {
                            match send_request(&entry.run_state_path(), &IpcRequest::Stop) {
                                Ok(IpcResponse::Ok { message }) => self.set_ok(message),
                                Ok(IpcResponse::Error { message }) => self.set_err(message),
                                Err(e) => self.set_err(e),
                                _ => {}
                            }
                        }
                        if icons::icon_button(ui, Icon::Reset, l.pick("Reset", "重新啟動"), text_color).clicked() {
                            match send_request(&entry.run_state_path(), &IpcRequest::Reset) {
                                Ok(IpcResponse::Ok { message }) => self.set_ok(message),
                                Ok(IpcResponse::Error { message }) => self.set_err(message),
                                Err(e) => self.set_err(e),
                                _ => {}
                            }
                        }
                    } else if icons::icon_button(ui, Icon::Play, l.pick("Start (GUI)", "啟動 (GUI)"), pal.green)
                        .clicked()
                    {
                        match spawn_vm_process(&entry, true) {
                            Ok(pid) => {
                                let msg = match l {
                                    Locale::EnUs => format!("Started '{}' (PID {pid})", entry.def.name),
                                    Locale::ZhTw => format!("已啟動「{}」(PID {pid})", entry.def.name),
                                };
                                self.set_ok(msg);
                            }
                            Err(e) => {
                                let msg = match l {
                                    Locale::EnUs => format!("Failed to start VM: {e}"),
                                    Locale::ZhTw => format!("無法啟動虛擬機：{e}"),
                                };
                                self.set_err(msg);
                            }
                        }
                    }
                });
            });

            if let Some(st) = &live {
                ui.add_space(4.0);
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(format!("PID: {}", st.pid));
                        ui.separator();
                        ui.label(match l {
                            Locale::EnUs => format!("Uptime: {}s", st.uptime_secs),
                            Locale::ZhTw => format!("執行時間：{} 秒", st.uptime_secs),
                        });
                        ui.separator();
                        ui.label(match l {
                            Locale::EnUs => format!("Exits: {} ({:.0}/s)", st.total_exits, st.exits_per_sec),
                            Locale::ZhTw => format!("退出次數：{} ({:.0}/秒)", st.total_exits, st.exits_per_sec),
                        });
                        if let Some(iso) = &st.iso_path {
                            ui.separator();
                            ui.label(format!("ISO: {iso}"));
                        }
                    });
                });
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if icons::tab_button(
                    ui,
                    Icon::Info,
                    l.pick("Overview & Devices", "總覽與裝置"),
                    self.tab == DetailTab::Overview,
                )
                .clicked()
                {
                    self.tab = DetailTab::Overview;
                }
                if icons::tab_button(
                    ui,
                    Icon::Sliders,
                    l.pick("Hardware & Ports", "硬體與連接埠"),
                    self.tab == DetailTab::Settings,
                )
                .clicked()
                {
                    self.tab = DetailTab::Settings;
                }
                if icons::tab_button(
                    ui,
                    Icon::Layers,
                    l.pick("Snapshots", "快照"),
                    self.tab == DetailTab::Snapshots,
                )
                .clicked()
                {
                    self.tab = DetailTab::Snapshots;
                }
            });
            ui.separator();

            match self.tab {
                DetailTab::Overview => self.show_overview_tab(ui, sel, &entry, live.as_ref()),
                DetailTab::Settings => self.show_settings_tab(ui, sel, running),
                DetailTab::Snapshots => self.show_snapshots_tab(ui, &entry, running),
            }
        });

        self.show_wizard_window(ctx);
        self.show_close_prompt(ctx);
        self.show_stopping_modal(ctx);
    }
}

impl ManagerApp {
    fn show_overview_tab(
        &mut self,
        ui: &mut egui::Ui,
        sel: usize,
        entry: &VmEntry,
        live: Option<&VmLiveStatus>,
    ) {
        let pal = theme::palette(ui);
        let l = self.locale;
        let text_color = ui.visuals().text_color();
        let on = l.pick("On", "開啟");
        let off = l.pick("Off", "關閉");

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.strong(l.pick("Configuration", "組態"));
            egui::Grid::new("vm_summary_grid").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
                icon_label(ui, Icon::File, l.pick("Config file:", "設定檔："));
                ui.label(entry.config_path.display().to_string());
                ui.end_row();
                icon_label(ui, Icon::File, l.pick("Log file:", "紀錄檔："));
                ui.horizontal(|ui| {
                    let log = vm_log_path(entry);
                    ui.label(log.display().to_string());
                    let exists = log.exists();
                    ui.add_enabled_ui(exists, |ui| {
                        if icons::small_icon_button(ui, Icon::FolderOpen, l.pick("Open", "開啟"), text_color).clicked()
                        {
                            open_in_explorer(&log);
                        }
                    });
                });
                ui.end_row();
                icon_label(ui, Icon::Cpu, l.pick("CPU / RAM:", "CPU / 記憶體："));
                ui.label(format!("{} vCPU, {} MiB", entry.def.vcpus, entry.def.ram_mib));
                ui.end_row();
                icon_label(ui, Icon::Disk, l.pick("Disk (NVMe):", "磁碟 (NVMe)："));
                ui.label(
                    entry
                        .resolved_disk()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| l.pick("(none)", "（無）").to_owned()),
                );
                ui.end_row();
                icon_label(ui, Icon::Network, l.pick("Network / Audio:", "網路 / 音效："));
                ui.label(format!(
                    "e1000e NAT: {}  |  Intel HDA: {}",
                    if entry.def.net {
                        l.pick("On (10.0.2.15/24)", "開啟 (10.0.2.15/24)")
                    } else {
                        off
                    },
                    if entry.def.audio { on } else { off }
                ));
                ui.end_row();
                icon_label(ui, Icon::Shield, l.pick("Platform:", "平台功能："));
                ui.label(format!(
                    "TPM 2.0: {}  |  Hyper-V: {}  |  COM2: {}",
                    if entry.def.tpm { on } else { off },
                    if entry.def.hyperv { on } else { off },
                    entry.def.com2.as_deref().unwrap_or(off),
                ));
                ui.end_row();
            });

            ui.add_space(12.0);
            icons::section_header(
                ui,
                Icon::Disc,
                if live.is_some() {
                    l.pick("Optical Disc (Live AHCI ATAPI Hot-Swap)", "光碟機（即時熱插拔 AHCI ATAPI）")
                } else {
                    l.pick("Optical Disc (ISO)", "光碟映像檔 (ISO)")
                },
            );
            let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y + 6.0);
            ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icons::icon_button(ui, Icon::Eject, l.pick("Eject", "退出"), text_color).clicked() {
                    self.iso_input.clear();
                    if live.is_some() {
                        match send_request(&entry.run_state_path(), &IpcRequest::SwapIso { path: None }) {
                            Ok(IpcResponse::Ok { message }) => self.set_ok(message),
                            Ok(IpcResponse::Error { message }) => self.set_err(message),
                            Err(e) => self.set_err(e),
                            _ => {}
                        }
                    } else {
                        self.vms[sel].def.iso = None;
                        let _ = self.vms[sel].def.save(&self.vms[sel].config_path);
                        self.set_ok(l.pick("Cleared ISO in vm.toml", "已清除 vm.toml 中的 ISO 設定"));
                    }
                }
                let set_label = if live.is_some() {
                    l.pick("Insert / Swap", "插入 / 更換")
                } else {
                    l.pick("Set ISO", "設定 ISO")
                };
                if icons::icon_button(ui, Icon::Disc, set_label, text_color).clicked() {
                    let trimmed = self.iso_input.trim().to_owned();
                    let opt = (!trimmed.is_empty()).then_some(trimmed);
                    if live.is_some() {
                        match send_request(&entry.run_state_path(), &IpcRequest::SwapIso { path: opt }) {
                            Ok(IpcResponse::Ok { message }) => self.set_ok(message),
                            Ok(IpcResponse::Error { message }) => self.set_err(message),
                            Err(e) => self.set_err(e),
                            _ => {}
                        }
                    } else {
                        self.vms[sel].def.iso = opt.map(PathBuf::from);
                        match self.vms[sel].def.save(&self.vms[sel].config_path) {
                            Ok(()) => self.set_ok(l.pick("Updated ISO in vm.toml", "已更新 vm.toml 中的 ISO 設定")),
                            Err(e) => self.set_err(match l {
                                Locale::EnUs => format!("Save failed: {e}"),
                                Locale::ZhTw => format!("儲存失敗：{e}"),
                            }),
                        }
                    }
                }
                let dialog_idle = self.dialog.is_none();
                if ui
                    .add_enabled_ui(dialog_idle, |ui| {
                        icons::icon_button(ui, Icon::FolderOpen, l.pick("Browse…", "瀏覽…"), text_color)
                    })
                    .inner
                    .clicked()
                {
                    self.open_dialog(DialogTarget::OverviewIso);
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.iso_input)
                        .hint_text(l.pick("Path to .iso file", ".iso 檔案路徑"))
                        .desired_width(ui.available_width()),
                );
            });

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                icons::inline(ui, Icon::Usb, 16.0, pal.accent);
                ui.strong(l.pick("Host USB Devices (xHCI Passthrough)", "主機 USB 裝置（xHCI 直通）"));
                if icons::small_icon_button(ui, Icon::Refresh, l.pick("Refresh USB", "重新整理 USB"), text_color)
                    .clicked()
                {
                    self.host_usb = usb::list_host_devices().unwrap_or_default();
                }
            });
            if let Some(st) = live
                && !st.usb_devices.is_empty()
            {
                ui.label(l.pick("Hot-plugged in running VM:", "已熱插拔至執行中 VM："));
                for (port, label) in &st.usb_devices {
                    ui.horizontal(|ui| {
                        ui.label(match l {
                            Locale::EnUs => format!("Port {port}: {label}"),
                            Locale::ZhTw => format!("連接埠 {port}：{label}"),
                        });
                        if icons::small_icon_button(ui, Icon::Unplug, l.pick("Detach", "移除"), text_color).clicked() {
                            match send_request(&entry.run_state_path(), &IpcRequest::DetachUsb { port: *port }) {
                                Ok(IpcResponse::Ok { message }) => self.set_ok(message),
                                Ok(IpcResponse::Error { message }) => self.set_err(message),
                                Err(e) => self.set_err(e),
                                _ => {}
                            }
                        }
                    });
                }
            }
            egui::Grid::new("host_usb_grid")
                .num_columns(3)
                .spacing([16.0, 6.0])
                .show(ui, |ui| {
                    for dev in self.host_usb.clone() {
                        let id = format!("{:04x}:{:04x}", dev.vendor_id, dev.product_id);
                        let name = dev.product.as_deref().unwrap_or(l.pick("USB Device", "USB 裝置"));
                        let driver = dev.driver.as_deref().unwrap_or("-");
                        ui.monospace(&id);
                        ui.label(format!("{name} [{:?}, {driver}]", dev.speed));
                        if live.is_some() {
                            if icons::small_icon_button(ui, Icon::Plug, l.pick("Hot-Plug", "熱插拔"), text_color)
                                .clicked()
                            {
                                match send_request(&entry.run_state_path(), &IpcRequest::AttachUsb { filter: id }) {
                                    Ok(IpcResponse::Ok { message }) => self.set_ok(message),
                                    Ok(IpcResponse::Error { message }) => self.set_err(message),
                                    Err(e) => self.set_err(e),
                                    _ => {}
                                }
                            }
                        } else {
                            let pinned = self.vms[sel].def.usb.contains(&id);
                            let (icon, label) = if pinned {
                                (Icon::Unpin, l.pick("Remove", "取消釘選"))
                            } else {
                                (Icon::Pin, l.pick("Pin to VM", "釘選至 VM"))
                            };
                            if icons::small_icon_button(ui, icon, label, text_color).clicked() {
                                if pinned {
                                    self.vms[sel].def.usb.retain(|x| x != &id);
                                } else {
                                    self.vms[sel].def.usb.push(id);
                                }
                                let _ = self.vms[sel].def.save(&self.vms[sel].config_path);
                            }
                        }
                        ui.end_row();
                    }
                });
        });
    }

    fn show_settings_tab(&mut self, ui: &mut egui::Ui, sel: usize, running: bool) {
        let pal = theme::palette(ui);
        let l = self.locale;
        let text_color = ui.visuals().text_color();
        if running {
            ui.colored_label(
                pal.amber,
                l.pick(
                    "VM is running. Saved settings take effect on next start.",
                    "虛擬機正在執行中，儲存的設定將於下次啟動時生效。",
                ),
            );
            ui.add_space(4.0);
        }
        let def = &mut self.vms[sel].def;
        egui::Grid::new("vm_settings_grid").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
            icon_label(ui, Icon::Cpu, l.pick("vCPUs:", "虛擬 CPU："));
            ui.add(egui::Slider::new(&mut def.vcpus, 1..=16));
            ui.end_row();

            icon_label(ui, Icon::Memory, l.pick("RAM (MiB):", "記憶體 (MiB)："));
            ui.add(egui::Slider::new(&mut def.ram_mib, 256..=16384).step_by(256.0));
            ui.end_row();

            icon_label(ui, Icon::Serial, l.pick("COM2 Passthrough:", "COM2 序列埠直通："));
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.com2_input)
                        .hint_text(l.pick("e.g. COM3:115200 or loopback", "例如 COM3:115200 或 loopback"))
                        .desired_width(220.0),
                );
                egui::ComboBox::from_id_salt("com2_picker")
                    .selected_text(l.pick("Pick port", "選擇序列埠"))
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(self.com2_input.is_empty(), l.pick("(none)", "（無）")).clicked() {
                            self.com2_input.clear();
                        }
                        if ui.selectable_label(self.com2_input == "loopback", "loopback").clicked() {
                            self.com2_input = "loopback".into();
                        }
                        for p in &self.host_serial {
                            if ui.selectable_label(self.com2_input == p.name, &p.name).clicked() {
                                self.com2_input = format!("{}:115200", p.name);
                            }
                        }
                    });
            });
            ui.end_row();

            ui.label(l.pick("Devices:", "裝置："));
            ui.vertical(|ui| {
                ui.checkbox(
                    &mut def.net,
                    l.pick("Intel 82574L Network (e1000e user-mode NAT)", "Intel 82574L 網路卡 (e1000e NAT)"),
                );
                ui.checkbox(&mut def.audio, l.pick("Intel ICH9 HD Audio (cpal)", "Intel ICH9 HD 音效 (cpal)"));
                ui.checkbox(
                    &mut def.hyperv,
                    l.pick("Hyper-V Enlightenments (Windows acceleration)", "Hyper-V 強化加速（Windows 最佳化）"),
                );
                ui.checkbox(&mut def.tpm, l.pick("TPM 2.0 CRB Device (Windows 11)", "TPM 2.0 CRB 裝置（Windows 11）"));
                ui.checkbox(&mut def.large_pages, l.pick("Large-page Guest RAM", "大頁面客體記憶體"));
                ui.checkbox(&mut def.hud, l.pick("Show Stats HUD on startup", "啟動時顯示效能統計 HUD"));
            });
            ui.end_row();

            icon_label(ui, Icon::Network, l.pick("Port Forwards:", "連接埠轉發："));
            ui.vertical(|ui| {
                let mut remove = None;
                for (i, row) in self.forward_inputs.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(row)
                                .hint_text("tcp:127.0.0.1:2375:2375")
                                .desired_width(220.0),
                        );
                        if ui.small_button(l.pick("Remove", "移除")).clicked() {
                            remove = Some(i);
                        }
                    });
                }
                if let Some(i) = remove {
                    self.forward_inputs.remove(i);
                }
                if icons::icon_button(ui, Icon::Plus, l.pick("Add Forward", "新增轉發"), text_color).clicked() {
                    self.forward_inputs.push(String::new());
                }
            });
            ui.end_row();
        });

        ui.add_space(10.0);
        if icons::icon_button(ui, Icon::Save, l.pick("Save Settings", "儲存設定"), text_color).clicked() {
            let trimmed = self.com2_input.trim();
            let mut candidate = self.vms[sel].def.clone();
            candidate.com2 = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            candidate.forwards = self
                .forward_inputs
                .iter()
                .map(|row| row.trim().to_owned())
                .filter(|row| !row.is_empty())
                .collect();
            match candidate.parsed_forwards() {
                Err(e) => self.set_err(match l {
                    Locale::EnUs => format!("Port forwards: {e}"),
                    Locale::ZhTw => format!("連接埠轉發格式錯誤：{e}"),
                }),
                Ok(_) => {
                    self.vms[sel].def = candidate;
                    match self.vms[sel].def.save(&self.vms[sel].config_path) {
                        Ok(()) => self.set_ok(l.pick("Saved vm.toml", "已儲存 vm.toml")),
                        Err(e) => self.set_err(match l {
                            Locale::EnUs => format!("Failed to save vm.toml: {e}"),
                            Locale::ZhTw => format!("無法儲存 vm.toml：{e}"),
                        }),
                    }
                }
            }
        }
    }

    fn show_snapshots_tab(&mut self, ui: &mut egui::Ui, entry: &VmEntry, running: bool) {
        let pal = theme::palette(ui);
        let l = self.locale;
        let text_color = ui.visuals().text_color();
        if running {
            ui.colored_label(
                pal.amber,
                l.pick(
                    "Stop the VM before creating or restoring disk snapshots.",
                    "請先停止虛擬機，再建立或還原磁碟快照。",
                ),
            );
            ui.add_space(6.0);
        }

        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.snap_name)
                    .hint_text(l.pick("snapshot-name", "快照名稱"))
                    .desired_width(160.0),
            );
            ui.add(
                egui::TextEdit::singleline(&mut self.snap_desc)
                    .hint_text(l.pick("Optional description", "說明（選填）"))
                    .desired_width(220.0),
            );
            let can_create = !running && !self.snap_name.trim().is_empty();
            if ui
                .add_enabled_ui(can_create, |ui| {
                    icons::icon_button(ui, Icon::Camera, l.pick("Create Snapshot", "建立快照"), text_color)
                })
                .inner
                .clicked()
            {
                match entry.resolved_disk() {
                    Some(disk) => {
                        let vars = entry.resolved_vars();
                        match create_snapshot(
                            &entry.snapshots_dir(),
                            &self.snap_name,
                            &self.snap_desc,
                            &disk,
                            vars.as_deref(),
                        ) {
                            Ok(s) => {
                                let msg = match l {
                                    Locale::EnUs => format!("Created snapshot '{}'", s.meta.name),
                                    Locale::ZhTw => format!("已建立快照「{}」", s.meta.name),
                                };
                                self.set_ok(msg);
                                self.snap_name.clear();
                                self.snap_desc.clear();
                                self.snapshots = list_snapshots(&entry.snapshots_dir()).unwrap_or_default();
                            }
                            Err(e) => self.set_err(match l {
                                Locale::EnUs => format!("Snapshot failed: {e}"),
                                Locale::ZhTw => format!("建立快照失敗：{e}"),
                            }),
                        }
                    }
                    None => self.set_err(l.pick("VM has no virtual disk configured", "此虛擬機未設定虛擬磁碟")),
                }
            }
        });

        ui.add_space(8.0);
        ui.separator();

        let snaps = self.snapshots.clone();
        if snaps.is_empty() {
            ui.label(
                egui::RichText::new(l.pick("No snapshots yet.", "尚無快照。")).color(pal.secondary),
            );
            return;
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            for snap in snaps {
                ui.horizontal(|ui| {
                    icons::inline(ui, Icon::Layers, 16.0, pal.accent);
                    ui.strong(&snap.meta.name);
                    ui.label(format!("{:.2} MiB", snap.meta.disk_bytes as f64 / (1024.0 * 1024.0)));
                    if !snap.meta.description.is_empty() {
                        ui.label(format!("— {}", snap.meta.description));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled_ui(!running, |ui| {
                                icons::icon_button(ui, Icon::Trash, l.pick("Delete", "刪除"), pal.red)
                            })
                            .inner
                            .clicked()
                        {
                            match delete_snapshot(&entry.snapshots_dir(), &snap.meta.name) {
                                Ok(()) => {
                                    let msg = match l {
                                        Locale::EnUs => format!("Deleted snapshot '{}'", snap.meta.name),
                                        Locale::ZhTw => format!("已刪除快照「{}」", snap.meta.name),
                                    };
                                    self.set_ok(msg);
                                    self.snapshots = list_snapshots(&entry.snapshots_dir()).unwrap_or_default();
                                }
                                Err(e) => self.set_err(match l {
                                    Locale::EnUs => format!("Delete failed: {e}"),
                                    Locale::ZhTw => format!("刪除失敗：{e}"),
                                }),
                            }
                        }
                        if ui
                            .add_enabled_ui(!running, |ui| {
                                icons::icon_button(ui, Icon::Restore, l.pick("Restore", "還原"), text_color)
                            })
                            .inner
                            .clicked()
                            && let Some(disk) = entry.resolved_disk()
                        {
                            let vars = entry.resolved_vars();
                            match restore_snapshot(&entry.snapshots_dir(), &snap.meta.name, &disk, vars.as_deref()) {
                                Ok(_) => {
                                    let msg = match l {
                                        Locale::EnUs => format!("Restored snapshot '{}'", snap.meta.name),
                                        Locale::ZhTw => format!("已還原快照「{}」", snap.meta.name),
                                    };
                                    self.set_ok(msg);
                                }
                                Err(e) => self.set_err(match l {
                                    Locale::EnUs => format!("Restore failed: {e}"),
                                    Locale::ZhTw => format!("還原失敗：{e}"),
                                }),
                            }
                        }
                    });
                });
                ui.separator();
            }
        });
    }

    fn show_wizard_window(&mut self, ctx: &egui::Context) {
        if !self.wizard.open {
            return;
        }
        let l = self.locale;
        let pal = theme::palette_for(self.theme);
        let mut open = self.wizard.open;
        let mut create_clicked = false;
        let mut cancel_clicked = false;
        let mut browse: Option<DialogTarget> = None;
        let dialog_idle = self.dialog.is_none();
        let text_color = ctx.style().visuals.text_color();

        egui::Window::new(l.pick("New Virtual Machine Wizard", "新增虛擬機精靈"))
            .id(egui::Id::new("myvm_new_vm_wizard"))
            .open(&mut open)
            .resizable(false)
            .default_width(540.0)
            .show(ctx, |ui| {
                egui::Grid::new("wizard_grid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label(l.pick("VM Name:", "虛擬機名稱："));
                    ui.add(egui::TextEdit::singleline(&mut self.wizard.name).desired_width(300.0));
                    ui.end_row();

                    ui.label(l.pick("OS Preset:", "作業系統預設："));
                    ui.horizontal(|ui| {
                        if ui.selectable_label(self.wizard.preset == GuestPreset::Linux, "Linux").clicked() {
                            self.wizard.apply_preset(GuestPreset::Linux);
                        }
                        if ui.selectable_label(self.wizard.preset == GuestPreset::Windows11, "Windows 11").clicked() {
                            self.wizard.apply_preset(GuestPreset::Windows11);
                        }
                        if ui
                            .selectable_label(self.wizard.preset == GuestPreset::Custom, l.pick("Custom", "自訂"))
                            .clicked()
                        {
                            self.wizard.apply_preset(GuestPreset::Custom);
                        }
                    });
                    ui.end_row();

                    ui.label(l.pick("vCPUs:", "虛擬 CPU："));
                    ui.add(egui::Slider::new(&mut self.wizard.vcpus, 1..=16));
                    ui.end_row();

                    ui.label(l.pick("RAM (MiB):", "記憶體 (MiB)："));
                    ui.add(egui::Slider::new(&mut self.wizard.ram_mib, 256..=16384).step_by(256.0));
                    ui.end_row();

                    ui.label(l.pick("Disk Size (GiB):", "磁碟大小 (GiB)："));
                    ui.add(egui::Slider::new(&mut self.wizard.disk_gib, 1..=256));
                    ui.end_row();

                    ui.label(l.pick("Disk Format:", "磁碟格式："));
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.wizard.disk_format, DiskFormat::Qcow2, "QCOW2");
                        ui.selectable_value(&mut self.wizard.disk_format, DiskFormat::Vhdx, "VHDX");
                        ui.selectable_value(&mut self.wizard.disk_format, DiskFormat::Raw, "Raw");
                    });
                    ui.end_row();

                    ui.label(l.pick("Installer ISO:", "安裝光碟 ISO："));
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.wizard.iso)
                                .hint_text(l.pick("(optional) path to .iso", "（選填）.iso 檔案路徑"))
                                .desired_width(300.0),
                        );
                        if ui
                            .add_enabled_ui(dialog_idle, |ui| {
                                icons::icon_button(ui, Icon::FolderOpen, l.pick("Browse…", "瀏覽…"), text_color)
                            })
                            .inner
                            .clicked()
                        {
                            browse = Some(DialogTarget::WizardIso);
                        }
                    });
                    ui.end_row();

                    ui.label(l.pick("OVMF Firmware:", "OVMF 韌體："));
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.wizard.firmware).desired_width(300.0),
                            );
                            if ui
                                .add_enabled_ui(dialog_idle, |ui| {
                                    icons::icon_button(ui, Icon::FolderOpen, l.pick("Browse…", "瀏覽…"), text_color)
                                })
                                .inner
                                .clicked()
                            {
                                browse = Some(DialogTarget::WizardFirmware);
                            }
                        });
                        if self.wizard.firmware_missing {
                            ui.colored_label(
                                pal.red,
                                l.pick("code.fd not found in this folder", "此資料夾內找不到 code.fd"),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label(l.pick("Features:", "功能："));
                    ui.vertical(|ui| {
                        ui.checkbox(&mut self.wizard.net, l.pick("Network (e1000e NAT)", "網路 (e1000e NAT)"));
                        ui.checkbox(&mut self.wizard.audio, l.pick("Audio (Intel HDA)", "音效 (Intel HDA)"));
                        ui.checkbox(
                            &mut self.wizard.hyperv,
                            l.pick("Hyper-V Enlightenments", "Hyper-V 強化加速"),
                        );
                        ui.checkbox(&mut self.wizard.tpm, "TPM 2.0");
                    });
                    ui.end_row();
                });

                if let Some(err) = &self.wizard.error {
                    ui.add_space(4.0);
                    ui.colored_label(pal.red, err);
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if icons::icon_button(ui, Icon::Check, l.pick("Create VM", "建立虛擬機"), pal.green).clicked() {
                        create_clicked = true;
                    }
                    if icons::icon_button(ui, Icon::Close, l.pick("Cancel", "取消"), text_color).clicked() {
                        cancel_clicked = true;
                    }
                });
            });

        if cancel_clicked {
            open = false;
        }

        if let Some(target) = browse {
            self.open_dialog(target);
        }

        if create_clicked {
            let iso = self.wizard.iso.trim();
            let params = CreateVmParams {
                name: self.wizard.name.clone(),
                preset: self.wizard.preset,
                firmware: PathBuf::from(self.wizard.firmware.trim()),
                vcpus: self.wizard.vcpus,
                ram_mib: self.wizard.ram_mib,
                disk_bytes: self.wizard.disk_gib.saturating_mul(1 << 30),
                disk_format: self.wizard.disk_format,
                iso: (!iso.is_empty()).then(|| PathBuf::from(iso)),
                net: self.wizard.net,
                audio: self.wizard.audio,
                hyperv: self.wizard.hyperv,
                tpm: self.wizard.tpm,
            };
            match create_vm_in(&self.vms_dir, &params) {
                Ok(entry) => {
                    open = false;
                    let msg = match l {
                        Locale::EnUs => format!("Created VM '{}' at {}", entry.def.name, entry.dir.display()),
                        Locale::ZhTw => format!("已建立虛擬機「{}」於 {}", entry.def.name, entry.dir.display()),
                    };
                    self.set_ok(msg);
                    self.reload_vms();
                    if let Some(idx) = self.vms.iter().position(|v| v.def.name == entry.def.name) {
                        self.select_vm(idx);
                    }
                }
                Err(e) => self.wizard.error = Some(e.to_string()),
            }
        }

        self.wizard.open = open;
    }
}

/// Launch the desktop `egui` VM Manager window.
pub fn run_manager(vms_dir: Option<PathBuf>) -> Result<(), String> {
    if tray::try_activate_existing() {
        return Ok(());
    }
    let dir = vms_dir.unwrap_or_else(default_vms_dir);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("MyVM Manager")
            .with_inner_size([960.0, 640.0])
            .with_min_inner_size([720.0, 480.0])
            .with_icon(std::sync::Arc::new(icons::app_icon_data(64))),
        ..Default::default()
    };
    // The shared Docker UI opens URLs and terminals through the host, so install the Windows ones
    // before the first frame.
    dockui::host::install(dockui::host::HostActions {
        open_url,
        open_shell: crate::docker::shell::open_shell_for_manager,
        prepare_desktop: crate::docker::host_prepare_desktop,
        show_desktop: crate::docker::host_show_desktop,
        desktop_available: crate::docker::host_desktop_available,
    });
    eframe::run_native(
        "MyVM Manager",
        options,
        Box::new(move |cc| {
            i18n::install_cjk_fonts(&cc.egui_ctx);
            let mut app = ManagerApp::new(dir);
            theme::apply(&cc.egui_ctx, app.theme);
            i18n::set_locale(&cc.egui_ctx, app.locale);
            app.tray = TrayHandle::spawn(cc.egui_ctx.clone(), app.docker.tray_status(app.locale));
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| format!("manager UI failed: {e}"))
}
