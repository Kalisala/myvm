//! A 9P2000.L file server that exports one host directory.
//!
//! The server speaks the 9P2000.L dialect (the one the Linux `v9fs` client uses
//! with `version=9p2000.L`) over any `Read + Write` stream. [`serve`] runs it on
//! a TCP listener restricted to loopback peers, so the guest can mount the share
//! with `trans=tcp`.
//!
//! Confinement is the security boundary: every host path is rebuilt from the
//! canonical root plus validated components, and links (symlinks, and on Windows
//! any reparse point) are refused at every depth. See `docs/phase5b1-results.md`
//! for the supported operations and limits.

#![forbid(unsafe_code)]

mod errno;
mod names;
mod session;
mod tree;
mod wire;

use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use crate::session::Session;
use crate::wire::Fail;

/// Default upper bound on the negotiated message size (1 MiB).
pub const DEFAULT_MAX_MSIZE: u32 = 1024 * 1024;

/// Maximum concurrent connections served by [`serve`].
const MAX_CONNECTIONS: usize = 4;

/// How often [`serve`] wakes to check its stop flag while idle.
const ACCEPT_POLL: Duration = Duration::from_secs(1);

/// Export settings for one share.
#[derive(Clone)]
pub struct Config {
    /// Host directory to export. Must exist.
    pub root: PathBuf,
    /// Shared secret the client must present as `aname` in `Tattach`.
    /// Must not be empty.
    pub token: String,
    /// Refuse every mutation with `EROFS`.
    pub read_only: bool,
    /// Upper bound on the negotiated message size, in `512..=16 MiB`.
    pub max_msize: u32,
    /// Owner reported by `Tgetattr`.
    pub uid: u32,
    /// Group reported by `Tgetattr`.
    pub gid: u32,
    /// Permission bits reported for regular files.
    pub file_mode: u32,
    /// Permission bits reported for directories.
    pub dir_mode: u32,
}

impl Config {
    /// A read-write share with the default msize and modes, owned by uid/gid 0.
    pub fn new(root: impl Into<PathBuf>, token: impl Into<String>) -> Self {
        Config {
            root: root.into(),
            token: token.into(),
            read_only: false,
            max_msize: DEFAULT_MAX_MSIZE,
            uid: 0,
            gid: 0,
            file_mode: 0o644,
            dir_mode: 0o755,
        }
    }
}

/// Serves one 9P session until the peer closes the stream.
///
/// Returns `Ok(())` on a clean end of stream (including a peer that disconnects
/// mid-message). Returns an `InvalidData` error when the peer sends a frame whose
/// declared size is outside `7..=msize` or whose body does not parse; the
/// connection is closed in that case.
pub fn serve_connection(config: Arc<Config>, mut stream: impl Read + Write) -> io::Result<()> {
    let root = session::validate(&config)?;
    let mut session = Session::new(config, root);
    let mut framer = wire::Framer::default();
    loop {
        let Some(frame) = framer.next_frame(&mut stream, session.frame_limit())? else {
            return Ok(());
        };
        let (ty, tag, body) = wire::split(&frame);
        match session.handle(ty, tag, body) {
            Ok(reply) => {
                stream.write_all(&reply)?;
                stream.flush()?;
            }
            Err(Fail::Errno(errno)) => {
                stream.write_all(&wire::error_frame(tag, errno))?;
                stream.flush()?;
            }
            Err(Fail::Malformed) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "malformed 9P message body",
                ));
            }
        }
    }
}

/// Accepts loopback connections on `listener` and serves each on its own thread.
///
/// At most four connections are served at once; further peers are closed at
/// once. Non-loopback peers are dropped. The loop checks `stop` at least once
/// per second and returns when it is set. Sessions already running are not
/// interrupted; they end when their client disconnects.
pub fn serve(listener: TcpListener, config: Arc<Config>, stop: Arc<AtomicBool>) {
    if let Err(e) = listener.set_nonblocking(true) {
        log::error!("p9: cannot make listener non-blocking: {e}");
        return;
    }
    let active = Arc::new(AtomicUsize::new(0));
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, peer)) => {
                if !peer.ip().is_loopback() {
                    log::warn!("p9: refusing non-loopback peer {peer}");
                    continue;
                }
                if active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                    log::warn!("p9: connection limit reached, refusing {peer}");
                    continue;
                }
                if let Err(e) = stream.set_nonblocking(false) {
                    log::warn!("p9: cannot make {peer} blocking: {e}");
                    continue;
                }
                let _ = stream.set_nodelay(true);
                active.fetch_add(1, Ordering::SeqCst);
                let slot = ConnectionSlot(Arc::clone(&active));
                let config = Arc::clone(&config);
                let spawned = thread::Builder::new()
                    .name("p9-session".to_string())
                    .spawn(move || {
                        let _slot = slot;
                        if let Err(e) = serve_connection(config, stream) {
                            log::warn!("p9: session from {peer} ended: {e}");
                        }
                    });
                if let Err(e) = spawned {
                    log::error!("p9: cannot start session thread: {e}");
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(ACCEPT_POLL),
            Err(e) => {
                log::warn!("p9: accept failed: {e}");
                thread::sleep(ACCEPT_POLL);
            }
        }
    }
}

/// Releases a connection slot when its session thread ends, even on panic.
struct ConnectionSlot(Arc<AtomicUsize>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
