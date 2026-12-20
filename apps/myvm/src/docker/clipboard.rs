//! Clipboard sync between the Windows clipboard and the desktop (doc section 3.8, phase 4b).
//!
//! The decision is `dockerkit::clipboard_sync`, which is pure and tested with a fake clock. This module does the I/O:
//! the Windows clipboard (CF_UNICODETEXT, through Win32, in [`win`]), the desktop agent's `GET` and `POST
//! /clipboard` through `dockerkit::agent::AgentClient`, and the thread that polls both.
//!
//! The thread runs in the VM process, next to the display window (`myvm boot --gui`, `--clipboard-config`). It does
//! nothing unless the display window is visible, the desktop is on and `clipboard_sync` is on. It reads those
//! settings from the engine's `vm.toml` every few seconds, so a change in the manager applies without a reboot.
//!
//! Failures are silent retries. The agent is retried after a short back-off (longer when the agent refuses because
//! the clipboard is off), and the Windows clipboard is retried on the next tick when another app holds it. A log line
//! is written once per change of state, never once per retry, and nothing here panics or waits on the UI thread.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use dockerkit::agent::{self, AgentClient, AgentError};
use dockerkit::clipboard_sync::{Action, ClipboardSync};
use frontend::{DisplayController, DisplayState};
use machine::vm_config::VmDefinition;

/// How often the Windows clipboard is read, and the thread checks its stop flag.
const TICK: Duration = Duration::from_millis(250);
/// How often the desktop's clipboard is polled while the agent answers.
const GUEST_POLL: Duration = Duration::from_secs(1);
/// How often `vm.toml` is read again for the settings.
const SETTINGS_CHECK: Duration = Duration::from_secs(2);
/// The pause after an agent failure before the next call.
const RETRY_BACKOFF: Duration = Duration::from_secs(2);
/// The pause when the agent refuses because the clipboard is off (403): nothing changes until the user acts.
const OFF_BACKOFF: Duration = Duration::from_secs(5);

/// The thread that keeps the clipboards in step. Dropping it asks the thread to stop. It does not wait for the
/// thread, so a call in flight does not hold up the window's exit.
pub struct ClipboardBridge {
    stop: Arc<AtomicBool>,
}

impl ClipboardBridge {
    /// Start the `myvm-clipboard` thread. `config` is the engine's `vm.toml`; `display` says when the window is shown.
    pub fn start(config: PathBuf, display: DisplayController) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        // The handle is dropped: the thread is detached, and the stop flag is what ends it.
        let _detached = thread::Builder::new()
            .name("myvm-clipboard".into())
            .spawn(move || run(&config, &display, &thread_stop))?;
        Ok(Self { stop })
    }
}

impl Drop for ClipboardBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// The engine's settings the bridge needs, read from `vm.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Settings {
    api_port: u16,
    agent_port: u16,
    desktop: bool,
    clipboard_sync: bool,
}

/// The settings from `vm.toml`, or `None` when the file cannot be read or the engine has no agent port (0 is off).
fn read_settings(config: &Path) -> Option<Settings> {
    let def = VmDefinition::load(config).ok()?;
    let docker = def.docker?;
    if docker.agent_port == 0 {
        return None;
    }
    Some(Settings {
        api_port: docker.api_port,
        agent_port: docker.agent_port,
        desktop: docker.desktop,
        clipboard_sync: docker.clipboard_sync,
    })
}

fn run(config: &Path, display: &DisplayController, stop: &AtomicBool) {
    let started = Instant::now();
    let mut sync = ClipboardSync::new(false);
    let mut settings: Option<Settings> = None;
    let mut settings_read: Option<Instant> = None;
    let mut link = Link::default();
    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if settings_read.is_none_or(|at| now.duration_since(at) >= SETTINGS_CHECK) {
            settings = read_settings(config);
            settings_read = Some(now);
        }
        let visible = matches!(display.state(), DisplayState::Visible { .. });
        match settings {
            Some(settings) if visible && settings.desktop && settings.clipboard_sync => {
                // Starting from a fresh baseline each time sync turns on: what the two sides hold then is not sent.
                sync.set_enabled(true);
                tick(&mut sync, &mut link, settings, started.elapsed(), now);
            }
            _ => {
                sync.set_enabled(false);
                link.disconnect();
            }
        }
        thread::sleep(TICK);
    }
}

/// One pass: read the Windows clipboard, and poll the desktop when it is due.
fn tick(sync: &mut ClipboardSync, link: &mut Link, settings: Settings, since_start: Duration, now: Instant) {
    let sequence = win::sequence();
    let read = match &link.host_read {
        Some((seen, text)) if sequence != 0 && *seen == sequence => Ok(text.clone()),
        _ => win::read_text().inspect(|text| link.host_read = Some((sequence, text.clone()))),
    };
    match read {
        Ok(text) => {
            if link.host_note.ok() {
                log::info!("clipboard sync: the Windows clipboard works again");
            }
            let action = sync.host_text(since_start, text.as_deref());
            link.apply(action, settings, now);
        }
        // Another app holds the clipboard: nothing was read, so nothing changed. The next tick tries again.
        Err(e) => {
            let problem = format!("the Windows clipboard is busy ({e}); retrying");
            if link.host_note.problem(problem.clone()) {
                log::info!("clipboard sync: {problem}");
            }
        }
    }
    if link.guest_due(now) {
        link.poll_guest(sync, settings, since_start, now);
    }
}

/// The desktop side of the bridge: the agent client, when it is connected, its back-off, and what was last logged.
#[derive(Default)]
struct Link {
    agent: Option<AgentClient>,
    backoff_until: Option<Instant>,
    last_poll: Option<Instant>,
    agent_note: Note,
    host_note: Note,
    /// The Windows clipboard's text as last read, with the sequence number it had. While the number is the same the
    /// clipboard has not changed, and the next tick does not open it.
    host_read: Option<(u32, Option<String>)>,
}

impl Link {
    fn disconnect(&mut self) {
        self.agent = None;
        self.backoff_until = None;
        self.last_poll = None;
        self.host_read = None;
    }

    fn guest_due(&self, now: Instant) -> bool {
        self.last_poll.is_none_or(|at| now.duration_since(at) >= GUEST_POLL)
    }

    /// A connected client, reading the token from the desktop when there is none. `None` during a back-off or when the
    /// token cannot be read (the failure is noted and backed off).
    fn client(&mut self, settings: Settings, now: Instant) -> Option<AgentClient> {
        if self.backoff_until.is_some_and(|until| now < until) {
            return None;
        }
        if let Some(client) = &self.agent {
            return Some(client.clone());
        }
        match agent::fetch_token(settings.api_port) {
            Ok(token) => {
                let client = AgentClient::new(settings.agent_port, token);
                self.agent = Some(client.clone());
                Some(client)
            }
            Err(e) => {
                self.agent_failed(&e, now);
                None
            }
        }
    }

    fn agent_failed(&mut self, error: &AgentError, now: Instant) {
        self.backoff_until = Some(now + backoff_for(error));
        if token_is_stale(error) {
            self.agent = None;
        }
        if self.agent_note.problem(describe(error)) {
            log::info!("clipboard sync: {}", describe(error));
        }
    }

    fn agent_worked(&mut self) {
        self.backoff_until = None;
        if self.agent_note.ok() {
            log::info!("clipboard sync: working again");
        }
    }

    /// Carry out an action. A push that cannot reach the agent is dropped here, and the same action is returned again on
    /// the next reading, so it is tried again without any state of its own.
    fn apply(&mut self, action: Action, settings: Settings, now: Instant) {
        match action {
            Action::Nothing => {}
            Action::PushToGuest(text) => {
                let Some(client) = self.client(settings, now) else { return };
                match client.clipboard_set(&text) {
                    Ok(()) => self.agent_worked(),
                    Err(e) => self.agent_failed(&e, now),
                }
            }
            Action::PullToHost(text) => match win::write_text(&text) {
                Ok(()) => {
                    if self.host_note.ok() {
                        log::info!("clipboard sync: the Windows clipboard works again");
                    }
                }
                Err(e) => {
                    if self.host_note.problem(format!("the Windows clipboard could not be written ({e}); retrying")) {
                        log::info!("clipboard sync: the Windows clipboard could not be written ({e}); retrying");
                    }
                }
            },
        }
    }

    fn poll_guest(&mut self, sync: &mut ClipboardSync, settings: Settings, since_start: Duration, now: Instant) {
        // Marked as polled before the call, so a slow or failed call does not turn into a tight retry loop.
        self.last_poll = Some(now);
        let Some(client) = self.client(settings, now) else { return };
        match client.clipboard_get() {
            Ok(text) => {
                self.agent_worked();
                let action = sync.guest_text(since_start, Some(&text));
                self.apply(action, settings, now);
            }
            Err(e) => self.agent_failed(&e, now),
        }
    }
}

/// How long to wait after `error` before the next call to the agent.
fn backoff_for(error: &AgentError) -> Duration {
    match error {
        AgentError::Disabled => OFF_BACKOFF,
        _ => RETRY_BACKOFF,
    }
}

/// Whether `error` means the token or the agent is gone, so the token must be read again.
fn token_is_stale(error: &AgentError) -> bool {
    matches!(error, AgentError::NotRunning | AgentError::Unauthorized)
}

/// The one-line reason for an agent failure, as it is logged.
fn describe(error: &AgentError) -> String {
    match error {
        AgentError::Disabled => "the desktop's clipboard is off (clipboard.off is set); sync is paused".to_owned(),
        other => other.to_string(),
    }
}

/// The last problem logged for one side. [`Note::problem`] says whether a new problem began, so the caller logs once
/// per change of state and not once per retry.
#[derive(Default)]
struct Note {
    problem: Option<String>,
}

impl Note {
    /// Record `text` as the current problem. `true` when it is new (not the problem already recorded).
    fn problem(&mut self, text: String) -> bool {
        if self.problem.as_deref() == Some(text.as_str()) {
            return false;
        }
        self.problem = Some(text);
        true
    }

    /// Clear the problem. `true` when there was one, so the caller can log that it recovered.
    fn ok(&mut self) -> bool {
        self.problem.take().is_some()
    }
}

/// The text in a UTF-16 clipboard buffer, without its terminating NUL. `None` for an invalid buffer (a lone surrogate),
/// which is treated as no text.
pub fn utf16_to_text(units: &[u16]) -> Option<String> {
    String::from_utf16(units).ok()
}

/// The UTF-16 buffer for a clipboard write: the text with a terminating NUL, as CF_UNICODETEXT wants.
pub fn text_to_utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
mod win {
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
        OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    use super::{text_to_utf16, utf16_to_text};

    /// The clipboard format for text, as the API takes it.
    const FORMAT: u32 = CF_UNICODETEXT.0 as u32;

    /// The clipboard's change counter: it moves whenever any app changes the clipboard. 0 means it cannot be read.
    pub fn sequence() -> u32 {
        // SAFETY: a plain query with no arguments.
        unsafe { GetClipboardSequenceNumber() }
    }

    /// The Windows clipboard's text. `Ok(None)` when it holds no text. `Err` when another app holds the clipboard or a
    /// call failed; nothing was read in that case.
    pub fn read_text() -> Result<Option<String>, String> {
        // SAFETY: the checks are plain queries. The clipboard is opened for this read only and closed on every path.
        if unsafe { IsClipboardFormatAvailable(FORMAT) }.is_err() {
            return Ok(None);
        }
        unsafe { OpenClipboard(None) }.map_err(|e| format!("OpenClipboard: {e}"))?;
        let text = read_open();
        // SAFETY: the clipboard was opened above by this thread.
        let _ = unsafe { CloseClipboard() };
        text
    }

    /// Reads the text while the clipboard is open. The buffer is locked only for the copy.
    fn read_open() -> Result<Option<String>, String> {
        // SAFETY: the handle comes from GetClipboardData while the clipboard is open. It is locked, read within its size
        // and unlocked before returning. The clipboard owns the memory, so it is not freed here.
        unsafe {
            let handle = GetClipboardData(FORMAT).map_err(|e| format!("GetClipboardData: {e}"))?;
            if handle.0.is_null() {
                return Ok(None);
            }
            let memory = HGLOBAL(handle.0);
            let bytes = GlobalSize(memory);
            let ptr = GlobalLock(memory) as *const u16;
            if ptr.is_null() {
                return Err("GlobalLock failed".to_owned());
            }
            let capacity = bytes / std::mem::size_of::<u16>();
            let mut len = 0;
            while len < capacity && *ptr.add(len) != 0 {
                len += 1;
            }
            let text = utf16_to_text(std::slice::from_raw_parts(ptr, len));
            let _ = GlobalUnlock(memory);
            Ok(text)
        }
    }

    /// Replace the Windows clipboard's text. `Err` when another app holds the clipboard; the caller retries.
    pub fn write_text(text: &str) -> Result<(), String> {
        let units = text_to_utf16(text);
        // SAFETY: the memory is allocated, filled within its size and unlocked before it is handed to the clipboard. On
        // every failure after the allocation it is freed here, and once SetClipboardData succeeds the clipboard owns it.
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, units.len() * std::mem::size_of::<u16>())
                .map_err(|e| format!("GlobalAlloc: {e}"))?;
            let ptr = GlobalLock(memory) as *mut u16;
            if ptr.is_null() {
                let _ = GlobalFree(Some(memory));
                return Err("GlobalLock failed".to_owned());
            }
            std::ptr::copy_nonoverlapping(units.as_ptr(), ptr, units.len());
            let _ = GlobalUnlock(memory);
            if let Err(e) = OpenClipboard(None) {
                let _ = GlobalFree(Some(memory));
                return Err(format!("OpenClipboard: {e}"));
            }
            let set = EmptyClipboard().and_then(|()| SetClipboardData(FORMAT, Some(HANDLE(memory.0))).map(|_| ()));
            let _ = CloseClipboard();
            if let Err(e) = set {
                let _ = GlobalFree(Some(memory));
                return Err(format!("SetClipboardData: {e}"));
            }
            Ok(())
        }
    }
}

#[cfg(not(windows))]
mod win {
    pub fn sequence() -> u32 {
        0
    }

    pub fn read_text() -> Result<Option<String>, String> {
        Err("the Windows clipboard is only available on Windows".to_owned())
    }

    pub fn write_text(_text: &str) -> Result<(), String> {
        Err("the Windows clipboard is only available on Windows".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use machine::vm_config::{DockerSettings, GuestPreset};

    #[test]
    fn utf16_round_trips_text_with_a_terminating_nul() {
        let text = "中文 剪貼簿 🙂";
        let buffer = text_to_utf16(text);
        assert_eq!(buffer.last(), Some(&0), "the buffer ends with a NUL");
        assert_eq!(utf16_to_text(&buffer[..buffer.len() - 1]).as_deref(), Some(text));
    }

    #[test]
    fn an_invalid_utf16_buffer_is_no_text() {
        assert_eq!(utf16_to_text(&[0xD800]), None, "a lone high surrogate");
        assert_eq!(utf16_to_text(&[]).as_deref(), Some(""));
    }

    #[test]
    fn agent_errors_map_to_back_offs_and_token_reads() {
        assert_eq!(backoff_for(&AgentError::Disabled), OFF_BACKOFF);
        assert_eq!(backoff_for(&AgentError::Timeout), RETRY_BACKOFF);
        assert_eq!(backoff_for(&AgentError::NotRunning), RETRY_BACKOFF);
        assert!(token_is_stale(&AgentError::NotRunning));
        assert!(token_is_stale(&AgentError::Unauthorized));
        assert!(!token_is_stale(&AgentError::Disabled), "a clipboard that is off keeps its token");
        assert!(!token_is_stale(&AgentError::Timeout));
    }

    #[test]
    fn the_clipboard_off_reason_names_the_flag() {
        assert!(describe(&AgentError::Disabled).contains("clipboard.off"));
    }

    #[test]
    fn a_note_reports_only_a_change_of_state() {
        let mut note = Note::default();
        assert!(note.problem("agent down".to_owned()), "a new problem is logged");
        assert!(!note.problem("agent down".to_owned()), "the same problem is not logged again");
        assert!(note.problem("agent refused".to_owned()), "a different problem is logged");
        assert!(note.ok(), "recovery is logged once");
        assert!(!note.ok(), "a second recovery says nothing");
    }

    #[test]
    fn a_settings_read_needs_a_docker_table_with_an_agent_port() {
        let dir = std::env::temp_dir().join(format!("myvm-clipboard-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("vm.toml");

        let mut def = VmDefinition::for_preset("d", GuestPreset::Linux, PathBuf::from("fw"));
        assert_eq!(read_settings(&path), None, "a file that does not exist");
        def.save(&path).unwrap();
        assert_eq!(read_settings(&path), None, "an engine without a [docker] table has no desktop");

        def.docker = Some(DockerSettings { desktop: true, ..DockerSettings::default() });
        def.save(&path).unwrap();
        assert_eq!(
            read_settings(&path),
            Some(Settings { api_port: 2375, agent_port: 7410, desktop: true, clipboard_sync: true })
        );

        def.docker = Some(DockerSettings { agent_port: 0, clipboard_sync: false, ..DockerSettings::default() });
        def.save(&path).unwrap();
        assert_eq!(read_settings(&path), None, "agent_port 0 turns the agent, and so the sync, off");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
