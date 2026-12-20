//! The dock's reads of the desktop (phase 4c, part 2): the open windows and a picture of the desktop, from the
//! desktop agent. Each read runs on its own thread, so the window never waits for it, and its result comes back on a
//! channel that the app polls.
//!
//! The agent's token. The entry script writes it to `/run/myvm/agent.token` in the desktop, which is the run volume
//! the dock sees at `/tmp/myvm-desktop`. The file is root-only (mode 600), and the dock runs as uid 1000, so the dock
//! cannot read it there. It asks the engine instead: `docker exec` as root in the desktop container, which is what
//! `myvm docker agent` does on the host (`dockerkit::agent::fetch_token`). The dock already talks to that engine, so
//! this adds no access. The token is kept until a call says it is wrong.

use std::sync::mpsc;
use std::thread;

use dockerkit::agent::{self, AgentClient};
use dockerkit::desktop_view_state::{Reading, THUMBNAIL_WIDTH, ViewError, WindowRow};
use eframe::egui;

/// One finished read: what it found, and the token to keep for the next one (`None` when it must be read again).
pub struct Outcome {
    pub reading: Reading,
    pub token: Option<String>,
}

/// Start one read on a worker thread. The result is sent on `tx`, and the window is woken to take it. An error from
/// starting the thread is returned, and nothing is sent.
pub fn spawn_read(
    ctx: egui::Context,
    tx: mpsc::Sender<Outcome>,
    engine_port: u16,
    agent_port: u16,
    token: Option<String>,
) -> Result<(), String> {
    thread::Builder::new()
        .name("myvm-dock-desktop".into())
        .spawn(move || {
            let outcome = read(engine_port, agent_port, token);
            // The app may have closed; the result is then dropped.
            let _ = tx.send(outcome);
            ctx.request_repaint();
        })
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// One read: the token (fetched when there is none), the window list and the picture. Blocks for the agent's calls.
pub fn read(engine_port: u16, agent_port: u16, token: Option<String>) -> Outcome {
    let token = match token {
        Some(token) => token,
        None => match agent::fetch_token(engine_port) {
            Ok(token) => token,
            Err(error) => {
                let error = ViewError::from(&error);
                return Outcome { reading: Reading { windows: Err(error), thumbnail: Err(error) }, token: None };
            }
        },
    };
    let client = AgentClient::new(agent_port, token.clone());
    let windows = client
        .windows()
        .map(|list| list.into_iter().map(WindowRow::from).collect())
        .map_err(|e| ViewError::from(&e));
    let thumbnail = client.screenshot_scaled(Some(THUMBNAIL_WIDTH)).map_err(|e| ViewError::from(&e));
    let wrong_token = [windows.as_ref().err(), thumbnail.as_ref().err()]
        .into_iter()
        .flatten()
        .any(|error| error.forgets_token());
    Outcome { reading: Reading { windows, thumbnail }, token: (!wrong_token).then_some(token) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A port nothing listens on: the engine (and the agent) are "not running" there.
    const CLOSED: u16 = 1;

    #[test]
    fn with_no_engine_the_read_fails_plainly_and_keeps_no_token() {
        // The dock runs inside the engine, so an unreachable engine is not the usual case. It is an error the popover
        // words as an unexpected answer, and the token is not kept.
        let outcome = read(CLOSED, CLOSED, None);
        assert_eq!(outcome.reading.windows, Err(ViewError::Other));
        assert_eq!(outcome.reading.thumbnail, Err(ViewError::Other));
        assert_eq!(outcome.token, None);
    }

    #[test]
    fn a_token_that_the_agent_refuses_is_dropped_so_the_next_read_fetches_it_again() {
        // With a token but no agent, the calls fail as not running, and that means the token must be read again.
        let outcome = read(CLOSED, CLOSED, Some("00ff".to_owned()));
        assert_eq!(outcome.reading.windows, Err(ViewError::NotRunning));
        assert_eq!(outcome.token, None);
    }
}
