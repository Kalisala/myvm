//! The accept loop: one thread per connection, at most [`MAX_CONNECTIONS`] at a time. A connection past the cap is
//! answered with 503 at once and closed, so a flood cannot exhaust the desktop's threads.

use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::http::{Deadline, Response, write_response};
use crate::routes::App;

/// Most connections served at once.
pub const MAX_CONNECTIONS: usize = 8;
/// The time a request may take to arrive, in total, and the longest one read or write may block.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Counts the connections in flight; the count goes down when the guard is dropped, even if the handler panics.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Serve connections from `listener` forever.
pub fn serve(listener: TcpListener, app: Arc<App>) {
    let active = Arc::new(AtomicUsize::new(0));
    for incoming in listener.incoming() {
        let Ok(mut stream) = incoming else { continue };
        if active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
            let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
            let _ = write_response(&mut stream, &Response::error(503, "too many connections"));
            continue;
        }
        active.fetch_add(1, Ordering::SeqCst);
        let slot = Slot(Arc::clone(&active));
        let app = Arc::clone(&app);
        thread::spawn(move || {
            let _slot = slot;
            handle(&app, stream);
        });
    }
}

/// Answer one connection: read its request within the time limit, then reply and close.
fn handle(app: &App, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
    let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
    let response = {
        let mut bounded = Deadline { inner: &mut stream, until: Instant::now() + REQUEST_TIMEOUT };
        app.process(&mut bounded)
    };
    let _ = write_response(&mut stream, &response);
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::fake::FakeHost;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn app() -> Arc<App> {
        Arc::new(App::new("tok".to_owned(), Arc::new(FakeHost::default())))
    }

    /// Serve one loopback listener in the background and return its port.
    fn start() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = app();
        thread::spawn(move || serve(listener, app));
        port
    }

    fn exchange(port: u16, raw: &[u8]) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(raw).unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn a_loopback_request_gets_a_reply_and_the_connection_closes() {
        let port = start();
        let reply = exchange(port, b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
        assert!(reply.contains("Connection: close"));
        assert!(reply.contains("\"ok\":true"));
    }

    #[test]
    fn a_silent_client_is_cut_off_with_408_after_the_limit() {
        let port = start();
        let started = Instant::now();
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(b"GET /health HTTP/1.1\r\n").unwrap();
        let mut out = String::new();
        let _ = stream.read_to_string(&mut out);
        assert!(out.starts_with("HTTP/1.1 408"), "{out}");
        assert!(started.elapsed() < Duration::from_secs(15), "the request was not held open for long");
    }

    #[test]
    fn the_limits_are_the_design_numbers() {
        assert_eq!(MAX_CONNECTIONS, 8);
        assert_eq!(REQUEST_TIMEOUT, Duration::from_secs(5));
        assert_eq!(crate::http::MAX_HEAD_BYTES, 8 * 1024);
        assert_eq!(crate::http::MAX_BODY_BYTES, 1024 * 1024);
    }
}
