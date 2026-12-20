//! The two platform actions the shared UI asks of the dock: open a link, and open a terminal in a container.
//!
//! Both go through the engine, which the dock reaches on the loopback. A terminal is the desktop's own (`foot` in
//! the desktop container, see `dockerkit::terminal`). A link opens in Firefox, the desktop app container that runs
//! the browser (see `dockerkit::open_link`): `docker exec -d <firefox> firefox <url>`. `main` sets the port once,
//! before the window opens.

use std::io;
use std::sync::OnceLock;
use std::thread;

use dockerkit::api;
use dockerkit::open_link::{self, OpenPlan};
use dockerkit::terminal;

/// The engine's API port, set once by `main`.
static ENGINE_PORT: OnceLock<u16> = OnceLock::new();

/// Remember the engine port for [`open_shell`] and [`open_url`]. The first call wins.
pub fn set_engine_port(port: u16) {
    let _ = ENGINE_PORT.set(port);
}

/// Open `url` in Firefox for a caller that has no window to report to: the shared UI, after a finished run that
/// has a link. The engine call runs on a thread of its own, so the UI does not wait for it. A failure is written to
/// the dock's log; the dock's own "Open" button shows its failures (see `app.rs`).
pub fn open_url(url: &str) {
    let Some(port) = ENGINE_PORT.get().copied() else { return };
    let url = url.to_owned();
    let _ = thread::Builder::new().name("myvm-dock-link".into()).spawn(move || {
        if let Err(error) = open_in_firefox(port, &url) {
            eprintln!("myvm-dock: {error}");
        }
    });
}

/// Start Firefox on `url` in the desktop app container, with a fresh list of the engine's containers. The link is
/// checked first (`dockerkit::open_link`), so only a web link reaches the exec, as one argument with no shell.
fn open_in_firefox(port: u16, url: &str) -> Result<(), String> {
    let containers = api::all_containers(port)?;
    match open_link::plan_open(url, &containers) {
        OpenPlan::Run { container, argv } => api::exec_start_detached(port, &container, &argv, &[]).map(|_| ()),
        OpenPlan::NoBrowser => Err(format!("no running Firefox app to open {url}")),
        OpenPlan::Refused(problem) => Err(format!("refused to open {url}: {problem:?}")),
    }
}

/// Open a terminal in `container` running `cmd` (or its shell), on the desktop. `engine` and `title` are
/// not needed: the dock has one engine, and the desktop's terminal has no title bar of its own.
pub fn open_shell(_engine: &str, container: &str, cmd: Option<&[String]>, _title: &str) -> io::Result<()> {
    let port = ENGINE_PORT.get().copied().ok_or_else(|| io::Error::other("the engine port is not set"))?;
    terminal::open_terminal_with(port, container, cmd).map_err(io::Error::other)
}
