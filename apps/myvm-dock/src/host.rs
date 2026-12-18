//! The two platform actions the shared UI asks of the dock: open a link, and open a terminal in a container.
//!
//! A terminal is the desktop's own (`foot` in the desktop container, see `dockerkit::terminal`), so it needs
//! only the engine's port. `main` sets the port once, before the window opens.

use std::io;
use std::process::{Child, Command};
use std::sync::OnceLock;
use std::thread;

use dockerkit::terminal;

/// The engine's API port, set once by `main`.
static ENGINE_PORT: OnceLock<u16> = OnceLock::new();

/// Remember the engine port for [`open_shell`]. The first call wins.
pub fn set_engine_port(port: u16) {
    let _ = ENGINE_PORT.set(port);
}

/// Open `url` in a browser: `firefox`, else `xdg-open`. Failure is ignored, as the UI has no better
/// answer for it. The dock image has neither program yet (see the open items in the report).
pub fn open_url(url: &str) {
    for program in ["firefox", "xdg-open"] {
        if let Ok(child) = Command::new(program).arg(url).spawn() {
            reap(child);
            return;
        }
    }
}

/// Wait for a child on a thread of its own, so an opened browser does not stay a zombie for the dock's life.
fn reap(mut child: Child) {
    thread::spawn(move || {
        let _ = child.wait();
    });
}

/// Open a terminal in `container` running `cmd` (or its shell), on the desktop. `engine` and `title` are
/// not needed: the dock has one engine, and the desktop's terminal has no title bar of its own.
pub fn open_shell(_engine: &str, container: &str, cmd: Option<&[String]>, _title: &str) -> io::Result<()> {
    let port = ENGINE_PORT.get().copied().ok_or_else(|| io::Error::other("the engine port is not set"))?;
    terminal::open_terminal_with(port, container, cmd).map_err(io::Error::other)
}
