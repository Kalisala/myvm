//! `myvm boot`: boot firmware on the PC platform and stream its COM1 console.
//!
//! Serial output goes to stdout. Diagnostics (per-vCPU state, exit statistics,
//! boot time) go to stderr, so the console stays clean.

use std::collections::VecDeque;
#[cfg(windows)]
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[cfg(windows)]
use crate::console::{ConsoleRawGuard, INTERACTIVE_HINT, StdinForwarder};
#[cfg(windows)]
use crate::gui::GuiBridge;
#[cfg(windows)]
use crate::ipc::IpcServer;
#[cfg(windows)]
use devices::Xhci;
#[cfg(windows)]
use machine::StatsSnapshot;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::thread::JoinHandle;
#[cfg(windows)]
use usb::{TabletDiag, UsbTablet};
#[cfg(windows)]
use machine::pc::{Firmware, PcConfig, PcIo, PcMachine, PcOutcome, PcStorage, stop_channel};
use machine::pc::{StopHandle, StopReason};

use crate::docker::publish::PublishTarget;
#[cfg(windows)]
use crate::docker::clipboard::ClipboardBridge;
use crate::docker::inbox::DropBridge;
use crate::docker::publish::DockerPublisher;
use crate::docker::shares::SharesHost;

pub const USAGE: &str = "usage: myvm boot --firmware <dir> [options]

options:
  --firmware <dir>      directory with code.fd and vars.fd (required)
  --vars <file>         writable OVMF NVRAM file (initialized from <firmware>/vars.fd if missing)
  --disk <file>         virtual disk image (raw, qcow2, or vhdx) attached via NVMe (00:03.0)
  --iso <file>          ISO image attached as an AHCI ATAPI CD-ROM (00:1F.2)
  --usb <VID:PID>       pass through a host USB device on xHCI (repeatable; see `myvm usb list`)
  --usb-disk <file>     attach a disk image as a virtual USB Mass Storage drive on xHCI (repeatable)
  --com2 <target>       attach COM2 (0x2F8, IRQ 3): COMn[:baud], loopback, or tcp:host:port
  --no-net              disable the Intel 82574L (e1000e) user-mode NAT network adapter
  --forward <spec>      forward a host TCP port to the guest (repeatable): [tcp:][HOSTADDR:]HOSTPORT:GUESTPORT,
                        e.g. 2375:2375 or 0.0.0.0:8080:80 (host address defaults to 127.0.0.1)
  --no-audio            disable the Intel ICH9 HDA audio controller
  --ram <size>          guest RAM, e.g. 512M or 2G (default 2G)
  --vcpus <n>           virtual CPUs, 1 to 255 (default 1)
  --gui                 open a host window showing the VM display with keyboard and mouse input
  --gui-on-demand       as --gui, but no window until `myvm ctl <vm> display show`; closing the
                        window (or `display hide`) keeps the VM running
  --hud                show the live performance/stats overlay at startup (toggle with F12 in --gui)
  -i, --interactive     forward stdin to COM1 (default when stdin is a terminal, --until and --gui are unset)
  --no-interactive      disable stdin forwarding even in a terminal
  --timeout <secs>      stop with failure after this many seconds (default 60, or none when interactive/--gui)
  --no-timeout         run until the guest powers off or the VM is stopped (no default 60 s limit)
  --docker-publish <api-port>[,<addr>]
                        publish the TCP ports of Docker containers reachable through the API forward
                        on the host, on <addr> (default 127.0.0.1); used by `myvm docker`
  --clipboard-config <vm.toml>
                        share the clipboard with the desktop while the window is open, with the
                        settings read from this engine config; used by `myvm docker`
  --docker-shares <vm.toml>
                        serve the Windows folders of [[docker.shares]] to the engine (read-only
                        or read-write per share) and mount them there; used by `myvm docker`
  --docker-config <vm.toml>
                        copy files dropped on the window into the engine's inbox, with the Docker
                        settings read from this engine config; used by `myvm docker`
  --until <text>        stop with success when this text appears on the serial console
  --stats               print exit statistics at the end
  --debugcon <file|->   write port 0x402 output to a file, or to stderr with '-'
  --max-restarts <n>    rebuild and boot again on guest reset, at most n times (default 3)
  --no-large-pages      do not try large pages for guest RAM
  --no-hyperv           disable Hyper-V CPUID/MSR enlightenments
  --no-tpm              disable the TPM 2.0 CRB device and ACPI TPM2 table
  --ipc-state <file>    enable live IPC control server and write PID/port descriptor to <file>
  --vm-name <name>      display name shown in the GUI title bar and IPC status
  RUST_LOG=trace        device trace logs (unmapped port and MMIO accesses) on stderr";

/// Serial output is flushed at least this often while the guest writes.
const FLUSH_EVERY: Duration = Duration::from_millis(100);

const DEFAULT_RAM: u64 = 2 << 30;
const DEFAULT_TIMEOUT_SECS: f64 = 60.0;
const DEFAULT_RESTARTS: u32 = 3;

/// Parsed `boot` options.
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    pub firmware: PathBuf,
    pub vars: Option<PathBuf>,
    pub disk: Option<PathBuf>,
    pub iso: Option<PathBuf>,
    pub usb: Vec<usb::UsbFilter>,
    pub usb_disks: Vec<PathBuf>,
    pub com2: Option<devices::SerialSpec>,
    pub net: bool,
    pub forwards: Vec<devices::PortForward>,
    pub audio: bool,
    pub ram_bytes: u64,
    pub vcpus: u32,
    pub timeout: Option<Duration>,
    pub interactive: Option<bool>,
    pub gui: bool,
    /// Like `gui`, but the window opens only when asked over IPC (`ShowDisplay`).
    pub gui_on_demand: bool,
    pub hud: bool,
    pub stats: bool,
    pub debugcon: Option<String>,
    pub until: Option<String>,
    pub max_restarts: u32,
    pub large_pages: bool,
    pub hyperv: bool,
    pub tpm: bool,
    pub ipc_state: Option<PathBuf>,
    pub vm_name: Option<String>,
    /// Run without the headless 60 s default limit (ignored when `--timeout` is given).
    pub no_timeout: bool,
    /// Publish container TCP ports from the Docker API behind this host port.
    pub docker_publish: Option<PublishTarget>,
    /// The engine's `vm.toml`, for the clipboard sync (phase 4b). Read again every few seconds.
    pub clipboard_config: Option<PathBuf>,
    /// The engine's `vm.toml`, for the shared Windows folders (phase 5b-2). Read again every few seconds.
    pub docker_shares: Option<PathBuf>,
    /// The engine's `vm.toml`, for the file drop onto the window (phase 4c): the API port of the engine.
    pub docker_config: Option<PathBuf>,
}

impl Options {
    /// Whether the VM has a display window, either from the start (`--gui`) or on demand
    /// (`--gui-on-demand`).
    pub fn has_display(&self) -> bool {
        self.gui || self.gui_on_demand
    }

    /// Resolve whether interactive stdin forwarding is enabled, given whether
    /// host stdin is a terminal.
    pub fn resolve_interactive(&self, stdin_is_terminal: bool) -> bool {
        match self.interactive {
            Some(v) => v,
            None => !self.has_display() && self.until.is_none() && stdin_is_terminal,
        }
    }

    /// Resolve the effective run timeout: explicit `--timeout` wins, otherwise
    /// `None` in interactive or display mode and 60s in non-interactive headless mode.
    pub fn resolve_timeout(&self, interactive: bool) -> Option<Duration> {
        match self.timeout {
            Some(t) => Some(t),
            None if interactive || self.has_display() || self.no_timeout => None,
            None => Some(Duration::from_secs_f64(DEFAULT_TIMEOUT_SECS)),
        }
    }
}

/// Entry point for `myvm boot <args…>`.
pub fn run(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let opts = match parse(args) {
        Ok(opts) => opts,
        Err(msg) => {
            eprintln!("{msg}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    boot(&opts)
}

/// Parse `boot` arguments. Errors name the offending option.
pub fn parse(args: &[String]) -> Result<Options, String> {
    let mut firmware = None;
    let mut vars = None;
    let mut disk = None;
    let mut iso = None;
    let mut usb = Vec::new();
    let mut usb_disks = Vec::new();
    let mut com2 = None;
    let mut net = true;
    let mut forwards = Vec::new();
    let mut audio = true;
    let mut ram_bytes = DEFAULT_RAM;
    let mut vcpus = 1u32;
    let mut timeout_secs: Option<f64> = None;
    let mut interactive_flag = false;
    let mut no_interactive_flag = false;
    let mut gui = false;
    let mut gui_on_demand = false;
    let mut hud = false;
    let mut stats = false;
    let mut debugcon = None;
    let mut until = None;
    let mut max_restarts = DEFAULT_RESTARTS;
    let mut large_pages = true;
    let mut hyperv = true;
    let mut tpm = true;
    let mut ipc_state = None;
    let mut vm_name = None;
    let mut no_timeout = false;
    let mut docker_publish = None;
    let mut clipboard_config = None;
    let mut docker_shares = None;
    let mut docker_config = None;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{arg} needs a value"))
        };
        match arg.as_str() {
            "--firmware" => firmware = Some(PathBuf::from(value()?)),
            "--vars" => vars = Some(PathBuf::from(value()?)),
            "--disk" => disk = Some(PathBuf::from(value()?)),
            "--iso" => iso = Some(PathBuf::from(value()?)),
            "--usb" => {
                let raw = value()?;
                let filter = usb::UsbFilter::parse(&raw).map_err(|e| format!("--usb: {e}"))?;
                usb.push(filter);
            }
            "--usb-disk" => usb_disks.push(PathBuf::from(value()?)),
            "--com2" => {
                let raw = value()?;
                let spec = devices::SerialSpec::parse(&raw).map_err(|e| format!("--com2: {e}"))?;
                com2 = Some(spec);
            }
            "--net" => net = true,
            "--no-net" => net = false,
            "--forward" => {
                let raw = value()?;
                let fwd = raw
                    .parse::<devices::PortForward>()
                    .map_err(|e| format!("--forward: {e}"))?;
                forwards.push(fwd);
            }
            "--audio" => audio = true,
            "--no-audio" => audio = false,
            "--ram" => ram_bytes = parse_size(&value()?).map_err(|e| format!("--ram: {e}"))?,
            "--vcpus" => {
                vcpus = value()?.parse().map_err(|_| "--vcpus needs a number".to_owned())?;
            }
            "-i" | "--interactive" => interactive_flag = true,
            "--no-interactive" => no_interactive_flag = true,
            "--gui" => gui = true,
            "--gui-on-demand" => gui_on_demand = true,
            "--hud" => hud = true,
            "--timeout" => {
                let secs = value()?
                    .parse::<f64>()
                    .ok()
                    .filter(|s| s.is_finite() && *s > 0.0)
                    .ok_or_else(|| "--timeout needs a positive number of seconds".to_owned())?;
                timeout_secs = Some(secs);
            }
            "--no-timeout" => no_timeout = true,
            "--docker-publish" => {
                let raw = value()?;
                docker_publish = Some(PublishTarget::parse(&raw).map_err(|e| format!("--docker-publish: {e}"))?);
            }
            "--clipboard-config" => clipboard_config = Some(PathBuf::from(value()?)),
            "--docker-shares" => docker_shares = Some(PathBuf::from(value()?)),
            "--docker-config" => docker_config = Some(PathBuf::from(value()?)),
            "--stats" => stats = true,
            "--debugcon" => debugcon = Some(value()?),
            "--until" => until = Some(value()?),
            "--max-restarts" => {
                max_restarts = value()?.parse().map_err(|_| "--max-restarts needs a number".to_owned())?;
            }
            "--no-large-pages" => large_pages = false,
            "--no-hyperv" => hyperv = false,
            "--no-tpm" => tpm = false,
            "--ipc-state" => ipc_state = Some(PathBuf::from(value()?)),
            "--vm-name" => vm_name = Some(value()?),
            other => return Err(format!("unknown option {other}")),
        }
    }

    if interactive_flag && no_interactive_flag {
        return Err("cannot pass both --interactive and --no-interactive".to_owned());
    }
    if gui && gui_on_demand {
        return Err("cannot pass both --gui and --gui-on-demand".to_owned());
    }
    if !net && !forwards.is_empty() {
        return Err("--forward needs the network adapter; remove --no-net".to_owned());
    }
    let interactive = if interactive_flag {
        Some(true)
    } else if no_interactive_flag {
        Some(false)
    } else {
        None
    };

    let firmware = firmware.ok_or_else(|| "--firmware is required".to_owned())?;
    if !(1..=255).contains(&vcpus) {
        return Err(format!("--vcpus {vcpus}: must be 1 to 255"));
    }
    if until.as_deref() == Some("") {
        return Err("--until needs a non-empty text".to_owned());
    }
    let timeout = timeout_secs
        .map(Duration::try_from_secs_f64)
        .transpose()
        .map_err(|e| format!("--timeout: {e}"))?;
    Ok(Options {
        firmware,
        vars,
        disk,
        iso,
        usb,
        usb_disks,
        com2,
        net,
        forwards,
        audio,
        ram_bytes,
        vcpus,
        timeout,
        interactive,
        gui,
        gui_on_demand,
        hud,
        stats,
        debugcon,
        until,
        max_restarts,
        large_pages,
        hyperv,
        tpm,
        ipc_state,
        vm_name,
        no_timeout,
        docker_publish,
        clipboard_config,
        docker_shares,
        docker_config,
    })
}

/// `512M`, `2G`, `4096K` or a plain byte count.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let text = text.trim();
    let (digits, scale) = if let Some(d) = text.strip_suffix(['k', 'K']) {
        (d, 1u64 << 10)
    } else if let Some(d) = text.strip_suffix(['m', 'M']) {
        (d, 1 << 20)
    } else if let Some(d) = text.strip_suffix(['g', 'G']) {
        (d, 1 << 30)
    } else {
        (text, 1)
    };
    let n: u64 = digits.parse().map_err(|_| format!("'{text}' is not a size (try 512M or 2G)"))?;
    n.checked_mul(scale).ok_or_else(|| format!("'{text}' is too large"))
}

/// Flags the serial console raises when the text the caller waits for appears.
struct Until {
    pattern: Vec<u8>,
    /// The last `pattern.len()` bytes written.
    window: VecDeque<u8>,
}

impl Until {
    fn feed(&mut self, bytes: &[u8]) -> bool {
        let mut matched = false;
        for &b in bytes {
            self.window.push_back(b);
            if self.window.len() > self.pattern.len() {
                self.window.pop_front();
            }
            matched |= self.window.len() == self.pattern.len() && self.window.iter().eq(self.pattern.iter());
        }
        matched
    }
}

/// COM1's sink: stdout, with a flush after each newline and every [`FLUSH_EVERY`]
/// (or on every write when interactive). When the `--until` text appears it
/// records the time and asks the machine to stop.
struct SerialOut {
    stop: StopHandle,
    until: Option<Until>,
    matched: Arc<OnceLock<Instant>>,
    last_flush: Instant,
    flush_every_write: bool,
}

impl Write for SerialOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        {
            let mut out = io::stdout().lock();
            out.write_all(buf)?;
            if self.flush_every_write || buf.contains(&b'\n') || self.last_flush.elapsed() >= FLUSH_EVERY {
                out.flush()?;
                self.last_flush = Instant::now();
            }
        }
        if let Some(until) = &mut self.until
            && until.feed(buf)
        {
            let _ = self.matched.set(Instant::now());
            io::stdout().flush()?;
            self.stop.request(StopReason::Requested);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stdout().flush()
    }
}

#[cfg(windows)]
fn boot(opts: &Options) -> ExitCode {
    let hv = match crate::backend() {
        Ok(hv) => hv,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };
    let mut firmware = match Firmware::load(&opts.firmware) {
        Ok(fw) => fw,
        Err(e) => {
            eprintln!("firmware: {e}");
            return ExitCode::from(2);
        }
    };
    if let Some(vars_path) = &opts.vars {
        if vars_path.exists() {
            match std::fs::read(vars_path) {
                Ok(bytes) => firmware.vars = bytes,
                Err(e) => {
                    eprintln!("--vars {}: {e}", vars_path.display());
                    return ExitCode::from(2);
                }
            }
        } else if let Err(e) = std::fs::write(vars_path, &firmware.vars) {
            eprintln!("--vars {}: {e}", vars_path.display());
            return ExitCode::from(2);
        }
    }

    // Check the forwards' host ports before any window or thread starts; the NIC binds them again later.
    for fwd in &opts.forwards {
        if let Err(e) = std::net::TcpListener::bind((fwd.host_addr, fwd.host_port)) {
            eprintln!("--forward {fwd}: cannot bind {}:{}: {e}", fwd.host_addr, fwd.host_port);
            return ExitCode::FAILURE;
        }
    }

    let mut storage = PcStorage {
        com2: opts.com2.clone(),
        net: opts.net,
        forwards: opts.forwards.clone(),
        audio: opts.audio,
        attach_ahci: opts.ipc_state.is_some(),
        ..PcStorage::default()
    };
    if let Some(disk_path) = &opts.disk {
        match storage::open_disk(disk_path, false) {
            Ok(d) => {
                sync_before_boot(&*d, &disk_path.display().to_string());
                storage.disk = Some(d);
            }
            Err(e) => {
                eprintln!("--disk {}: {e}", disk_path.display());
                return ExitCode::from(2);
            }
        }
    }
    if let Some(iso_path) = &opts.iso {
        match storage::IsoImage::open(iso_path) {
            Ok(cd) => storage.cdrom = Some(Arc::new(cd)),
            Err(e) => {
                eprintln!("--iso {}: {e}", iso_path.display());
                return ExitCode::from(2);
            }
        }
    }
    for usb_disk_path in &opts.usb_disks {
        match storage::open_disk(usb_disk_path, false) {
            Ok(disk) => {
                sync_before_boot(&*disk, &usb_disk_path.display().to_string());
                let dev = usb::UsbMassStorage::new(disk);
                storage.usb_devices.push(dev as Arc<dyn usb::UsbDevice>);
            }
            Err(e) => {
                eprintln!("--usb-disk {}: {e}", usb_disk_path.display());
                return ExitCode::from(2);
            }
        }
    }
    for &filter in &opts.usb {
        match usb::HostUsbDevice::open(filter) {
            Ok(dev) => {
                let info = dev.info();
                eprintln!(
                    "attached host USB {:04x}:{:04x} ({:?}, {})",
                    info.vendor_id,
                    info.product_id,
                    info.speed,
                    info.product.as_deref().unwrap_or("unnamed"),
                );
                storage.usb_devices.push(dev as Arc<dyn usb::UsbDevice>);
            }
            Err(e) => {
                eprintln!("--usb {filter}: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    let interactive = opts.resolve_interactive(io::stdin().is_terminal());
    let timeout = opts.resolve_timeout(interactive);

    let ipc_server = match &opts.ipc_state {
        Some(path) => {
            let name = opts.vm_name.clone().unwrap_or_else(|| "MyVM".to_owned());
            let initial_iso = opts.iso.as_ref().map(|p| p.display().to_string());
            match IpcServer::start(path.clone(), name, opts.vcpus, opts.ram_bytes, initial_iso) {
                Ok(srv) => Some(Arc::new(srv)),
                Err(e) => {
                    eprintln!("--ipc-state {}: {e}", path.display());
                    return ExitCode::FAILURE;
                }
            }
        }
        None => None,
    };

    // Publishes container ports from the Docker API. Dropping it at the end of this function
    // stops its thread.
    let docker = match opts.docker_publish {
        Some(target) => match DockerPublisher::start(target) {
            Ok(publisher) => Some(Arc::new(publisher)),
            Err(e) => {
                eprintln!("--docker-publish: cannot start the publisher: {e}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    // Serves the shared Windows folders and mounts them in the engine (phase 5b-2). Dropping it at the end of this
    // function stops its thread and the share servers.
    let _shares = match &opts.docker_shares {
        Some(config) => match SharesHost::start(config.clone()) {
            Ok(host) => Some(host),
            Err(e) => {
                eprintln!("--docker-shares: shared folders are off: {e}");
                None
            }
        },
        None => None,
    };

    if opts.has_display() {
        return boot_gui(hv, opts, firmware, storage, interactive, timeout, ipc_server, docker);
    }

    let stdin_forwarder = if interactive {
        eprintln!("{INTERACTIVE_HINT}");
        Some(StdinForwarder::spawn(ConsoleRawGuard::new()))
    } else {
        None
    };

    run_boot_loop(
        &hv,
        opts,
        &mut firmware,
        &storage,
        interactive,
        timeout,
        stdin_forwarder.as_ref(),
        None,
        ipc_server.as_deref(),
        docker.as_deref(),
    )
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn boot_gui(
    hv: hv::whpx::Whpx,
    opts: &Options,
    mut firmware: Firmware,
    storage: PcStorage,
    interactive: bool,
    timeout: Option<Duration>,
    ipc_server: Option<Arc<IpcServer>>,
    docker: Option<Arc<DockerPublisher>>,
) -> ExitCode {
    let bridge = GuiBridge::new(1280, 800);
    let vm_bridge = Arc::clone(&bridge);
    let opts_owned = opts.clone();
    let title = match &opts.vm_name {
        Some(name) => format!("MyVM — {name}"),
        None => "MyVM".to_string(),
    };

    // The controller outlives both threads. IPC shows and hides the window through it. The VM
    // thread quits the event loop when the VM ends, so the process exits with the VM's code even
    // when no window is open.
    let (default_width, default_height) = frontend::DEFAULT_DISPLAY_SIZE;
    let controller = frontend::DisplayController::new();
    if !opts.gui_on_demand {
        controller.show(default_width, default_height);
    }
    if let Some(ipc) = &ipc_server {
        ipc.attach_display(controller.clone());
    }
    let vm_controller = controller.clone();
    // The clipboard sync (phase 4b) runs while the window is visible. It stops when the thread is dropped at the end of
    // this function, after the window has closed.
    // Files dropped on the window are copied into the engine's inbox (phase 4c). The bridge lasts as long as the window
    // thread does, like the clipboard sync below.
    let _drop = opts.docker_config.as_ref().map(|config| DropBridge::start(config.clone(), controller.clone()));
    let _clipboard = match &opts.clipboard_config {
        Some(config) => match ClipboardBridge::start(config.clone(), controller.clone()) {
            Ok(bridge) => Some(bridge),
            Err(e) => {
                eprintln!("--clipboard-config: clipboard sync is off: {e}");
                None
            }
        },
        None => None,
    };

    let vm_thread = std::thread::Builder::new()
        .name("myvm-vm".into())
        .spawn(move || {
            let stdin_forwarder = if interactive {
                eprintln!("{INTERACTIVE_HINT}");
                Some(StdinForwarder::spawn(ConsoleRawGuard::new()))
            } else {
                None
            };
            let code = run_boot_loop(
                &hv,
                &opts_owned,
                &mut firmware,
                &storage,
                interactive,
                timeout,
                stdin_forwarder.as_ref(),
                Some(&vm_bridge),
                ipc_server.as_deref(),
                docker.as_deref(),
            );
            vm_controller.quit();
            code
        })
        .expect("spawn VM thread");

    let window_icon = {
        let icon = crate::icons::app_icon_data(64);
        Some((icon.rgba, icon.width, icon.height))
    };
    let window_cfg = frontend::WindowConfig {
        title,
        initial_width: default_width,
        initial_height: default_height,
        start_grabbed: true,
        show_hud: opts.hud,
        window_icon,
    };
    // `--gui` stops the VM when its window closes. `--gui-on-demand` only hides the window.
    let close = if opts.gui_on_demand {
        frontend::CloseAction::Hide
    } else {
        let close_bridge = Arc::clone(&bridge);
        frontend::CloseAction::Exit(Box::new(move || close_bridge.request_close()))
    };
    let display: Arc<dyn frontend::DisplaySource> = Arc::clone(&bridge) as Arc<dyn frontend::DisplaySource>;
    let input: Arc<dyn frontend::InputSink> = Arc::clone(&bridge) as Arc<dyn frontend::InputSink>;
    let stats_provider: Arc<dyn frontend::StatsProvider> = Arc::clone(&bridge) as Arc<dyn frontend::StatsProvider>;

    let gui_res = frontend::run_window_with_controller(
        window_cfg,
        controller,
        display,
        input,
        stats_provider,
        close,
    );
    bridge.request_close();
    let vm_code = vm_thread.join().unwrap_or(ExitCode::FAILURE);
    if let Err(e) = gui_res {
        eprintln!("gui error: {e}");
        return ExitCode::FAILURE;
    }
    vm_code
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn run_boot_loop(
    hv: &hv::whpx::Whpx,
    opts: &Options,
    firmware: &mut Firmware,
    storage: &PcStorage,
    interactive: bool,
    timeout: Option<Duration>,
    stdin_forwarder: Option<&StdinForwarder>,
    gui: Option<&GuiBridge>,
    ipc: Option<&IpcServer>,
    docker: Option<&DockerPublisher>,
) -> ExitCode {
    let mut restarts = 0u32;
    loop {
        if gui.is_some_and(GuiBridge::is_closed) {
            return ExitCode::SUCCESS;
        }
        let attempt = match boot_once(hv, opts, firmware, storage, interactive, timeout, stdin_forwarder, gui, ipc, docker) {
            Ok(a) => a,
            Err(msg) => {
                eprintln!("boot failed: {msg}");
                let _ = io::stdout().flush();
                return ExitCode::FAILURE;
            }
        };
        if let Some(vars_path) = &opts.vars {
            firmware.vars = attempt.vars.clone();
            if let Err(e) = std::fs::write(vars_path, &firmware.vars) {
                eprintln!("warning: failed to persist --vars {}: {e}", vars_path.display());
            }
        }
        if attempt.outcome.reason == StopReason::Reset
            && restarts < opts.max_restarts
            && !gui.is_some_and(GuiBridge::is_closed)
        {
            restarts += 1;
            eprintln!("guest reset; booting again ({restarts} of {})", opts.max_restarts);
            continue;
        }
        return finish(opts, interactive || gui.is_some() || ipc.is_some(), &attempt);
    }
}

#[cfg(not(windows))]
fn boot(_opts: &Options) -> ExitCode {
    eprintln!("boot needs the WHPX backend, which exists on Windows only (KVM is planned)");
    ExitCode::FAILURE
}

/// One boot of the machine, from build to stop.
#[cfg(windows)]
struct Attempt {
    outcome: PcOutcome,
    /// When the `--until` text was seen, if it was.
    matched: Option<Instant>,
    /// When `PcMachine::run` started, for the boot-time report.
    run_started: Instant,
    stats: Vec<StatsSnapshot>,
    total: StatsSnapshot,
    /// Live OVMF variable store contents at the end of this attempt.
    vars: Vec<u8>,
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn boot_once(
    hv: &hv::whpx::Whpx,
    opts: &Options,
    firmware: &Firmware,
    storage: &PcStorage,
    interactive: bool,
    timeout: Option<Duration>,
    stdin: Option<&StdinForwarder>,
    gui: Option<&GuiBridge>,
    ipc: Option<&IpcServer>,
    docker: Option<&DockerPublisher>,
) -> Result<Attempt, String> {
    let (stop, events) = stop_channel();
    let matched = Arc::new(OnceLock::new());
    let serial = SerialOut {
        stop: stop.clone(),
        until: opts.until.as_ref().map(|text| Until {
            pattern: text.as_bytes().to_vec(),
            window: VecDeque::new(),
        }),
        matched: Arc::clone(&matched),
        last_flush: Instant::now(),
        flush_every_write: interactive,
    };
    let debugcon: Box<dyn Write + Send> = match opts.debugcon.as_deref() {
        None => Box::new(io::sink()),
        Some("-") => Box::new(io::stderr()),
        Some(path) => Box::new(File::create(path).map_err(|e| format!("--debugcon {path}: {e}"))?),
    };
    let config = PcConfig {
        ram_bytes: opts.ram_bytes,
        vcpus: opts.vcpus,
        large_pages: opts.large_pages,
        hyperv: opts.hyperv,
        tpm: opts.tpm,
    };
    let io = PcIo {
        serial: Box::new(serial),
        debugcon,
    };
    let stop_for_stdin = stop.clone();
    let stop_for_gui = stop.clone();
    let stop_for_ipc = stop.clone();
    let mut pc = PcMachine::new_with_storage(hv, config, firmware, io, storage.clone(), stop, events)
        .map_err(|e| e.to_string())?;
    if let Some(stdin) = stdin {
        stdin.set_target(Arc::downgrade(pc.serial()), stop_for_stdin);
    }
    if let Some(ipc) = ipc {
        ipc.attach(
            pc.ahci().cloned(),
            Arc::clone(pc.xhci()),
            Arc::clone(pc.stats()),
            pc.net_control(),
            pc.power_button(),
            stop_for_ipc,
        );
    }
    if let Some(docker) = docker {
        docker.set_machine(pc.net_control());
    }
    if let Some(gui) = gui {
        gui.attach(
            Arc::clone(pc.display()),
            Arc::clone(pc.ps2()),
            Arc::clone(pc.tablet()),
            Arc::clone(pc.stats()),
            opts.vcpus,
            stop_for_gui,
        );
    }
    // Mouse stall watchdog: samples the USB tablet and logs controller state if the guest stops taking reports.
    let mouse_stop = Arc::new(AtomicBool::new(false));
    let mouse_watchdog = spawn_mouse_watchdog(
        Arc::clone(pc.tablet()),
        Arc::clone(pc.xhci()),
        Arc::clone(&mouse_stop),
    );
    let run_started = Instant::now();
    let run_result = pc.run(timeout);
    // The NAT is about to go away with this machine; the publisher must not keep using it.
    if let Some(docker) = docker {
        docker.set_machine(None);
    }
    mouse_stop.store(true, Ordering::SeqCst);
    if let Some(handle) = mouse_watchdog {
        let _ = handle.join();
    }
    if let Some(gui) = gui {
        gui.detach();
    }
    if let Some(ipc) = ipc {
        ipc.detach();
    }
    if let Some(stdin) = stdin {
        stdin.clear_target();
    }
    let outcome = run_result.map_err(|e| e.to_string())?;
    let _ = io::stdout().flush();

    let stats = pc.stats();
    let per_vcpu = (0..opts.vcpus as usize).map(|i| stats.snapshot_vcpu(i)).collect();
    let total = stats.snapshot();
    let vars = pc.firmware_vars();
    Ok(Attempt {
        outcome,
        matched: matched.get().copied(),
        run_started,
        stats: per_vcpu,
        total,
        vars,
    })
}

/// How often the mouse watchdog samples the USB tablet.
#[cfg(windows)]
const MOUSE_WATCH_INTERVAL: Duration = Duration::from_millis(250);
/// Queued mouse reports that the guest has not taken for longer than this are a stall.
#[cfg(windows)]
const MOUSE_STALL_AFTER: Duration = Duration::from_secs(1);
/// While a stall lasts, it is reported this often (at debug level, except for the warn-level reports below).
#[cfg(windows)]
const MOUSE_STALL_REPEAT: Duration = Duration::from_secs(10);
/// Reports of a stall that is still going are logged at warn level at most this often. Between
/// them they go to debug. An idle guest that never reads its tablet stalls forever.
#[cfg(windows)]
const MOUSE_STALL_WARN_EVERY: Duration = Duration::from_secs(300);

/// True when the tablet is configured, has reports queued, and the guest has not taken one recently.
/// The watchdog arms only after the guest has read at least one report, so the window between
/// SET_CONFIGURATION and the HID driver's first poll at boot is not reported as a stall.
#[cfg(windows)]
fn is_mouse_stalled(d: &TabletDiag) -> bool {
    d.configured
        && d.queue_len > 0
        && match d.since_last_consumed {
            Some(idle) => idle > MOUSE_STALL_AFTER,
            None => false,
        }
}

/// Header line of a stall log entry: the tablet counters, with the time since the stall started
/// for a repeat.
#[cfg(windows)]
fn mouse_stall_header(stalled_for: Option<Duration>, d: &TabletDiag) -> String {
    match stalled_for {
        None => format!("mouse stall: tablet {d:?}"),
        Some(t) => format!("mouse stall still in progress after {t:?}: tablet {d:?}"),
    }
}

/// One stall, from its first sample until consumption resumes, and when it was last reported.
#[cfg(windows)]
#[derive(Clone, Copy, Debug)]
struct StallEpisode {
    start: Instant,
    last_report: Instant,
    last_warn: Instant,
}

/// What the watchdog logs for one sample.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StallReport {
    /// The stall began. Logged at warn.
    Started,
    /// The stall is still going. Logged at warn when `warn` is set, otherwise at debug.
    Repeat { stalled_for: Duration, warn: bool },
    /// Consumption resumed after `stalled_for`. Logged at warn.
    Recovered { stalled_for: Duration },
}

/// Advance the stall state by one sample and return what to log, if anything.
#[cfg(windows)]
fn mouse_stall_step(episode: &mut Option<StallEpisode>, stalled: bool, now: Instant) -> Option<StallReport> {
    let Some(ep) = episode.as_mut() else {
        if !stalled {
            return None;
        }
        *episode = Some(StallEpisode { start: now, last_report: now, last_warn: now });
        return Some(StallReport::Started);
    };
    if !stalled {
        let stalled_for = now.duration_since(ep.start);
        *episode = None;
        return Some(StallReport::Recovered { stalled_for });
    }
    if now.duration_since(ep.last_report) < MOUSE_STALL_REPEAT {
        return None;
    }
    ep.last_report = now;
    let warn = now.duration_since(ep.last_warn) >= MOUSE_STALL_WARN_EVERY;
    if warn {
        ep.last_warn = now;
    }
    Some(StallReport::Repeat { stalled_for: now.duration_since(ep.start), warn })
}

/// The xHCI controller state, logged at debug. The dump is large, so it is built only when debug
/// output is on.
#[cfg(windows)]
fn log_controller_dump(xhci: &Xhci) {
    if log::log_enabled!(log::Level::Debug) {
        log::debug!("{}", xhci.diag_dump());
    }
}

/// Body of the `myvm-mouse-watchdog` thread. Logs when a stall starts, again every
/// [`MOUSE_STALL_REPEAT`] while it lasts, and once when consumption resumes. An idle guest that
/// never reads its tablet stalls for good, so after the first report most of them go to debug.
#[cfg(windows)]
fn mouse_watchdog(tablet: &UsbTablet, xhci: &Xhci, stop: &AtomicBool) {
    let mut announced_configured = false;
    let mut episode: Option<StallEpisode> = None;
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(MOUSE_WATCH_INTERVAL);
        let d = tablet.diag();
        if d.configured && !announced_configured {
            announced_configured = true;
            log::info!("mouse: USB tablet configured by guest");
        }
        match mouse_stall_step(&mut episode, is_mouse_stalled(&d), Instant::now()) {
            None => {}
            Some(StallReport::Started) => {
                log::warn!("{}", mouse_stall_header(None, &d));
                log_controller_dump(xhci);
            }
            Some(StallReport::Repeat { stalled_for, warn }) => {
                let header = mouse_stall_header(Some(stalled_for), &d);
                if warn {
                    log::warn!("{header}");
                } else {
                    log::debug!("{header}");
                }
                log_controller_dump(xhci);
            }
            Some(StallReport::Recovered { stalled_for }) => {
                log::warn!("mouse stall recovered after {stalled_for:?}");
            }
        }
    }
}

/// Start the mouse watchdog thread. Returns `None` (with a warning) if the thread cannot be created.
#[cfg(windows)]
fn spawn_mouse_watchdog(tablet: Arc<UsbTablet>, xhci: Arc<Xhci>, stop: Arc<AtomicBool>) -> Option<JoinHandle<()>> {
    match std::thread::Builder::new()
        .name("myvm-mouse-watchdog".to_owned())
        .spawn(move || mouse_watchdog(&tablet, &xhci, &stop))
    {
        Ok(handle) => Some(handle),
        Err(e) => {
            log::warn!("mouse watchdog not started: {e}");
            None
        }
    }
}

/// Report an attempt and choose the exit code.
#[cfg(windows)]
fn finish(opts: &Options, interactive: bool, attempt: &Attempt) -> ExitCode {
    let reason = &attempt.outcome.reason;
    let success = match (&opts.until, attempt.matched) {
        (Some(text), Some(at)) => {
            let secs = at.duration_since(attempt.run_started).as_secs_f64();
            eprintln!("reached {text:?} after {secs:.3} s (vCPU run; the run took {:.3} s in all)", attempt.outcome.elapsed.as_secs_f64());
            true
        }
        (Some(text), None) => {
            eprintln!("did not reach {text:?}: {reason}");
            false
        }
        (None, _) => *reason == StopReason::PowerOff || (interactive && *reason == StopReason::Requested),
    };

    if !success || opts.stats {
        for report in &attempt.outcome.vcpus {
            let s = &report.sregs;
            let exit = report.last_exit.map_or_else(|| "none".to_owned(), |e| e.to_string());
            eprintln!(
                "vCPU {}: rip={:#x} cs={:#x} (base {:#x}) cr0={:#x} rflags={:#x} last exit {exit}{}",
                report.index,
                report.regs.rip,
                s.cs.selector,
                s.cs.base,
                s.cr0,
                report.regs.rflags,
                report.error.as_deref().map(|e| format!(" error: {e}")).unwrap_or_default(),
            );
        }
    }
    if !success {
        eprintln!("stopped: {reason}");
    }
    if opts.stats || !success {
        eprintln!("exit statistics (all vCPUs):\n{}", attempt.total);
        if attempt.stats.len() > 1 {
            for (i, s) in attempt.stats.iter().enumerate() {
                eprintln!("exit statistics, vCPU {i}:\n{s}");
            }
        }
    }
    if success { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// Syncs taking longer than this are reported on stderr.
const SLOW_SYNC_REPORT: Duration = Duration::from_millis(500);

/// Write a writable disk image's dirty page-cache backlog to stable media before the guest
/// starts. A guest Flush that has to write back a large backlog can outlast OVMF's 5 s NVMe
/// command timeout, so the backlog is cleared up front. A failed sync is logged, not fatal.
fn sync_before_boot(backend: &dyn storage::BlockBackend, label: &str) {
    if backend.read_only() {
        return;
    }
    let started = Instant::now();
    if let Err(e) = backend.flush() {
        eprintln!("myvm: warning: could not flush {label} before boot: {e}");
        return;
    }
    if let Some(line) = slow_sync_report(label, started.elapsed()) {
        eprintln!("{line}");
    }
}

/// The stderr line for a pre-boot sync that took long enough to be worth reporting.
fn slow_sync_report(label: &str, elapsed: Duration) -> Option<String> {
    (elapsed > SLOW_SYNC_REPORT)
        .then(|| format!("myvm: flushed {label} to disk in {:.1} s before boot", elapsed.as_secs_f64()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Disk stand-in that counts `flush()` calls and can be told to fail them.
    struct FlushCounter {
        read_only: bool,
        fail: bool,
        flushes: AtomicUsize,
    }

    impl FlushCounter {
        fn new(read_only: bool, fail: bool) -> Self {
            Self { read_only, fail, flushes: AtomicUsize::new(0) }
        }

        fn count(&self) -> usize {
            self.flushes.load(Ordering::SeqCst)
        }
    }

    impl storage::BlockBackend for FlushCounter {
        fn size_bytes(&self) -> u64 {
            0
        }
        fn sector_size(&self) -> u32 {
            512
        }
        fn read_only(&self) -> bool {
            self.read_only
        }
        fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> io::Result<()> {
            Ok(())
        }
        fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn flush(&self) -> io::Result<()> {
            self.flushes.fetch_add(1, Ordering::SeqCst);
            if self.fail { Err(io::Error::other("injected flush failure")) } else { Ok(()) }
        }
    }

    #[test]
    fn pre_boot_sync_flushes_a_writable_image_once() {
        let disk = FlushCounter::new(false, false);
        sync_before_boot(&disk, "disk.qcow2");
        assert_eq!(disk.count(), 1);
    }

    #[test]
    fn pre_boot_sync_skips_read_only_media() {
        let disk = FlushCounter::new(true, false);
        sync_before_boot(&disk, "iso.img");
        assert_eq!(disk.count(), 0);
    }

    #[test]
    fn pre_boot_sync_failure_is_not_fatal() {
        let disk = FlushCounter::new(false, true);
        sync_before_boot(&disk, "disk.qcow2");
        assert_eq!(disk.count(), 1);
    }

    #[test]
    fn slow_pre_boot_sync_is_reported_only_past_the_threshold() {
        assert_eq!(slow_sync_report("a.qcow2", Duration::from_millis(500)), None);
        assert_eq!(
            slow_sync_report("a.qcow2", Duration::from_millis(2300)).as_deref(),
            Some("myvm: flushed a.qcow2 to disk in 2.3 s before boot"),
        );
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn sizes_take_k_m_g_suffixes() {
        assert_eq!(parse_size("2G"), Ok(2 << 30));
        assert_eq!(parse_size("512m"), Ok(512 << 20));
        assert_eq!(parse_size("4096K"), Ok(4096 << 10));
        assert_eq!(parse_size("1234"), Ok(1234));
        assert!(parse_size("G").is_err());
        assert!(parse_size("2X").is_err());
        assert!(parse_size("99999999999G").is_err());
    }

    #[test]
    fn parses_the_documented_options_with_defaults() {
        let o = parse(&args(&["--firmware", "firmware/ovmf", "--until", "Shell>"])).unwrap();
        assert_eq!(o.firmware, PathBuf::from("firmware/ovmf"));
        assert_eq!(o.ram_bytes, 2 << 30);
        assert_eq!(o.vcpus, 1);
        assert_eq!(o.timeout, None);
        assert_eq!(o.interactive, None);
        assert_eq!(o.until.as_deref(), Some("Shell>"));
        assert!(o.large_pages);
        assert!(o.hyperv);
        assert!(o.tpm);
        assert!(o.net);
        assert!(o.audio);
        assert_eq!(o.com2, None);
        assert_eq!(o.max_restarts, DEFAULT_RESTARTS);
    }

    #[test]
    fn parses_every_option() {
        let o = parse(&args(&[
            "--firmware", "fw", "--vars", "vm.vars", "--disk", "vm.raw", "--iso", "linux.iso",
            "--usb", "0781:5567", "--usb", "0x1d6b:0x0002", "--usb-disk", "stick.qcow2",
            "--com2", "COM3:115200", "--no-net", "--no-audio",
            "--ram", "512M", "--vcpus", "4", "--timeout", "2.5", "--stats",
            "--debugcon", "-", "--max-restarts", "0", "--no-large-pages", "--no-hyperv", "--no-tpm", "-i",
        ]))
        .unwrap();
        assert_eq!(o.vars, Some(PathBuf::from("vm.vars")));
        assert_eq!(o.disk, Some(PathBuf::from("vm.raw")));
        assert_eq!(o.iso, Some(PathBuf::from("linux.iso")));
        assert_eq!(
            o.usb,
            vec![
                usb::UsbFilter { vendor_id: 0x0781, product_id: 0x5567 },
                usb::UsbFilter { vendor_id: 0x1d6b, product_id: 0x0002 },
            ]
        );
        assert_eq!(o.usb_disks, vec![PathBuf::from("stick.qcow2")]);
        assert_eq!(
            o.com2,
            Some(devices::SerialSpec::HostPort { name: "COM3".into(), baud_rate: 115_200 })
        );
        assert!(!o.net);
        assert!(!o.audio);
        assert_eq!(o.ram_bytes, 512 << 20);
        assert_eq!(o.vcpus, 4);
        assert_eq!(o.timeout, Some(Duration::from_millis(2500)));
        assert_eq!(o.interactive, Some(true));
        assert!(o.stats);
        assert_eq!(o.debugcon.as_deref(), Some("-"));
        assert_eq!(o.max_restarts, 0);
        assert!(!o.large_pages);
        assert!(!o.hyperv);
        assert!(!o.tpm);
    }

    #[test]
    fn resolves_interactive_and_timeout_defaults() {
        let default_o = parse(&args(&["--firmware", "fw"])).unwrap();
        assert!(default_o.resolve_interactive(true));
        assert!(!default_o.resolve_interactive(false));
        assert_eq!(default_o.resolve_timeout(true), None);
        assert_eq!(default_o.resolve_timeout(false), Some(Duration::from_secs(60)));

        let with_until = parse(&args(&["--firmware", "fw", "--until", "Shell>"])).unwrap();
        assert!(!with_until.resolve_interactive(true));

        let explicit_i = parse(&args(&["--firmware", "fw", "--interactive", "--until", "Shell>"])).unwrap();
        assert!(explicit_i.resolve_interactive(false));
        assert_eq!(explicit_i.resolve_timeout(true), None);

        let explicit_short_i = parse(&args(&["--firmware", "fw", "-i", "--timeout", "30"])).unwrap();
        assert!(explicit_short_i.resolve_interactive(false));
        assert_eq!(explicit_short_i.resolve_timeout(true), Some(Duration::from_secs(30)));

        let no_i = parse(&args(&["--firmware", "fw", "--no-interactive"])).unwrap();
        assert!(!no_i.resolve_interactive(true));
        assert_eq!(no_i.resolve_timeout(false), Some(Duration::from_secs(60)));

        let gui = parse(&args(&["--firmware", "fw", "--gui", "--hud"])).unwrap();
        assert!(gui.gui);
        assert!(gui.hud);
        assert!(!gui.resolve_interactive(true));
        assert_eq!(gui.resolve_timeout(false), None);
    }

    #[test]
    fn gui_on_demand_has_a_display_without_the_headless_timeout() {
        let o = parse(&args(&["--firmware", "fw", "--gui-on-demand"])).unwrap();
        assert!(o.gui_on_demand);
        assert!(!o.gui);
        assert!(o.has_display());
        assert!(!o.resolve_interactive(true), "stdin forwarding stays off, as with --gui");
        assert_eq!(o.resolve_timeout(false), None, "no 60 s limit while a display can be shown");

        let gui = parse(&args(&["--firmware", "fw", "--gui"])).unwrap();
        assert!(!gui.gui_on_demand);
        assert!(gui.has_display());

        let headless = parse(&args(&["--firmware", "fw"])).unwrap();
        assert!(!headless.has_display());

        let both = parse(&args(&["--firmware", "fw", "--gui", "--gui-on-demand"])).unwrap_err();
        assert!(both.contains("--gui-on-demand"), "{both}");
    }

    #[test]
    fn parses_repeatable_forward_options() {
        let o = parse(&args(&[
            "--firmware", "fw", "--forward", "2375:2375", "--forward", "0.0.0.0:8080:80", "--forward", "tcp:22:2222",
        ]))
        .unwrap();
        assert_eq!(o.forwards.len(), 3);
        assert_eq!(o.forwards[0].host_port, 2375);
        assert_eq!(o.forwards[1].host_addr, std::net::Ipv4Addr::UNSPECIFIED);
        assert_eq!(o.forwards[2].guest_port, 2222);

        assert!(parse(&args(&["--firmware", "fw", "--forward", "udp:53:53"])).unwrap_err().contains("UDP"));
        assert!(parse(&args(&["--firmware", "fw", "--forward", "x:y"])).unwrap_err().contains("--forward"));
        let conflict = parse(&args(&["--firmware", "fw", "--no-net", "--forward", "80:80"])).unwrap_err();
        assert!(conflict.contains("--no-net"), "{conflict}");
    }

    #[test]
    fn parses_docker_config_and_keeps_it_optional() {
        let o = parse(&args(&["--firmware", "fw", "--docker-config", "C:/vms/d/vm.toml"])).unwrap();
        assert_eq!(o.docker_config, Some(PathBuf::from("C:/vms/d/vm.toml")));
        assert_eq!(parse(&args(&["--firmware", "fw"])).unwrap().docker_config, None);
        assert!(parse(&args(&["--firmware", "fw", "--docker-config"])).is_err(), "the flag needs a path");
    }

    #[test]
    fn parses_clipboard_config_and_keeps_it_optional() {
        let o = parse(&args(&["--firmware", "fw", "--clipboard-config", "C:/vms/d/vm.toml"])).unwrap();
        assert_eq!(o.clipboard_config, Some(PathBuf::from("C:/vms/d/vm.toml")));
        assert_eq!(parse(&args(&["--firmware", "fw"])).unwrap().clipboard_config, None);
        let shares = parse(&args(&["--firmware", "fw", "--docker-shares", "C:/vms/d/vm.toml"])).unwrap();
        assert_eq!(shares.docker_shares, Some(PathBuf::from("C:/vms/d/vm.toml")));
        assert_eq!(parse(&args(&["--firmware", "fw"])).unwrap().docker_shares, None);
        assert!(parse(&args(&["--firmware", "fw", "--docker-shares"])).is_err(), "the flag needs a path");
        assert!(parse(&args(&["--firmware", "fw", "--clipboard-config"])).is_err(), "the flag needs a path");
    }

    #[test]
    fn parses_docker_publish_and_no_timeout() {
        let o = parse(&args(&["--firmware", "fw", "--docker-publish", "2375"])).unwrap();
        assert_eq!(
            o.docker_publish,
            Some(PublishTarget { api_port: 2375, publish_addr: std::net::Ipv4Addr::LOCALHOST })
        );
        let o = parse(&args(&["--firmware", "fw", "--docker-publish", "2376,0.0.0.0", "--no-timeout"])).unwrap();
        assert_eq!(o.docker_publish.map(|t| t.api_port), Some(2376));
        assert_eq!(o.resolve_timeout(false), None, "--no-timeout lifts the headless 60 s default");
        assert_eq!(
            parse(&args(&["--firmware", "fw"])).unwrap().resolve_timeout(false),
            Some(Duration::from_secs(60))
        );
        assert!(parse(&args(&["--firmware", "fw", "--docker-publish", "0"])).unwrap_err().contains("--docker-publish"));
    }

    #[test]
    fn rejects_bad_input_with_a_reason() {
        assert!(parse(&args(&["--vcpus", "1"])).unwrap_err().contains("--firmware"));
        assert!(parse(&args(&["--firmware", "fw", "--vcpus", "0"])).unwrap_err().contains("1 to 255"));
        assert!(parse(&args(&["--firmware", "fw", "--timeout", "-1"])).is_err());
        assert!(parse(&args(&["--firmware", "fw", "--bogus"])).unwrap_err().contains("--bogus"));
        assert!(parse(&args(&["--firmware", "fw", "--usb", "not-a-vid"])).unwrap_err().contains("--usb"));
        assert!(parse(&args(&["--firmware"])).unwrap_err().contains("needs a value"));
        assert!(
            parse(&args(&["--firmware", "fw", "--interactive", "--no-interactive"]))
                .unwrap_err()
                .contains("--no-interactive")
        );
        assert!(
            parse(&args(&["--firmware", "fw", "-i", "--no-interactive"]))
                .unwrap_err()
                .contains("--no-interactive")
        );
    }

    #[test]
    fn until_matches_text_split_across_writes() {
        let mut u = Until { pattern: b"Shell>".to_vec(), window: VecDeque::new() };
        assert!(!u.feed(b"UEFI Interactive Sh"));
        assert!(!u.feed(b"ell v2\r\nShe"));
        assert!(u.feed(b"ll>"));
        assert!(!u.feed(b"x"), "the window moves on after the match");
    }
}

#[cfg(all(test, windows))]
mod mouse_watchdog_tests {
    use super::*;

    fn diag(configured: bool, queue_len: usize, injected: u64, since: Option<Duration>) -> TabletDiag {
        TabletDiag {
            configured,
            queue_len,
            injected,
            consumed: 0,
            dropped: 0,
            resets: 0,
            set_config_count: u64::from(configured),
            since_last_consumed: since,
        }
    }

    #[test]
    fn stall_needs_configured_queued_reports_and_a_long_idle_gap() {
        // Healthy: reports queued but the guest took one a moment ago.
        assert!(!is_mouse_stalled(&diag(true, 3, 9, Some(Duration::from_millis(40)))));
        // Stalled: queued for more than a second without consumption.
        assert!(is_mouse_stalled(&diag(true, 3, 9, Some(Duration::from_millis(1500)))));
        // Never consumed yet (driver still starting at boot): not armed.
        assert!(!is_mouse_stalled(&diag(true, 1, 1, None)));
        // Nothing queued, or the guest has not configured the tablet: not a stall.
        assert!(!is_mouse_stalled(&diag(true, 0, 9, Some(Duration::from_secs(60)))));
        assert!(!is_mouse_stalled(&diag(false, 3, 9, Some(Duration::from_secs(60)))));
        // Never injected and never consumed: nothing to stall on.
        assert!(!is_mouse_stalled(&diag(true, 0, 0, None)));
    }

    #[test]
    fn stall_header_names_the_tablet_and_how_long_the_stall_has_lasted() {
        let d = diag(true, 2, 5, Some(Duration::from_millis(1250)));
        let first = mouse_stall_header(None, &d);
        assert_eq!(
            first,
            format!(
                "mouse stall: tablet TabletDiag {{ configured: true, queue_len: 2, injected: 5, consumed: 0, \
                 dropped: 0, resets: 0, set_config_count: 1, since_last_consumed: Some({:?}) }}",
                Duration::from_millis(1250)
            )
        );
        let again = mouse_stall_header(Some(Duration::from_secs(10)), &d);
        assert!(again.starts_with("mouse stall still in progress after 10s: tablet TabletDiag {"));
    }

    #[test]
    fn a_stall_is_reported_once_then_repeats_quietly_and_warns_every_five_minutes() {
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let mut episode = None;
        assert_eq!(mouse_stall_step(&mut episode, true, at(0)), Some(StallReport::Started));
        assert_eq!(mouse_stall_step(&mut episode, true, at(5)), None, "inside the repeat interval");

        let repeat = |secs: u64, warn: bool| Some(StallReport::Repeat { stalled_for: Duration::from_secs(secs), warn });
        assert_eq!(mouse_stall_step(&mut episode, true, at(10)), repeat(10, false));
        assert_eq!(mouse_stall_step(&mut episode, true, at(290)), repeat(290, false), "still under five minutes since the start");
        assert_eq!(mouse_stall_step(&mut episode, true, at(300)), repeat(300, true), "five minutes since the start: warn");
        assert_eq!(mouse_stall_step(&mut episode, true, at(310)), repeat(310, false), "the next warn is five minutes on");
        assert_eq!(mouse_stall_step(&mut episode, true, at(600)), repeat(600, true));
    }

    #[test]
    fn recovery_is_reported_once_and_a_new_stall_starts_a_new_episode() {
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let mut episode = None;
        assert_eq!(mouse_stall_step(&mut episode, false, at(0)), None, "no stall, nothing to log");
        mouse_stall_step(&mut episode, true, at(1));
        assert_eq!(
            mouse_stall_step(&mut episode, false, at(61)),
            Some(StallReport::Recovered { stalled_for: Duration::from_secs(60) })
        );
        assert!(episode.is_none());
        assert_eq!(mouse_stall_step(&mut episode, false, at(70)), None);
        assert_eq!(mouse_stall_step(&mut episode, true, at(80)), Some(StallReport::Started));
    }
}
