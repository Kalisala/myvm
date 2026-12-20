//! The dock's sound (doc section 5a): whether the desktop has its sound device, and the mute and volume of its default
//! output. Every call runs `pactl` or `test` in the desktop container through the engine's exec API, so it blocks for a
//! moment. The app calls these on its own threads and gets the results through a channel. The commands and the parsing
//! are in `dockerkit::audio`, where they are tested.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use dockerkit::api;
use dockerkit::audio::{self, AudioChange, SinkState};
use dockerkit::terminal::DESKTOP_CONTAINER;

/// How long one `pactl` call may run.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// How many times the first state read is tried, a second apart. The sound server starts a moment after the desktop is
/// ready, so the first read can find no server yet.
const FIRST_READ_TRIES: u32 = 15;

/// What a sound job reports to the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoundEvent {
    /// Whether the desktop container has the sound device. Sent once, when the dock starts.
    Available(bool),
    /// The state read from the desktop, after a read or a change. An error says what went wrong.
    State(Result<SinkState, String>),
}

/// Whether the desktop container has the sound device (`/dev/snd`), which the engine's VM provides when its audio is on.
pub fn has_sound_device(port: u16) -> bool {
    api::exec_capture_env(port, DESKTOP_CONTAINER, &audio::sound_device_check_argv(), &[], None, CALL_TIMEOUT)
        .is_ok_and(|out| out.exit_code == 0)
}

/// Run `argv` through `pactl` in the desktop container and return its standard output.
fn pactl(port: u16, argv: &[String]) -> Result<String, String> {
    let out = api::exec_capture_env(port, DESKTOP_CONTAINER, argv, &audio::pactl_env(), None, CALL_TIMEOUT)?;
    if out.exit_code != 0 {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if stderr.is_empty() { format!("pactl exited with {}", out.exit_code) } else { stderr });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The mute and volume of the desktop's default output.
pub fn read_state(port: u16) -> Result<SinkState, String> {
    let mute = pactl(port, &audio::read_mute_argv())?;
    let volume = pactl(port, &audio::read_volume_argv())?;
    audio::parse_state(&mute, &volume)
}

/// Make `change` in the desktop, then read the state back.
pub fn apply(port: u16, change: AudioChange) -> Result<SinkState, String> {
    pactl(port, &change.argv())?;
    read_state(port)
}

/// Run the start-up check on a thread: whether the sound device is there, and then the first state, retried while the
/// sound server starts. Each result is sent as an event, and `wake` is called after each one so the app repaints.
pub fn spawn_check(port: u16, events: mpsc::Sender<SoundEvent>, wake: impl Fn() + Send + 'static) {
    // A dock that cannot start a thread just has no sound button; the rest of the dock is unaffected.
    let _ = thread::Builder::new().name("myvm-dock-sound".into()).spawn(move || {
        let available = has_sound_device(port);
        let _ = events.send(SoundEvent::Available(available));
        wake();
        if !available {
            return;
        }
        let mut result = read_state(port);
        for _ in 1..FIRST_READ_TRIES {
            if result.is_ok() {
                break;
            }
            thread::sleep(Duration::from_secs(1));
            result = read_state(port);
        }
        let _ = events.send(SoundEvent::State(result));
        wake();
    });
}

/// Run `work` on a thread and send its state as an event. `wake` is called after the event is sent.
pub fn spawn_state_job(
    work: impl FnOnce() -> Result<SinkState, String> + Send + 'static,
    events: mpsc::Sender<SoundEvent>,
    wake: impl FnOnce() + Send + 'static,
) {
    let _ = thread::Builder::new().name("myvm-dock-sound".into()).spawn(move || {
        let _ = events.send(SoundEvent::State(work()));
        wake();
    });
}
