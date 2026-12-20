//! Host client for the desktop agent (`myvm-agent`, doc section 3.8, phase 4a). The agent runs in `myvm-desktop` and
//! listens on the guest's port, which the host forwards to `127.0.0.1:<agent_port>`. Every call but `/health`
//! carries the bearer token, which the host reads from the container with an exec (`fetch_token`).
//!
//! The client speaks plain HTTP through [`api::request_full`], as the engine calls do. Errors are typed
//! ([`AgentError`]) so the CLI and the manager can say what is wrong: the agent is not running, the token is
//! wrong, the clipboard is off, a call timed out, the request was refused, or the engine failed.

use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use serde_json::{Value, json};

use crate::api;
use crate::terminal::DESKTOP_CONTAINER;

/// The guest port of the agent and its default host port (`[docker] agent_port`). Zero on the host means off.
pub const DEFAULT_AGENT_PORT: u16 = 7410;
/// Where the desktop's entrypoint writes the bearer token inside the container.
pub const TOKEN_PATH: &str = "/run/myvm/agent.token";
/// The largest clipboard text the agent accepts, in bytes (the agent's own limit).
pub const CLIPBOARD_MAX_BYTES: usize = 256 * 1024;

const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the connection probe waits. A healthy agent on loopback accepts at once.
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// A screenshot is a grim capture (up to 10 s on the agent) and a PNG download.
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(15);
const TOKEN_TIMEOUT: Duration = Duration::from_secs(5);

/// Why an agent call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentError {
    /// Nothing answers on the agent's port, or the desktop has no agent (no token). The desktop is off, or the
    /// agent did not start (its log is `/run/myvm/agent.log` in the desktop container).
    NotRunning,
    /// The agent refused the token (401).
    Unauthorized,
    /// The agent refused the call because the feature is off: the clipboard flag (403).
    Disabled,
    /// The agent did not answer in time, or a desktop tool timed out (408, 504, socket timeouts).
    Timeout,
    /// The request was not valid (400, 404, 405, 411, 413, 431, 501). The text is the agent's message.
    Invalid(String),
    /// Anything else: an engine failure, or a 5xx from the agent. The text says what.
    Engine(String),
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => write!(
                f,
                "the desktop agent is not running: the desktop is off, or its agent did not start \
                 (see /run/myvm/agent.log in the {DESKTOP_CONTAINER} container)"
            ),
            Self::Unauthorized => write!(f, "the desktop agent refused the token; restart the desktop to get a new one"),
            Self::Disabled => write!(f, "the desktop agent refused the call: the clipboard is off for this desktop"),
            Self::Timeout => write!(f, "the desktop agent did not answer in time"),
            Self::Invalid(message) => write!(f, "the desktop agent refused the request: {message}"),
            Self::Engine(message) => write!(f, "the desktop agent failed: {message}"),
        }
    }
}

/// The agent's `/health` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Health {
    pub version: String,
}

/// One toplevel window from `/windows`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub app_id: String,
    pub title: String,
}

/// A client for the agent on `127.0.0.1:port` with the bearer token `token`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentClient {
    pub port: u16,
    pub token: String,
}

impl AgentClient {
    pub fn new(port: u16, token: impl Into<String>) -> Self {
        Self { port, token: token.into() }
    }

    /// `GET /health`: the agent's version. No token is sent.
    pub fn health(&self) -> Result<Health, AgentError> {
        let body = self.call("GET", "/health", None, HEALTH_TIMEOUT, false)?;
        let value = parse_json(&body)?;
        let version = value.get("version").and_then(Value::as_str).unwrap_or_default().to_owned();
        Ok(Health { version })
    }

    /// `GET /screenshot`: the PNG bytes of the desktop, at full size.
    pub fn screenshot(&self) -> Result<Vec<u8>, AgentError> {
        self.screenshot_scaled(None)
    }

    /// `GET /screenshot?w=N` when `width` is given: the PNG scaled to `width` pixels wide.
    pub fn screenshot_scaled(&self, width: Option<u32>) -> Result<Vec<u8>, AgentError> {
        let path = match width {
            Some(w) => format!("/screenshot?w={w}"),
            None => "/screenshot".to_owned(),
        };
        self.call("GET", &path, None, SCREENSHOT_TIMEOUT, true)
    }

    /// `GET /windows`: the toplevel windows, by app-id and title.
    pub fn windows(&self) -> Result<Vec<WindowInfo>, AgentError> {
        let body = self.call("GET", "/windows", None, CALL_TIMEOUT, true)?;
        let value = parse_json(&body)?;
        let list = value.get("windows").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(list
            .iter()
            .map(|w| WindowInfo {
                app_id: w.get("app_id").and_then(Value::as_str).unwrap_or_default().to_owned(),
                title: w.get("title").and_then(Value::as_str).unwrap_or_default().to_owned(),
            })
            .collect())
    }

    /// `POST /launch`: start `argv` on the desktop. Returns the process id.
    pub fn launch(&self, argv: &[String]) -> Result<u32, AgentError> {
        let body = json!({ "argv": argv });
        let reply = self.call("POST", "/launch", Some(&body), CALL_TIMEOUT, true)?;
        let value = parse_json(&reply)?;
        value
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .ok_or_else(|| AgentError::Engine("the launch reply has no pid".to_owned()))
    }

    /// `GET /clipboard`: the clipboard's text.
    pub fn clipboard_get(&self) -> Result<String, AgentError> {
        let body = self.call("GET", "/clipboard", None, CALL_TIMEOUT, true)?;
        let value = parse_json(&body)?;
        Ok(value.get("text").and_then(Value::as_str).unwrap_or_default().to_owned())
    }

    /// `POST /clipboard`: replace the clipboard's text. Text over [`CLIPBOARD_MAX_BYTES`] is refused here, before a
    /// request is sent.
    pub fn clipboard_set(&self, text: &str) -> Result<(), AgentError> {
        if text.len() > CLIPBOARD_MAX_BYTES {
            return Err(AgentError::Invalid(format!("the text is over {CLIPBOARD_MAX_BYTES} bytes")));
        }
        let body = json!({ "text": text });
        self.call("POST", "/clipboard", Some(&body), CALL_TIMEOUT, true).map(|_| ())
    }

    /// `POST /mode`: set the desktop output to `width`x`height`.
    pub fn set_mode(&self, width: u32, height: u32) -> Result<(), AgentError> {
        let body = json!({ "width": width, "height": height });
        self.call("POST", "/mode", Some(&body), CALL_TIMEOUT, true).map(|_| ())
    }

    /// One call: sends the token when `auth` is set, returns the body of a 2xx reply, and maps anything else to an
    /// [`AgentError`].
    fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
        auth: bool,
    ) -> Result<Vec<u8>, AgentError> {
        let bytes = body.map(|b| serde_json::to_vec(b).unwrap_or_default());
        let auth_value = format!("Bearer {}", self.token);
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if bytes.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        if auth {
            headers.push(("Authorization", auth_value.as_str()));
        }
        // Probe the connection first. On Windows a refused loopback connect is reported as a timeout after the
        // connect timeout, so any failure to connect is read here as "not running", and only a request that
        // connected and then stalled counts as a timeout.
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        if TcpStream::connect_timeout(&addr, PROBE_TIMEOUT).is_err() {
            return Err(AgentError::NotRunning);
        }
        let resp = api::request_full(self.port, method, path, &headers, bytes.as_deref(), timeout)
            .map_err(|e| classify_io(&e))?;
        if (200..300).contains(&resp.status) {
            Ok(resp.body)
        } else {
            Err(classify_status(resp.status, &resp.body))
        }
    }
}

/// Map a socket error to an agent error: nothing listening is "not running", a timeout is a timeout.
pub fn classify_io(e: &io::Error) -> AgentError {
    match e.kind() {
        io::ErrorKind::ConnectionRefused => AgentError::NotRunning,
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => AgentError::Timeout,
        _ => AgentError::Engine(e.to_string()),
    }
}

/// Map a non-2xx reply to an agent error, using the agent's `{"error": ...}` text when it has one.
pub fn classify_status(status: u16, body: &[u8]) -> AgentError {
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| format!("HTTP {status}"));
    match status {
        401 => AgentError::Unauthorized,
        403 => AgentError::Disabled,
        408 | 504 => AgentError::Timeout,
        400 | 404 | 405 | 411 | 413 | 431 | 501 => AgentError::Invalid(message),
        _ => AgentError::Engine(message),
    }
}

fn parse_json(body: &[u8]) -> Result<Value, AgentError> {
    serde_json::from_slice(body).map_err(|e| AgentError::Engine(format!("the reply is not JSON: {e}")))
}

/// Read the bearer token from the desktop container. `NotRunning` when the container is not running or has no token
/// (no agent was started). `Engine` for any other failure.
pub fn fetch_token(engine_port: u16) -> Result<String, AgentError> {
    let cmd = vec!["cat".to_owned(), TOKEN_PATH.to_owned()];
    let out = match api::exec_capture(engine_port, DESKTOP_CONTAINER, &cmd, TOKEN_TIMEOUT) {
        Ok(out) => out,
        Err(e) if e.contains("not running") || e.contains("No such container") || e.contains("404") => {
            return Err(AgentError::NotRunning);
        }
        Err(e) => return Err(AgentError::Engine(e)),
    };
    if out.exit_code != 0 {
        return Err(AgentError::NotRunning);
    }
    let token = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AgentError::Engine("the agent token in the desktop is not a hex string".to_owned()));
    }
    Ok(token)
}

/// The host forward for the agent: `tcp:127.0.0.1:<port>:<port>`. The guest port is the agent's port, because the
/// desktop container shares the VM's network.
pub fn agent_forward_spec(port: u16) -> String {
    format!("tcp:127.0.0.1:{port}:{port}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A fake agent on loopback: it reads each request (head and `Content-Length` body), records the whole request
    /// text, and answers with the reply whose route is the request's path (`404` when none matches).
    fn fake_agent(routes: Vec<(&'static str, Vec<u8>)>) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte) {
                        Ok(1) => head.push(byte[0]),
                        _ => break,
                    }
                }
                // The client's connection probe connects and closes without a request: that is not recorded.
                if head.is_empty() {
                    continue;
                }
                let head_text = String::from_utf8_lossy(&head).into_owned();
                let length: usize = head_text
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; length];
                let _ = stream.read_exact(&mut body);
                let path = head_text.split_whitespace().nth(1).unwrap_or("").to_owned();
                seen_bg.lock().unwrap().push(format!("{head_text}{}", String::from_utf8_lossy(&body)));
                let reply = routes
                    .iter()
                    .find(|(p, _)| *p == path.as_str())
                    .map(|(_, r)| r.clone())
                    .unwrap_or_else(|| http("404 Not Found", r#"{"error":"no route"}"#));
                let _ = stream.write_all(&reply);
            }
        });
        (port, seen)
    }

    fn http(status: &str, body: &str) -> Vec<u8> {
        format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
            .into_bytes()
    }

    #[test]
    fn health_parses_the_version_and_sends_no_token() {
        let (port, seen) = fake_agent(vec![("/health", http("200 OK", r#"{"ok":true,"version":"0.2.2"}"#))]);
        let client = AgentClient::new(port, "secret");
        assert_eq!(client.health().unwrap(), Health { version: "0.2.2".into() });
        let request = seen.lock().unwrap()[0].clone();
        assert!(request.starts_with("GET /health HTTP/1.1"), "{request}");
        assert!(!request.contains("Authorization"), "health is open: {request}");
    }

    #[test]
    fn launch_sends_the_token_and_the_argv_and_returns_the_pid() {
        let (port, seen) = fake_agent(vec![("/launch", http("200 OK", r#"{"pid":77}"#))]);
        let client = AgentClient::new(port, "abc123");
        let pid = client.launch(&["foot".to_owned(), "-e".to_owned(), "sh".to_owned()]).unwrap();
        assert_eq!(pid, 77);
        let request = seen.lock().unwrap()[0].clone();
        assert!(request.starts_with("POST /launch HTTP/1.1"), "{request}");
        assert!(request.contains("Authorization: Bearer abc123"), "{request}");
        assert!(request.contains(r#"{"argv":["foot","-e","sh"]}"#), "{request}");
    }

    #[test]
    fn statuses_map_to_the_typed_errors() {
        assert_eq!(classify_status(401, br#"{"error":"x"}"#), AgentError::Unauthorized);
        assert_eq!(classify_status(403, b""), AgentError::Disabled);
        assert_eq!(classify_status(408, b""), AgentError::Timeout);
        assert_eq!(classify_status(504, b""), AgentError::Timeout);
        assert_eq!(classify_status(400, br#"{"error":"argv is empty"}"#), AgentError::Invalid("argv is empty".into()));
        assert_eq!(classify_status(413, br#"{"error":"too big"}"#), AgentError::Invalid("too big".into()));
        assert_eq!(classify_status(500, br#"{"error":"grim failed"}"#), AgentError::Engine("grim failed".into()));
        assert_eq!(classify_status(502, b""), AgentError::Engine("HTTP 502".into()));
    }

    #[test]
    fn socket_errors_map_to_not_running_and_timeout() {
        let refused = io::Error::new(io::ErrorKind::ConnectionRefused, "refused");
        assert_eq!(classify_io(&refused), AgentError::NotRunning);
        let slow = io::Error::new(io::ErrorKind::TimedOut, "slow");
        assert_eq!(classify_io(&slow), AgentError::Timeout);
        let other = io::Error::other("reset");
        assert!(matches!(classify_io(&other), AgentError::Engine(_)));
    }

    #[test]
    fn a_closed_port_is_not_running() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let client = AgentClient::new(port, "t");
        assert_eq!(client.health().unwrap_err(), AgentError::NotRunning);
    }

    #[test]
    fn the_clipboard_limit_is_checked_before_a_request_is_sent() {
        // Port 1 is never listened on here: the call must fail on the size check, not on the connection.
        let client = AgentClient::new(1, "t");
        let big = "a".repeat(CLIPBOARD_MAX_BYTES + 1);
        assert!(matches!(client.clipboard_set(&big), Err(AgentError::Invalid(_))));
    }

    #[test]
    fn clipboard_set_posts_the_text_and_get_reads_it_back() {
        let (port, seen) = fake_agent(vec![
            ("/clipboard", http("200 OK", r#"{"text":"hello"}"#)),
        ]);
        let client = AgentClient::new(port, "t");
        assert_eq!(client.clipboard_get().unwrap(), "hello");
        client.clipboard_set("line\n\"quoted\"").unwrap();
        let post = seen.lock().unwrap()[1].clone();
        assert!(post.starts_with("POST /clipboard"), "{post}");
        assert!(post.contains(r#"{"text":"line\n\"quoted\""}"#), "{post}");
    }

    #[test]
    fn windows_parse_into_app_id_and_title_pairs() {
        let (port, _) = fake_agent(vec![("/windows", http("200 OK", r#"{"windows":[{"app_id":"foot","title":"shell"}]}"#))]);
        let windows = AgentClient::new(port, "t").windows().unwrap();
        assert_eq!(windows, vec![WindowInfo { app_id: "foot".into(), title: "shell".into() }]);
    }

    #[test]
    fn set_mode_sends_the_size() {
        let (port, seen) = fake_agent(vec![("/mode", http("200 OK", r#"{"ok":true}"#))]);
        AgentClient::new(port, "t").set_mode(1280, 800).unwrap();
        let request = seen.lock().unwrap()[0].clone();
        assert!(request.contains(r#""width":1280"#) && request.contains(r#""height":800"#), "{request}");
    }

    #[test]
    fn a_screenshot_returns_the_png_bytes() {
        let png = b"\x89PNG\r\n\x1a\nrest";
        let mut reply =
            format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\n\r\n", png.len()).into_bytes();
        reply.extend_from_slice(png);
        let (port, seen) = fake_agent(vec![("/screenshot?w=800", reply)]);
        let client = AgentClient::new(port, "t");
        assert_eq!(client.screenshot_scaled(Some(800)).unwrap(), png);
        assert!(seen.lock().unwrap()[0].starts_with("GET /screenshot?w=800 HTTP/1.1"));
    }

    #[test]
    fn an_unauthorized_reply_is_surfaced() {
        let (port, _) = fake_agent(vec![("/mode", http("401 Unauthorized", r#"{"error":"bad token"}"#))]);
        assert_eq!(AgentClient::new(port, "bad").set_mode(1280, 800).unwrap_err(), AgentError::Unauthorized);
    }

    #[test]
    fn a_forward_uses_the_same_port_on_both_sides() {
        assert_eq!(agent_forward_spec(7410), "tcp:127.0.0.1:7410:7410");
    }

    /// Engine stream frames for an exec: a kind byte, three zero bytes, the length, then the payload.
    fn framed(parts: &[(u8, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (kind, data) in parts {
            out.push(*kind);
            out.extend_from_slice(&[0, 0, 0]);
            out.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
            out.extend_from_slice(data);
        }
        out
    }

    fn upgraded(body: &[u8]) -> Vec<u8> {
        let mut reply = b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.raw-stream\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n".to_vec();
        reply.extend_from_slice(body);
        reply
    }

    #[test]
    fn fetch_token_reads_the_file_from_the_desktop_container() {
        let token = "0a1b2c3d4e5f60718293a4b5c6d7e8f900112233445566778";
        let stream = framed(&[(1, token.as_bytes())]);
        let (port, seen) = api::tests::scripted_engine(vec![
            ("/containers/myvm-desktop/exec", vec![http("201 Created", r#"{"Id":"e1"}"#)]),
            ("/exec/e1/start", vec![upgraded(&stream)]),
            ("/exec/e1/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":0}"#)]),
        ]);
        assert_eq!(fetch_token(port).unwrap(), token);
        let create: Value = serde_json::from_slice(&seen.lock().unwrap()[0].1).unwrap();
        assert_eq!(create["Cmd"], json!(["cat", TOKEN_PATH]));
    }

    #[test]
    fn fetch_token_says_not_running_for_a_stopped_desktop_or_a_missing_file() {
        let (port, _) = api::tests::scripted_engine(vec![(
            "/containers/myvm-desktop/exec",
            vec![http("409 Conflict", r#"{"message":"Container myvm-desktop is not running"}"#)],
        )]);
        assert_eq!(fetch_token(port).unwrap_err(), AgentError::NotRunning);

        let stream = framed(&[(2, b"cat: can't open\n")]);
        let (port, _) = api::tests::scripted_engine(vec![
            ("/containers/myvm-desktop/exec", vec![http("201 Created", r#"{"Id":"e2"}"#)]),
            ("/exec/e2/start", vec![upgraded(&stream)]),
            ("/exec/e2/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":1}"#)]),
        ]);
        assert_eq!(fetch_token(port).unwrap_err(), AgentError::NotRunning);
    }

    #[test]
    fn fetch_token_refuses_a_token_that_is_not_hex() {
        let stream = framed(&[(1, b"not a token")]);
        let (port, _) = api::tests::scripted_engine(vec![
            ("/containers/myvm-desktop/exec", vec![http("201 Created", r#"{"Id":"e3"}"#)]),
            ("/exec/e3/start", vec![upgraded(&stream)]),
            ("/exec/e3/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":0}"#)]),
        ]);
        assert!(matches!(fetch_token(port), Err(AgentError::Engine(_))));
    }

    #[test]
    fn errors_read_as_plain_sentences() {
        let text = AgentError::NotRunning.to_string();
        assert!(text.contains("not running") && text.contains("agent.log"), "{text}");
        assert!(AgentError::Disabled.to_string().contains("clipboard"));
    }
}
