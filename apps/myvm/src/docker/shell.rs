//! `myvm docker shell`: an interactive terminal inside a running container, with no docker CLI.
//!
//! The console is put in raw VT mode. Keys reach the container as the bytes the console produces
//! (arrow keys as escape sequences, Ctrl+C as 0x03), and the container's output is written with VT
//! processing on. The session opens `CONIN$` and `CONOUT$` directly, so it works even when the
//! process has no standard handles, as happens with a window started by [`launch_shell_window`].
//! The console's code pages are set to UTF-8 for the session and restored afterwards. The window
//! size goes to the container when the session starts and whenever it changes (polled every 250 ms).

use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::{env, io};

use dockerkit::terminal::open_terminal_with;
use machine::vm_config::{TERMINAL_FOOT, VmEntry};

use super::api;
use super::{DEFAULT_VM_NAME, docker_settings, load_entry};
use crate::ipc;

/// Program run when `--cmd` is not given: bash if the container has it, otherwise sh.
pub const DEFAULT_SHELL: &[&str] = &["sh", "-c", "command -v bash >/dev/null 2>&1 && exec bash || exec sh"];

/// Options of `myvm docker shell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOpts {
    /// Container name or id.
    pub container: String,
    /// Program to run, split on white space. `None` runs [`DEFAULT_SHELL`].
    pub cmd: Option<Vec<String>>,
    /// Engine VM name.
    pub engine: String,
    /// Console window title, when the window was opened by the manager.
    pub title: Option<String>,
}

/// Parse the arguments after `myvm docker shell`.
pub fn parse_shell_args(args: &[String]) -> Result<ShellOpts, String> {
    let mut container = None;
    let mut cmd = None;
    let mut engine = DEFAULT_VM_NAME.to_owned();
    let mut title = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--cmd" => {
                let text = it.next().ok_or("--cmd needs a program, for example --cmd python3")?;
                let words: Vec<String> = text.split_whitespace().map(str::to_owned).collect();
                if words.is_empty() {
                    return Err("--cmd needs a program, for example --cmd python3".to_owned());
                }
                cmd = Some(words);
            }
            "--name" => engine = it.next().ok_or("--name needs an engine name")?.clone(),
            "--title" => title = Some(it.next().ok_or("--title needs text")?.clone()),
            flag if flag.starts_with("--") => return Err(format!("unknown option {flag}")),
            value => {
                if container.is_some() {
                    return Err(format!("only one container may be named, got '{value}' too"));
                }
                container = Some(value.to_owned());
            }
        }
    }
    let container = container.ok_or("name a container, for example: myvm docker shell myvm-python")?;
    if !api::valid_container_ref(&container) {
        return Err(format!("'{container}' is not a container name or id"));
    }
    Ok(ShellOpts { container, cmd, engine, title })
}

/// `myvm docker shell <container> [--cmd <program>] [--name <engine>] [--title <text>]`.
pub fn shell_cmd(args: &[String]) -> ExitCode {
    match parse_shell_args(args).and_then(|opts| run_shell(&opts)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("docker shell: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_shell(opts: &ShellOpts) -> Result<ExitCode, String> {
    let entry = load_entry(&opts.engine)?;
    let api_port = docker_settings(&entry)?.api_port;
    if !api::ping(api_port) {
        return Err(format!("engine '{}' is not answering; start it with `myvm docker start`", opts.engine));
    }
    let info = api::inspect_container(api_port, &opts.container)?;
    if info.state != "running" {
        return Err(format!("{} is not running (state: {})", info.name, info.state));
    }
    let program: Vec<String> = match &opts.cmd {
        Some(words) => words.clone(),
        None => DEFAULT_SHELL.iter().map(|s| (*s).to_owned()).collect(),
    };
    let shown = opts.cmd.as_ref().map_or_else(|| "bash or sh".to_owned(), |c| c.join(" "));
    let exec_id = api::exec_create(api_port, &info.id, &program, true)?;
    let session = api::exec_start_hijacked(api_port, &exec_id, true)?;
    println!("Connected to {} ({shown}). Type exit to leave.", info.name);
    let code = run_console_session(api_port, &exec_id, session, opts.title.as_deref())?;
    // 126 and 127 are Docker's "cannot run" and "not found" exit codes.
    if opts.cmd.is_none() && matches!(code, Some(126 | 127)) {
        eprintln!("{} has no shell inside, so a terminal cannot open in it. Use Logs instead.", info.name);
    }
    Ok(match code {
        Some(exit) => ExitCode::from(u8::try_from(exit).unwrap_or(1)),
        None => ExitCode::SUCCESS,
    })
}

/// Open a new console window running `myvm docker shell` for `container`. Windows Terminal gets a
/// new tab when `wt.exe` is on PATH. Otherwise a new console window opens. Neither inherits pipes.
pub fn launch_shell_window(engine: &str, container: &str, cmd: Option<&[String]>, title: &str) -> io::Result<()> {
    let exe = myvm_exe()?;
    let mut shell_args: Vec<String> = ["docker", "shell", container, "--name", engine, "--title", title]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    if let Some(words) = cmd.filter(|w| !w.is_empty()) {
        shell_args.push("--cmd".to_owned());
        shell_args.push(words.join(" "));
    }
    if let Some(wt) = find_on_path("wt.exe") {
        let mut command = Command::new(wt);
        command.arg("new-tab").arg("--title").arg(title).arg(&exe).args(&shell_args);
        ipc::spawn_detached(command, Stdio::null(), Stdio::null())?;
        return Ok(());
    }
    let mut command = Command::new(&exe);
    command.args(&shell_args);
    ipc::spawn_in_new_console(command)?;
    Ok(())
}

/// `myvm.exe` next to this program. `myvmw.exe` (the windowless launcher) is not a CLI, so its
/// sibling `myvm.exe` is used instead.
fn myvm_exe() -> io::Result<PathBuf> {
    let current = env::current_exe()?;
    let is_launcher = current.file_stem().is_some_and(|s| s.eq_ignore_ascii_case("myvmw"));
    if is_launcher {
        Ok(current.with_file_name(format!("myvm{}", env::consts::EXE_SUFFIX)))
    } else {
        Ok(current)
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path).map(|dir| dir.join(name)).find(|candidate| candidate.is_file())
}

/// The terminal a manager button opens: the Windows console, or `foot` on the desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalChoice {
    Console,
    Foot,
}

/// The terminal for the setting `terminal` (`console` or `foot`), given whether the desktop is on. `foot` runs on
/// the desktop, so it needs the desktop to be on, and without it the console is used. Any other setting is the
/// console too.
pub fn pick_terminal(setting: &str, desktop_on: bool) -> TerminalChoice {
    if setting == TERMINAL_FOOT && desktop_on { TerminalChoice::Foot } else { TerminalChoice::Console }
}

/// Open a terminal in `container` for a manager button, honouring the engine's `terminal` setting (see
/// [`pick_terminal`]). An engine whose settings cannot be read gets the console. The desktop terminal runs the
/// same `docker exec` as `myvm docker desktop term`, through the engine's API port.
pub fn open_shell_for_manager(engine: &str, container: &str, cmd: Option<&[String]>, title: &str) -> io::Result<()> {
    let settings = load_entry(engine).and_then(|entry: VmEntry| docker_settings(&entry)).ok();
    let choice = settings.as_ref().map_or(TerminalChoice::Console, |s| pick_terminal(&s.terminal, s.desktop));
    match (choice, settings) {
        (TerminalChoice::Foot, Some(settings)) => {
            open_terminal_with(settings.api_port, container, cmd).map_err(io::Error::other)
        }
        _ => launch_shell_window(engine, container, cmd, title),
    }
}

#[cfg(windows)]
fn run_console_session(
    api_port: u16,
    exec_id: &str,
    session: api::HijackedStream,
    title: Option<&str>,
) -> Result<Option<i64>, String> {
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    let console = Arc::new(console::RawConsole::open()?);
    if let Some(title) = title {
        console::set_title(title);
    }
    let (mut output, mut keystrokes) = session.into_parts();

    let input_console = Arc::clone(&console);
    thread::Builder::new()
        .name("myvm-shell-input".to_owned())
        .spawn(move || {
            let mut buf = [0u8; 1024];
            loop {
                match input_console.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if keystrokes.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                }
            }
        })
        .map_err(|e| format!("start input thread: {e}"))?;

    let done = Arc::new(AtomicBool::new(false));
    let resize_console = Arc::clone(&console);
    let resize_done = Arc::clone(&done);
    let resize_exec = exec_id.to_owned();
    thread::spawn(move || {
        let mut sent = None;
        while !resize_done.load(Ordering::Relaxed) {
            if let Some(size) = resize_console.size() {
                // A failed resize (the exec may not be running yet) is retried on the next tick.
                if sent != Some(size) && api::exec_resize(api_port, &resize_exec, size.0, size.1).is_ok() {
                    sent = Some(size);
                }
            }
            thread::sleep(Duration::from_millis(250));
        }
    });

    let mut buf = vec![0u8; 16 * 1024];
    let outcome = loop {
        match output.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                if let Err(e) = console.write_all(&buf[..n]) {
                    break Err(format!("console write failed: {e}"));
                }
            }
            Err(e) => break Err(format!("lost the connection to the container: {e}")),
        }
    };
    done.store(true, Ordering::Relaxed);
    console.restore();

    // The exit code is known a moment after the stream closes.
    let mut code = None;
    for _ in 0..10 {
        if let Ok(Some(exit)) = api::exec_exit_code(api_port, exec_id) {
            code = Some(exit);
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    outcome?;
    eprintln!("Session ended.");
    Ok(code)
}

#[cfg(not(windows))]
fn run_console_session(
    _api_port: u16,
    _exec_id: &str,
    _session: api::HijackedStream,
    _title: Option<&str>,
) -> Result<Option<i64>, String> {
    Err("docker shell needs a Windows console".to_owned())
}

/// The Windows console as a raw VT terminal, restored when dropped.
#[cfg(windows)]
mod console {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile, WriteFile,
    };
    use windows::Win32::System::Console::{
        CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleCP,
        GetConsoleMode, GetConsoleOutputCP, GetConsoleScreenBufferInfo, SetConsoleCP, SetConsoleMode,
        SetConsoleOutputCP, SetConsoleTitleW,
    };
    use windows::core::{HSTRING, PCWSTR, w};

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const CP_UTF8: u32 = 65001;

    fn open_device(name: PCWSTR) -> Result<HANDLE, String> {
        unsafe {
            CreateFileW(
                name,
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }
        .map_err(|e| e.to_string())
    }

    /// The console's input and output in raw VT mode. Dropping it, or calling [`RawConsole::restore`],
    /// puts the original modes and code pages back.
    pub struct RawConsole {
        input: HANDLE,
        output: HANDLE,
        in_mode: CONSOLE_MODE,
        out_mode: CONSOLE_MODE,
        in_cp: u32,
        out_cp: u32,
        restored: AtomicBool,
    }

    // SAFETY: the handles are console device handles. Reads and writes from different threads are
    // independent: one thread reads input while the main thread writes output.
    unsafe impl Send for RawConsole {}
    unsafe impl Sync for RawConsole {}

    impl RawConsole {
        /// Attach to the console. Fails when there is no console window to attach to.
        pub fn open() -> Result<Self, String> {
            let input = open_device(w!("CONIN$")).map_err(|e| format!("no console window ({e})"))?;
            let output = match open_device(w!("CONOUT$")) {
                Ok(handle) => handle,
                Err(e) => {
                    unsafe {
                        let _ = CloseHandle(input);
                    }
                    return Err(format!("no console window ({e})"));
                }
            };
            let mut in_mode = CONSOLE_MODE(0);
            let mut out_mode = CONSOLE_MODE(0);
            let captured = unsafe {
                GetConsoleMode(input, &mut in_mode).and(GetConsoleMode(output, &mut out_mode))
            };
            if let Err(e) = captured {
                unsafe {
                    let _ = CloseHandle(input);
                    let _ = CloseHandle(output);
                }
                return Err(format!("cannot read console modes: {e}"));
            }
            let (in_cp, out_cp) = unsafe { (GetConsoleCP(), GetConsoleOutputCP()) };
            // From here on the struct restores the originals when it is dropped.
            let console = Self { input, output, in_mode, out_mode, in_cp, out_cp, restored: AtomicBool::new(false) };

            let raw_input = (in_mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                | ENABLE_VIRTUAL_TERMINAL_INPUT;
            let raw_output = out_mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING | ENABLE_PROCESSED_OUTPUT;
            let applied = unsafe {
                SetConsoleCP(CP_UTF8)
                    .and(SetConsoleOutputCP(CP_UTF8))
                    .and(SetConsoleMode(input, raw_input))
                    .and(SetConsoleMode(output, raw_output))
            };
            match applied {
                Ok(()) => Ok(console),
                Err(e) => {
                    console.restore();
                    Err(format!("cannot set up the console: {e}"))
                }
            }
        }

        /// Put the original console modes and code pages back. Only the first call does anything.
        pub fn restore(&self) {
            if self.restored.swap(true, Ordering::SeqCst) {
                return;
            }
            unsafe {
                let _ = SetConsoleMode(self.input, self.in_mode);
                let _ = SetConsoleMode(self.output, self.out_mode);
                let _ = SetConsoleCP(self.in_cp);
                let _ = SetConsoleOutputCP(self.out_cp);
            }
        }

        /// Read keystrokes, as VT sequences, without line editing.
        pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
            let mut read = 0u32;
            unsafe { ReadFile(self.input, Some(buf), Some(&mut read), None) }.map_err(io::Error::other)?;
            Ok(read as usize)
        }

        /// Write all of `bytes` (UTF-8) to the console.
        pub fn write_all(&self, mut bytes: &[u8]) -> io::Result<()> {
            while !bytes.is_empty() {
                let mut written = 0u32;
                unsafe { WriteFile(self.output, Some(bytes), Some(&mut written), None) }.map_err(io::Error::other)?;
                if written == 0 {
                    return Err(io::Error::new(io::ErrorKind::WriteZero, "the console accepted no output"));
                }
                bytes = &bytes[written as usize..];
            }
            Ok(())
        }

        /// The visible window as `(rows, columns)`.
        pub fn size(&self) -> Option<(u16, u16)> {
            let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
            unsafe { GetConsoleScreenBufferInfo(self.output, &mut info) }.ok()?;
            let window = info.srWindow;
            let rows = (window.Bottom - window.Top + 1).max(1);
            let cols = (window.Right - window.Left + 1).max(1);
            Some((rows as u16, cols as u16))
        }
    }

    impl Drop for RawConsole {
        fn drop(&mut self) {
            self.restore();
            unsafe {
                let _ = CloseHandle(self.input);
                let _ = CloseHandle(self.output);
            }
        }
    }

    /// Set the console window title.
    pub fn set_title(title: &str) {
        let _ = unsafe { SetConsoleTitleW(&HSTRING::from(title)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn shell_args_parse_container_program_engine_and_title() {
        let opts = parse_shell_args(&args(&["myvm-python", "--cmd", "python3 -q", "--name", "docker2", "--title", "Python"]))
            .unwrap();
        assert_eq!(opts.container, "myvm-python");
        assert_eq!(opts.cmd, Some(vec!["python3".to_owned(), "-q".to_owned()]));
        assert_eq!(opts.engine, "docker2");
        assert_eq!(opts.title.as_deref(), Some("Python"));

        let plain = parse_shell_args(&args(&["web"])).unwrap();
        assert_eq!(plain.cmd, None);
        assert_eq!(plain.engine, DEFAULT_VM_NAME);
    }

    #[test]
    fn shell_args_refuse_bad_input_with_a_reason() {
        assert!(parse_shell_args(&args(&[])).unwrap_err().contains("name a container"));
        assert!(parse_shell_args(&args(&["a", "b"])).is_err());
        assert!(parse_shell_args(&args(&["web", "--cmd"])).is_err());
        assert!(parse_shell_args(&args(&["web", "--cmd", "   "])).is_err());
        assert!(parse_shell_args(&args(&["web", "--bogus"])).is_err());
        assert!(parse_shell_args(&args(&["we/b"])).unwrap_err().contains("not a container"));
    }

    #[test]
    fn the_terminal_is_foot_only_when_chosen_and_the_desktop_is_on() {
        assert_eq!(pick_terminal("foot", true), TerminalChoice::Foot);
        assert_eq!(pick_terminal("foot", false), TerminalChoice::Console, "no desktop, so the console");
        assert_eq!(pick_terminal("console", true), TerminalChoice::Console);
        assert_eq!(pick_terminal("console", false), TerminalChoice::Console);
        assert_eq!(pick_terminal("", true), TerminalChoice::Console, "an empty setting is the console");
        assert_eq!(pick_terminal("xterm", true), TerminalChoice::Console, "an unknown setting is the console");
        assert_eq!(pick_terminal("FOOT", true), TerminalChoice::Console, "the names are exact");
    }

    #[test]
    fn default_shell_prefers_bash_and_falls_back_to_sh() {
        assert_eq!(DEFAULT_SHELL[0], "sh");
        assert!(DEFAULT_SHELL[2].contains("exec bash") && DEFAULT_SHELL[2].contains("exec sh"));
    }
}
