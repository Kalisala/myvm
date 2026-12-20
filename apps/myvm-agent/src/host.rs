//! What the agent asks the desktop for: a screenshot, the window list, the outputs, the output mode, launching an
//! app, and the clipboard. [`SystemHost`] does it with the Wayland tools (`grim`, `lswt`, `wlr-randr`, `wl-paste`,
//! `wl-copy`) and is the only code that spawns processes. [`fake::FakeHost`] answers from memory, so the routes are
//! tested without a compositor.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::parse::CLIPBOARD_MAX_BYTES;

/// Why a host action failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    /// The tool did not finish in time.
    Timeout,
    /// The tool's output is over its limit.
    TooLarge,
    /// The tool failed; the text says how.
    Failed(String),
}

/// The desktop actions the routes need. Every method may block for up to its tool's timeout.
pub trait Host: Send + Sync {
    /// A PNG of the output. `scale` is the `grim -s` factor, or `None` for full size.
    fn screenshot(&self, scale: Option<f64>) -> Result<Vec<u8>, HostError>;
    /// The `lswt -c ta` text: one window per line.
    fn windows_text(&self) -> Result<String, HostError>;
    /// The `wlr-randr` text: the outputs and their modes.
    fn outputs_text(&self) -> Result<String, HostError>;
    /// Set the output's custom mode to `width`x`height` at 60 Hz.
    fn set_mode(&self, output: &str, width: u32, height: u32) -> Result<(), HostError>;
    /// Whether `program` (a bare name looked up in PATH, or an absolute path) is an executable file here.
    fn executable_found(&self, program: &str) -> bool;
    /// Start `argv` detached, with the Wayland environment. Returns its process id.
    fn launch(&self, argv: &[String]) -> Result<u32, HostError>;
    /// Whether the clipboard endpoints may be used (the host's `clipboard.off` flag is not set).
    fn clipboard_enabled(&self) -> bool;
    /// The clipboard's text as bytes (empty when there is none).
    fn clipboard_get(&self) -> Result<Vec<u8>, HostError>;
    /// Replace the clipboard's text.
    fn clipboard_set(&self, text: &[u8]) -> Result<(), HostError>;
}

const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(10);
const SCREENSHOT_MAX_BYTES: usize = 32 << 20;
const TOOL_TIMEOUT: Duration = Duration::from_secs(5);
const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(20);
const STDERR_MAX_BYTES: usize = 64 << 10;

/// The desktop's own host: the Wayland tools, run with the compositor's environment.
#[derive(Debug, Clone)]
pub struct SystemHost {
    /// `XDG_RUNTIME_DIR` for the tools: the compositor's socket directory.
    pub runtime_dir: PathBuf,
    /// `WAYLAND_DISPLAY` for the tools.
    pub display: String,
    /// The flag file that turns the clipboard endpoints off.
    pub clipboard_flag: PathBuf,
    /// Where the output of launched apps goes (appended to).
    pub app_log: PathBuf,
}

impl SystemHost {
    /// The desktop container's layout (`entry.sh`).
    pub fn desktop() -> Self {
        Self {
            runtime_dir: PathBuf::from("/run/myvm/wl"),
            display: "wayland-0".to_owned(),
            clipboard_flag: PathBuf::from("/run/myvm/clipboard.off"),
            app_log: PathBuf::from("/run/myvm/apps.log"),
        }
    }

    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("XDG_RUNTIME_DIR", &self.runtime_dir).env("WAYLAND_DISPLAY", &self.display);
        cmd
    }

    /// Run a tool and capture its stdout (up to `limit` bytes) and stderr, within `timeout`.
    fn capture(
        &self,
        program: &str,
        args: &[String],
        timeout: Duration,
        limit: usize,
    ) -> Result<(bool, Vec<u8>, String), HostError> {
        let mut cmd = self.command(program);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| HostError::Failed(format!("{program}: {e}")))?;
        let out = read_in_thread(child.stdout.take(), limit);
        let err = read_in_thread(child.stderr.take(), STDERR_MAX_BYTES);
        let status = wait_with_timeout(&mut child, timeout)?;
        let (stdout, over) = out.join().unwrap_or_default();
        let (stderr, _) = err.join().unwrap_or_default();
        let stderr = String::from_utf8_lossy(&stderr).trim().to_owned();
        if over {
            return Err(HostError::TooLarge);
        }
        Ok((status.success(), stdout, stderr))
    }

    /// Run a tool with `input` on its stdin and no output captured. `wl-copy` forks into the background to keep
    /// serving the selection, so its output pipes must not be read: the parent exits, and that is awaited.
    fn feed(&self, program: &str, args: &[&str], input: &[u8], timeout: Duration) -> Result<(), HostError> {
        let mut cmd = self.command(program);
        cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| HostError::Failed(format!("{program}: {e}")))?;
        if let Some(mut pipe) = child.stdin.take() {
            let data = input.to_vec();
            // The write runs on its own thread: a tool that exits early closes the pipe, and that must not hang us.
            thread::spawn(move || {
                let _ = pipe.write_all(&data);
            });
        }
        let status = wait_with_timeout(&mut child, timeout)?;
        if status.success() { Ok(()) } else { Err(HostError::Failed(format!("{program} failed"))) }
    }
}

/// Read a pipe to its end on a thread. It keeps the first `limit` bytes and reports whether there were more. The rest
/// is drained, not kept, so the tool never blocks on a full pipe while the agent decides it is too large.
fn read_in_thread<R: Read + Send + 'static>(pipe: Option<R>, limit: usize) -> thread::JoinHandle<(Vec<u8>, bool)> {
    thread::spawn(move || {
        let mut kept = Vec::new();
        let mut over = false;
        if let Some(mut pipe) = pipe {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let room = limit.saturating_sub(kept.len());
                        if n > room {
                            over = true;
                        }
                        kept.extend_from_slice(&chunk[..room.min(n)]);
                    }
                }
            }
        }
        (kept, over)
    })
}

/// Wait for `child` until `timeout`, killing it when the time is up.
fn wait_with_timeout(child: &mut Child, timeout: Duration) -> Result<ExitStatus, HostError> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(HostError::Timeout);
            }
            Ok(None) => thread::sleep(POLL),
            Err(e) => return Err(HostError::Failed(format!("wait: {e}"))),
        }
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

impl Host for SystemHost {
    fn screenshot(&self, scale: Option<f64>) -> Result<Vec<u8>, HostError> {
        let mut args = Vec::new();
        if let Some(scale) = scale {
            args.push("-s".to_owned());
            args.push(format!("{scale:.6}"));
        }
        args.push("-".to_owned());
        let (ok, png, stderr) = self.capture("grim", &args, SCREENSHOT_TIMEOUT, SCREENSHOT_MAX_BYTES)?;
        if ok { Ok(png) } else { Err(HostError::Failed(format!("grim failed: {stderr}"))) }
    }

    fn windows_text(&self) -> Result<String, HostError> {
        let args = ["-c".to_owned(), "ta".to_owned()];
        let (ok, out, stderr) = self.capture("lswt", &args, TOOL_TIMEOUT, 256 << 10)?;
        if ok { Ok(String::from_utf8_lossy(&out).into_owned()) } else { Err(HostError::Failed(format!("lswt failed: {stderr}"))) }
    }

    fn outputs_text(&self) -> Result<String, HostError> {
        let (ok, out, stderr) = self.capture("wlr-randr", &[], TOOL_TIMEOUT, 256 << 10)?;
        if ok { Ok(String::from_utf8_lossy(&out).into_owned()) } else { Err(HostError::Failed(format!("wlr-randr failed: {stderr}"))) }
    }

    fn set_mode(&self, output: &str, width: u32, height: u32) -> Result<(), HostError> {
        let args = [
            "--output".to_owned(),
            output.to_owned(),
            "--custom-mode".to_owned(),
            format!("{width}x{height}@60"),
        ];
        let (ok, _, stderr) = self.capture("wlr-randr", &args, TOOL_TIMEOUT, 0)?;
        if ok { Ok(()) } else { Err(HostError::Failed(format!("wlr-randr failed: {stderr}"))) }
    }

    fn executable_found(&self, program: &str) -> bool {
        if program.starts_with('/') {
            return is_executable(Path::new(program));
        }
        std::env::var_os("PATH")
            .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| is_executable(&dir.join(program))))
    }

    fn launch(&self, argv: &[String]) -> Result<u32, HostError> {
        let mut cmd = self.command(&argv[0]);
        cmd.args(&argv[1..]).stdin(Stdio::null());
        // Output goes to the apps log, so a crashing app leaves a trace. Without the log it goes nowhere.
        let log = OpenOptions::new().create(true).append(true).open(&self.app_log).ok();
        match log.map(|f| (f.try_clone(), f)) {
            Some((Ok(copy), file)) => {
                cmd.stdout(Stdio::from(file)).stderr(Stdio::from(copy));
            }
            _ => {
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Its own process group, so a signal to the agent's group does not reach the app.
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| HostError::Failed(format!("{}: {e}", argv[0])))?;
        let pid = child.id();
        // Reap the app when it exits, so the agent does not keep zombies.
        thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(pid)
    }

    fn clipboard_enabled(&self) -> bool {
        !self.clipboard_flag.exists()
    }

    fn clipboard_get(&self) -> Result<Vec<u8>, HostError> {
        let args = ["--no-newline".to_owned(), "--type".to_owned(), "text".to_owned()];
        let mut cmd = self.command("wl-paste");
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| HostError::Failed(format!("wl-paste: {e}")))?;
        let out = read_in_thread(child.stdout.take(), CLIPBOARD_MAX_BYTES);
        let err = read_in_thread(child.stderr.take(), STDERR_MAX_BYTES);
        let status = wait_with_timeout(&mut child, CLIPBOARD_TIMEOUT)?;
        let (bytes, over) = out.join().unwrap_or_default();
        if over {
            return Err(HostError::TooLarge);
        }
        if status.success() {
            return Ok(bytes);
        }
        // An empty clipboard is not an error: wl-paste says so on stderr and exits 1.
        let (stderr, _) = err.join().unwrap_or_default();
        let stderr = String::from_utf8_lossy(&stderr).into_owned();
        if stderr.contains("No selection") { Ok(Vec::new()) } else { Err(HostError::Failed(format!("wl-paste failed: {}", stderr.trim()))) }
    }

    fn clipboard_set(&self, text: &[u8]) -> Result<(), HostError> {
        self.feed("wl-copy", &[], text, CLIPBOARD_TIMEOUT)
    }
}

/// A host that answers from memory, for the route tests. It records what it was asked to do.
pub mod fake {
    use super::*;
    use std::sync::Mutex;

    /// What the fake returns and what it recorded.
    #[derive(Debug, Default)]
    pub struct FakeHost {
        pub screenshot_png: Vec<u8>,
        pub screenshot_error: Option<HostError>,
        pub windows: String,
        pub outputs: String,
        pub executables: Vec<String>,
        pub clipboard_off: bool,
        pub clipboard: Mutex<Vec<u8>>,
        pub launched: Mutex<Vec<Vec<String>>>,
        pub modes: Mutex<Vec<(String, u32, u32)>>,
        pub scales: Mutex<Vec<Option<f64>>>,
    }

    impl Host for FakeHost {
        fn screenshot(&self, scale: Option<f64>) -> Result<Vec<u8>, HostError> {
            self.scales.lock().unwrap().push(scale);
            match &self.screenshot_error {
                Some(e) => Err(e.clone()),
                None => Ok(self.screenshot_png.clone()),
            }
        }
        fn windows_text(&self) -> Result<String, HostError> {
            Ok(self.windows.clone())
        }
        fn outputs_text(&self) -> Result<String, HostError> {
            Ok(self.outputs.clone())
        }
        fn set_mode(&self, output: &str, width: u32, height: u32) -> Result<(), HostError> {
            self.modes.lock().unwrap().push((output.to_owned(), width, height));
            Ok(())
        }
        fn executable_found(&self, program: &str) -> bool {
            self.executables.iter().any(|p| p == program)
        }
        fn launch(&self, argv: &[String]) -> Result<u32, HostError> {
            self.launched.lock().unwrap().push(argv.to_vec());
            Ok(4242)
        }
        fn clipboard_enabled(&self) -> bool {
            !self.clipboard_off
        }
        fn clipboard_get(&self) -> Result<Vec<u8>, HostError> {
            Ok(self.clipboard.lock().unwrap().clone())
        }
        fn clipboard_set(&self, text: &[u8]) -> Result<(), HostError> {
            *self.clipboard.lock().unwrap() = text.to_vec();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn a_pipe_keeps_its_limit_and_reports_the_overflow_without_blocking() {
        let (kept, over) = read_in_thread(Some(Cursor::new(vec![7u8; 10])), 4).join().unwrap();
        assert_eq!(kept, vec![7u8; 4]);
        assert!(over);

        let (kept, over) = read_in_thread(Some(Cursor::new(vec![1u8; 4])), 4).join().unwrap();
        assert_eq!(kept.len(), 4);
        assert!(!over, "exactly the limit is not over it");

        let (kept, over) = read_in_thread::<Cursor<Vec<u8>>>(None, 4).join().unwrap();
        assert!(kept.is_empty() && !over);
    }

    #[test]
    fn the_desktop_host_points_at_the_compositor_and_the_flag_file() {
        let host = SystemHost::desktop();
        assert_eq!(host.runtime_dir, PathBuf::from("/run/myvm/wl"));
        assert_eq!(host.display, "wayland-0");
        assert_eq!(host.clipboard_flag, PathBuf::from("/run/myvm/clipboard.off"));
    }
}
