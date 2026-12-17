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
use crate::icons::{self, Icon, palette};
use crate::ipc::{IpcRequest, IpcResponse, VmLiveStatus, query_status, send_request, spawn_vm_process, vm_log_path};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DetailTab {
    Overview,
    Settings,
    Snapshots,
}

/// Which control a native file dialog result is delivered to.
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

/// A native file dialog running on its own thread.
///
/// The dialog blocks until the user answers, so it runs off the UI thread and the
/// UI polls `rx` every frame until the answer arrives.
struct PendingDialog {
    target: DialogTarget,
    rx: mpsc::Receiver<Option<PathBuf>>,
}

impl PendingDialog {
    fn spawn(target: DialogTarget, start_dir: Option<PathBuf>) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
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
                        .add_filter("Disc images", &["iso"])
                        .add_filter("All files", &["*"])
                        .pick_file()
                };
                // The receiver is gone only if the manager has closed; nothing to report then.
                let _ = tx.send(picked);
            })
            .map(|_| Self { target, rx })
    }
}

/// The user's Downloads folder, if it exists.
fn downloads_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .map(|home| PathBuf::from(home).join("Downloads"))
        .filter(|dir| dir.is_dir())
}

/// Start folder for an ISO picker: the folder of the current ISO path, else Downloads.
fn iso_start_dir(current: &str) -> Option<PathBuf> {
    Path::new(current.trim())
        .parent()
        .filter(|dir| dir.is_dir())
        .map(Path::to_path_buf)
        .or_else(downloads_dir)
}

/// Start folder for the firmware picker: the current value, if it is an existing folder.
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
    /// Set when the folder picked for firmware has no `code.fd`.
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
    vms: Vec<VmEntry>,
    selected: Option<usize>,
    tab: DetailTab,
    status_banner: Option<(bool, String)>,

    // Live IPC status map populated asynchronously by the poller thread.
    live_states: Arc<Mutex<HashMap<PathBuf, VmLiveStatus>>>,
    poll_paths: Arc<Mutex<Vec<PathBuf>>>,
    poll_stop: Arc<AtomicBool>,
    poll_thread: Option<JoinHandle<()>>,

    // Cached host hardware lists for one-click pickers.
    host_usb: Vec<usb::HostUsbInfo>,
    host_serial: Vec<devices::HostSerialInfo>,

    // Per-VM transient UI fields.
    iso_input: String,
    snap_name: String,
    snap_desc: String,
    snapshots: Vec<SnapshotEntry>,
    com2_input: String,
    /// One editable `forwards` row per port forward (saved to vm.toml on Save).
    forward_inputs: Vec<String>,

    wizard: WizardState,
    /// The file dialog currently open, if any. Only one runs at a time.
    dialog: Option<PendingDialog>,

    /// The Docker panel, which manages the engine VM (the VM whose `vm.toml` has `[docker]`).
    docker: DockerPanel,
    /// The Docker panel is the central view. It is the default, and a VM is selected by clicking it.
    docker_selected: bool,
    /// The "start Docker when MyVM opens" setting has been applied (it runs once, on the first frame).
    docker_autostart_checked: bool,
}

impl ManagerApp {
    fn new(vms_dir: PathBuf) -> Self {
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
        };
        // Keep the first ordinary VM selected behind the Docker panel, so switching back is instant.
        if let Some(first) = normal_vm_indices(&app.vms).first().copied() {
            app.select_vm(first);
        }
        app.docker_selected = true;
        app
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
            // The Docker panel stays in view; a VM selection is re-resolved when a VM is shown again.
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

    /// Open a native file dialog for `target`, unless one is already open.
    fn open_dialog(&mut self, target: DialogTarget) {
        if self.dialog.is_some() {
            return;
        }
        let start = match target {
            DialogTarget::OverviewIso => iso_start_dir(&self.iso_input),
            DialogTarget::WizardIso => iso_start_dir(&self.wizard.iso),
            DialogTarget::WizardFirmware => firmware_start_dir(&self.wizard.firmware),
        };
        match PendingDialog::spawn(target, start) {
            Ok(dialog) => self.dialog = Some(dialog),
            Err(e) => self.set_err(format!("Could not open file dialog: {e}")),
        }
    }

    /// Deliver a finished dialog's pick to the control it was opened from.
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

    /// Check for a finished file dialog without blocking the frame.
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
}

impl Drop for ManagerApp {
    fn drop(&mut self) {
        self.poll_stop.store(true, Ordering::Release);
        if let Some(h) = self.poll_thread.take() {
            let _ = h.join();
        }
    }
}

/// A grid label with a small muted icon in front of it.
/// Open `path` with Windows Explorer, which launches the file's associated program. Errors are ignored.
pub(crate) fn open_in_explorer(path: &Path) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
    #[cfg(not(windows))]
    let _ = path;
}

/// Open `url` in the default browser, through Windows Explorer. Errors are ignored.
pub(crate) fn open_url(url: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(url).spawn();
    }
    #[cfg(not(windows))]
    let _ = url;
}

fn icon_label(ui: &mut egui::Ui, icon: Icon, text: &str) {
    ui.horizontal(|ui| {
        icons::inline(ui, icon, 14.0, palette::MUTED);
        ui.label(text);
    });
}

impl eframe::App for ManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Refresh every second so live telemetry stays crisp even when idle.
        ctx.request_repaint_after(Duration::from_secs(1));
        self.poll_dialog(ctx);

        let engine_running = find_engine(&self.vms).is_some_and(|i| self.live_status_for(&self.vms[i]).is_some());
        if self.docker.tick(ctx, engine_running) {
            self.reload_vms();
        }
        if !self.docker_autostart_checked {
            self.docker_autostart_checked = true;
            self.docker.start_on_open(ctx);
        }

        egui::SidePanel::left("vm_sidebar")
            .resizable(true)
            .default_width(260.0)
            .show(ctx, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    icons::logo(ui, 28.0);
                    ui.label(egui::RichText::new("MyVM").strong().size(20.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icons::ghost_button(ui, Icon::Refresh, 16.0, "Refresh VMs").clicked() {
                            self.reload_vms();
                        }
                        if icons::icon_button(ui, Icon::Plus, "New VM", palette::ACCENT).clicked() {
                            self.wizard = WizardState::new();
                            self.wizard.open = true;
                        }
                    });
                });
                ui.label(
                    egui::RichText::new(self.vms_dir.display().to_string())
                        .small()
                        .weak(),
                );
                ui.separator();

                // The Docker entry is pinned above the VM list. Its engine VM is not listed again.
                let (docker_color, docker_caption) = self.docker.sidebar_status();
                let mut docker_clicked = false;
                ui.horizontal(|ui| {
                    icons::dot(ui, docker_color);
                    icons::inline(ui, Icon::Container, 16.0, palette::ACCENT);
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
                        egui::TextFormat::simple(egui::FontId::proportional(11.0), palette::MUTED),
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
                        ui.label("No VMs yet. Click 'New VM' to create one.");
                    }
                    for idx in normal {
                        let entry = &self.vms[idx];
                        let running = self.live_status_for(entry).is_some();
                        let is_selected = !self.docker_selected && self.selected == Some(idx);
                        ui.horizontal(|ui| {
                            icons::status_dot(ui, running);
                            icons::inline(ui, Icon::Monitor, 16.0, palette::ACCENT);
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
                                    palette::MUTED,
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
                    (Icon::Check, palette::GREEN)
                } else {
                    (Icon::Warning, palette::RED)
                };
                ui.horizontal(|ui| {
                    icons::inline(ui, icon, 16.0, color);
                    ui.colored_label(color, &msg);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icons::ghost_button(ui, Icon::Close, 12.0, "Close").clicked() {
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
                        ui.heading("Welcome to MyVM");
                        ui.add_space(8.0);
                        ui.label("Create a virtual machine or select one from the sidebar.");
                        ui.add_space(12.0);
                        if icons::icon_button(ui, Icon::Plus, "Create New VM", palette::ACCENT).clicked() {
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

            // Header bar with lifecycle actions.
            let text_color = ui.visuals().text_color();
            ui.horizontal(|ui| {
                ui.heading(&entry.def.name);
                icons::status_dot(ui, running);
                if running {
                    ui.colored_label(palette::GREEN, "Running");
                } else {
                    ui.colored_label(palette::MUTED, "Stopped");
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !running && icons::icon_button(ui, Icon::Trash, "Delete", palette::RED).clicked() {
                        match delete_vm_dir(&entry) {
                            Ok(()) => {
                                self.set_ok(format!("Deleted VM '{}'", entry.def.name));
                                self.reload_vms();
                                return;
                            }
                            Err(e) => self.set_err(format!("Delete failed: {e}")),
                        }
                    }
                    if running {
                        if icons::icon_button(ui, Icon::Stop, "Stop", palette::RED).clicked() {
                            match send_request(&entry.run_state_path(), &IpcRequest::Stop) {
                                Ok(IpcResponse::Ok { message }) => self.set_ok(message),
                                Ok(IpcResponse::Error { message }) => self.set_err(message),
                                Err(e) => self.set_err(e),
                                _ => {}
                            }
                        }
                        if icons::icon_button(ui, Icon::Reset, "Reset", text_color).clicked() {
                            match send_request(&entry.run_state_path(), &IpcRequest::Reset) {
                                Ok(IpcResponse::Ok { message }) => self.set_ok(message),
                                Ok(IpcResponse::Error { message }) => self.set_err(message),
                                Err(e) => self.set_err(e),
                                _ => {}
                            }
                        }
                    } else if icons::icon_button(ui, Icon::Play, "Start (GUI)", palette::GREEN).clicked() {
                        match spawn_vm_process(&entry, true) {
                            Ok(pid) => self.set_ok(format!("Started '{}' (PID {pid})", entry.def.name)),
                            Err(e) => self.set_err(format!("Failed to start VM: {e}")),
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
                        ui.label(format!("Uptime: {}s", st.uptime_secs));
                        ui.separator();
                        ui.label(format!("Exits: {} ({:.0}/s)", st.total_exits, st.exits_per_sec));
                        if let Some(iso) = &st.iso_path {
                            ui.separator();
                            ui.label(format!("ISO: {iso}"));
                        }
                    });
                });
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if icons::tab_button(ui, Icon::Info, "Overview & Devices", self.tab == DetailTab::Overview).clicked() {
                    self.tab = DetailTab::Overview;
                }
                if icons::tab_button(ui, Icon::Sliders, "Hardware & Ports", self.tab == DetailTab::Settings).clicked() {
                    self.tab = DetailTab::Settings;
                }
                if icons::tab_button(ui, Icon::Layers, "Snapshots", self.tab == DetailTab::Snapshots).clicked() {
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
        let text_color = ui.visuals().text_color();
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.strong("Configuration");
            egui::Grid::new("vm_summary_grid").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
                icon_label(ui, Icon::File, "Config file:");
                ui.label(entry.config_path.display().to_string());
                ui.end_row();
                icon_label(ui, Icon::File, "Log file:");
                ui.horizontal(|ui| {
                    let log = vm_log_path(entry);
                    ui.label(log.display().to_string());
                    let exists = log.exists();
                    ui.add_enabled_ui(exists, |ui| {
                        if icons::small_icon_button(ui, Icon::FolderOpen, "Open", text_color).clicked() {
                            open_in_explorer(&log);
                        }
                    });
                });
                ui.end_row();
                icon_label(ui, Icon::Cpu, "CPU / RAM:");
                ui.label(format!("{} vCPU(s), {} MiB", entry.def.vcpus, entry.def.ram_mib));
                ui.end_row();
                icon_label(ui, Icon::Disk, "Disk (NVMe):");
                ui.label(
                    entry
                        .resolved_disk()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "(none)".to_owned()),
                );
                ui.end_row();
                icon_label(ui, Icon::Network, "Network / Audio:");
                ui.label(format!(
                    "e1000e NAT: {}  |  Intel HDA: {}",
                    if entry.def.net { "On (10.0.2.15/24)" } else { "Off" },
                    if entry.def.audio { "On" } else { "Off" }
                ));
                ui.end_row();
                icon_label(ui, Icon::Shield, "Platform:");
                ui.label(format!(
                    "TPM 2.0: {}  |  Hyper-V: {}  |  COM2: {}",
                    if entry.def.tpm { "On" } else { "Off" },
                    if entry.def.hyperv { "On" } else { "Off" },
                    entry.def.com2.as_deref().unwrap_or("Off"),
                ));
                ui.end_row();
            });

            ui.add_space(12.0);
            icons::section_header(
                ui,
                Icon::Disc,
                if live.is_some() {
                    "Optical Disc (Live AHCI ATAPI Hot-Swap)"
                } else {
                    "Optical Disc (ISO)"
                },
            );
            // Right-to-left: the buttons take their natural width and the path field fills the rest.
            // Bound the row height: a bare `with_layout` here claims all remaining height and
            // pushes everything below (the USB list) out of view.
            let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y + 6.0);
            ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icons::icon_button(ui, Icon::Eject, "Eject", text_color).clicked() {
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
                        self.set_ok("Cleared ISO in vm.toml");
                    }
                }
                let set_label = if live.is_some() { "Insert / Swap" } else { "Set ISO" };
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
                            Ok(()) => self.set_ok("Updated ISO in vm.toml"),
                            Err(e) => self.set_err(format!("Save failed: {e}")),
                        }
                    }
                }
                let dialog_idle = self.dialog.is_none();
                if ui
                    .add_enabled_ui(dialog_idle, |ui| {
                        icons::icon_button(ui, Icon::FolderOpen, "Browse…", text_color)
                    })
                    .inner
                    .clicked()
                {
                    self.open_dialog(DialogTarget::OverviewIso);
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.iso_input)
                        .hint_text("Path to .iso file")
                        .desired_width(ui.available_width()),
                );
            });

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                icons::inline(ui, Icon::Usb, 16.0, palette::ACCENT);
                ui.strong("Host USB Devices (xHCI Passthrough)");
                if icons::small_icon_button(ui, Icon::Refresh, "Refresh USB", text_color).clicked() {
                    self.host_usb = usb::list_host_devices().unwrap_or_default();
                }
            });
            if let Some(st) = live
                && !st.usb_devices.is_empty()
            {
                ui.label("Hot-plugged in running VM:");
                for (port, label) in &st.usb_devices {
                    ui.horizontal(|ui| {
                        ui.label(format!("Port {port}: {label}"));
                        if icons::small_icon_button(ui, Icon::Unplug, "Detach", text_color).clicked() {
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
                        let name = dev.product.as_deref().unwrap_or("USB Device");
                        let driver = dev.driver.as_deref().unwrap_or("-");
                        ui.monospace(&id);
                        ui.label(format!("{name} [{:?}, {driver}]", dev.speed));
                        if live.is_some() {
                            if icons::small_icon_button(ui, Icon::Plug, "Hot-Plug", text_color).clicked() {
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
                                (Icon::Unpin, "Remove")
                            } else {
                                (Icon::Pin, "Pin to VM")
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
        let text_color = ui.visuals().text_color();
        if running {
            ui.colored_label(
                palette::AMBER,
                "VM is running. Saved settings take effect on next start.",
            );
            ui.add_space(4.0);
        }
        let def = &mut self.vms[sel].def;
        egui::Grid::new("vm_settings_grid").num_columns(2).spacing([16.0, 8.0]).show(ui, |ui| {
            icon_label(ui, Icon::Cpu, "vCPUs:");
            ui.add(egui::Slider::new(&mut def.vcpus, 1..=16));
            ui.end_row();

            icon_label(ui, Icon::Memory, "RAM (MiB):");
            ui.add(egui::Slider::new(&mut def.ram_mib, 256..=16384).step_by(256.0));
            ui.end_row();

            icon_label(ui, Icon::Serial, "COM2 Passthrough:");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.com2_input)
                        .hint_text("e.g. COM3:115200 or loopback")
                        .desired_width(220.0),
                );
                egui::ComboBox::from_id_salt("com2_picker")
                    .selected_text("Pick port")
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(self.com2_input.is_empty(), "(none)").clicked() {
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

            ui.label("Devices:");
            ui.vertical(|ui| {
                ui.checkbox(&mut def.net, "Intel 82574L Network (e1000e user-mode NAT)");
                ui.checkbox(&mut def.audio, "Intel ICH9 HD Audio (cpal)");
                ui.checkbox(&mut def.hyperv, "Hyper-V Enlightenments (Windows acceleration)");
                ui.checkbox(&mut def.tpm, "TPM 2.0 CRB Device (Windows 11)");
                ui.checkbox(&mut def.large_pages, "Large-page Guest RAM");
                ui.checkbox(&mut def.hud, "Show Stats HUD on startup");
            });
            ui.end_row();

            icon_label(ui, Icon::Network, "Port Forwards:");
            ui.vertical(|ui| {
                let mut remove = None;
                for (i, row) in self.forward_inputs.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(row)
                                .hint_text("tcp:127.0.0.1:2375:2375")
                                .desired_width(220.0),
                        );
                        if ui.small_button("Remove").clicked() {
                            remove = Some(i);
                        }
                    });
                }
                if let Some(i) = remove {
                    self.forward_inputs.remove(i);
                }
                if icons::icon_button(ui, Icon::Plus, "Add Forward", text_color).clicked() {
                    self.forward_inputs.push(String::new());
                }
            });
            ui.end_row();
        });

        ui.add_space(10.0);
        if icons::icon_button(ui, Icon::Save, "Save Settings", text_color).clicked() {
            let trimmed = self.com2_input.trim();
            let mut candidate = self.vms[sel].def.clone();
            candidate.com2 = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            candidate.forwards = self
                .forward_inputs
                .iter()
                .map(|row| row.trim().to_owned())
                .filter(|row| !row.is_empty())
                .collect();
            // Validate before touching the saved definition, so a bad row leaves vm.toml as it was.
            match candidate.parsed_forwards() {
                Err(e) => self.set_err(format!("Port forwards: {e}")),
                Ok(_) => {
                    self.vms[sel].def = candidate;
                    match self.vms[sel].def.save(&self.vms[sel].config_path) {
                        Ok(()) => self.set_ok("Saved vm.toml"),
                        Err(e) => self.set_err(format!("Failed to save vm.toml: {e}")),
                    }
                }
            }
        }
    }

    fn show_snapshots_tab(&mut self, ui: &mut egui::Ui, entry: &VmEntry, running: bool) {
        let text_color = ui.visuals().text_color();
        if running {
            ui.colored_label(
                palette::AMBER,
                "Stop the VM before creating or restoring disk snapshots.",
            );
            ui.add_space(6.0);
        }

        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.snap_name)
                    .hint_text("snapshot-name")
                    .desired_width(160.0),
            );
            ui.add(
                egui::TextEdit::singleline(&mut self.snap_desc)
                    .hint_text("Optional description")
                    .desired_width(220.0),
            );
            let can_create = !running && !self.snap_name.trim().is_empty();
            if ui
                .add_enabled_ui(can_create, |ui| {
                    icons::icon_button(ui, Icon::Camera, "Create Snapshot", text_color)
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
                                self.set_ok(format!("Created snapshot '{}'", s.meta.name));
                                self.snap_name.clear();
                                self.snap_desc.clear();
                                self.snapshots = list_snapshots(&entry.snapshots_dir()).unwrap_or_default();
                            }
                            Err(e) => self.set_err(format!("Snapshot failed: {e}")),
                        }
                    }
                    None => self.set_err("VM has no virtual disk configured"),
                }
            }
        });

        ui.add_space(8.0);
        ui.separator();

        let snaps = self.snapshots.clone();
        if snaps.is_empty() {
            ui.label("No snapshots yet.");
            return;
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            for snap in snaps {
                ui.horizontal(|ui| {
                    icons::inline(ui, Icon::Layers, 16.0, palette::ACCENT);
                    ui.strong(&snap.meta.name);
                    ui.label(format!("{:.2} MiB", snap.meta.disk_bytes as f64 / (1024.0 * 1024.0)));
                    if !snap.meta.description.is_empty() {
                        ui.label(format!("— {}", snap.meta.description));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled_ui(!running, |ui| {
                                icons::icon_button(ui, Icon::Trash, "Delete", palette::RED)
                            })
                            .inner
                            .clicked()
                        {
                            match delete_snapshot(&entry.snapshots_dir(), &snap.meta.name) {
                                Ok(()) => {
                                    self.set_ok(format!("Deleted snapshot '{}'", snap.meta.name));
                                    self.snapshots = list_snapshots(&entry.snapshots_dir()).unwrap_or_default();
                                }
                                Err(e) => self.set_err(format!("Delete failed: {e}")),
                            }
                        }
                        if ui
                            .add_enabled_ui(!running, |ui| {
                                icons::icon_button(ui, Icon::Restore, "Restore", text_color)
                            })
                            .inner
                            .clicked()
                            && let Some(disk) = entry.resolved_disk()
                        {
                            let vars = entry.resolved_vars();
                            match restore_snapshot(&entry.snapshots_dir(), &snap.meta.name, &disk, vars.as_deref()) {
                                Ok(_) => self.set_ok(format!("Restored snapshot '{}'", snap.meta.name)),
                                Err(e) => self.set_err(format!("Restore failed: {e}")),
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
        let mut open = self.wizard.open;
        let mut create_clicked = false;
        let mut cancel_clicked = false;
        // Browse clicks are recorded here and handled after the window closure, which
        // borrows the wizard fields.
        let mut browse: Option<DialogTarget> = None;
        let dialog_idle = self.dialog.is_none();
        let text_color = ctx.style().visuals.text_color();

        egui::Window::new("New Virtual Machine Wizard")
            .open(&mut open)
            .resizable(false)
            .default_width(540.0)
            .show(ctx, |ui| {
                egui::Grid::new("wizard_grid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label("VM Name:");
                    ui.add(egui::TextEdit::singleline(&mut self.wizard.name).desired_width(300.0));
                    ui.end_row();

                    ui.label("OS Preset:");
                    ui.horizontal(|ui| {
                        if ui.selectable_label(self.wizard.preset == GuestPreset::Linux, "Linux").clicked() {
                            self.wizard.apply_preset(GuestPreset::Linux);
                        }
                        if ui.selectable_label(self.wizard.preset == GuestPreset::Windows11, "Windows 11").clicked() {
                            self.wizard.apply_preset(GuestPreset::Windows11);
                        }
                        if ui.selectable_label(self.wizard.preset == GuestPreset::Custom, "Custom").clicked() {
                            self.wizard.apply_preset(GuestPreset::Custom);
                        }
                    });
                    ui.end_row();

                    ui.label("vCPUs:");
                    ui.add(egui::Slider::new(&mut self.wizard.vcpus, 1..=16));
                    ui.end_row();

                    ui.label("RAM (MiB):");
                    ui.add(egui::Slider::new(&mut self.wizard.ram_mib, 256..=16384).step_by(256.0));
                    ui.end_row();

                    ui.label("Disk Size (GiB):");
                    ui.add(egui::Slider::new(&mut self.wizard.disk_gib, 1..=256));
                    ui.end_row();

                    ui.label("Disk Format:");
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.wizard.disk_format, DiskFormat::Qcow2, "QCOW2");
                        ui.selectable_value(&mut self.wizard.disk_format, DiskFormat::Vhdx, "VHDX");
                        ui.selectable_value(&mut self.wizard.disk_format, DiskFormat::Raw, "Raw");
                    });
                    ui.end_row();

                    ui.label("Installer ISO:");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.wizard.iso)
                                .hint_text("(optional) path to .iso")
                                .desired_width(300.0),
                        );
                        if ui
                            .add_enabled_ui(dialog_idle, |ui| {
                                icons::icon_button(ui, Icon::FolderOpen, "Browse…", text_color)
                            })
                            .inner
                            .clicked()
                        {
                            browse = Some(DialogTarget::WizardIso);
                        }
                    });
                    ui.end_row();

                    ui.label("OVMF Firmware:");
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.wizard.firmware).desired_width(300.0),
                            );
                            if ui
                                .add_enabled_ui(dialog_idle, |ui| {
                                    icons::icon_button(ui, Icon::FolderOpen, "Browse…", text_color)
                                })
                                .inner
                                .clicked()
                            {
                                browse = Some(DialogTarget::WizardFirmware);
                            }
                        });
                        if self.wizard.firmware_missing {
                            ui.colored_label(palette::RED, "code.fd not found in this folder");
                        }
                    });
                    ui.end_row();

                    ui.label("Features:");
                    ui.vertical(|ui| {
                        ui.checkbox(&mut self.wizard.net, "Network (e1000e NAT)");
                        ui.checkbox(&mut self.wizard.audio, "Audio (Intel HDA)");
                        ui.checkbox(&mut self.wizard.hyperv, "Hyper-V Enlightenments");
                        ui.checkbox(&mut self.wizard.tpm, "TPM 2.0");
                    });
                    ui.end_row();
                });

                if let Some(err) = &self.wizard.error {
                    ui.add_space(4.0);
                    ui.colored_label(palette::RED, err);
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if icons::icon_button(ui, Icon::Check, "Create VM", palette::GREEN).clicked() {
                        create_clicked = true;
                    }
                    if icons::icon_button(ui, Icon::Close, "Cancel", text_color).clicked() {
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
                    self.set_ok(format!("Created VM '{}' at {}", entry.def.name, entry.dir.display()));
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
    let dir = vms_dir.unwrap_or_else(default_vms_dir);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("MyVM Manager")
            .with_inner_size([960.0, 640.0])
            .with_min_inner_size([720.0, 480.0])
            .with_icon(std::sync::Arc::new(icons::app_icon_data(64))),
        ..Default::default()
    };
    eframe::run_native(
        "MyVM Manager",
        options,
        Box::new(move |_cc| Ok(Box::new(ManagerApp::new(dir)))),
    )
    .map_err(|e| format!("manager UI failed: {e}"))
}
