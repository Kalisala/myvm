//! MyVM command-line entry point.
//!
//! P0 commands:
//! - `myvm caps`            report whether a hypervisor backend is usable
//! - `myvm hello [--stats]` boot the built-in real-mode test guest

use std::process::ExitCode;

const USAGE: &str = "usage: myvm <caps | hello [--stats]>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["caps"] => caps(),
        ["hello"] => hello(false),
        ["hello", "--stats"] => hello(true),
        _ => {
            eprintln!("{USAGE}");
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
