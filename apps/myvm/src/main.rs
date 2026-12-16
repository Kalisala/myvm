//! MyVM command-line entry point.
//!
//! - `myvm caps`                    report whether a hypervisor backend is usable
//! - `myvm hello [--stats]`         boot the built-in real-mode test guest
//! - `myvm boot --firmware <dir> …` boot OVMF on the PC platform (see `boot --help`)
//!
//! Logging goes to stderr through `env_logger`; set `RUST_LOG` (for example
//! `RUST_LOG=devices=trace` to see unmapped port and MMIO accesses).

mod boot;
mod console;
#[cfg(windows)]
mod gui;

use std::process::ExitCode;

const USAGE: &str = "usage:
  myvm caps
  myvm hello [--stats]
  myvm disk create <path> <size>         create a raw virtual disk (e.g. 4G)
  myvm boot --firmware <dir> [options]   (myvm boot --help)";

fn main() -> ExitCode {
    env_logger::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("boot") => boot::run(&args[1..]),
        Some("disk") => disk_cmd(&args[1..]),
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
    println!("no hypervisor backend for this host yet (KVM is planned)");
    ExitCode::FAILURE
}

#[cfg(not(windows))]
fn hello(_show_stats: bool) -> ExitCode {
    caps()
}
