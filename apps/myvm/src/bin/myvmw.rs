//! `myvmw.exe`: windowless launcher for the MyVM desktop manager (like `pythonw.exe`).
//!
//! `myvm.exe` stays a console-subsystem program so the CLI keeps working in terminals: shells
//! wait for it, exit codes propagate, and `myvm boot` can drive the serial console over stdin.
//! Starting it from a shortcut or Explorer would open a black console window, so shortcuts point
//! here instead. This GUI-subsystem stub starts the sibling `myvm.exe` with `CREATE_NO_WINDOW`
//! and exits; any arguments are forwarded (no arguments opens the manager).

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::{Command, ExitCode, Stdio};

#[cfg(windows)]
fn main() -> ExitCode {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let exe = match std::env::current_exe() {
        Ok(path) => path.with_file_name("myvm.exe"),
        Err(e) => return fail(&format!("Cannot locate myvmw.exe: {e}")),
    };
    let spawned = Command::new(&exe)
        .args(std::env::args_os().skip(1))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    match spawned {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => fail(&format!("Cannot start {}:\n{e}", exe.display())),
    }
}

/// No console exists to print to, so surface launch failures in a message box.
#[cfg(windows)]
fn fail(message: &str) -> ExitCode {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::HSTRING;

    unsafe {
        MessageBoxW(None, &HSTRING::from(message), &HSTRING::from("MyVM"), MB_OK | MB_ICONERROR);
    }
    ExitCode::FAILURE
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    // Non-Windows hosts have no console-window problem; just run `myvm` in place.
    let exe = std::env::current_exe().map(|p| p.with_file_name("myvm"));
    match exe.and_then(|exe| Command::new(exe).args(std::env::args_os().skip(1)).status()) {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}
