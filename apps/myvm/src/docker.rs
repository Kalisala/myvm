//! `myvm docker`: a Docker engine in a small Alpine VM, driven from the Windows host.
//!
//! - `create` downloads the pinned Alpine cloud image (SHA-512 checked and cached), builds a
//!   headless VM around it, and provisions Docker on a first boot driven by a NoCloud seed.
//! - `start` and `stop` run the VM in the background and power it off cleanly.
//! - The engine's API is forwarded to `127.0.0.1:<api-port>`, and the VM process publishes the
//!   containers' TCP ports on the host (see [`publish`]).
//! - `run` and `apps` start curated apps (see [`templates`]), and `shell` opens a terminal in a
//!   container. None of them needs the Windows `docker` CLI.
//! - `desktop` runs the graphical desktop container in the engine (see [`desktop`]), and `dock` the Docker
//!   manager that runs on that desktop (see [`dock`]).

// Portable Docker code lives in the dockerkit crate; these re-exports keep the old paths.
pub use dockerkit::common::{
    CreateOpts, DEFAULT_API_PORT, DEFAULT_DISK_BYTES, DEFAULT_RAM_MIB, DEFAULT_VCPUS, DEFAULT_VM_NAME, DockerProgress,
    Stage,
};
pub use dockerkit::{api, desktop_ui_state, hub, tar, templates};
pub mod agent;
pub mod inbox;
pub mod clipboard;
pub mod desktop;
pub mod dock;
pub mod keyboard;
pub mod prune;
pub mod publish;
pub mod run;
pub mod shares;
pub mod shell;
pub mod state;

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use machine::vm_config::{
    CreateVmParams, DockerSettings, GuestPreset, VM_CONFIG_FILE, VM_RUN_STATE_FILE, VmDefinition, VmEntry,
    create_vm_in, default_vms_dir, delete_vm_dir, detect_firmware_dir, validate_vm_name,
};
use sha2::{Digest, Sha512};
use storage::{DiskFormat, SeedFile, convert_disk, disk_info, open_disk, resize_disk, write_cidata_seed};

use crate::boot::parse_size;
use crate::ipc::{self, IpcRequest, IpcResponse};
use desktop::DesktopSetup;

pub const USAGE: &str = "usage:
  myvm docker create [--name docker] [--disk-size 32G] [--ram 4G] [--vcpus 2]
                     [--api-port 2375] [--image <qcow2>] [--force]
  myvm docker start|stop|status|env [--name docker]
  myvm docker apps                       list the one-click apps
  myvm docker run <app-or-image> [--port HOST:CONTAINER] [--env NAME=VALUE]
                     [--name <container>] [--engine docker]
  myvm docker shell <container> [--cmd <program>] [--name docker]
  myvm docker desktop enable|disable|status|open|term <container>|layout <xkb|auto> [--name docker]
  myvm docker agent status|windows|screenshot <file.png>|clipboard get|clipboard set <text>|launch <argv...>|mode <w> <h> [--name docker]
  myvm docker share add <name> <windows-folder> [--ro] [--allow-root] | list | remove <name>  [--name docker]
  myvm docker copy-in <file-or-folder>... [--name docker]   (copy into the engine's /srv/myvm/inbox, as a drop on the window does)";

/// Alpine cloud image the engine VM is built from (x86_64, tiny, qcow2).
const ALPINE_VERSION: &str = "3.25.1";
const ALPINE_IMAGE_FILE: &str = "alpine-3.25.1-x86_64-tiny-r0.qcow2";
const ALPINE_URL: &str = "https://dl-cdn.alpinelinux.org/alpine/v3.25/releases/cloud/alpine-3.25.1-x86_64-tiny-r0.qcow2";
/// Same file from the `latest-stable` tree, used only if the `v3.25` path fails to download.
const ALPINE_FALLBACK_URL: &str =
    "https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/cloud/alpine-3.25.1-x86_64-tiny-r0.qcow2";
const ALPINE_SHA512: &str = "b5a7672d0198ae33c8681652b58157a0ecb8b6d6731dff01cdda280df0279c96f51a85474b59fecd06d31e680159929d4bb526619eaa90f04aaf74c27cf51849";

/// The engine's API port inside the guest (`DOCKER_OPTS` in the provisioning script).
const GUEST_API_PORT: u16 = 2375;
const DISK_FILE: &str = "disk.qcow2";
const SEED_FILE: &str = "seed.img";
/// The guest's serial output from the first boot, in the engine's VM folder.
pub const PROVISION_LOG: &str = "provision.log";

/// Overall limit for the first boot, which installs Docker.
const PROVISION_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const PROVISION_POLL: Duration = Duration::from_millis(500);
/// After the guest reports Docker ready, how long it may take to power off before it is stopped.
const PROVISION_EXIT_GRACE: Duration = Duration::from_secs(60);
/// How long `docker start` waits for the engine to answer `/_ping`.
const READY_TIMEOUT: Duration = Duration::from_secs(180);
const PING_INTERVAL: Duration = Duration::from_secs(1);
/// How long `docker stop` waits for the ACPI power-off before forcing the VM to stop.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(60);
const FORCE_STOP_TIMEOUT: Duration = Duration::from_secs(15);

const MARKER_START: &str = "MYVM-PROVISION-START";
const MARKER_READY: &str = "MYVM-DOCKER-READY";
const MARKER_FAILED: &str = "MYVM-DOCKER-FAILED";
/// OVMF's message when it cannot find a boot option (a known intermittent failure).
const MARKER_NO_BOOT: &str = "No bootable option or device was found";
const TAIL_LINES: usize = 30;

/// The NoCloud `user-data` script, run once by tiny-cloud on first boot. It reports progress on
/// the serial console (`ttyS0`), which `create` reads from `provision.log`.
const USER_DATA: &str = r##"#!/bin/sh
exec >/dev/ttyS0 2>&1
echo MYVM-PROVISION-START
if ! apk add --no-cache -q docker acpid >/dev/null; then echo MYVM-DOCKER-FAILED apk; poweroff; exit 1; fi
echo 'DOCKER_OPTS="-H unix:///var/run/docker.sock -H tcp://0.0.0.0:2375 --tls=false"' >> /etc/conf.d/docker
rc-update add cgroups boot; rc-service cgroups start
rc-update add acpid default; rc-service acpid start
rc-update add docker default
rc-service docker start
for i in $(seq 1 90); do docker info >/dev/null 2>&1 && break; sleep 1; done
if docker info >/dev/null 2>&1; then echo MYVM-DOCKER-READY; else tail -20 /var/log/docker.log; echo MYVM-DOCKER-FAILED dockerd; fi
for f in $(find /boot -maxdepth 3 -iname limine.conf 2>/dev/null); do sed -i 's/^timeout:.*/timeout: 0/' "$f"; done
sync; poweroff
"##;

/// Print one progress event the way `myvm docker` always has.
fn print_cli(event: DockerProgress) {
    match event {
        DockerProgress::Stage(_) => {}
        DockerProgress::Download { done, total: Some(total) } if total > 0 => {
            eprintln!("  {}% ({} of {} MiB)", done * 100 / total, done >> 20, total >> 20);
        }
        DockerProgress::Download { done, .. } => eprintln!("  {} MiB", done >> 20),
        DockerProgress::Info(line) => println!("{line}"),
        DockerProgress::Log(line) => eprintln!("{line}"),
    }
}

/// Entry point for `myvm docker <args>`.
pub fn docker_cmd(args: &[String]) -> ExitCode {
    let Some((sub, rest)) = args.split_first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let result = match sub.as_str() {
        "create" => return create_cmd(rest),
        "shell" => return shell::shell_cmd(rest),
        "run" => return run::run_cmd(rest),
        "apps" => return run::apps_cmd(rest),
        "desktop" => return desktop_cmd(rest),
        "agent" => return agent::agent_cmd(rest),
        "share" => return shares::share_cmd(rest),
        "copy-in" => return inbox::copy_in_cmd(rest),
        "start" | "stop" | "status" | "env" => {
            let name = match parse_name(rest) {
                Ok(name) => name,
                Err(e) => {
                    eprintln!("docker {sub}: {e}\n{USAGE}");
                    return ExitCode::from(2);
                }
            };
            match sub.as_str() {
                "start" => start(&name),
                "stop" => stop(&name),
                "status" => status(&name),
                _ => env(&name),
            }
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("docker {sub}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Parse the arguments after `docker create`. Every option has a default.
pub fn parse_create_args(args: &[String]) -> Result<CreateOpts, String> {
    let mut opts = CreateOpts {
        name: DEFAULT_VM_NAME.to_owned(),
        disk_bytes: DEFAULT_DISK_BYTES,
        ram_mib: DEFAULT_RAM_MIB,
        vcpus: DEFAULT_VCPUS,
        api_port: DEFAULT_API_PORT,
        image: None,
        force: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag == "--force" {
            opts.force = true;
            continue;
        }
        let value = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--name" => opts.name = value.clone(),
            "--disk-size" => opts.disk_bytes = parse_size(value).map_err(|e| format!("--disk-size: {e}"))?,
            "--ram" => {
                let bytes = parse_size(value).map_err(|e| format!("--ram: {e}"))?;
                opts.ram_mib = bytes >> 20;
            }
            "--vcpus" => {
                opts.vcpus = value
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=255).contains(n))
                    .ok_or_else(|| format!("--vcpus: '{value}' is not a number from 1 to 255"))?;
            }
            "--api-port" => {
                opts.api_port = value
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or_else(|| format!("--api-port: '{value}' is not a port number"))?;
            }
            "--image" => opts.image = Some(PathBuf::from(value)),
            other => return Err(format!("unknown option '{other}'")),
        }
    }
    validate_vm_name(&opts.name).map_err(|e| format!("--name: {e}"))?;
    if opts.ram_mib == 0 {
        return Err("--ram must be at least 1 MiB".to_owned());
    }
    if opts.disk_bytes == 0 {
        return Err("--disk-size must be greater than zero".to_owned());
    }
    Ok(opts)
}

fn create_cmd(args: &[String]) -> ExitCode {
    let opts = match parse_create_args(args) {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("docker create: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match create_engine_in(&default_vms_dir(), &opts, &mut print_cli) {
        Ok(entry) => {
            println!("Docker engine VM '{}' is provisioned at {}.", opts.name, entry.dir.display());
            println!("Next: myvm docker start");
            print_env(opts.api_port);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("docker create: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Build the Docker engine VM `opts.name` under `vms_dir`: fetch the base image, prepare the disk,
/// write the seed and `vm.toml`, and run the first boot that installs Docker. Used by both the CLI
/// and the manager GUI. `progress` receives every step and status line as it happens.
///
/// With `opts.force`, an existing VM folder with that name is replaced, unless it is running.
pub fn create_engine_in(
    vms_dir: &Path,
    opts: &CreateOpts,
    progress: &mut dyn FnMut(DockerProgress),
) -> Result<VmEntry, String> {
    let dir = vms_dir.join(&opts.name);
    if dir.exists() {
        if !opts.force {
            return Err(format!(
                "VM '{}' already exists at {}; pass --force to replace it",
                opts.name,
                dir.display()
            ));
        }
        if ipc::query_status(&dir.join(VM_RUN_STATE_FILE)).is_some() {
            return Err(format!("VM '{}' is running; run `myvm docker stop` first", opts.name));
        }
    }
    check_api_port(opts.api_port)?;

    progress(DockerProgress::Stage(Stage::Download));
    let image = match &opts.image {
        Some(path) => {
            if !path.is_file() {
                return Err(format!("--image {}: no such file", path.display()));
            }
            progress(DockerProgress::Log(
                "warning: --image given; the image is used without the pinned SHA-512 check".to_owned(),
            ));
            path.clone()
        }
        None => ensure_base_image(&cache_images_dir(), progress)?,
    };
    let image_info = disk_info(&image).map_err(|e| format!("base image {}: {e}", image.display()))?;
    if opts.disk_bytes < image_info.virtual_size {
        return Err(format!(
            "--disk-size {} bytes is smaller than the base image ({} bytes)",
            opts.disk_bytes, image_info.virtual_size
        ));
    }
    let firmware = detect_firmware_dir();
    if !firmware.join("code.fd").is_file() {
        return Err(format!(
            "OVMF firmware not found in {} (run myvm from the MyVM install folder)",
            firmware.display()
        ));
    }

    progress(DockerProgress::Stage(Stage::Prepare));
    if dir.exists() {
        remove_vm_dir(&dir)?;
    }
    let defaults = VmDefinition::for_preset(&opts.name, GuestPreset::Linux, firmware.clone());
    let params = CreateVmParams {
        name: opts.name.clone(),
        preset: GuestPreset::Linux,
        firmware,
        vcpus: opts.vcpus,
        ram_mib: opts.ram_mib,
        disk_bytes: 0,
        disk_format: DiskFormat::Qcow2,
        iso: None,
        net: true,
        audio: false,
        hyperv: defaults.hyperv,
        tpm: false,
    };
    let created = create_vm_in(vms_dir, &params).map_err(|e| format!("create VM: {e}"))?;

    let disk_path = created.dir.join(DISK_FILE);
    progress(DockerProgress::Log(format!(
        "copying the base image and sizing the disk to {} GiB…",
        opts.disk_bytes >> 30
    )));
    convert_disk(&image, &disk_path, DiskFormat::Qcow2).map_err(|e| format!("copy base image: {e}"))?;
    if opts.disk_bytes > image_info.virtual_size {
        resize_disk(&disk_path, opts.disk_bytes).map_err(|e| format!("resize disk: {e}"))?;
    }
    // Make the new image durable before the first boot. Otherwise the guest's first
    // Flush has to write back the whole freshly-written image, which stalls the NVMe
    // queue for seconds and can make OVMF time out. (`convert_disk` already flushes;
    // this covers the resize and keeps the guarantee explicit.)
    open_disk(&disk_path, false)
        .and_then(|disk| disk.flush())
        .map_err(|e| format!("sync disk image: {e}"))?;

    let meta = meta_data(&opts.name, unix_secs());
    write_cidata_seed(
        created.dir.join(SEED_FILE),
        &[
            SeedFile { name: "meta-data", data: meta.as_bytes() },
            SeedFile { name: "user-data", data: USER_DATA.as_bytes() },
        ],
    )
    .map_err(|e| format!("write {SEED_FILE}: {e}"))?;

    let mut def = created.def.clone();
    def.disk = Some(PathBuf::from(DISK_FILE));
    def.usb_disks = vec![PathBuf::from(SEED_FILE)];
    def.forwards = vec![format!("tcp:127.0.0.1:{}:{GUEST_API_PORT}", opts.api_port)];
    def.docker = Some(DockerSettings {
        api_port: opts.api_port,
        ..DockerSettings::default()
    });
    def.save(&created.config_path).map_err(|e| format!("write vm.toml: {e}"))?;
    let entry = VmEntry { def, ..created };

    progress(DockerProgress::Stage(Stage::Install));
    progress(DockerProgress::Log(
        "first boot: installing Docker in the VM (about 2 to 3 minutes)…".to_owned(),
    ));
    if let Err(e) = provision(&entry, progress) {
        return Err(format!(
            "{e}\nThe VM is kept at {} for inspection (provision.log, vm.log). Run `myvm docker create --force` to start over.",
            entry.dir.display()
        ));
    }

    progress(DockerProgress::Stage(Stage::Ready));
    Ok(entry)
}

/// Whether the engine VM in `dir` finished its first boot: `provision.log` holds the guest's
/// "Docker ready" marker. A VM that failed setup has no marker, so the manager offers setup again.
pub fn is_provisioned(dir: &Path) -> bool {
    read_text(&dir.join(PROVISION_LOG)).contains(MARKER_READY)
}

/// Whether `vms_dir\docker` already exists and so must be replaced for a new setup. `Ok(true)` if it
/// is a Docker engine (safe to replace), `Ok(false)` if there is no such folder, and an error
/// (leaving the folder alone) if the folder holds some other VM.
pub fn setup_replaces_existing(vms_dir: &Path) -> Result<bool, String> {
    let dir = vms_dir.join(DEFAULT_VM_NAME);
    if !dir.exists() {
        return Ok(false);
    }
    match VmDefinition::load(&dir.join(VM_CONFIG_FILE)) {
        Ok(def) if def.docker.is_some() => Ok(true),
        _ => Err(format!(
            "a VM named '{DEFAULT_VM_NAME}' already exists in {} and it is not a Docker engine. Rename or delete \
             that folder, then try again.",
            vms_dir.display()
        )),
    }
}

fn start(name: &str) -> Result<(), String> {
    let entry = load_entry(name)?;
    let port = docker_settings(&entry)?.api_port;
    start_engine(&entry, &mut print_cli)?;
    print_env(port);
    Ok(())
}

/// Start the engine VM in the background (unless it is already running) and wait until its API
/// answers `/_ping`. Returns the engine's version string. Blocks for up to [`READY_TIMEOUT`], so the
/// manager calls it from a background thread.
pub fn start_engine(entry: &VmEntry, progress: &mut dyn FnMut(DockerProgress)) -> Result<String, String> {
    let name = entry.def.name.as_str();
    let settings = docker_settings(entry)?;
    let port = settings.api_port;
    let state = entry.run_state_path();
    let vm_log = ipc::vm_log_path(entry);

    // A boot reads the VM's `audio` from its vm.toml, so the managed setting is written before the boot below (not for an
    // engine that is already running, which keeps the device it booted with).
    let booted;
    let entry = if ipc::query_status(&state).is_some() {
        entry
    } else {
        booted = engine_for_boot(entry, &settings, progress)?;
        &booted
    };

    let mut child = None;
    if ipc::query_status(&state).is_some() {
        progress(DockerProgress::Info(format!(
            "'{name}' is already running; waiting for its engine on 127.0.0.1:{port}"
        )));
    } else {
        let mut args = ipc::build_boot_args(entry, false);
        // A headless boot would otherwise stop after 60 s; the engine must outlive this command.
        args.push("--no-timeout".to_owned());
        args.extend(engine_boot_extra(settings.desktop).iter().map(|flag| (*flag).to_owned()));
        let log = File::create(&vm_log).map_err(|e| format!("create {}: {e}", vm_log.display()))?;
        child = Some(
            ipc::spawn_boot_child(&args, Stdio::null(), Stdio::from(log))
                .map_err(|e| format!("start '{name}': {e}"))?,
        );
        progress(DockerProgress::Info(format!(
            "started '{name}' in the background; waiting up to {} s for the Docker engine…",
            READY_TIMEOUT.as_secs()
        )));
    }

    let started = Instant::now();
    while !api::ping(port) {
        if let Some(c) = child.as_mut()
            && let Some(status) = c.try_wait().map_err(|e| format!("check the VM process: {e}"))?
        {
            return Err(format!("the VM exited during startup ({status}); see {}", vm_log.display()));
        }
        if started.elapsed() >= READY_TIMEOUT {
            return Err(format!(
                "the Docker engine did not answer on 127.0.0.1:{port} within {} s. The VM is still running; \
                 see {} (or stop it with `myvm docker stop`)",
                READY_TIMEOUT.as_secs(),
                vm_log.display()
            ));
        }
        thread::sleep(PING_INTERVAL);
    }

    let version = api::version(port).unwrap_or_else(|e| format!("(unknown: {e})"));
    progress(DockerProgress::Info(format!("Docker engine ready: server {version} on tcp://127.0.0.1:{port}")));
    if settings.desktop {
        // The engine is up either way; a desktop or a dock that does not start is reported, not fatal.
        match desktop::ensure_desktop(port, &DesktopSetup::from_settings(&settings, entry.def.audio), progress) {
            Ok(()) => {
                if let Err(e) = dock::ensure_dock(port, settings.ime, settings.agent_port, progress) {
                    progress(DockerProgress::Log(format!("warning: the dock did not start: {e}")));
                }
            }
            Err(e) => progress(DockerProgress::Log(format!("warning: the desktop did not start: {e}"))),
        }
    }
    Ok(version)
}

/// The engine's entry as the next boot uses it. With the desktop and its sound on, the VM's own `audio` is turned on in
/// its `vm.toml`, so the boot has the HDA device the desktop's sound needs. The user never edits that file for it. Nothing
/// else changes, and the entry is returned as it was when no change is needed.
fn engine_for_boot(
    entry: &VmEntry,
    settings: &DockerSettings,
    progress: &mut dyn FnMut(DockerProgress),
) -> Result<VmEntry, String> {
    if !desktop::wants_engine_sound(settings.desktop, settings.audio, entry.def.audio) {
        return Ok(entry.clone());
    }
    let mut def = entry.def.clone();
    def.audio = true;
    def.save(&entry.config_path).map_err(|e| format!("write {}: {e}", entry.config_path.display()))?;
    progress(DockerProgress::Log("turned on the engine's audio in vm.toml, so the desktop can play sound".to_owned()));
    Ok(VmEntry { def, ..entry.clone() })
}

/// Boot arguments that the engine VM needs for its desktop. With the desktop on, the VM starts with
/// `--gui-on-demand`, so its display window is created only when asked (doc section 3.3). With it off,
/// nothing is added and the boot is as it always was.
pub fn engine_boot_extra(desktop: bool) -> &'static [&'static str] {
    if desktop { &["--gui-on-demand"] } else { &[] }
}

fn stop(name: &str) -> Result<(), String> {
    let entry = load_entry(name)?;
    stop_engine(&entry, &mut print_cli)
}

/// Power the engine VM off cleanly with an ACPI request, falling back to a forced stop after
/// [`SHUTDOWN_TIMEOUT`]. A VM that is not running counts as stopped. Blocks for up to about a
/// minute, so the manager calls it from a background thread.
pub fn stop_engine(entry: &VmEntry, progress: &mut dyn FnMut(DockerProgress)) -> Result<(), String> {
    let name = entry.def.name.as_str();
    let state = entry.run_state_path();
    if ipc::query_status(&state).is_none() {
        progress(DockerProgress::Info(format!("'{name}' is not running")));
        return Ok(());
    }

    request(&state, &IpcRequest::Shutdown)?;
    progress(DockerProgress::Info(format!(
        "sent an ACPI power-off to '{name}'; waiting up to {} s for a clean shutdown…",
        SHUTDOWN_TIMEOUT.as_secs()
    )));
    if wait_until_stopped(&state, SHUTDOWN_TIMEOUT) {
        progress(DockerProgress::Info(format!("'{name}' powered off cleanly")));
        return Ok(());
    }

    progress(DockerProgress::Log(format!(
        "'{name}' did not power off within {} s; forcing it to stop",
        SHUTDOWN_TIMEOUT.as_secs()
    )));
    request(&state, &IpcRequest::Stop)?;
    if wait_until_stopped(&state, FORCE_STOP_TIMEOUT) {
        progress(DockerProgress::Info(format!("'{name}' stopped (forced; the guest did not power off)")));
        Ok(())
    } else {
        Err(format!("'{name}' is still running after a forced stop; see {}", ipc::vm_log_path(entry).display()))
    }
}

fn status(name: &str) -> Result<(), String> {
    let entry = load_entry(name)?;
    let port = docker_settings(&entry)?.api_port;
    let state = entry.run_state_path();
    let Some(vm) = ipc::query_status(&state) else {
        println!("VM '{name}': stopped");
        return Ok(());
    };
    println!(
        "VM '{name}': running (pid {}, up {} s, {} vCPU, {} MiB RAM)",
        vm.pid,
        vm.uptime_secs,
        vm.vcpus,
        vm.ram_bytes >> 20
    );
    if api::ping(port) {
        let version = api::version(port).unwrap_or_else(|e| format!("unknown ({e})"));
        println!("engine: answering on tcp://127.0.0.1:{port}, Docker {version}");
        match api::containers(port) {
            Ok(list) => println!("containers: {} running", list.len()),
            Err(e) => println!("containers: unknown ({e})"),
        }
    } else {
        println!("engine: not answering on 127.0.0.1:{port} (see {})", ipc::vm_log_path(&entry).display());
    }
    match request(&state, &IpcRequest::ListForwards) {
        Ok(lines) if lines.trim().is_empty() => println!("port forwards: none"),
        Ok(lines) => {
            println!("port forwards:");
            for line in lines.lines() {
                println!("  {line}");
            }
        }
        Err(e) => println!("port forwards: unknown ({e})"),
    }
    Ok(())
}

fn env(name: &str) -> Result<(), String> {
    let entry = load_entry(name)?;
    print_env(docker_settings(&entry)?.api_port);
    Ok(())
}

/// What `myvm docker desktop` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopCommand {
    /// Turn the desktop on in the engine's settings, and start it now if the engine runs.
    Enable,
    /// Turn the desktop off, and remove its container and the dock's if the engine runs.
    Disable,
    /// Print the setting and what the desktop is doing.
    Status,
    /// Show the desktop window, starting the engine first when it is stopped.
    Open,
    /// Open a terminal on the desktop, attached to this container.
    Term(String),
    /// Set the desktop's keyboard layout: an xkb name, or `auto` to follow the Windows keyboard.
    Layout(String),
}

/// Parsed `myvm docker desktop` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopOpts {
    pub command: DesktopCommand,
    /// Engine VM name.
    pub engine: String,
}

/// Parse the arguments after `myvm docker desktop`.
pub fn parse_desktop_args(args: &[String]) -> Result<DesktopOpts, String> {
    let (sub, rest) = args
        .split_first()
        .ok_or("name a desktop command: enable, disable, status, open or term <container>")?;
    let mut engine = DEFAULT_VM_NAME.to_owned();
    let mut positional = Vec::new();
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        if arg == "--name" {
            engine = it.next().ok_or("--name needs an engine name")?.clone();
        } else if arg.starts_with("--") {
            return Err(format!("unknown option {arg}"));
        } else {
            positional.push(arg.clone());
        }
    }
    let command = match (sub.as_str(), positional.as_slice()) {
        ("enable", []) => DesktopCommand::Enable,
        ("disable", []) => DesktopCommand::Disable,
        ("status", []) => DesktopCommand::Status,
        ("open", []) => DesktopCommand::Open,
        ("term", [container]) if api::valid_container_ref(container) => DesktopCommand::Term(container.clone()),
        ("term", [container]) => return Err(format!("'{container}' is not a container name or id")),
        ("term", _) => return Err("term needs one container, for example: myvm docker desktop term myvm-python".into()),
        ("layout", [layout]) if layout == machine::vm_config::XKB_LAYOUT_AUTO || keyboard::valid_layout_name(layout) => {
            DesktopCommand::Layout(layout.clone())
        }
        ("layout", [layout]) => return Err(format!("'{layout}' is not an xkb layout name (for example us, de or auto)")),
        ("layout", _) => return Err("layout needs one name, for example: myvm docker desktop layout de".into()),
        (name @ ("enable" | "disable" | "status" | "open"), _) => {
            return Err(format!("{name} takes no container name"));
        }
        (other, _) => return Err(format!("unknown desktop command '{other}'")),
    };
    Ok(DesktopOpts { command, engine })
}

/// `myvm docker desktop enable|disable|status|open|term <container> [--name <engine>]`.
fn desktop_cmd(args: &[String]) -> ExitCode {
    match parse_desktop_args(args).and_then(|opts| run_desktop(&opts)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("docker desktop: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_desktop(opts: &DesktopOpts) -> Result<(), String> {
    let entry = load_entry(&opts.engine)?;
    let settings = docker_settings(&entry)?;
    let port = settings.api_port;
    let running = ipc::query_status(&entry.run_state_path()).is_some();
    let answering = running && api::ping(port);
    match &opts.command {
        DesktopCommand::Enable => {
            set_desktop(&entry, true)?;
            println!("desktop: on for '{}'", entry.def.name);
            if answering {
                desktop::ensure_desktop(port, &DesktopSetup::from_settings(&settings, entry.def.audio), &mut print_cli)?;
                println!("desktop: ready");
                match dock::ensure_dock(port, settings.ime, settings.agent_port, &mut print_cli) {
                    Ok(status) => println!("dock: {status}"),
                    Err(e) => eprintln!("docker desktop: warning: the dock did not start: {e}"),
                }
            } else {
                println!("desktop: it starts with the engine (myvm docker start)");
            }
            if let Some(hint) = desktop::ram_hint(entry.def.ram_mib, true, &entry.config_path.display().to_string()) {
                println!("{hint}");
            }
            let config = entry.config_path.display().to_string();
            if let Some(hint) = desktop::sound_restart_hint(true, settings.audio, entry.def.audio, &config) {
                println!("{hint}");
            }
            println!(
                "The display window needs the engine restarted once to pick up --gui-on-demand: \
                 myvm docker stop, then myvm docker start."
            );
            Ok(())
        }
        DesktopCommand::Disable => {
            set_desktop(&entry, false)?;
            println!("desktop: off for '{}'", entry.def.name);
            if answering {
                // remove_desktop also removes the dock's container, which cannot run without the desktop.
                desktop::remove_desktop(port)?;
                println!("desktop: containers removed, the dock's too (images and volumes are kept)");
            }
            Ok(())
        }
        DesktopCommand::Status => {
            println!("desktop setting: {}, X11 for containers: {}", on_off(settings.desktop), on_off(settings.desktop_x11));
            let layout = keyboard::resolve_layout(&settings.xkb_layout, keyboard::host_langid);
            println!("keyboard: {} (in use: {layout}), Chinese input: {}", settings.xkb_layout, on_off(settings.ime));
            println!("sound: {} (the engine's VM audio: {})", on_off(settings.audio), on_off(entry.def.audio));
            if !running {
                println!("desktop: engine stopped");
                println!("dock: engine stopped");
            } else {
                println!("desktop: {}", desktop::desktop_status(port, settings.ime));
                println!("dock: {}", dock::dock_status(port, settings.ime));
            }
            Ok(())
        }
        DesktopCommand::Open => {
            open_desktop(&entry, &mut print_cli)?;
            println!("desktop: window opened");
            Ok(())
        }
        DesktopCommand::Term(container) => {
            if !answering {
                return Err(format!(
                    "engine '{}' is not answering; start it with `myvm docker start`",
                    entry.def.name
                ));
            }
            desktop::open_terminal(port, container)?;
            println!("desktop: opened a terminal attached to {container}");
            Ok(())
        }
        DesktopCommand::Layout(layout) => {
            set_desktop_layout(&entry, layout)?;
            println!("desktop keyboard: {layout} for '{}'", entry.def.name);
            println!("It applies the next time the desktop starts (myvm docker desktop open, or the next engine start).");
            Ok(())
        }
    }
}

/// Show the desktop window, starting the engine and the desktop first when they are not up.
/// Blocks for as long as an engine start takes, so the manager calls it from a background thread.
pub fn open_desktop(entry: &VmEntry, progress: &mut dyn FnMut(DockerProgress)) -> Result<(), String> {
    let settings = docker_settings(entry)?;
    if !settings.desktop {
        return Err("the desktop is off for this engine; turn it on with `myvm docker desktop enable`".to_owned());
    }
    start_engine(entry, progress)?;
    show_desktop_window(entry)
}

/// Make the desktop ready for an app that draws on it: the desktop container runs and its compositor
/// answers, and the dock starts with it (best effort). Blocks while the desktop starts, so callers run it
/// off the UI thread.
pub(crate) fn prepare_desktop(
    settings: &DockerSettings,
    vm_audio: bool,
    api_port: u16,
    progress: &mut dyn FnMut(DockerProgress),
) -> Result<(), String> {
    if !settings.desktop {
        return Err("The desktop is off. Turn it on in the Docker panel.".to_owned());
    }
    desktop::ensure_desktop(api_port, &DesktopSetup::from_settings(settings, vm_audio), progress)?;
    // An app runs without the dock, so a dock that does not start is reported, not fatal.
    if let Err(e) = dock::ensure_dock(api_port, settings.ime, settings.agent_port, progress) {
        progress(DockerProgress::Log(format!("warning: the dock did not start: {e}")));
    }
    Ok(())
}

/// [`prepare_desktop`] for the shared Docker UI, which knows the engine only by its port. It uses the
/// default engine's settings and reports nothing.
pub(crate) fn host_prepare_desktop(api_port: u16) -> Result<(), String> {
    let entry = load_entry(DEFAULT_VM_NAME)?;
    let settings = docker_settings(&entry)?;
    prepare_desktop(&settings, entry.def.audio, api_port, &mut |_| {})
}

/// Show the desktop window of the default engine. A failure is ignored: the app is running either way.
pub(crate) fn host_show_desktop() {
    if let Ok(entry) = load_entry(DEFAULT_VM_NAME) {
        let _ = show_desktop_window(&entry);
    }
}

/// Whether the desktop is turned on for the default engine, for the shared Docker UI's "Show windows on the
/// desktop" option. An engine that cannot be read counts as having no desktop.
pub(crate) fn host_desktop_available() -> bool {
    load_entry(DEFAULT_VM_NAME).and_then(|entry| docker_settings(&entry)).is_ok_and(|settings| settings.desktop)
}

/// Show the desktop window of an engine that is running.
pub(crate) fn show_desktop_window(entry: &VmEntry) -> Result<(), String> {
    match ipc::show_display(&entry.run_state_path(), None)? {
        ipc::IpcResponse::Error { message } => Err(display_error_hint(&message)),
        _ => Ok(()),
    }
}

/// A running engine that was started before the desktop was turned on has no display window to
/// show; say how to fix that instead of repeating the bare IPC error.
fn display_error_hint(message: &str) -> String {
    if message.contains("no display window") {
        format!("{message}; restart the engine once (`myvm docker stop`, then `myvm docker start`) so it starts with a display")
    } else {
        message.to_owned()
    }
}

/// Save `desktop` in the engine's `[docker]` settings, keeping everything else.
pub(crate) fn set_desktop(entry: &VmEntry, on: bool) -> Result<(), String> {
    save_docker_settings(entry, |settings| settings.desktop = on)
}

/// Save `desktop_x11` in the engine's `[docker]` settings, keeping everything else. It takes effect the
/// next time the desktop container is created (`ensure_desktop` recreates it when the setting changed).
pub(crate) fn set_desktop_x11(entry: &VmEntry, on: bool) -> Result<(), String> {
    save_docker_settings(entry, |settings| settings.desktop_x11 = on)
}

/// Save `clipboard_sync` in the engine's `[docker]` settings, keeping everything else. The clipboard bridge in the VM
/// process reads it again within a few seconds, so no restart is needed.
pub(crate) fn set_desktop_clipboard(entry: &VmEntry, on: bool) -> Result<(), String> {
    save_docker_settings(entry, |settings| settings.clipboard_sync = on)
}

/// Save the desktop's keyboard layout (`auto` or an xkb name). It takes effect the next time the desktop starts,
/// because `ensure_desktop` recreates the container when the layout changed. The variant is cleared, because a
/// variant belongs to one layout.
pub(crate) fn set_desktop_layout(entry: &VmEntry, layout: &str) -> Result<(), String> {
    save_docker_settings(entry, |settings| {
        settings.xkb_layout = layout.to_owned();
        settings.xkb_variant.clear();
    })
}

/// Save the Chinese input add-on choice. The desktop image changes with it, so the desktop restarts the next
/// time it starts (`ensure_desktop` builds the other image).
pub(crate) fn set_desktop_ime(entry: &VmEntry, on: bool) -> Result<(), String> {
    save_docker_settings(entry, |settings| settings.ime = on)
}

/// Save the desktop's sound setting. The desktop gets the sound device at its next start when the engine's VM has
/// audio; the engine's next boot turns the VM's audio on when the desktop is on (see `engine_for_boot`).
pub(crate) fn set_desktop_audio(entry: &VmEntry, on: bool) -> Result<(), String> {
    save_docker_settings(entry, |settings| settings.audio = on)
}

/// Save which terminal the manager's Terminal buttons open (`console` or `foot`).
pub(crate) fn set_terminal(entry: &VmEntry, terminal: &str) -> Result<(), String> {
    save_docker_settings(entry, |settings| settings.terminal = terminal.to_owned())
}

/// Save the engine VM's RAM in its `vm.toml`, in MiB. The engine must be restarted for it to take effect.
pub(crate) fn set_engine_ram(entry: &VmEntry, ram_mib: u64) -> Result<(), String> {
    let mut def = entry.def.clone();
    def.ram_mib = ram_mib;
    def.save(&entry.config_path).map_err(|e| format!("write {}: {e}", entry.config_path.display()))
}

fn save_docker_settings(entry: &VmEntry, change: impl FnOnce(&mut DockerSettings)) -> Result<(), String> {
    let mut settings = docker_settings(entry)?;
    change(&mut settings);
    let mut def = entry.def.clone();
    def.docker = Some(settings);
    def.save(&entry.config_path).map_err(|e| format!("write {}: {e}", entry.config_path.display()))
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// The lines a user needs to point the Windows `docker` CLI at the engine.
fn print_env(port: u16) {
    println!("PowerShell:  $env:DOCKER_HOST=\"tcp://127.0.0.1:{port}\"");
    println!("cmd.exe:     set DOCKER_HOST=tcp://127.0.0.1:{port}");
    println!("or a docker context (no environment variable needed):");
    println!("  docker context create myvm --docker host=tcp://127.0.0.1:{port}");
    println!("  docker context use myvm");
}

fn parse_name(args: &[String]) -> Result<String, String> {
    match args {
        [] => Ok(DEFAULT_VM_NAME.to_owned()),
        [flag, name] if flag == "--name" => Ok(name.clone()),
        _ => Err(format!("unexpected arguments {args:?}")),
    }
}

/// Load `<vms>/<name>/vm.toml`. Unlike `resolve_vm_entry`, a folder in the current directory
/// cannot shadow the VM name.
fn load_entry(name: &str) -> Result<VmEntry, String> {
    validate_vm_name(name)?;
    let dir = default_vms_dir().join(name);
    let config_path = dir.join(VM_CONFIG_FILE);
    if !config_path.is_file() {
        return Err(format!("no VM '{name}' (create it with `myvm docker create`)"));
    }
    let def = VmDefinition::load(&config_path).map_err(|e| format!("cannot read {}: {e}", config_path.display()))?;
    Ok(VmEntry { dir, config_path, def })
}

fn docker_settings(entry: &VmEntry) -> Result<DockerSettings, String> {
    entry
        .def
        .docker
        .clone()
        .ok_or_else(|| format!("VM '{}' has no Docker settings; create it with `myvm docker create`", entry.def.name))
}

/// Send one request to a running VM and return its message.
fn request(state: &Path, req: &IpcRequest) -> Result<String, String> {
    match ipc::send_request(state, req)? {
        IpcResponse::Ok { message } => Ok(message),
        IpcResponse::Error { message } => Err(message),
        IpcResponse::Status(_) => Err("unexpected status reply".to_owned()),
    }
}

fn wait_until_stopped(state: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if ipc::query_status(state).is_none() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(500));
    }
}

/// Fail early if something already owns the API port on loopback.
pub fn check_api_port(port: u16) -> Result<(), String> {
    match TcpListener::bind(("127.0.0.1", port)) {
        Ok(_listener) => Ok(()),
        Err(e) => Err(format!(
            "127.0.0.1:{port} is already in use ({e}). If Docker Desktop is running, turn off \
             Settings > General > \"Expose daemon on tcp://localhost:2375 without TLS\", or pick another \
             port with --api-port"
        )),
    }
}

fn remove_vm_dir(dir: &Path) -> Result<(), String> {
    let config_path = dir.join(VM_CONFIG_FILE);
    match VmDefinition::load(&config_path) {
        Ok(def) => {
            let entry = VmEntry { dir: dir.to_path_buf(), config_path, def };
            delete_vm_dir(&entry).map_err(|e| format!("delete {}: {e}", dir.display()))
        }
        // An unreadable vm.toml must not block a forced re-create.
        Err(_) => fs::remove_dir_all(dir).map_err(|e| format!("delete {}: {e}", dir.display())),
    }
}

/// Cache folder for downloaded base images: `%LOCALAPPDATA%\MyVM\cache\images`.
fn cache_images_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(|| PathBuf::from(".cache"));
    base.join("MyVM").join("cache").join("images")
}

/// Return a verified copy of the pinned Alpine image in `dir`, downloading it if needed.
fn ensure_base_image(dir: &Path, progress: &mut dyn FnMut(DockerProgress)) -> Result<PathBuf, String> {
    let dest = dir.join(ALPINE_IMAGE_FILE);
    if dest.is_file() {
        match sha512_file(&dest) {
            Ok(hash) if hash == ALPINE_SHA512 => {
                progress(DockerProgress::Log(format!("using cached base image {}", dest.display())));
                return Ok(dest);
            }
            Ok(_) => progress(DockerProgress::Log(
                "cached base image fails its SHA-512 check; downloading it again".to_owned(),
            )),
            Err(e) => progress(DockerProgress::Log(format!(
                "cannot read cached base image ({e}); downloading it again"
            ))),
        }
        let _ = fs::remove_file(&dest);
    }

    fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let part = dir.join(format!("{ALPINE_IMAGE_FILE}.part"));
    let mut last_error = String::new();
    for url in [ALPINE_URL, ALPINE_FALLBACK_URL] {
        progress(DockerProgress::Log(format!(
            "downloading the Alpine {ALPINE_VERSION} cloud image from {url}"
        )));
        match download(url, &part, progress) {
            Ok(hash) if hash == ALPINE_SHA512 => {
                let _ = fs::remove_file(&dest);
                fs::rename(&part, &dest).map_err(|e| format!("rename {}: {e}", part.display()))?;
                progress(DockerProgress::Log(format!("verified SHA-512 of {}", dest.display())));
                return Ok(dest);
            }
            Ok(hash) => {
                let _ = fs::remove_file(&part);
                return Err(format!(
                    "SHA-512 mismatch for {url}: got {hash}, expected {ALPINE_SHA512}. The file was discarded."
                ));
            }
            Err(e) => {
                progress(DockerProgress::Log(format!("download failed: {e}")));
                last_error = e;
            }
        }
    }
    let _ = fs::remove_file(&part);
    Err(format!("could not download the Alpine image: {last_error}"))
}

/// Download `url` to `part`, reporting progress, and return the SHA-512 of the bytes written.
fn download(url: &str, part: &Path, progress: &mut dyn FnMut(DockerProgress)) -> Result<String, String> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .build(),
    );
    let mut resp = agent.get(url).call().map_err(|e| e.to_string())?;
    let total = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    let mut body = resp.body_mut().as_reader();
    let mut file = File::create(part).map_err(|e| format!("create {}: {e}", part.display()))?;
    let mut hasher = Sha512::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut done: u64 = 0;
    // Progress events: every 5% when the size is known, otherwise every 16 MiB.
    let mut next_pct: u64 = 5;
    let mut next_mib: u64 = 16;
    loop {
        let n = body.read(&mut buf).map_err(|e| format!("download interrupted: {e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| format!("write {}: {e}", part.display()))?;
        hasher.update(&buf[..n]);
        done += n as u64;
        if let Some(t) = total.filter(|t| *t > 0) {
            while next_pct <= 100 && done * 100 >= t * next_pct {
                progress(DockerProgress::Download { done, total: Some(t) });
                next_pct += 5;
            }
        } else {
            while done >= next_mib << 20 {
                progress(DockerProgress::Download { done, total: None });
                next_mib += 16;
            }
        }
    }
    file.sync_all().map_err(|e| format!("sync {}: {e}", part.display()))?;
    if let Some(t) = total
        && done != t
    {
        return Err(format!("download ended after {done} of {t} bytes"));
    }
    Ok(hex(&hasher.finalize()))
}

fn sha512_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha512::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

enum Attempt {
    Ready,
    NoBootDevice,
}

/// First boot: run the VM headless with the seed attached and watch its serial log until the
/// guest reports the engine ready (or failed). Retries once if OVMF cannot find the disk.
fn provision(entry: &VmEntry, progress: &mut dyn FnMut(DockerProgress)) -> Result<(), String> {
    let mut attempt = 1;
    loop {
        match provision_once(entry, progress)? {
            Attempt::Ready => return Ok(()),
            Attempt::NoBootDevice if attempt < 2 => {
                progress(DockerProgress::Log(
                    "the firmware did not find the boot disk (a known intermittent OVMF/NVMe issue); retrying the first boot once…"
                        .to_owned(),
                ));
                attempt += 1;
            }
            Attempt::NoBootDevice => return Err("the firmware did not find the boot disk on two attempts".to_owned()),
        }
    }
}

fn provision_once(entry: &VmEntry, progress: &mut dyn FnMut(DockerProgress)) -> Result<Attempt, String> {
    let log_path = entry.dir.join(PROVISION_LOG);
    let vm_log = ipc::vm_log_path(entry);
    let serial_out = File::create(&log_path).map_err(|e| format!("create {}: {e}", log_path.display()))?;
    let stderr_out = File::create(&vm_log).map_err(|e| format!("create {}: {e}", vm_log.display()))?;

    let mut args = ipc::build_boot_args(entry, false);
    args.extend(["--no-interactive", "--timeout", "900"].map(str::to_owned));
    let mut child = ipc::spawn_boot_child(&args, Stdio::from(serial_out), Stdio::from(stderr_out))
        .map_err(|e| format!("start the VM for provisioning: {e}"))?;

    let started = Instant::now();
    let mut announced_start = false;
    let mut ready_since: Option<Instant> = None;
    loop {
        thread::sleep(PROVISION_POLL);
        let serial = read_text(&log_path);
        let no_boot = serial.contains(MARKER_NO_BOOT) || read_text(&vm_log).contains(MARKER_NO_BOOT);

        if serial.contains(MARKER_FAILED) {
            stop_child(&mut child);
            return Err(format!(
                "Docker provisioning failed inside the VM. Last {TAIL_LINES} lines of {}:\n{}",
                log_path.display(),
                last_lines(&serial, TAIL_LINES)
            ));
        }
        if !announced_start && serial.contains(MARKER_START) {
            announced_start = true;
            progress(DockerProgress::Info("installing Docker in the VM…".to_owned()));
        }
        if ready_since.is_none() && serial.contains(MARKER_READY) {
            ready_since = Some(Instant::now());
            progress(DockerProgress::Info(
                "Docker engine is ready in the VM; waiting for it to power off…".to_owned(),
            ));
        }

        if let Some(status) = child.try_wait().map_err(|e| format!("check the VM process: {e}"))? {
            if ready_since.is_some() {
                return Ok(Attempt::Ready);
            }
            if no_boot {
                return Ok(Attempt::NoBootDevice);
            }
            return Err(format!(
                "the VM stopped before Docker was ready ({status}). Last {TAIL_LINES} lines of {}:\n{}",
                log_path.display(),
                last_lines(&serial, TAIL_LINES)
            ));
        }
        if ready_since.is_none() && no_boot {
            stop_child(&mut child);
            return Ok(Attempt::NoBootDevice);
        }
        if let Some(since) = ready_since
            && since.elapsed() >= PROVISION_EXIT_GRACE
        {
            progress(DockerProgress::Log(format!(
                "the VM did not power off within {} s; stopping it",
                PROVISION_EXIT_GRACE.as_secs()
            )));
            stop_child(&mut child);
            return Ok(Attempt::Ready);
        }
        if started.elapsed() >= PROVISION_TIMEOUT {
            stop_child(&mut child);
            return Err(format!(
                "provisioning did not finish within {} minutes; see {}",
                PROVISION_TIMEOUT.as_secs() / 60,
                log_path.display()
            ));
        }
    }
}

fn stop_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn read_text(path: &Path) -> String {
    fs::read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default()
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// `meta-data` for the NoCloud seed. The instance id changes with every `create`, so the guest
/// runs `user-data` on its first boot.
fn meta_data(name: &str, unix_secs: u64) -> String {
    let host = hostname_for(name);
    format!("instance-id: myvm-{host}-{unix_secs}\nlocal-hostname: {host}\n")
}

/// A DNS-safe host name from a VM name: lower case, `[a-z0-9-]` only, at most 63 characters.
pub fn hostname_for(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().map(|c| c.to_ascii_lowercase()) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed: String = out.trim_matches('-').chars().take(63).collect();
    let trimmed = trimmed.trim_end_matches('-');
    if trimmed.is_empty() {
        "myvm-docker".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn create_defaults_when_no_options_are_given() {
        let o = parse_create_args(&[]).unwrap();
        assert_eq!(
            o,
            CreateOpts {
                name: "docker".into(),
                disk_bytes: 32 << 30,
                ram_mib: 4096,
                vcpus: 2,
                api_port: 2375,
                image: None,
                force: false,
            }
        );
    }

    #[test]
    fn create_parses_sizes_and_other_options() {
        let o = parse_create_args(&args(&[
            "--name", "dev", "--disk-size", "32G", "--ram", "4096M", "--vcpus", "4", "--api-port", "2376", "--image",
            "base.qcow2", "--force",
        ]))
        .unwrap();
        assert_eq!(o.name, "dev");
        assert_eq!(o.disk_bytes, 32 << 30);
        assert_eq!(o.ram_mib, 4096);
        assert_eq!(o.vcpus, 4);
        assert_eq!(o.api_port, 2376);
        assert_eq!(o.image, Some(PathBuf::from("base.qcow2")));
        assert!(o.force);

        let o = parse_create_args(&args(&["--ram", "4G"])).unwrap();
        assert_eq!(o.ram_mib, 4096);
    }

    #[test]
    fn create_rejects_bad_arguments_with_a_reason() {
        assert!(parse_create_args(&args(&["--vcpus", "0"])).unwrap_err().contains("--vcpus"));
        assert!(parse_create_args(&args(&["--vcpus", "256"])).unwrap_err().contains("--vcpus"));
        assert!(parse_create_args(&args(&["--api-port", "0"])).unwrap_err().contains("--api-port"));
        assert!(parse_create_args(&args(&["--disk-size", "big"])).unwrap_err().contains("--disk-size"));
        assert!(parse_create_args(&args(&["--name", "bad/name"])).unwrap_err().contains("--name"));
        assert!(parse_create_args(&args(&["--bogus", "1"])).unwrap_err().contains("--bogus"));
        assert!(parse_create_args(&args(&["--ram"])).unwrap_err().contains("needs a value"));
    }

    #[test]
    fn name_defaults_to_docker_and_accepts_name_flag() {
        assert_eq!(parse_name(&[]).unwrap(), "docker");
        assert_eq!(parse_name(&args(&["--name", "x"])).unwrap(), "x");
        assert!(parse_name(&args(&["x"])).is_err());
    }

    #[test]
    fn desktop_commands_parse_with_the_engine_name_anywhere() {
        let parse = |list: &[&str]| parse_desktop_args(&args(list));
        assert_eq!(parse(&["enable"]).unwrap(), DesktopOpts { command: DesktopCommand::Enable, engine: "docker".into() });
        assert_eq!(parse(&["disable", "--name", "dev"]).unwrap().engine, "dev");
        assert_eq!(parse(&["status", "--name", "dev"]).unwrap().command, DesktopCommand::Status);
        assert_eq!(parse(&["open"]).unwrap().command, DesktopCommand::Open);
        assert_eq!(
            parse(&["term", "myvm-python", "--name", "dev"]).unwrap(),
            DesktopOpts { command: DesktopCommand::Term("myvm-python".into()), engine: "dev".into() }
        );
    }

    #[test]
    fn desktop_command_errors_name_the_problem() {
        let parse = |list: &[&str]| parse_desktop_args(&args(list)).unwrap_err();
        assert!(parse(&[]).contains("name a desktop command"));
        assert!(parse(&["sing"]).contains("unknown desktop command 'sing'"));
        assert!(parse(&["term"]).contains("term needs one container"));
        assert!(parse(&["term", "a", "b"]).contains("term needs one container"));
        assert!(parse(&["term", "we/b"]).contains("not a container name or id"));
        assert!(parse(&["enable", "web"]).contains("enable takes no container name"));
        assert!(parse(&["enable", "--bogus"]).contains("unknown option --bogus"));
        assert!(parse(&["term", "web", "--name"]).contains("--name needs an engine name"));
    }

    #[test]
    fn the_gui_flag_is_passed_only_with_the_desktop_on() {
        assert_eq!(engine_boot_extra(true), &["--gui-on-demand"][..]);
        assert!(engine_boot_extra(false).is_empty());
    }

    #[test]
    fn hostnames_are_sanitized() {
        assert_eq!(hostname_for("My VM_1"), "my-vm-1");
        assert_eq!(hostname_for("--weird__name!!"), "weird-name");
        assert_eq!(hostname_for("docker"), "docker");
        assert_eq!(hostname_for("   "), "myvm-docker");
        assert_eq!(hostname_for(&"a".repeat(100)).len(), 63);
    }

    #[test]
    fn meta_data_has_instance_id_and_hostname() {
        let meta = meta_data("My VM", 1_780_000_000);
        assert_eq!(meta, "instance-id: myvm-my-vm-1780000000\nlocal-hostname: my-vm\n");
    }

    #[test]
    fn user_data_reports_progress_and_powers_off() {
        assert!(USER_DATA.starts_with("#!/bin/sh\n"));
        for marker in [MARKER_START, MARKER_READY, MARKER_FAILED] {
            assert!(USER_DATA.contains(marker), "missing {marker}");
        }
        assert!(USER_DATA.contains("exec >/dev/ttyS0 2>&1"));
        assert!(USER_DATA.contains("rc-update add cgroups boot"));
        assert!(USER_DATA.contains("-H tcp://0.0.0.0:2375"));
        assert!(USER_DATA.contains("acpid"), "ACPI power-off needs acpid in the guest");
        assert!(USER_DATA.trim_end().ends_with("poweroff"));
    }

    #[test]
    fn user_data_skips_the_bootloader_menu_before_powering_off() {
        // The ESP is mounted at /boot; its limine.conf has `timeout: 10`, which the guest shortens.
        let line = "find /boot -maxdepth 3 -iname limine.conf";
        assert!(USER_DATA.contains(line));
        assert!(USER_DATA.contains("sed -i 's/^timeout:.*/timeout: 0/' \"$f\""));
        let sed_at = USER_DATA.find(line).unwrap();
        let poweroff_at = USER_DATA.find("sync; poweroff").expect("the script ends with sync; poweroff");
        assert!(sed_at < poweroff_at, "the menu fix must run before the power-off");
    }

    #[test]
    fn an_engine_is_provisioned_only_after_the_ready_marker() {
        let dir = std::env::temp_dir().join(format!("myvm-docker-provisioned-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(!is_provisioned(&dir), "no provision.log yet");
        fs::write(dir.join(PROVISION_LOG), "MYVM-PROVISION-START\nMYVM-DOCKER-FAILED apk\n").unwrap();
        assert!(!is_provisioned(&dir), "a failed run is not provisioned");
        fs::write(dir.join(PROVISION_LOG), "MYVM-PROVISION-START\nMYVM-DOCKER-READY\n").unwrap();
        assert!(is_provisioned(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn setup_replaces_only_a_folder_that_is_a_docker_engine() {
        use machine::vm_config::{DockerSettings, GuestPreset, VmDefinition};

        let root = std::env::temp_dir().join(format!("myvm-docker-replace-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        assert_eq!(setup_replaces_existing(&root), Ok(false), "no docker folder yet");

        // A folder named `docker` holding some other VM must not be deleted by a setup.
        let docker_dir = root.join(DEFAULT_VM_NAME);
        fs::create_dir_all(&docker_dir).unwrap();
        let other = VmDefinition::for_preset("docker", GuestPreset::Linux, PathBuf::from("fw"));
        other.save(&docker_dir.join(VM_CONFIG_FILE)).unwrap();
        assert!(setup_replaces_existing(&root).unwrap_err().contains("not a Docker engine"));

        // A folder holding a Docker engine (for example a failed setup) may be replaced.
        let mut engine = other.clone();
        engine.docker = Some(DockerSettings::default());
        engine.save(&docker_dir.join(VM_CONFIG_FILE)).unwrap();
        assert_eq!(setup_replaces_existing(&root), Ok(true));

        // A folder with no readable vm.toml is not ours either.
        fs::remove_file(docker_dir.join(VM_CONFIG_FILE)).unwrap();
        assert!(setup_replaces_existing(&root).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn port_in_use_gives_a_friendly_message_that_names_docker_desktop() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let err = check_api_port(port).unwrap_err();
        assert!(err.contains(&format!("127.0.0.1:{port}")), "{err}");
        assert!(err.contains("Expose daemon on tcp://localhost:2375"), "{err}");
        assert!(err.contains("--api-port"), "{err}");
        drop(listener);
        assert!(check_api_port(port).is_ok(), "the port is free again once released");
    }

    #[test]
    fn user_data_and_meta_data_fit_one_seed() {
        let meta = meta_data("docker", 1);
        let seed = storage::build_fat_seed(
            "CIDATA",
            &[
                SeedFile { name: "meta-data", data: meta.as_bytes() },
                SeedFile { name: "user-data", data: USER_DATA.as_bytes() },
            ],
        );
        assert!(seed.is_ok(), "{:?}", seed.err());
    }

    #[test]
    fn sha512_matches_the_standard_test_vector() {
        // SHA-512("abc") from FIPS 180-4.
        assert_eq!(
            hex(&Sha512::digest(b"abc")),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        let path = std::env::temp_dir().join(format!("myvm-sha512-test-{}", std::process::id()));
        fs::write(&path, b"abc").unwrap();
        assert_eq!(sha512_file(&path).unwrap(), hex(&Sha512::digest(b"abc")));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn pinned_image_constants_are_consistent() {
        assert!(ALPINE_URL.ends_with(ALPINE_IMAGE_FILE));
        assert!(ALPINE_FALLBACK_URL.ends_with(ALPINE_IMAGE_FILE));
        assert_eq!(ALPINE_SHA512.len(), 128);
        assert!(ALPINE_SHA512.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert!(ALPINE_IMAGE_FILE.contains(ALPINE_VERSION));
    }

    #[test]
    fn last_lines_keeps_the_tail() {
        let text = (1..=40).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let tail = last_lines(&text, TAIL_LINES);
        assert_eq!(tail.lines().count(), 30);
        assert!(tail.starts_with("line 11\n"));
        assert!(tail.ends_with("line 40"));
        assert_eq!(last_lines("short", 30), "short");
    }
}
