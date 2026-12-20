//! Process-per-VM IPC control server and client (`PLAN.md` §2).
//!
//! Each running VM process listens on an ephemeral loopback port (`127.0.0.1:0`)
//! and writes a `.run.json` descriptor containing its PID and port. The manager
//! UI and `myvm ctl` talk to running VMs over short-timeout JSON-lines messages
//! so the UI never blocks even if a guest hangs.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use devices::{AcpiPm, Ahci, NetControl, PortForward, Xhci};
use frontend::{DEFAULT_DISPLAY_SIZE, DisplayController, DisplayState};
use machine::ExitStats;
use machine::pc::{StopHandle, StopReason};
use machine::vm_config::VmEntry;
use serde::{Deserialize, Serialize};

const ACCEPT_POLL: Duration = Duration::from_millis(50);
const CLIENT_CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Descriptor written to `<vm-dir>/.run.json` while a VM process is running.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunState {
    pub pid: u32,
    pub ipc_port: u16,
    pub started_unix_secs: u64,
    pub vm_name: String,
}

/// Request sent over one JSON line from the manager or `myvm ctl` to a VM process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    Status,
    SwapIso { path: Option<String> },
    AttachUsb { filter: String },
    DetachUsb { port: u8 },
    /// Start a host-to-guest TCP forward; `spec` is `[tcp:][HOSTADDR:]HOSTPORT:GUESTPORT`.
    AddForward { spec: String },
    /// Stop a forward; `spec` identifies it by host address and port (the guest port is ignored).
    RemoveForward { spec: String },
    /// Reply `Ok` with one forward per line in `message` (empty when there are none).
    ListForwards,
    /// Press the guest's ACPI power button (a clean shutdown request for an ACPI-aware OS).
    Shutdown,
    Reset,
    Stop,
    /// Open the display window, or raise it when it is open. Without a size the window opens at
    /// `DEFAULT_DISPLAY_SIZE`. An open window keeps its size. Replies with an error when the VM
    /// has no display.
    ShowDisplay {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
    },
    /// Close the display window. The VM keeps running.
    HideDisplay,
}

/// Live runtime telemetry returned by `IpcRequest::Status`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VmLiveStatus {
    pub vm_name: String,
    pub pid: u32,
    pub vcpus: u32,
    pub ram_bytes: u64,
    pub uptime_secs: u64,
    pub total_exits: u64,
    pub exits_per_sec: f64,
    pub iso_path: Option<String>,
    pub usb_devices: Vec<(u8, String)>,
    /// Display window state. `None` when the VM has no display (started headless).
    #[serde(default)]
    pub display: Option<DisplayStatus>,
}

/// Display window state reported in `VmLiveStatus::display`. The type lives in dockerkit, where the
/// desktop UI reads it too; its JSON form is unchanged.
pub use dockerkit::display::DisplayStatus;

/// The IPC form of the window controller's state.
fn display_status(state: DisplayState) -> DisplayStatus {
    match state {
        DisplayState::Hidden => DisplayStatus::Hidden,
        DisplayState::Visible { width, height } => DisplayStatus::Visible { width, height },
    }
}

/// Sides accepted for a window requested over IPC, in logical pixels.
const DISPLAY_SIDE_RANGE: RangeInclusive<u32> = 320..=4096;

const NO_DISPLAY: &str = "VM has no display window (boot with --gui or --gui-on-demand)";

/// Response returned over one JSON line from the VM process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IpcResponse {
    Status(VmLiveStatus),
    Ok { message: String },
    Error { message: String },
}

#[cfg(windows)]
struct ActiveHandles {
    ahci: Option<Arc<Ahci>>,
    xhci: Arc<Xhci>,
    stats: Arc<ExitStats>,
    /// Port-forward control of the NAT NIC, when the machine has one.
    net: Option<NetControl>,
    /// ACPI PM block, for the power button (`Shutdown`).
    power: Arc<AcpiPm>,
    stop: StopHandle,
}

#[cfg(not(windows))]
struct ActiveHandles {
    ahci: Option<Arc<Ahci>>,
    xhci: Arc<Xhci>,
    stats: Arc<ExitStats>,
    net: Option<NetControl>,
    power: Arc<AcpiPm>,
    stop: StopHandle,
}

const NO_FORWARD_CONTROL: &str = "VM is not running or has no network adapter";

struct SharedState {
    vm_name: String,
    vcpus: u32,
    ram_bytes: u64,
    started_at: Instant,
    active: RwLock<Option<ActiveHandles>>,
    iso_path: Mutex<Option<String>>,
    usb_devices: Mutex<BTreeMap<u8, String>>,
    /// Window control of a GUI boot. `None` when the VM runs headless.
    display: RwLock<Option<DisplayController>>,
}

/// Background IPC listener owned by a running `myvm boot` process.
pub struct IpcServer {
    state_path: PathBuf,
    port: u16,
    shared: Arc<SharedState>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl IpcServer {
    /// Start listening on `127.0.0.1:0`, write `RunState` to `state_path`, and
    /// spawn the background IPC thread.
    pub fn start(
        state_path: PathBuf,
        vm_name: String,
        vcpus: u32,
        ram_bytes: u64,
        initial_iso: Option<String>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();

        if let Some(parent) = state_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let started_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let run_state = RunState {
            pid: std::process::id(),
            ipc_port: port,
            started_unix_secs,
            vm_name: vm_name.clone(),
        };
        let json = serde_json::to_string_pretty(&run_state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        fs::write(&state_path, json)?;

        let shared = Arc::new(SharedState {
            vm_name,
            vcpus,
            ram_bytes,
            started_at: Instant::now(),
            active: RwLock::new(None),
            iso_path: Mutex::new(initial_iso),
            usb_devices: Mutex::new(BTreeMap::new()),
            display: RwLock::new(None),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let shared_bg = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("myvm-ipc".into())
            .spawn(move || run_ipc_loop(listener, shared_bg, stop_bg))?;

        Ok(Self {
            state_path,
            port,
            shared,
            stop,
            thread: Some(handle),
        })
    }

    /// Ephemeral loopback port this server is bound to.
    #[allow(dead_code)]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Bind the active `PcMachine`'s control handles for the current boot attempt.
    pub fn attach(
        &self,
        ahci: Option<Arc<Ahci>>,
        xhci: Arc<Xhci>,
        stats: Arc<ExitStats>,
        net: Option<NetControl>,
        power: Arc<AcpiPm>,
        stop: StopHandle,
    ) {
        *self.shared.active.write().unwrap() = Some(ActiveHandles { ahci, xhci, stats, net, power, stop });
    }

    /// Give the IPC server the window controller of a GUI boot, so `ShowDisplay` and
    /// `HideDisplay` reach the window. Headless boots never call this.
    pub fn attach_display(&self, display: DisplayController) {
        *self.shared.display.write().unwrap() = Some(display);
    }

    /// Detach after a boot attempt ends (before reset rebuild or process exit).
    pub fn detach(&self) {
        *self.shared.active.write().unwrap() = None;
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.state_path);
    }
}

fn run_ipc_loop(listener: TcpListener, shared: Arc<SharedState>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                let _ = handle_client(stream, &shared);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL);
            }
            Err(e) => {
                eprintln!("ipc accept error: {e}");
                thread::sleep(ACCEPT_POLL);
            }
        }
    }
}

fn handle_client(stream: TcpStream, shared: &SharedState) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT))?;

    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let resp = match serde_json::from_str::<IpcRequest>(line.trim()) {
        Ok(req) => dispatch_request(req, shared),
        Err(e) => IpcResponse::Error { message: format!("invalid request: {e}") },
    };
    let mut out = serde_json::to_string(&resp)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    out.push('\n');
    writer.write_all(out.as_bytes())?;
    writer.flush()
}

fn dispatch_request(req: IpcRequest, shared: &SharedState) -> IpcResponse {
    match req {
        IpcRequest::Status => {
            let (total_exits, exits_per_sec) = {
                let guard = shared.active.read().unwrap();
                match guard.as_ref() {
                    Some(a) => {
                        let snap = a.stats.snapshot();
                        (snap.total_exits, snap.total_rate())
                    }
                    None => (0, 0.0),
                }
            };
            let iso_path = shared.iso_path.lock().unwrap().clone();
            let usb_devices: Vec<(u8, String)> = shared
                .usb_devices
                .lock()
                .unwrap()
                .iter()
                .map(|(&p, label)| (p, label.clone()))
                .collect();
            IpcResponse::Status(VmLiveStatus {
                vm_name: shared.vm_name.clone(),
                pid: std::process::id(),
                vcpus: shared.vcpus,
                ram_bytes: shared.ram_bytes,
                uptime_secs: shared.started_at.elapsed().as_secs(),
                total_exits,
                exits_per_sec,
                iso_path,
                usb_devices,
                display: shared
                    .display
                    .read()
                    .unwrap()
                    .as_ref()
                    .map(|d| display_status(d.state())),
            })
        }
        IpcRequest::SwapIso { path } => {
            let ahci = shared
                .active
                .read()
                .unwrap()
                .as_ref()
                .and_then(|a| a.ahci.clone());
            let Some(ahci) = ahci else {
                return IpcResponse::Error {
                    message: "VM has no AHCI ATAPI optical drive attached".to_owned(),
                };
            };
            match path {
                None => {
                    ahci.swap_cdrom(None);
                    *shared.iso_path.lock().unwrap() = None;
                    IpcResponse::Ok { message: "ejected ISO".to_owned() }
                }
                Some(p) => match storage::IsoImage::open(&p) {
                    Ok(iso) => {
                        ahci.swap_cdrom(Some(Arc::new(iso)));
                        *shared.iso_path.lock().unwrap() = Some(p.clone());
                        IpcResponse::Ok { message: format!("inserted ISO {p}") }
                    }
                    Err(e) => IpcResponse::Error { message: format!("open ISO '{p}': {e}") },
                },
            }
        }
        IpcRequest::AttachUsb { filter } => {
            let parsed = match usb::UsbFilter::parse(&filter) {
                Ok(f) => f,
                Err(e) => return IpcResponse::Error { message: e },
            };
            let xhci = match shared.active.read().unwrap().as_ref() {
                Some(a) => Arc::clone(&a.xhci),
                None => return IpcResponse::Error { message: "VM is not running".to_owned() },
            };
            match usb::HostUsbDevice::open(parsed) {
                Ok(dev) => {
                    let label = format!(
                        "{:04x}:{:04x} {}",
                        dev.info().vendor_id,
                        dev.info().product_id,
                        dev.info().product.as_deref().unwrap_or("USB Device"),
                    );
                    match xhci.attach_auto(dev as Arc<dyn usb::UsbDevice>) {
                        Some(port) => {
                            shared.usb_devices.lock().unwrap().insert(port, label.clone());
                            IpcResponse::Ok { message: format!("attached {label} on xHCI port {port}") }
                        }
                        None => IpcResponse::Error {
                            message: "no free xHCI root hub port available".to_owned(),
                        },
                    }
                }
                Err(e) => IpcResponse::Error { message: format!("open host USB {filter}: {e}") },
            }
        }
        IpcRequest::DetachUsb { port } => {
            let xhci = match shared.active.read().unwrap().as_ref() {
                Some(a) => Arc::clone(&a.xhci),
                None => return IpcResponse::Error { message: "VM is not running".to_owned() },
            };
            if xhci.detach_device(port) {
                shared.usb_devices.lock().unwrap().remove(&port);
                IpcResponse::Ok { message: format!("detached xHCI port {port}") }
            } else {
                IpcResponse::Error { message: format!("no device attached on xHCI port {port}") }
            }
        }
        IpcRequest::AddForward { spec } => {
            let fwd = match spec.parse::<PortForward>() {
                Ok(fwd) => fwd,
                Err(e) => return IpcResponse::Error { message: e },
            };
            let Some(net) = forward_control(shared) else {
                return IpcResponse::Error { message: NO_FORWARD_CONTROL.to_owned() };
            };
            match net.add_forward(fwd) {
                Ok(()) => IpcResponse::Ok { message: format!("forwarding {fwd}") },
                Err(e) => IpcResponse::Error { message: e.to_string() },
            }
        }
        IpcRequest::RemoveForward { spec } => {
            let fwd = match spec.parse::<PortForward>() {
                Ok(fwd) => fwd,
                Err(e) => return IpcResponse::Error { message: e },
            };
            let Some(net) = forward_control(shared) else {
                return IpcResponse::Error { message: NO_FORWARD_CONTROL.to_owned() };
            };
            if net.remove_forward(fwd.host_addr, fwd.host_port) {
                IpcResponse::Ok {
                    message: format!("removed forward on {}:{}", fwd.host_addr, fwd.host_port),
                }
            } else {
                IpcResponse::Error {
                    message: format!("no forward on {}:{}", fwd.host_addr, fwd.host_port),
                }
            }
        }
        IpcRequest::ListForwards => {
            let Some(net) = forward_control(shared) else {
                return IpcResponse::Error { message: NO_FORWARD_CONTROL.to_owned() };
            };
            let lines: Vec<String> = net.list_forwards().iter().map(ToString::to_string).collect();
            IpcResponse::Ok { message: lines.join("\n") }
        }
        IpcRequest::Shutdown => match shared.active.read().unwrap().as_ref() {
            Some(a) => {
                a.power.press_power_button();
                IpcResponse::Ok { message: "ACPI power button pressed".to_owned() }
            }
            None => IpcResponse::Error { message: "VM is not running".to_owned() },
        },
        IpcRequest::Reset => {
            if let Some(a) = shared.active.read().unwrap().as_ref() {
                a.stop.request(StopReason::Reset);
                IpcResponse::Ok { message: "guest reset requested".to_owned() }
            } else {
                IpcResponse::Error { message: "VM is not running".to_owned() }
            }
        }
        IpcRequest::Stop => {
            if let Some(a) = shared.active.read().unwrap().as_ref() {
                a.stop.request(StopReason::Requested);
                IpcResponse::Ok { message: "VM stop requested".to_owned() }
            } else {
                IpcResponse::Error { message: "VM is not running".to_owned() }
            }
        }
        IpcRequest::ShowDisplay { width, height } => {
            let Some(display) = display_control(shared) else {
                return IpcResponse::Error { message: NO_DISPLAY.to_owned() };
            };
            let (width, height) = match display_size(width, height) {
                Ok(size) => size,
                Err(message) => return IpcResponse::Error { message },
            };
            display.show(width, height);
            match display_status(display.state()) {
                DisplayStatus::Visible { width, height } => {
                    IpcResponse::Ok { message: format!("display visible at {width}x{height}") }
                }
                DisplayStatus::Hidden => IpcResponse::Ok { message: "display hidden".to_owned() },
            }
        }
        IpcRequest::HideDisplay => match display_control(shared) {
            Some(display) => {
                display.hide();
                IpcResponse::Ok { message: "display hidden".to_owned() }
            }
            None => IpcResponse::Error { message: NO_DISPLAY.to_owned() },
        },
    }
}

/// Window control of a GUI boot, if the VM has one.
fn display_control(shared: &SharedState) -> Option<DisplayController> {
    shared.display.read().unwrap().clone()
}

/// The window size asked for over IPC: each side defaults to `DEFAULT_DISPLAY_SIZE` when omitted,
/// and must lie in `DISPLAY_SIDE_RANGE`.
fn display_size(width: Option<u32>, height: Option<u32>) -> Result<(u32, u32), String> {
    let width = width.unwrap_or(DEFAULT_DISPLAY_SIZE.0);
    let height = height.unwrap_or(DEFAULT_DISPLAY_SIZE.1);
    if DISPLAY_SIDE_RANGE.contains(&width) && DISPLAY_SIDE_RANGE.contains(&height) {
        Ok((width, height))
    } else {
        Err(format!(
            "display size {width}x{height}: each side must be {} to {} pixels",
            DISPLAY_SIDE_RANGE.start(),
            DISPLAY_SIDE_RANGE.end(),
        ))
    }
}

/// Port-forward control of the running boot attempt, if it has a NAT NIC.
fn forward_control(shared: &SharedState) -> Option<NetControl> {
    shared.active.read().unwrap().as_ref().and_then(|a| a.net.clone())
}

/// Read the `.run.json` descriptor if present.
pub fn read_run_state(state_path: &Path) -> Option<RunState> {
    let text = fs::read_to_string(state_path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Send one IPC request to the VM described by `state_path`.
pub fn send_request(state_path: &Path, req: &IpcRequest) -> Result<IpcResponse, String> {
    let state = read_run_state(state_path)
        .ok_or_else(|| format!("VM does not appear to be running (missing {})", state_path.display()))?;
    send_request_to_port(state.ipc_port, req)
}

/// Send one IPC request directly to a known loopback port.
pub fn send_request_to_port(port: u16, req: &IpcRequest) -> Result<IpcResponse, String> {
    let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, CLIENT_CONNECT_TIMEOUT)
        .map_err(|e| format!("connect to VM IPC port {port}: {e}"))?;
    let _ = stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT));

    let mut payload = serde_json::to_string(req).map_err(|e| e.to_string())?;
    payload.push('\n');
    stream
        .write_all(payload.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write IPC request: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("read IPC response: {e}"))?;
    serde_json::from_str(line.trim()).map_err(|e| format!("parse IPC response: {e}"))
}

/// Fast non-blocking status probe for a managed VM. Returns `None` if stopped
/// or unreachable.
pub fn query_status(state_path: &Path) -> Option<VmLiveStatus> {
    match send_request(state_path, &IpcRequest::Status) {
        Ok(IpcResponse::Status(s)) => Some(s),
        _ => None,
    }
}

/// Open the VM's display window, at `size` (width, height) or at the default size. An open
/// window is raised and keeps its size.
pub fn show_display(state_path: &Path, size: Option<(u32, u32)>) -> Result<IpcResponse, String> {
    let (width, height) = match size {
        Some((w, h)) => (Some(w), Some(h)),
        None => (None, None),
    };
    send_request(state_path, &IpcRequest::ShowDisplay { width, height })
}

/// Close the VM's display window. The VM keeps running.
pub fn hide_display(state_path: &Path) -> Result<IpcResponse, String> {
    send_request(state_path, &IpcRequest::HideDisplay)
}

/// Build the `myvm boot ...` CLI argument vector for launching `entry` as an
/// isolated child process with IPC enabled.
pub fn build_boot_args(entry: &VmEntry, gui: bool) -> Vec<String> {
    let def = &entry.def;
    let mut args = vec![
        "boot".to_owned(),
        "--firmware".to_owned(),
        def.firmware.display().to_string(),
        "--vcpus".to_owned(),
        def.vcpus.to_string(),
        "--ram".to_owned(),
        format!("{}M", def.ram_mib),
        "--ipc-state".to_owned(),
        entry.run_state_path().display().to_string(),
        "--vm-name".to_owned(),
        def.name.clone(),
    ];
    if let Some(vars) = entry.resolved_vars() {
        args.push("--vars".to_owned());
        args.push(vars.display().to_string());
    }
    if let Some(disk) = entry.resolved_disk() {
        args.push("--disk".to_owned());
        args.push(disk.display().to_string());
    }
    if let Some(iso) = entry.resolved_iso() {
        args.push("--iso".to_owned());
        args.push(iso.display().to_string());
    }
    for ud in &def.usb_disks {
        let resolved = machine::vm_config::VmDefinition::resolve_path(&entry.dir, ud);
        args.push("--usb-disk".to_owned());
        args.push(resolved.display().to_string());
    }
    for u in &def.usb {
        args.push("--usb".to_owned());
        args.push(u.clone());
    }
    if let Some(com2) = &def.com2
        && !com2.trim().is_empty()
    {
        args.push("--com2".to_owned());
        args.push(com2.clone());
    }
    if !def.net {
        args.push("--no-net".to_owned());
    }
    for fwd in &def.forwards {
        args.push("--forward".to_owned());
        args.push(fwd.clone());
    }
    // The desktop agent's forward (phase 4a). It is derived from the setting at each boot, so an engine made before
    // the agent existed gets it too, and a forward the user already wrote for the same port is not doubled.
    if let Some(docker) = &def.docker
        && docker.agent_port != 0
        && !def.forwards.iter().any(|f| f.ends_with(&format!(":{0}:{0}", docker.agent_port)))
    {
        args.push("--forward".to_owned());
        args.push(dockerkit::agent::agent_forward_spec(docker.agent_port));
    }
    // The clipboard sync (phase 4b) reads its settings from the engine config itself, so a change in the manager takes
    // effect within seconds, without a reboot. Only the agent's forward above needs one.
    if let Some(docker) = &def.docker
        && docker.agent_port != 0
    {
        args.push("--clipboard-config".to_owned());
        args.push(entry.config_path.display().to_string());
    }
    // The shared Windows folders (phase 5b-2) are read from the same config, so a `myvm docker share add` takes effect
    // without a reboot. The thread runs for every engine, so a share added later is picked up too.
    if def.docker.is_some() {
        args.push("--docker-shares".to_owned());
        args.push(entry.config_path.display().to_string());
    }
    // The file drop onto the window (phase 4c) reads the engine's API port from the same config.
    if def.docker.is_some() {
        args.push("--docker-config".to_owned());
        args.push(entry.config_path.display().to_string());
    }
    if let Some(docker) = &def.docker
        && docker.auto_publish
    {
        args.push("--docker-publish".to_owned());
        args.push(format!("{},{}", docker.api_port, docker.publish_addr));
    }
    if !def.audio {
        args.push("--no-audio".to_owned());
    }
    if !def.hyperv {
        args.push("--no-hyperv".to_owned());
    }
    if !def.tpm {
        args.push("--no-tpm".to_owned());
    }
    if !def.large_pages {
        args.push("--no-large-pages".to_owned());
    }
    if def.hud {
        args.push("--hud".to_owned());
    }
    if gui {
        args.push("--gui".to_owned());
    }
    args
}

/// Log file for a managed VM: `<entry.dir>/vm.log`. [`spawn_vm_process`] writes the VM's stderr here.
pub fn vm_log_path(entry: &VmEntry) -> PathBuf {
    entry.dir.join("vm.log")
}

/// Spawn `myvm <args>` as a detached child process. `args` is the full argument vector, normally
/// one from [`build_boot_args`] that starts with `boot`. The child is not killed when the returned
/// handle is dropped; callers that need to stop it early keep the [`Child`].
pub fn spawn_boot_child(args: &[String], stdout: Stdio, stderr: Stdio) -> io::Result<Child> {
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.args(args);
    spawn_detached(cmd, stdout, stderr)
}

/// Creation flags for a detached, long-lived child on Windows.
///
/// - `CREATE_NO_WINDOW` (`0x0800_0000`): `myvm.exe` is a console program. When the manager runs
///   without a console (via `myvmw.exe`), Windows would otherwise give each VM its own visible
///   console window.
/// - `CREATE_NEW_PROCESS_GROUP` (`0x0000_0200`): the child becomes the root of a new process
///   group, which has Ctrl+C disabled. A Ctrl+C in the caller's console (for example
///   `myvm docker start` run from a shell) therefore does not kill the VM.
///
/// `DETACHED_PROCESS` (`0x0000_0008`) is deliberately not used. Microsoft documents that
/// `CREATE_NO_WINDOW` is ignored when combined with `DETACHED_PROCESS`, and `DETACHED_PROCESS`
/// removes the console altogether, which the VM's console setup would then have to tolerate.
#[cfg(windows)]
const DETACHED_CHILD_FLAGS: u32 = 0x0800_0000 | 0x0000_0200;

/// Spawn `cmd` as a long-lived detached process: stdin is null, stdout and stderr are the given
/// handles, and the child gets [`DETACHED_CHILD_FLAGS`] on Windows.
///
/// Before spawning, the parent's own standard handles are made non-inheritable (see
/// [`detach_std_handles_from_children`]). Without that, a parent whose stdout is a pipe (for
/// example `myvm docker start | tail`) would leak that pipe into the VM, which holds it for its
/// whole life, so the reader never sees EOF.
pub fn spawn_detached(mut cmd: Command, stdout: Stdio, stderr: Stdio) -> io::Result<Child> {
    cmd.stdin(Stdio::null()).stdout(stdout).stderr(stderr);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(DETACHED_CHILD_FLAGS);
    }
    detach_std_handles_from_children();
    cmd.spawn()
}

/// Spawn `cmd` in a new console window, for an interactive session (`myvm docker shell`).
///
/// Unlike [`spawn_detached`] this does not use `CREATE_NO_WINDOW`, which would hide the console. The
/// child's standard handles are null, since the session opens `CONIN$` and `CONOUT$` itself. The
/// parent's standard handles are detached as in [`spawn_detached`], so no pipe leaks into the child.
pub fn spawn_in_new_console(mut cmd: Command) -> io::Result<Child> {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// `CREATE_NEW_CONSOLE`: the child gets its own console window.
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        cmd.creation_flags(CREATE_NEW_CONSOLE | 0x0000_0200);
    }
    detach_std_handles_from_children();
    cmd.spawn()
}

/// Make this process's standard input, output and error handles non-inheritable, so that they are
/// not inherited by later child processes.
///
/// Rust's `Command` on Windows calls `CreateProcessW` with `bInheritHandles = TRUE`, so every
/// inheritable handle in the parent is inherited, including the parent's own stdout/stderr when
/// they are pipes. Clearing `HANDLE_FLAG_INHERIT` on them stops that leak. The parent keeps using
/// them normally, since this changes only the inheritance flag.
///
/// Explicitly configured child stdio is not affected. For `Stdio::Inherit` (and `From<io::Stdout>`),
/// std duplicates the parent's handle with `inherit = true` at spawn time, so the child still gets
/// a usable handle after the parent's flag is cleared. `Stdio::null()`, files and `Stdio::piped()`
/// create their own inheritable handles. Std's `File` opens and sockets are already
/// non-inheritable by default (`OpenOptions::inherit_handle` defaults to false and sockets use
/// `WSA_FLAG_NO_HANDLE_INHERIT`), so they never leak.
#[cfg(windows)]
pub fn detach_std_handles_from_children() {
    use windows::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    let handles: Vec<windows::Win32::Foundation::HANDLE> =
        [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
            .into_iter()
            .filter_map(|id| unsafe { GetStdHandle(id) }.ok())
            .collect();
    clear_inherit(&handles);
}

/// No-op on platforms without handle inheritance hazards.
#[cfg(not(windows))]
pub fn detach_std_handles_from_children() {}

/// Clear `HANDLE_FLAG_INHERIT` on each handle. NULL and `INVALID_HANDLE_VALUE` are skipped, since
/// they stand for a missing standard handle (for example under `myvmw.exe`). Failures are ignored:
/// a console handle may refuse the change, and the flag is only a best-effort guard here.
#[cfg(windows)]
fn clear_inherit(handles: &[windows::Win32::Foundation::HANDLE]) {
    use windows::Win32::Foundation::{HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};
    for &handle in handles {
        if handle.0.is_null() || (handle.0 as isize) == -1 {
            continue;
        }
        // SAFETY: `handle` is a handle value taken from `GetStdHandle` or a test pipe. The call
        // only changes the inheritance flag and does not close or otherwise use the handle.
        let _ = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) };
    }
}

/// Spawn a managed VM in its own isolated OS process (`myvm boot ...`).
///
/// The VM's stderr (logs and diagnostics, including mouse stall reports) goes to
/// [`vm_log_path`], truncated on each start. If that file cannot be created, stderr is discarded.
/// Returns the child process PID immediately without blocking the caller.
pub fn spawn_vm_process(entry: &VmEntry, gui: bool) -> io::Result<u32> {
    let args = build_boot_args(entry, gui);
    let stderr = fs::File::create(vm_log_path(entry)).map_or_else(|_| Stdio::null(), Stdio::from);
    let child = spawn_boot_child(&args, Stdio::null(), stderr)?;
    Ok(child.id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn clear_inherit_drops_the_inherit_flag_on_a_pipe_handle() {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::{
            GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation,
        };

        let (reader, writer) = std::io::pipe().expect("create anonymous pipe");
        let handle = HANDLE(writer.as_raw_handle());
        let mut flags = 0u32;

        // Precondition: make the write end inheritable, as an inheritable parent stdout would be.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }
            .expect("set inherit flag");
        unsafe { GetHandleInformation(handle, &mut flags) }.expect("read handle flags");
        assert_ne!(flags & HANDLE_FLAG_INHERIT.0, 0, "precondition: handle is inheritable");

        // NULL and INVALID_HANDLE_VALUE must be skipped without error.
        let null = HANDLE(std::ptr::null_mut());
        let invalid = HANDLE(-1isize as *mut std::ffi::c_void);
        clear_inherit(&[null, invalid, handle]);

        unsafe { GetHandleInformation(handle, &mut flags) }.expect("read handle flags");
        assert_eq!(flags & HANDLE_FLAG_INHERIT.0, 0, "inherit flag must be cleared");
        drop((reader, writer));
    }

    /// Regression test for the handle-inheritance hang: a detached grandchild must not keep the
    /// parent's stdout pipe open. The test re-runs this binary as a child whose stdout is a pipe.
    /// The child spawns a long-lived `ping` through [`spawn_detached`] and returns. The parent must
    /// see EOF on that pipe as soon as the child exits, not after `ping` ends (about 20 s).
    #[cfg(windows)]
    #[test]
    fn detached_child_does_not_hold_the_parent_stdout_pipe() {
        const MARK: &str = "MYVM_DETACH_PIPE_TEST_CHILD";
        if std::env::var_os(MARK).is_some() {
            let mut cmd = Command::new("cmd");
            cmd.args(["/c", "ping -n 20 127.0.0.1 >nul"]);
            // Deliberately not waited on: the grandchild must outlive this test process so that a
            // leaked pipe handle would keep the parent's reader blocked.
            #[allow(clippy::zombie_processes)]
            let _grandchild = spawn_detached(cmd, Stdio::null(), Stdio::null())
                .expect("spawn detached grandchild");
            return;
        }

        let exe = std::env::current_exe().expect("test binary path");
        let mut parent = Command::new(exe)
            .args([
                "--exact",
                "ipc::tests::detached_child_does_not_hold_the_parent_stdout_pipe",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(MARK, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn test child");
        let mut stdout = parent.stdout.take().expect("child stdout pipe");
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            use std::io::Read;
            let mut sink = Vec::new();
            let _ = stdout.read_to_end(&mut sink);
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(15))
            .expect("stdout pipe stayed open after the detached child exited");
        assert!(parent.wait().expect("wait for test child").success());
    }

    #[test]
    fn forward_requests_use_snake_case_commands() {
        let req = IpcRequest::AddForward { spec: "tcp:8080:80".into() };
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(json, r#"{"cmd":"add_forward","spec":"tcp:8080:80"}"#);
        assert_eq!(serde_json::from_str::<IpcRequest>(&json).unwrap(), req);
        assert_eq!(
            serde_json::to_string(&IpcRequest::ListForwards).unwrap(),
            r#"{"cmd":"list_forwards"}"#
        );
    }

    #[test]
    fn boot_args_carry_docker_publish_only_when_auto_publish_is_on() {
        use machine::vm_config::{DockerSettings, GuestPreset, VmDefinition};

        let mut def = VmDefinition::for_preset("docker", GuestPreset::Linux, PathBuf::from("fw"));
        def.forwards = vec!["tcp:127.0.0.1:2375:2375".into()];
        def.docker = Some(DockerSettings::default());
        let mut entry = VmEntry {
            dir: PathBuf::from("vm"),
            config_path: PathBuf::from("vm/vm.toml"),
            def,
        };

        let args = build_boot_args(&entry, false);
        let at = args.iter().position(|a| a == "--docker-publish").expect("--docker-publish present");
        assert_eq!(args[at + 1], "2375,127.0.0.1");
        assert!(args.windows(2).any(|w| w[0] == "--forward" && w[1] == "tcp:127.0.0.1:2375:2375"));

        entry.def.docker = Some(DockerSettings { auto_publish: false, ..DockerSettings::default() });
        assert!(!build_boot_args(&entry, false).iter().any(|a| a == "--docker-publish"));

        entry.def.docker = None;
        assert!(!build_boot_args(&entry, false).iter().any(|a| a == "--docker-publish"));
    }

    #[test]
    fn boot_args_forward_the_agent_port_on_loopback_unless_it_is_off_or_already_forwarded() {
        use machine::vm_config::{DockerSettings, GuestPreset, VmDefinition};
        let forward = |args: &[String]| args.windows(2).any(|w| w[0] == "--forward" && w[1] == "tcp:127.0.0.1:7410:7410");

        let mut def = VmDefinition::for_preset("docker", GuestPreset::Linux, PathBuf::from("fw"));
        def.docker = Some(DockerSettings::default());
        let mut entry = VmEntry { dir: PathBuf::from("vm"), config_path: PathBuf::from("vm/vm.toml"), def };
        assert!(forward(&build_boot_args(&entry, false)), "the default port is forwarded");

        entry.def.docker = Some(DockerSettings { agent_port: 0, ..DockerSettings::default() });
        assert!(!forward(&build_boot_args(&entry, false)), "agent_port 0 turns the forward off");

        entry.def.docker = Some(DockerSettings::default());
        entry.def.forwards = vec!["tcp:127.0.0.1:7410:7410".into()];
        let count = build_boot_args(&entry, false).iter().filter(|a| a.as_str() == "tcp:127.0.0.1:7410:7410").count();
        assert_eq!(count, 1, "a forward the user wrote for the same port is not doubled");

        entry.def.forwards.clear();
        entry.def.docker = None;
        assert!(!forward(&build_boot_args(&entry, false)), "no docker settings, no agent forward");
    }

    #[test]
    fn boot_args_pass_the_engine_config_to_the_clipboard_sync_unless_the_agent_is_off() {
        use machine::vm_config::{DockerSettings, GuestPreset, VmDefinition};
        let config_arg = |args: &[String]| {
            args.windows(2).find(|w| w[0] == "--clipboard-config").map(|w| w[1].clone())
        };

        let mut def = VmDefinition::for_preset("docker", GuestPreset::Linux, PathBuf::from("fw"));
        def.docker = Some(DockerSettings { desktop: true, ..DockerSettings::default() });
        let mut entry = VmEntry { dir: PathBuf::from("vm"), config_path: PathBuf::from("vm/vm.toml"), def };
        assert_eq!(config_arg(&build_boot_args(&entry, true)).as_deref(), Some("vm/vm.toml"));
        // The file drop (phase 4c) reads the API port from the same config, whether or not the agent is on.
        let drop_arg = |args: &[String]| args.windows(2).find(|w| w[0] == "--docker-config").map(|w| w[1].clone());
        assert_eq!(drop_arg(&build_boot_args(&entry, true)).as_deref(), Some("vm/vm.toml"));
        entry.def.docker = None;
        assert_eq!(drop_arg(&build_boot_args(&entry, true)), None, "no docker settings, no file drop");
        entry.def.docker = Some(DockerSettings { desktop: true, ..DockerSettings::default() });

        // The sync is read from the file, so the switch in the manager needs no reboot: the arg does not depend on it.
        entry.def.docker = Some(DockerSettings { clipboard_sync: false, ..DockerSettings::default() });
        assert!(config_arg(&build_boot_args(&entry, true)).is_some(), "a clipboard setting change is read from the file");

        entry.def.docker = Some(DockerSettings { agent_port: 0, ..DockerSettings::default() });
        assert_eq!(config_arg(&build_boot_args(&entry, true)), None, "no agent, no clipboard sync");

        entry.def.docker = None;
        assert_eq!(config_arg(&build_boot_args(&entry, true)), None, "no docker settings, no clipboard sync");
    }

    #[test]
    fn boot_args_pass_the_engine_config_to_the_shared_folders_for_every_engine() {
        use machine::vm_config::{DockerSettings, GuestPreset, VmDefinition};
        let shares_arg = |args: &[String]| {
            args.windows(2).find(|w| w[0] == "--docker-shares").map(|w| w[1].clone())
        };
        let mut def = VmDefinition::for_preset("docker", GuestPreset::Linux, PathBuf::from("fw"));
        def.docker = Some(DockerSettings::default());
        let entry = VmEntry { dir: PathBuf::from("vm"), config_path: PathBuf::from("vm/vm.toml"), def };
        assert_eq!(shares_arg(&build_boot_args(&entry, false)).as_deref(), Some("vm/vm.toml"), "no shares yet is still served");

        let mut plain = entry.clone();
        plain.def.docker = None;
        assert_eq!(shares_arg(&build_boot_args(&plain, false)), None, "an ordinary VM has no shares");
    }

    #[test]
    fn shutdown_request_is_a_plain_command() {
        assert_eq!(serde_json::to_string(&IpcRequest::Shutdown).unwrap(), r#"{"cmd":"shutdown"}"#);
        let parsed: IpcRequest = serde_json::from_str(r#"{"cmd":"shutdown"}"#).unwrap();
        assert_eq!(parsed, IpcRequest::Shutdown);
    }

    #[test]
    fn display_requests_have_snake_case_names_and_older_requests_still_parse() {
        assert_eq!(
            serde_json::to_string(&IpcRequest::HideDisplay).unwrap(),
            r#"{"cmd":"hide_display"}"#
        );
        assert_eq!(
            serde_json::to_string(&IpcRequest::ShowDisplay { width: None, height: None }).unwrap(),
            r#"{"cmd":"show_display"}"#
        );
        let sized = IpcRequest::ShowDisplay { width: Some(1280), height: Some(800) };
        let json = serde_json::to_string(&sized).unwrap();
        assert_eq!(json, r#"{"cmd":"show_display","width":1280,"height":800}"#);
        assert_eq!(serde_json::from_str::<IpcRequest>(&json).unwrap(), sized);
        assert_eq!(
            serde_json::from_str::<IpcRequest>(r#"{"cmd":"show_display","height":900}"#).unwrap(),
            IpcRequest::ShowDisplay { width: None, height: Some(900) }
        );
        assert_eq!(
            serde_json::from_str::<IpcRequest>(r#"{"cmd":"stop"}"#).unwrap(),
            IpcRequest::Stop
        );
    }

    #[test]
    fn display_status_serializes_its_state_and_is_absent_from_older_status_lines() {
        let visible = DisplayStatus::Visible { width: 1280, height: 800 };
        assert_eq!(
            serde_json::to_value(visible).unwrap(),
            serde_json::json!({"state": "visible", "width": 1280, "height": 800})
        );
        assert_eq!(
            serde_json::to_value(DisplayStatus::Hidden).unwrap(),
            serde_json::json!({"state": "hidden"})
        );

        let older = r#"{"vm_name":"demo","pid":7,"vcpus":1,"ram_bytes":1073741824,"uptime_secs":3,
            "total_exits":0,"exits_per_sec":0.0,"iso_path":null,"usb_devices":[]}"#;
        let parsed: VmLiveStatus = serde_json::from_str(older).unwrap();
        assert_eq!(parsed.display, None, "a status line without the field parses as headless");

        let newer = r#"{"vm_name":"demo","pid":7,"vcpus":1,"ram_bytes":1073741824,"uptime_secs":3,
            "total_exits":0,"exits_per_sec":0.0,"iso_path":null,"usb_devices":[],
            "display":{"state":"hidden"}}"#;
        let parsed: VmLiveStatus = serde_json::from_str(newer).unwrap();
        assert_eq!(parsed.display, Some(DisplayStatus::Hidden));
    }

    fn test_shared(display: Option<DisplayController>) -> SharedState {
        SharedState {
            vm_name: "demo".into(),
            vcpus: 1,
            ram_bytes: 1 << 30,
            started_at: Instant::now(),
            active: RwLock::new(None),
            iso_path: Mutex::new(None),
            usb_devices: Mutex::new(BTreeMap::new()),
            display: RwLock::new(display),
        }
    }

    fn status_display(shared: &SharedState) -> Option<DisplayStatus> {
        match dispatch_request(IpcRequest::Status, shared) {
            IpcResponse::Status(s) => s.display,
            other => panic!("unexpected response: {other:?}"),
        }
    }

    #[test]
    fn a_headless_vm_reports_no_display_and_refuses_display_requests() {
        let shared = test_shared(None);
        assert_eq!(status_display(&shared), None);
        assert!(matches!(
            dispatch_request(IpcRequest::ShowDisplay { width: None, height: None }, &shared),
            IpcResponse::Error { .. }
        ));
        assert!(matches!(
            dispatch_request(IpcRequest::HideDisplay, &shared),
            IpcResponse::Error { .. }
        ));
    }

    #[test]
    fn show_and_hide_requests_drive_the_window_controller() {
        let display = DisplayController::new();
        let shared = test_shared(Some(display.clone()));
        assert_eq!(status_display(&shared), Some(DisplayStatus::Hidden));

        let shown = dispatch_request(
            IpcRequest::ShowDisplay { width: Some(1920), height: Some(1080) },
            &shared,
        );
        assert_eq!(
            shown,
            IpcResponse::Ok { message: "display visible at 1920x1080".to_owned() }
        );
        assert_eq!(display.state(), DisplayState::Visible { width: 1920, height: 1080 });
        assert_eq!(
            status_display(&shared),
            Some(DisplayStatus::Visible { width: 1920, height: 1080 })
        );

        // An open window keeps its size, whatever size the second request names.
        let again = dispatch_request(
            IpcRequest::ShowDisplay { width: Some(800), height: Some(600) },
            &shared,
        );
        assert_eq!(
            again,
            IpcResponse::Ok { message: "display visible at 1920x1080".to_owned() }
        );

        assert!(matches!(
            dispatch_request(IpcRequest::HideDisplay, &shared),
            IpcResponse::Ok { .. }
        ));
        assert_eq!(display.state(), DisplayState::Hidden);
        assert_eq!(status_display(&shared), Some(DisplayStatus::Hidden));
    }

    #[test]
    fn show_defaults_each_missing_side_and_rejects_sizes_out_of_range() {
        let display = DisplayController::new();
        let shared = test_shared(Some(display.clone()));

        dispatch_request(IpcRequest::ShowDisplay { width: None, height: None }, &shared);
        assert_eq!(
            display.state(),
            DisplayState::Visible { width: DEFAULT_DISPLAY_SIZE.0, height: DEFAULT_DISPLAY_SIZE.1 }
        );
        display.hide();

        match dispatch_request(IpcRequest::ShowDisplay { width: Some(100), height: None }, &shared) {
            IpcResponse::Error { message } => assert!(message.contains("320 to 4096"), "{message}"),
            other => panic!("unexpected response: {other:?}"),
        }
        assert!(matches!(
            dispatch_request(IpcRequest::ShowDisplay { width: Some(1280), height: Some(5000) }, &shared),
            IpcResponse::Error { .. }
        ));
        assert_eq!(display.state(), DisplayState::Hidden, "a rejected request changes nothing");
    }

    #[test]
    fn ipc_server_handles_status_and_cleans_up_state_file_on_drop() {
        let tmp = std::env::temp_dir().join(format!("myvm-ipc-test-{}.json", std::process::id()));
        let _ = fs::remove_file(&tmp);

        let server = IpcServer::start(tmp.clone(), "demo-vm".into(), 2, 2 << 30, Some("test.iso".into())).unwrap();
        assert!(tmp.is_file());

        let resp = send_request(&tmp, &IpcRequest::Status).unwrap();
        match resp {
            IpcResponse::Status(s) => {
                assert_eq!(s.vm_name, "demo-vm");
                assert_eq!(s.vcpus, 2);
                assert_eq!(s.ram_bytes, 2 << 30);
                assert_eq!(s.iso_path.as_deref(), Some("test.iso"));
            }
            other => panic!("unexpected response: {other:?}"),
        }

        drop(server);
        assert!(!tmp.exists(), "state file must be removed when IpcServer drops");
    }
}
