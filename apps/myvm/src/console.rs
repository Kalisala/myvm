//! Interactive COM1 console support: QEMU-style `Ctrl-A` escape filter,
//! Windows VT raw-mode console guard, and background stdin forwarder.

use std::io::{self, Read};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread;

use devices::Serial16550;
use machine::pc::{StopHandle, StopReason};

const CTRL_A: u8 = 0x01;
pub const INTERACTIVE_HINT: &str = "COM1 interactive mode (Ctrl-A x to quit, Ctrl-A h for help)";
const HELP_TEXT: &str = "console keys: Ctrl-A x quit, Ctrl-A a send Ctrl-A, Ctrl-A h help";

/// Action produced by [`EscapeFilter::step`] for a single input byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    Forward(u8),
    Help,
    Quit,
}

/// Summary of feeding a byte slice through [`EscapeFilter::feed`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FilterOutcome {
    pub help: bool,
    pub quit: bool,
}

/// QEMU-style `Ctrl-A` (`0x01`) escape state machine.
#[derive(Debug, Default)]
pub struct EscapeFilter {
    prefix: bool,
}

impl EscapeFilter {
    /// Process one input byte and return the action to take.
    pub fn step(&mut self, byte: u8) -> Action {
        if self.prefix {
            self.prefix = false;
            match byte {
                b'x' | b'X' => Action::Quit,
                b'a' | b'A' | CTRL_A => Action::Forward(CTRL_A),
                b'h' | b'?' => Action::Help,
                _ => Action::None,
            }
        } else if byte == CTRL_A {
            self.prefix = true;
            Action::None
        } else {
            Action::Forward(byte)
        }
    }

    /// Filter a chunk of input bytes, appending forwarded bytes to `out` and
    /// stopping immediately if `Ctrl-A x` requests quit.
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> FilterOutcome {
        let mut outcome = FilterOutcome::default();
        for &b in bytes {
            match self.step(b) {
                Action::None => {}
                Action::Forward(v) => out.push(v),
                Action::Help => outcome.help = true,
                Action::Quit => {
                    outcome.quit = true;
                    break;
                }
            }
        }
        outcome
    }
}

/// RAII guard that enables raw VT console input and VT output processing on
/// Windows console handles, restoring original modes on drop. Leaves
/// non-console (piped/redirected) handles untouched.
#[cfg(windows)]
pub struct ConsoleRawGuard {
    stdin: Option<(windows::Win32::Foundation::HANDLE, windows::Win32::System::Console::CONSOLE_MODE)>,
    stdout: Option<(windows::Win32::Foundation::HANDLE, windows::Win32::System::Console::CONSOLE_MODE)>,
}

#[cfg(windows)]
impl ConsoleRawGuard {
    /// Configure stdin/stdout console modes when attached to a Windows console.
    pub fn new() -> Self {
        use windows::Win32::System::Console::{
            CONSOLE_MODE, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
            ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode,
            GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
        };

        let mut stdin = None;
        if let Ok(handle) = unsafe { GetStdHandle(STD_INPUT_HANDLE) }
            && !handle.is_invalid()
        {
            let mut orig = CONSOLE_MODE(0);
            if unsafe { GetConsoleMode(handle, &mut orig) }.is_ok() {
                let raw = (orig & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                    | ENABLE_VIRTUAL_TERMINAL_INPUT;
                if unsafe { SetConsoleMode(handle, raw) }.is_ok() {
                    stdin = Some((handle, orig));
                }
            }
        }

        let mut stdout = None;
        if let Ok(handle) = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) }
            && !handle.is_invalid()
        {
            let mut orig = CONSOLE_MODE(0);
            if unsafe { GetConsoleMode(handle, &mut orig) }.is_ok() {
                let vt = orig | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
                if unsafe { SetConsoleMode(handle, vt) }.is_ok() {
                    stdout = Some((handle, orig));
                }
            }
        }

        Self { stdin, stdout }
    }

    /// True if stdin is a Windows console currently in raw VT mode.
    pub fn stdin_is_console(&self) -> bool {
        self.stdin.is_some()
    }
}

#[cfg(windows)]
impl Drop for ConsoleRawGuard {
    fn drop(&mut self) {
        use windows::Win32::System::Console::SetConsoleMode;
        if let Some((handle, orig)) = self.stdin {
            let _ = unsafe { SetConsoleMode(handle, orig) };
        }
        if let Some((handle, orig)) = self.stdout {
            let _ = unsafe { SetConsoleMode(handle, orig) };
        }
    }
}

#[cfg(not(windows))]
pub struct ConsoleRawGuard;

#[cfg(not(windows))]
impl ConsoleRawGuard {
    pub fn new() -> Self {
        Self
    }

    pub fn stdin_is_console(&self) -> bool {
        false
    }
}

struct ActiveTarget {
    uart: Weak<Serial16550>,
    stop: StopHandle,
}

/// Forwards host stdin to the active guest COM1 UART on a background thread.
/// Dropping clears the active target and restores console modes without
/// blocking on a pending console read.
pub struct StdinForwarder {
    target: Arc<Mutex<Option<ActiveTarget>>>,
    _raw_guard: ConsoleRawGuard,
}

impl StdinForwarder {
    /// Start the stdin reader thread, owning `raw_guard` for its lifetime.
    pub fn spawn(raw_guard: ConsoleRawGuard) -> Self {
        let raw_console_stdin = raw_guard.stdin_is_console();
        let target: Arc<Mutex<Option<ActiveTarget>>> = Arc::new(Mutex::new(None));
        let thread_target = Arc::clone(&target);
        thread::Builder::new()
            .name("myvm-stdin".to_owned())
            .spawn(move || reader_loop(raw_console_stdin, thread_target))
            .expect("spawn stdin forwarder thread");
        Self { target, _raw_guard: raw_guard }
    }

    /// Bind the forwarder to a running machine's UART and stop handle.
    pub fn set_target(&self, uart: Weak<Serial16550>, stop: StopHandle) {
        *self.target.lock().unwrap_or_else(PoisonError::into_inner) = Some(ActiveTarget { uart, stop });
    }

    /// Detach the current target (e.g. between guest resets or after exit).
    pub fn clear_target(&self) {
        *self.target.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

impl Drop for StdinForwarder {
    fn drop(&mut self) {
        self.clear_target();
    }
}

fn reader_loop(raw_console_stdin: bool, target: Arc<Mutex<Option<ActiveTarget>>>) {
    let mut filter = EscapeFilter::default();
    let mut buf = [0u8; 256];
    let mut out = Vec::with_capacity(256);

    loop {
        let n = match read_stdin_chunk(raw_console_stdin, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        out.clear();
        let outcome = filter.feed(&buf[..n], &mut out);
        if outcome.help {
            eprintln!("\r\n{HELP_TEXT}");
        }
        let guard = target.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = guard.as_ref() {
            if !out.is_empty()
                && let Some(uart) = active.uart.upgrade()
            {
                uart.push_rx(&out);
            }
            if outcome.quit {
                active.stop.request(StopReason::Requested);
                break;
            }
        } else if outcome.quit {
            break;
        }
    }
}

#[cfg(windows)]
fn read_stdin_chunk(raw_console_stdin: bool, buf: &mut [u8]) -> io::Result<usize> {
    if !raw_console_stdin {
        return io::stdin().read(buf);
    }
    use windows::Win32::Storage::FileSystem::ReadFile;
    use windows::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE};

    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) }.map_err(io::Error::other)?;
    let mut read = 0u32;
    unsafe { ReadFile(handle, Some(buf), Some(&mut read), None) }.map_err(io::Error::other)?;
    Ok(read as usize)
}

#[cfg(not(windows))]
fn read_stdin_chunk(_raw_console_stdin: bool, buf: &mut [u8]) -> io::Result<usize> {
    io::stdin().read(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_bytes_and_vt_sequences_pass_through() {
        let mut f = EscapeFilter::default();
        let mut out = Vec::new();
        let input = b"hello\r\x1b[A\x1b[B\x1b\x03";
        let outcome = f.feed(input, &mut out);
        assert_eq!(outcome, FilterOutcome { help: false, quit: false });
        assert_eq!(out, input);
    }

    #[test]
    fn ctrl_a_x_requests_quit_case_insensitively() {
        for key in *b"xX" {
            let mut f = EscapeFilter::default();
            let mut out = Vec::new();
            let outcome = f.feed(&[b'a', CTRL_A, key, b'b'], &mut out);
            assert_eq!(outcome, FilterOutcome { help: false, quit: true });
            assert_eq!(out, b"a", "bytes after quit are not forwarded");
        }
    }

    #[test]
    fn ctrl_a_a_or_double_ctrl_a_forwards_literal_ctrl_a() {
        for second in [b'a', b'A', CTRL_A] {
            let mut f = EscapeFilter::default();
            let mut out = Vec::new();
            let outcome = f.feed(&[CTRL_A, second, b'z'], &mut out);
            assert_eq!(outcome, FilterOutcome { help: false, quit: false });
            assert_eq!(out, [CTRL_A, b'z']);
        }
    }

    #[test]
    fn ctrl_a_help_sets_help_and_continues() {
        for key in *b"h?" {
            let mut f = EscapeFilter::default();
            let mut out = Vec::new();
            let outcome = f.feed(&[b'x', CTRL_A, key, b'y'], &mut out);
            assert_eq!(outcome, FilterOutcome { help: true, quit: false });
            assert_eq!(out, b"xy");
        }
    }

    #[test]
    fn unknown_escape_byte_is_ignored_without_stray_output() {
        let mut f = EscapeFilter::default();
        let mut out = Vec::new();
        let outcome = f.feed(&[b'1', CTRL_A, b'z', b'2'], &mut out);
        assert_eq!(outcome, FilterOutcome { help: false, quit: false });
        assert_eq!(out, b"12");
    }

    #[test]
    fn escape_sequence_split_across_chunks_works() {
        let mut f = EscapeFilter::default();
        let mut out = Vec::new();

        assert_eq!(f.feed(&[b'h', CTRL_A], &mut out), FilterOutcome::default());
        assert_eq!(out, b"h");

        out.clear();
        assert_eq!(f.feed(&[b'a', CTRL_A], &mut out), FilterOutcome::default());
        assert_eq!(out, [CTRL_A]);

        out.clear();
        assert_eq!(f.feed(b"x", &mut out), FilterOutcome { help: false, quit: true });
        assert!(out.is_empty());
    }
}
