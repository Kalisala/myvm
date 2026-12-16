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
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use devices::{Ahci, Xhci};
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
    Reset,
    Stop,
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
}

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
    stop: StopHandle,
}

#[cfg(not(windows))]
struct ActiveHandles {
    ahci: Option<Arc<Ahci>>,
    xhci: Arc<Xhci>,
    stats: Arc<ExitStats>,
    stop: StopHandle,
}

struct SharedState {
    vm_name: String,
    vcpus: u32,
    ram_bytes: u64,
    started_at: Instant,
    active: RwLock<Option<ActiveHandles>>,
    iso_path: Mutex<Option<String>>,
    usb_devices: Mutex<BTreeMap<u8, String>>,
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
        stop: StopHandle,
    ) {
        *self.shared.active.write().unwrap() = Some(ActiveHandles { ahci, xhci, stats, stop });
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
    }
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

/// Spawn a managed VM in its own isolated OS process (`myvm boot ...`).
///
/// The VM's stderr (logs and diagnostics, including mouse stall reports) goes to
/// [`vm_log_path`], truncated on each start. If that file cannot be created, stderr is discarded.
/// Returns the child process PID immediately without blocking the caller.
pub fn spawn_vm_process(entry: &VmEntry, gui: bool) -> io::Result<u32> {
    let exe = std::env::current_exe()?;
    let args = build_boot_args(entry, gui);
    let stderr = fs::File::create(vm_log_path(entry)).map_or_else(|_| Stdio::null(), Stdio::from);
    let mut cmd = Command::new(exe);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    // `myvm.exe` is a console program: when the manager itself runs without a console (started
    // via `myvmw.exe`), Windows would give every VM process its own black console window.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let child = cmd.spawn()?;
    Ok(child.id())
}

#[cfg(test)]
mod tests {
    use super::*;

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
