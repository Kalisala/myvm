//! `myvm-agent`: the host's control channel into the desktop container (doc section 3.8, phase 4a).
//!
//! It runs inside `myvm-desktop` (Alpine, host networking, the Wayland socket under `/run/myvm/wl`) and answers
//! a few HTTP endpoints: a screenshot, the window list, launching an app, the clipboard, and the output mode.
//! Everything except `GET /health` needs the bearer token that the desktop's entrypoint writes to
//! [`TOKEN_PATH`].
//!
//! - [`http`] reads requests and writes responses, with the limits of the design (8 KiB head, 1 MiB body,
//!   5 s per request, close after each reply).
//! - [`routes`] maps requests to endpoints and holds the authorization and the validation.
//! - [`host`] is the only place that spawns processes (`grim`, `lswt`, `wlr-randr`, `wl-paste`, `wl-copy`), behind
//!   a trait, so the routes are tested with a fake.
//! - [`parse`] reads the tools' output and the request bodies. It is pure and tested on sample text.
//! - [`server`] accepts connections, one thread each, at most [`server::MAX_CONNECTIONS`] at a time.

pub mod host;
pub mod http;
pub mod parse;
pub mod routes;
pub mod server;

pub use routes::{App, VERSION};

/// The port the agent listens on inside the guest, unless `MYVM_AGENT_PORT` says otherwise. The host forwards the
/// same port from `127.0.0.1` (`[docker] agent_port` in vm.toml).
pub const DEFAULT_PORT: u16 = 7410;
/// The address the agent binds. It is `0.0.0.0`, not loopback: the host's port forward connects to the guest's own
/// address, which a loopback listener would refuse. The bearer token guards every endpoint but `/health`.
pub const LISTEN_HOST: &str = "0.0.0.0";
/// Where the desktop's entrypoint writes the bearer token (mode 600) before it starts the agent.
pub const TOKEN_PATH: &str = "/run/myvm/agent.token";
