//! MyVM command-line and desktop GUI entry point.
//!
//! - `myvm` / `myvm manager [--dir <vms-dir>]`     launch the egui VM Manager & Wizard
//! - `myvm vm list | create | delete …`            manage TOML VM definitions
//! - `myvm run <name|vm.toml> [--gui|--headless]`  launch a managed VM (isolated process or foreground)
//! - `myvm snapshot list|create|restore|delete …`  manage VM disk + NVRAM snapshots
//! - `myvm docker create|start|stop|status|env`    a Docker engine in a small Alpine VM
//! - `myvm docker apps|run|shell`                  one-click apps, and a terminal in a container
//! - `myvm ctl <vm> status|swap-iso|eject-iso|usb-attach|usb-detach|forward|reset|shutdown|stop|display`
//! - `myvm caps`                                   report whether a hypervisor backend is usable
//! - `myvm hello [--stats]`                        boot the built-in real-mode test guest
//! - `myvm disk create <path> <size>`              create a virtual disk (.raw/.qcow2/.vhdx)
//! - `myvm usb list` / `myvm serial list`          enumerate host USB & COM devices
//! - `myvm boot --firmware <dir> …`                boot OVMF directly on the PC platform
//!
//! Logging goes to stderr through `env_logger`, at `warn` unless `RUST_LOG` is set (for example
//! `RUST_LOG=devices=trace` to see unmapped port and MMIO accesses). Managed VMs started from the
//! manager write their stderr to `<vm-dir>/vm.log`.

mod boot;
mod console;
mod docker;
mod docker_panel;
#[cfg(windows)]
mod gui;
mod ipc;
mod manager;
mod manager_settings;
mod tray;

// The shared egui Docker UI lives in the dockui crate. These re-exports keep the old `crate::` paths.
pub use dockui::{docker_apps_ui, i18n, icons, theme};

use std::path::PathBuf;
use std::process::ExitCode;

use machine::vm_config::{
    CreateVmParams, GuestPreset, create_vm_in, default_vms_dir, delete_vm_dir, detect_firmware_dir,
    list_vms_in, resolve_vm_entry,
};
use storage::{DiskFormat, create_snapshot, delete_snapshot, list_snapshots, restore_snapshot};

const USAGE: &str = "usage:
  myvm [manager [--dir <vms-dir>]]       open the desktop VM Manager & Wizard
  myvm vm list | create | delete ...     manage VM definitions (vm.toml)
  myvm run <name|vm.toml> [--headless]   boot a managed VM (GUI by default)
  myvm snapshot list|create|restore|delete <vm> ...
  myvm ctl <vm> status|swap-iso|eject-iso|usb-attach|usb-detach|forward|reset|shutdown|stop|display
  myvm docker create [--name docker] [--disk-size 32G] [--ram 4G] [--vcpus 2] [--api-port 2375] [--image <qcow2>] [--force]
  myvm docker start|stop|status|env [--name docker]
  myvm docker apps                       list the one-click apps
  myvm docker run <app-or-image> [--port HOST:CONTAINER] [--env NAME=VALUE] [--name N] [--engine docker]
  myvm docker shell <container> [--cmd <program>] [--name docker]
  myvm caps
  myvm hello [--stats]
  myvm disk create <path> <size>         create a virtual disk (.raw/.qcow2/.vhdx, e.g. 4G)
  myvm usb list                          list USB devices connected to the host
  myvm serial list                       list COM / serial ports on the host
  myvm boot --firmware <dir> [--gui|--gui-on-demand] [options]
                                         (myvm boot --help; --gui-on-demand opens no window until
                                         `myvm ctl <vm> display show`)";

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .format_timestamp_millis()
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return run_manager_cmd(&[]);
    }
    match args[0].as_str() {
        "manager" => run_manager_cmd(&args[1..]),
        "vm" => vm_cmd(&args[1..]),
        "run" => run_vm_cmd(&args[1..]),
        "snapshot" => snapshot_cmd(&args[1..]),
        "ctl" => ctl_cmd(&args[1..]),
        "docker" => docker::docker_cmd(&args[1..]),
        "boot" => boot::run(&args[1..]),
        "disk" => disk_cmd(&args[1..]),
        "usb" => usb_cmd(&args[1..]),
        "serial" => serial_cmd(&args[1..]),
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        _ => match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
            ["caps"] => caps(),
            ["hello"] => hello(false),
            ["hello", "--stats"] => hello(true),
            _ => {
                eprintln!("{USAGE}");
                ExitCode::from(2)
            }
        },
    }
}

fn run_manager_cmd(args: &[String]) -> ExitCode {
    let vms_dir = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => None,
        ["--dir", dir] => Some(PathBuf::from(dir)),
        _ => {
            eprintln!("usage: myvm manager [--dir <vms-dir>]");
            return ExitCode::from(2);
        }
    };
    match manager::run_manager(vms_dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}

fn vm_cmd(args: &[String]) -> ExitCode {
    let vms_dir = default_vms_dir();
    let strs: Vec<&str> = args.iter().map(String::as_str).collect();
    match strs.as_slice() {
        ["list"] => match list_vms_in(&vms_dir) {
            Ok(vms) => {
                if vms.is_empty() {
                    println!("no VMs in {} (use `myvm vm create <name>` or `myvm manager`)", vms_dir.display());
                    return ExitCode::SUCCESS;
                }
                println!("{:<18} {:<10} {:<6} {:<10} PATH", "NAME", "STATE", "VCPUS", "RAM");
                for vm in &vms {
                    let state = if ipc::query_status(&vm.run_state_path()).is_some() {
                        "running"
                    } else {
                        "stopped"
                    };
                    println!(
                        "{:<18} {:<10} {:<6} {:<10} {}",
                        vm.def.name,
                        state,
                        vm.def.vcpus,
                        format!("{} MiB", vm.def.ram_mib),
                        vm.dir.display()
                    );
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("vm list: {e}");
                ExitCode::FAILURE
            }
        },
        ["create", name, rest @ ..] => {
            let mut preset = GuestPreset::Linux;
            let mut firmware = detect_firmware_dir();
            let mut vcpus: Option<u32> = None;
            let mut ram_mib: Option<u64> = None;
            let mut disk_bytes: u64 = 16 << 30;
            let mut disk_format = DiskFormat::Qcow2;
            let mut iso: Option<PathBuf> = None;

            let mut it = rest.iter();
            while let Some(&flag) = it.next() {
                let Some(&val) = it.next() else {
                    eprintln!("vm create: {flag} needs a value");
                    return ExitCode::from(2);
                };
                match flag {
                    "--preset" => {
                        preset = match val.to_ascii_lowercase().as_str() {
                            "linux" => GuestPreset::Linux,
                            "windows" | "windows11" | "win11" => GuestPreset::Windows11,
                            "custom" => GuestPreset::Custom,
                            other => {
                                eprintln!("vm create: unknown preset '{other}' (use linux|windows11|custom)");
                                return ExitCode::from(2);
                            }
                        };
                    }
                    "--firmware" => firmware = PathBuf::from(val),
                    "--vcpus" => match val.parse::<u32>() {
                        Ok(n) if (1..=255).contains(&n) => vcpus = Some(n),
                        _ => {
                            eprintln!("vm create: invalid --vcpus '{val}'");
                            return ExitCode::from(2);
                        }
                    },
                    "--ram" => match boot::parse_size(val) {
                        Ok(bytes) => ram_mib = Some((bytes >> 20).max(128)),
                        Err(e) => {
                            eprintln!("vm create --ram: {e}");
                            return ExitCode::from(2);
                        }
                    },
                    "--disk-size" => match boot::parse_size(val) {
                        Ok(bytes) => disk_bytes = bytes,
                        Err(e) => {
                            eprintln!("vm create --disk-size: {e}");
                            return ExitCode::from(2);
                        }
                    },
                    "--format" => {
                        disk_format = match val.to_ascii_lowercase().as_str() {
                            "qcow2" => DiskFormat::Qcow2,
                            "vhdx" => DiskFormat::Vhdx,
                            "raw" => DiskFormat::Raw,
                            other => {
                                eprintln!("vm create: unknown format '{other}' (use qcow2|vhdx|raw)");
                                return ExitCode::from(2);
                            }
                        };
                    }
                    "--iso" => iso = Some(PathBuf::from(val)),
                    other => {
                        eprintln!("vm create: unknown option '{other}'");
                        return ExitCode::from(2);
                    }
                }
            }
            let defaults = machine::vm_config::VmDefinition::for_preset(*name, preset, firmware.clone());
            let params = CreateVmParams {
                name: (*name).to_owned(),
                preset,
                firmware,
                vcpus: vcpus.unwrap_or(defaults.vcpus),
                ram_mib: ram_mib.unwrap_or(defaults.ram_mib),
                disk_bytes,
                disk_format,
                iso,
                net: true,
                audio: true,
                hyperv: defaults.hyperv,
                tpm: defaults.tpm,
            };
            match create_vm_in(&vms_dir, &params) {
                Ok(entry) => {
                    println!(
                        "created VM '{}' ({} vCPU, {} MiB RAM) at {}",
                        entry.def.name,
                        entry.def.vcpus,
                        entry.def.ram_mib,
                        entry.config_path.display()
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("vm create: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        ["delete", name] => match resolve_vm_entry(&vms_dir, name) {
            Ok(entry) => {
                if ipc::query_status(&entry.run_state_path()).is_some() {
                    eprintln!("vm delete: '{}' is currently running; stop it first", entry.def.name);
                    return ExitCode::FAILURE;
                }
                match delete_vm_dir(&entry) {
                    Ok(()) => {
                        println!("deleted VM '{}'", entry.def.name);
                        ExitCode::SUCCESS
                    }
                    Err(e) => {
                        eprintln!("vm delete: {e}");
                        ExitCode::FAILURE
                    }
                }
            }
            Err(e) => {
                eprintln!("vm delete: {e}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!(
                "usage:
  myvm vm list
  myvm vm create <name> [--preset linux|windows11|custom] [--vcpus N] [--ram 2G] [--disk-size 16G] [--format qcow2|vhdx|raw] [--iso <file>] [--firmware <dir>]
  myvm vm delete <name>"
            );
            ExitCode::from(2)
        }
    }
}

fn run_vm_cmd(args: &[String]) -> ExitCode {
    if args.is_empty() {
        eprintln!("usage: myvm run <name|vm.toml> [--headless] [--detach] [extra boot flags...]");
        return ExitCode::from(2);
    }
    let vms_dir = default_vms_dir();
    let entry = match resolve_vm_entry(&vms_dir, &args[0]) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("run '{}': {e}", args[0]);
            return ExitCode::FAILURE;
        }
    };
    let mut gui = true;
    let mut detach = false;
    let mut extra = Vec::new();
    for arg in &args[1..] {
        match arg.as_str() {
            "--headless" => gui = false,
            "--gui" => gui = true,
            "--detach" => detach = true,
            _ => extra.push(arg.clone()),
        }
    }
    // A detached child reports bad forwards only in vm.log, so check them here first.
    if let Err(e) = entry.def.parsed_forwards() {
        eprintln!("run '{}': vm.toml forwards: {e}", entry.def.name);
        return ExitCode::from(2);
    }
    if detach {
        match ipc::spawn_vm_process(&entry, gui) {
            Ok(pid) => {
                println!("started VM '{}' in background process (PID {pid})", entry.def.name);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("run --detach: {e}");
                ExitCode::FAILURE
            }
        }
    } else {
        let mut boot_args = ipc::build_boot_args(&entry, gui);
        // Strip leading `"boot"` element before calling `boot::run` directly.
        boot_args.remove(0);
        boot_args.extend(extra);
        boot::run(&boot_args)
    }
}

fn snapshot_cmd(args: &[String]) -> ExitCode {
    let vms_dir = default_vms_dir();
    let strs: Vec<&str> = args.iter().map(String::as_str).collect();
    match strs.as_slice() {
        ["list", vm_ref] => match resolve_vm_entry(&vms_dir, vm_ref) {
            Ok(entry) => match list_snapshots(&entry.snapshots_dir()) {
                Ok(snaps) => {
                    if snaps.is_empty() {
                        println!("no snapshots for VM '{}'", entry.def.name);
                        return ExitCode::SUCCESS;
                    }
                    println!("{:<20} {:<12} {:<6} DESCRIPTION", "NAME", "SIZE", "VARS");
                    for s in &snaps {
                        println!(
                            "{:<20} {:<12} {:<6} {}",
                            s.meta.name,
                            format!("{:.2} MiB", s.meta.disk_bytes as f64 / (1024.0 * 1024.0)),
                            if s.meta.has_vars { "yes" } else { "no" },
                            if s.meta.description.is_empty() { "-" } else { &s.meta.description },
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("snapshot list: {e}");
                    ExitCode::FAILURE
                }
            },
            Err(e) => {
                eprintln!("snapshot list: {e}");
                ExitCode::FAILURE
            }
        },
        ["create", vm_ref, snap_name, rest @ ..] => {
            let desc = match rest {
                [] => "",
                ["--desc", d] => d,
                _ => {
                    eprintln!("usage: myvm snapshot create <vm> <snap-name> [--desc <text>]");
                    return ExitCode::from(2);
                }
            };
            let entry = match resolve_vm_entry(&vms_dir, vm_ref) {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("snapshot create: {e}");
                    return ExitCode::FAILURE;
                }
            };
            if ipc::query_status(&entry.run_state_path()).is_some() {
                eprintln!("snapshot create: stop VM '{}' first", entry.def.name);
                return ExitCode::FAILURE;
            }
            let Some(disk) = entry.resolved_disk() else {
                eprintln!("snapshot create: VM '{}' has no disk configured", entry.def.name);
                return ExitCode::FAILURE;
            };
            let vars = entry.resolved_vars();
            match create_snapshot(&entry.snapshots_dir(), snap_name, desc, &disk, vars.as_deref()) {
                Ok(s) => {
                    println!(
                        "created snapshot '{}' for '{}' ({:.2} MiB)",
                        s.meta.name,
                        entry.def.name,
                        s.meta.disk_bytes as f64 / (1024.0 * 1024.0)
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("snapshot create: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        ["restore", vm_ref, snap_name] => {
            let entry = match resolve_vm_entry(&vms_dir, vm_ref) {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("snapshot restore: {e}");
                    return ExitCode::FAILURE;
                }
            };
            if ipc::query_status(&entry.run_state_path()).is_some() {
                eprintln!("snapshot restore: stop VM '{}' first", entry.def.name);
                return ExitCode::FAILURE;
            }
            let Some(disk) = entry.resolved_disk() else {
                eprintln!("snapshot restore: VM '{}' has no disk configured", entry.def.name);
                return ExitCode::FAILURE;
            };
            let vars = entry.resolved_vars();
            match restore_snapshot(&entry.snapshots_dir(), snap_name, &disk, vars.as_deref()) {
                Ok(meta) => {
                    println!("restored snapshot '{}' for '{}'", meta.name, entry.def.name);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("snapshot restore: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        ["delete", vm_ref, snap_name] => match resolve_vm_entry(&vms_dir, vm_ref) {
            Ok(entry) => match delete_snapshot(&entry.snapshots_dir(), snap_name) {
                Ok(()) => {
                    println!("deleted snapshot '{snap_name}' for '{}'", entry.def.name);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("snapshot delete: {e}");
                    ExitCode::FAILURE
                }
            },
            Err(e) => {
                eprintln!("snapshot delete: {e}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!(
                "usage:
  myvm snapshot list <vm>
  myvm snapshot create <vm> <snap-name> [--desc <text>]
  myvm snapshot restore <vm> <snap-name>
  myvm snapshot delete <vm> <snap-name>"
            );
            ExitCode::from(2)
        }
    }
}

fn ctl_cmd(args: &[String]) -> ExitCode {
    let vms_dir = default_vms_dir();
    let strs: Vec<&str> = args.iter().map(String::as_str).collect();
    if strs.len() < 2 {
        eprintln!(
            "usage: myvm ctl <vm|state.json> status|swap-iso <iso>|eject-iso|usb-attach <VID:PID>|usb-detach <port>|forward add|rm|list [spec]|reset|shutdown|stop|display show [<width> <height>]|display hide|display status"
        );
        return ExitCode::from(2);
    }
    let state_path = {
        let p = PathBuf::from(strs[0]);
        if p.is_file() {
            p
        } else {
            match resolve_vm_entry(&vms_dir, strs[0]) {
                Ok(entry) => entry.run_state_path(),
                Err(e) => {
                    eprintln!("ctl '{}': {e}", strs[0]);
                    return ExitCode::FAILURE;
                }
            }
        }
    };
    let req = match &strs[1..] {
        ["status"] => ipc::IpcRequest::Status,
        ["swap-iso", iso] => ipc::IpcRequest::SwapIso { path: Some((*iso).to_owned()) },
        ["eject-iso"] => ipc::IpcRequest::SwapIso { path: None },
        ["usb-attach", filter] => ipc::IpcRequest::AttachUsb { filter: (*filter).to_owned() },
        ["usb-detach", port] => match port.parse::<u8>() {
            Ok(p) => ipc::IpcRequest::DetachUsb { port: p },
            Err(_) => {
                eprintln!("ctl usb-detach: invalid port '{port}'");
                return ExitCode::from(2);
            }
        },
        ["forward", "add", spec] => ipc::IpcRequest::AddForward { spec: (*spec).to_owned() },
        ["forward", "rm", spec] => ipc::IpcRequest::RemoveForward { spec: (*spec).to_owned() },
        ["forward", "list"] => ipc::IpcRequest::ListForwards,
        ["reset"] => ipc::IpcRequest::Reset,
        ["shutdown"] => ipc::IpcRequest::Shutdown,
        ["stop"] => ipc::IpcRequest::Stop,
        ["display", "show"] => ipc::IpcRequest::ShowDisplay { width: None, height: None },
        ["display", "show", width, height] => match (width.parse::<u32>(), height.parse::<u32>()) {
            (Ok(width), Ok(height)) => ipc::IpcRequest::ShowDisplay { width: Some(width), height: Some(height) },
            _ => {
                eprintln!("ctl display show: the width and height must be whole numbers of pixels");
                return ExitCode::from(2);
            }
        },
        ["display", "hide"] => ipc::IpcRequest::HideDisplay,
        ["display", "status"] => ipc::IpcRequest::Status,
        _ => {
            eprintln!("unknown ctl command: {:?}", &strs[1..]);
            return ExitCode::from(2);
        }
    };
    let display_only = matches!(&strs[1..], ["display", "status"]);
    let sent = match req {
        ipc::IpcRequest::ShowDisplay { width, height } => {
            ipc::show_display(&state_path, width.zip(height))
        }
        ipc::IpcRequest::HideDisplay => ipc::hide_display(&state_path),
        other => ipc::send_request(&state_path, &other),
    };
    match sent {
        Ok(ipc::IpcResponse::Status(st)) if display_only => {
            println!("display: {}", display_text(st.display));
            ExitCode::SUCCESS
        }
        Ok(ipc::IpcResponse::Status(st)) => {
            println!(
                "vm={} pid={} vcpus={} ram={}MiB uptime={}s exits={} ({:.0}/s) iso={} usb={:?} display={}",
                st.vm_name,
                st.pid,
                st.vcpus,
                st.ram_bytes >> 20,
                st.uptime_secs,
                st.total_exits,
                st.exits_per_sec,
                st.iso_path.as_deref().unwrap_or("none"),
                st.usb_devices,
                display_text(st.display),
            );
            ExitCode::SUCCESS
        }
        Ok(ipc::IpcResponse::Ok { message }) if message.is_empty() => {
            println!("no port forwards");
            ExitCode::SUCCESS
        }
        Ok(ipc::IpcResponse::Ok { message }) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Ok(ipc::IpcResponse::Error { message }) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("ctl: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The display window state as `myvm ctl` prints it.
fn display_text(display: Option<ipc::DisplayStatus>) -> String {
    match display {
        None => "none (headless VM)".to_owned(),
        Some(ipc::DisplayStatus::Hidden) => "hidden".to_owned(),
        Some(ipc::DisplayStatus::Visible { width, height }) => format!("visible {width}x{height}"),
    }
}

fn usb_cmd(args: &[String]) -> ExitCode {
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["list"] => match usb::list_host_devices() {
            Ok(devices) => {
                if devices.is_empty() {
                    println!("no host USB devices found");
                    return ExitCode::SUCCESS;
                }
                println!(
                    "{:<10} {:<6} {:<4} {:<12} {:<30} BUS",
                    "VID:PID", "SPEED", "ADDR", "DRIVER", "PRODUCT"
                );
                for d in &devices {
                    let speed = match d.speed {
                        usb::UsbSpeed::Low => "Low",
                        usb::UsbSpeed::Full => "Full",
                        usb::UsbSpeed::High => "High",
                        usb::UsbSpeed::Super => "Super",
                    };
                    let driver = d.driver.as_deref().unwrap_or("-");
                    let label = match (d.manufacturer.as_deref(), d.product.as_deref()) {
                        (Some(m), Some(p)) if !p.contains(m) => format!("{m} {p}"),
                        (_, Some(p)) => p.to_owned(),
                        (Some(m), None) => m.to_owned(),
                        (None, None) => format!("class {:02x}:{:02x}", d.class, d.subclass),
                    };
                    println!(
                        "{:04x}:{:04x}  {:<6} {:<4} {:<12} {:<30} {}",
                        d.vendor_id, d.product_id, speed, d.device_address, driver, label, d.bus_id
                    );
                }
                println!(
                    "\n{} host USB device(s). Pass --usb VID:PID to `myvm boot` to pass through (Windows requires WinUSB driver).",
                    devices.len()
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("usb list: {e}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("usage: myvm usb list");
            ExitCode::from(2)
        }
    }
}

fn serial_cmd(args: &[String]) -> ExitCode {
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["list"] => match devices::list_host_serial_ports() {
            Ok(ports) => {
                if ports.is_empty() {
                    println!("no host serial ports found");
                    return ExitCode::SUCCESS;
                }
                println!("{:<12} {:<10} DETAIL", "PORT", "TYPE");
                for p in &ports {
                    println!(
                        "{:<12} {:<10} {}",
                        p.name,
                        p.port_type,
                        p.detail.as_deref().unwrap_or("-")
                    );
                }
                println!(
                    "\n{} host serial port(s). Pass --com2 <PORT[:baud]> (or --com2 loopback) to `myvm boot`.",
                    ports.len()
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("serial list: {e}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("usage: myvm serial list");
            ExitCode::from(2)
        }
    }
}

fn disk_cmd(args: &[String]) -> ExitCode {
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["create", path, size_str] => {
            let size = match boot::parse_size(size_str) {
                Ok(n) => n,
                Err(msg) => {
                    eprintln!("disk create: {msg}");
                    return ExitCode::from(2);
                }
            };
            match storage::create_disk(path, storage::DiskFormat::from_extension(path), size) {
                Ok(disk) => {
                    println!(
                        "created {} disk {} ({} bytes, {} sectors)",
                        storage::DiskFormat::from_extension(path),
                        path,
                        disk.size_bytes(),
                        disk.sector_count(),
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("disk create {path}: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!("usage: myvm disk create <path> <size>");
            ExitCode::from(2)
        }
    }
}

#[cfg(windows)]
fn backend() -> Result<hv::whpx::Whpx, String> {
    hv::whpx::Whpx::new().map_err(|e| {
        format!(
            "WHPX is not usable: {e}\n\
             Enable it from an elevated PowerShell, then reboot:\n  \
             Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform"
        )
    })
}

#[cfg(windows)]
fn caps() -> ExitCode {
    match backend() {
        Ok(_) => {
            println!("WHPX: available");
            ExitCode::SUCCESS
        }
        Err(msg) => {
            println!("{msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn hello(show_stats: bool) -> ExitCode {
    let hv = match backend() {
        Ok(hv) => hv,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };
    let report = match machine::selftest::hello(&hv) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("selftest failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    print!("{}", String::from_utf8_lossy(&report.serial_output));
    if show_stats {
        println!("{}", report.stats);
    }
    let ok = report.exit == hv::VcpuExit::Halt
        && !report.timed_out
        && report.serial_output == machine::selftest::MESSAGE;
    if ok {
        ExitCode::SUCCESS
    } else {
        eprintln!("selftest FAILED: exit={} timed_out={}", report.exit, report.timed_out);
        ExitCode::FAILURE
    }
}

#[cfg(not(windows))]
fn caps() -> ExitCode {
    #[cfg(target_os = "linux")]
    {
        match hv::kvm::Kvm::new() {
            Ok(_) => {
                println!("KVM: available (/dev/kvm)");
                ExitCode::SUCCESS
            }
            Err(e) => {
                println!("KVM is not usable: {e}");
                ExitCode::FAILURE
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        println!("no hypervisor backend for this host");
        ExitCode::FAILURE
    }
}

#[cfg(not(windows))]
fn hello(_show_stats: bool) -> ExitCode {
    caps()
}
