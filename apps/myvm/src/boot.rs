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
  --no-audio            disable the Intel ICH9 HDA audio controller
  --ram <size>          guest RAM, e.g. 512M or 2G (default 2G)
  --vcpus <n>           virtual CPUs, 1 to 255 (default 1)
  --gui                 open a host window showing the VM display with keyboard and mouse input
  --hud                 show the live performance/stats overlay at startup (toggle with F12 in --gui)
  -i, --interactive     forward stdin to COM1 (default when stdin is a terminal, --until and --gui are unset)
  --no-interactive      disable stdin forwarding even in a terminal
  --timeout <secs>      stop with failure after this many seconds (default 60, or none when interactive/--gui)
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
    pub audio: bool,
    pub ram_bytes: u64,
    pub vcpus: u32,
    pub timeout: Option<Duration>,
    pub interactive: Option<bool>,
    pub gui: bool,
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
}

impl Options {
    /// Resolve whether interactive stdin forwarding is enabled, given whether
    /// host stdin is a terminal.
    pub fn resolve_interactive(&self, stdin_is_terminal: bool) -> bool {
        match self.interactive {
            Some(v) => v,
            None => !self.gui && self.until.is_none() && stdin_is_terminal,
        }
    }

    /// Resolve the effective run timeout: explicit `--timeout` wins, otherwise
    /// `None` in interactive or GUI mode and 60s in non-interactive headless mode.
    pub fn resolve_timeout(&self, interactive: bool) -> Option<Duration> {
        match self.timeout {
            Some(t) => Some(t),
            None if interactive || self.gui => None,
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
    let mut audio = true;
    let mut ram_bytes = DEFAULT_RAM;
    let mut vcpus = 1u32;
    let mut timeout_secs: Option<f64> = None;
    let mut interactive_flag = false;
    let mut no_interactive_flag = false;
    let mut gui = false;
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
            "--audio" => audio = true,
            "--no-audio" => audio = false,
            "--ram" => ram_bytes = parse_size(&value()?).map_err(|e| format!("--ram: {e}"))?,
            "--vcpus" => {
                vcpus = value()?.parse().map_err(|_| "--vcpus needs a number".to_owned())?;
            }
            "-i" | "--interactive" => interactive_flag = true,
            "--no-interactive" => no_interactive_flag = true,
            "--gui" => gui = true,
            "--hud" => hud = true,
            "--timeout" => {
                let secs = value()?
                    .parse::<f64>()
                    .ok()
                    .filter(|s| s.is_finite() && *s > 0.0)
                    .ok_or_else(|| "--timeout needs a positive number of seconds".to_owned())?;
                timeout_secs = Some(secs);
            }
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
        audio,
        ram_bytes,
        vcpus,
        timeout,
        interactive,
        gui,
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

    let mut storage = PcStorage {
        com2: opts.com2.clone(),
        net: opts.net,
        audio: opts.audio,
        attach_ahci: opts.ipc_state.is_some(),
        ..PcStorage::default()
    };
    if let Some(disk_path) = &opts.disk {
        match storage::open_disk(disk_path, false) {
            Ok(d) => storage.disk = Some(d),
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

    if opts.gui {
        return boot_gui(hv, opts, firmware, storage, interactive, timeout, ipc_server);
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
    )
}

#[cfg(windows)]
fn boot_gui(
    hv: hv::whpx::Whpx,
    opts: &Options,
    mut firmware: Firmware,
    storage: PcStorage,
    interactive: bool,
    timeout: Option<Duration>,
    ipc_server: Option<Arc<IpcServer>>,
) -> ExitCode {
    let bridge = GuiBridge::new(1280, 800);
    let vm_bridge = Arc::clone(&bridge);
    let opts_owned = opts.clone();
    let title = match &opts.vm_name {
        Some(name) => format!("MyVM — {name}"),
        None => "MyVM".to_string(),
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
            run_boot_loop(
                &hv,
                &opts_owned,
                &mut firmware,
                &storage,
                interactive,
                timeout,
                stdin_forwarder.as_ref(),
                Some(&vm_bridge),
                ipc_server.as_deref(),
            )
        })
        .expect("spawn VM thread");

    let window_icon = {
        let icon = crate::icons::app_icon_data(64);
        Some((icon.rgba, icon.width, icon.height))
    };
    let window_cfg = frontend::WindowConfig {
        title,
        initial_width: 1280,
        initial_height: 800,
        start_grabbed: true,
        show_hud: opts.hud,
        window_icon,
    };
    let close_bridge = Arc::clone(&bridge);
    let display: Arc<dyn frontend::DisplaySource> = Arc::clone(&bridge) as Arc<dyn frontend::DisplaySource>;
    let input: Arc<dyn frontend::InputSink> = Arc::clone(&bridge) as Arc<dyn frontend::InputSink>;
    let stats_provider: Arc<dyn frontend::StatsProvider> = Arc::clone(&bridge) as Arc<dyn frontend::StatsProvider>;

    let gui_res = frontend::run_window(
        window_cfg,
        display,
        input,
        stats_provider,
        Box::new(move || close_bridge.request_close()),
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
) -> ExitCode {
    let mut restarts = 0u32;
    loop {
        if gui.is_some_and(GuiBridge::is_closed) {
            return ExitCode::SUCCESS;
        }
        let attempt = match boot_once(hv, opts, firmware, storage, interactive, timeout, stdin_forwarder, gui, ipc) {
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
            stop_for_ipc,
        );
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
/// While a stall lasts, the full report is repeated at most this often.
#[cfg(windows)]
const MOUSE_STALL_REPEAT: Duration = Duration::from_secs(10);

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

/// Text of a stall log entry: a header line, then the tablet counters, then the controller dump.
#[cfg(windows)]
fn mouse_stall_report(stalled_for: Option<Duration>, d: &TabletDiag, controller: &str) -> String {
    match stalled_for {
        None => format!("mouse stall: tablet {d:?}\n{controller}"),
        Some(t) => format!("mouse stall still in progress after {t:?}: tablet {d:?}\n{controller}"),
    }
}

/// Body of the `myvm-mouse-watchdog` thread. Logs once when a stall starts, again every
/// [`MOUSE_STALL_REPEAT`] while it lasts, and once when consumption resumes.
#[cfg(windows)]
fn mouse_watchdog(tablet: &UsbTablet, xhci: &Xhci, stop: &AtomicBool) {
    let mut announced_configured = false;
    // Start of the current stall episode, and when its report was last logged.
    let mut episode: Option<(Instant, Instant)> = None;
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(MOUSE_WATCH_INTERVAL);
        let d = tablet.diag();
        if d.configured && !announced_configured {
            announced_configured = true;
            log::info!("mouse: USB tablet configured by guest");
        }
        let stalled = is_mouse_stalled(&d);
        match episode {
            None if stalled => {
                log::warn!("{}", mouse_stall_report(None, &d, &xhci.diag_dump()));
                let now = Instant::now();
                episode = Some((now, now));
            }
            Some((start, logged)) if stalled => {
                if logged.elapsed() >= MOUSE_STALL_REPEAT {
                    log::warn!("{}", mouse_stall_report(Some(start.elapsed()), &d, &xhci.diag_dump()));
                    episode = Some((start, Instant::now()));
                }
            }
            Some((start, _)) => {
                log::warn!("mouse stall recovered after {:?}", start.elapsed());
                episode = None;
            }
            None => {}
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn stall_report_has_header_then_tablet_then_controller_dump() {
        let d = diag(true, 2, 5, Some(Duration::from_millis(1250)));
        let dump = "xhci: USBCMD=0x00000001 RS=1 INTE=1 HCRST=0\n  IMAN=0x00000002 IP=0 IE=1";
        let first = mouse_stall_report(None, &d, dump);
        assert_eq!(
            first,
            format!(
                "mouse stall: tablet TabletDiag {{ configured: true, queue_len: 2, injected: 5, consumed: 0, \
                 dropped: 0, resets: 0, set_config_count: 1, since_last_consumed: Some({:?}) }}\n{dump}",
                Duration::from_millis(1250)
            )
        );
        let again = mouse_stall_report(Some(Duration::from_secs(10)), &d, dump);
        assert!(again.starts_with("mouse stall still in progress after 10s: tablet TabletDiag {"));
        assert!(again.ends_with(dump));
        println!("--- example stall log block ---\n{first}\n--- end ---");
    }
}
