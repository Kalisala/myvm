//! Minimal HTTP/1.1 client for the Docker Engine API, spoken over plain TCP to
//! `127.0.0.1:<port>` (the NAT forward of the engine's `-H tcp://0.0.0.0:2375`).
//!
//! The client sends `Connection: close`, reads until the response is complete (by
//! `Content-Length`, by the terminal chunk of a `chunked` body, or by EOF), and decodes
//! the body. The parsing functions take bytes, so they are unit-testable without a socket.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;

/// Connect, read and write timeout for ordinary API calls.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// The image list can take a second on an engine with many images, so it waits longer than other calls.
pub const IMAGE_LIST_TIMEOUT: Duration = Duration::from_secs(15);
/// Connect, read and write timeout for the readiness probe (`/_ping`).
pub const PING_TIMEOUT: Duration = Duration::from_secs(1);
/// Responses larger than this are refused; the Docker list and version endpoints are far smaller.
const MAX_RESPONSE_BYTES: usize = 8 << 20;

/// A parsed HTTP response with the body already de-chunked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
    /// The reply's headers as `(name, value)`, in the order they arrived.
    pub headers: Vec<(String, String)>,
}

impl HttpResponse {
    /// The first header called `name`, compared without regard to case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// One entry of the `Ports` array in `GET /containers/json` (other keys are ignored).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PortEntry {
    /// Host port the engine bound, when the container port is published.
    #[serde(rename = "PublicPort", default)]
    pub public_port: Option<u16>,
    /// The container's own port (`PrivatePort`), such as 80 for a web server published on 8080.
    #[serde(rename = "PrivatePort", default)]
    pub private_port: Option<u16>,
    /// `tcp` or `udp`.
    #[serde(rename = "Type", default)]
    pub kind: String,
}

/// Connect, read and write timeout for a container start, stop or removal. A stop waits for the
/// container's grace period (10 s by default), so this is longer than [`REQUEST_TIMEOUT`].
pub const CONTAINER_ACTION_TIMEOUT: Duration = Duration::from_secs(30);

/// One entry of `GET /containers/json`: the fields the publisher, `myvm docker status` and the
/// manager's Docker panel read. Other keys are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ContainerSummary {
    #[serde(rename = "Id", default)]
    pub id: String,
    /// Names with a leading slash, as Docker reports them (`/web`).
    #[serde(rename = "Names", default)]
    pub names: Vec<String>,
    #[serde(rename = "Image", default)]
    pub image: String,
    /// `created`, `running`, `exited`, ...
    #[serde(rename = "State", default)]
    pub state: String,
    /// Human-readable state, such as `Up 3 minutes`.
    #[serde(rename = "Status", default)]
    pub status: String,
    #[serde(rename = "Ports", default)]
    pub ports: Vec<PortEntry>,
    /// Labels the container was created with (`io.myvm.*` for apps run by MyVM).
    #[serde(rename = "Labels", default)]
    pub labels: BTreeMap<String, String>,
    #[serde(rename = "Mounts", default)]
    pub mounts: Vec<MountEntry>,
}

/// One mount of a container in `GET /containers/json`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MountEntry {
    /// `volume`, `bind`, ...
    #[serde(rename = "Type", default)]
    pub kind: String,
    /// Volume name. Empty for a bind mount.
    #[serde(rename = "Name", default)]
    pub name: String,
}

/// A container action the manager's Docker panel can request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerAction {
    Start,
    Stop,
    /// Stop and start again (`POST /containers/{id}/restart`). Used after a config file is saved.
    Restart,
    /// Forced removal (`DELETE ...?force=1`), so a running container is removed too.
    Remove,
}

#[derive(Deserialize)]
struct VersionInfo {
    #[serde(rename = "Version")]
    version: String,
}

#[derive(Deserialize)]
struct ApiError {
    message: String,
}

/// Loopback socket address of the engine's forwarded API port.
fn local_addr(port: u16) -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
}

/// `GET path` from the engine on `127.0.0.1:port`. Non-2xx statuses are returned, not errors.
pub fn get(port: u16, path: &str, timeout: Duration) -> io::Result<HttpResponse> {
    request(port, "GET", path, timeout)
}

/// `method path` to the engine on `127.0.0.1:port`. Non-2xx statuses are returned, not errors.
pub fn request(port: u16, method: &str, path: &str, timeout: Duration) -> io::Result<HttpResponse> {
    let mut stream = TcpStream::connect_timeout(&local_addr(port), timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    // A body-less POST still needs an explicit length, or some servers wait for one.
    let length = if method == "GET" { "" } else { "Content-Length: 0\r\n" };
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: myvm\r\nAccept: application/json\r\n{length}Connection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;

    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => {
                return parse_response(&buf, true)
                    .map_err(invalid)?
                    .ok_or_else(|| invalid("empty HTTP response"));
            }
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_RESPONSE_BYTES {
                    return Err(invalid("HTTP response is too large"));
                }
                if let Some(resp) = parse_response(&buf, false).map_err(invalid)? {
                    return Ok(resp);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// True when the engine answers `GET /_ping` with 200 within [`PING_TIMEOUT`].
pub fn ping(port: u16) -> bool {
    get(port, "/_ping", PING_TIMEOUT).is_ok_and(|r| r.status == 200)
}

/// The container events the dock waits for: a container made, started, stopped, changed, renamed or removed. The
/// filter keeps image, volume and network events out, so a build or a pull does not wake the dock.
const CONTAINER_EVENTS_PATH: &str = "/events?filters=%7B%22type%22%3A%5B%22container%22%5D%7D";

/// Wait for container events from `GET /events`, and call `on_event` once for each burst of them. The engine keeps the
/// connection open and writes only when something happens, so a caller that waits here costs the engine nothing while
/// idle, where asking for the container list every two seconds wakes the engine's processes each time. A burst is the
/// events that arrive within `settle` of each other: `on_event` runs after the quiet, so one `docker compose up` makes
/// one call. The function returns when the connection ends or fails (the engine stopped or restarted), when `on_event`
/// returns `false`, and the caller decides when to connect again.
pub fn watch_container_events(
    port: u16,
    settle: Duration,
    on_event: &mut dyn FnMut() -> bool,
) -> io::Result<()> {
    let mut stream = TcpStream::connect_timeout(&local_addr(port), REQUEST_TIMEOUT)?;
    stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
    let request = format!(
        "GET {CONTAINER_EVENTS_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: myvm\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    let mut chunk = [0u8; 4096];
    let mut head: Vec<u8> = Vec::new();
    let mut headers_done = false;
    let mut pending = false;
    loop {
        // With nothing pending, wait without a limit. After an event, wait one `settle` for more, then report.
        stream.set_read_timeout(if pending { Some(settle) } else { None })?;
        match stream.read(&mut chunk) {
            Ok(0) => {
                if pending {
                    on_event();
                }
                return Ok(());
            }
            Ok(n) => {
                if !headers_done {
                    head.extend_from_slice(&chunk[..n]);
                    let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") else {
                        if head.len() > MAX_RESPONSE_BYTES {
                            return Err(invalid("HTTP response is too large"));
                        }
                        continue;
                    };
                    let status_line = String::from_utf8_lossy(&head[..head.iter().position(|&b| b == b'\r').unwrap_or(0)])
                        .into_owned();
                    if !status_line.contains(" 200") {
                        return Err(invalid(format!("GET /events: {status_line}")));
                    }
                    headers_done = true;
                    // Bytes after the headers are already an event (the engine writes nothing until one happens).
                    if head.len() > end + 4 {
                        pending = true;
                    }
                    head = Vec::new();
                } else {
                    pending = true;
                }
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                if pending {
                    pending = false;
                    if !on_event() {
                        return Ok(());
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// The engine's `Version` string from `GET /version`.
pub fn version(port: u16) -> Result<String, String> {
    let resp = get(port, "/version", REQUEST_TIMEOUT).map_err(|e| format!("GET /version: {e}"))?;
    if resp.status != 200 {
        return Err(format!("GET /version: HTTP {}", resp.status));
    }
    parse_version(&resp.body)
}

/// Running containers from `GET /containers/json`.
pub fn containers(port: u16) -> Result<Vec<ContainerSummary>, String> {
    let resp = get(port, "/containers/json", REQUEST_TIMEOUT).map_err(|e| format!("GET /containers/json: {e}"))?;
    if resp.status != 200 {
        return Err(format!("GET /containers/json: HTTP {}", resp.status));
    }
    parse_containers(&resp.body)
}

/// Every container, running or not, from `GET /containers/json?all=1`.
pub fn all_containers(port: u16) -> Result<Vec<ContainerSummary>, String> {
    let resp = get(port, "/containers/json?all=1", REQUEST_TIMEOUT)
        .map_err(|e| format!("GET /containers/json: {e}"))?;
    if resp.status != 200 {
        return Err(format!("GET /containers/json: HTTP {}", resp.status));
    }
    parse_containers(&resp.body)
}

/// Run `action` on the container `id`. A container that is already in the requested state
/// (HTTP 304) counts as success.
pub fn container_action(port: u16, id: &str, action: ContainerAction) -> Result<(), String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    let (method, path) = match action {
        ContainerAction::Start => ("POST", format!("/containers/{id}/start")),
        ContainerAction::Stop => ("POST", format!("/containers/{id}/stop")),
        ContainerAction::Restart => ("POST", format!("/containers/{id}/restart")),
        ContainerAction::Remove => ("DELETE", format!("/containers/{id}?force=1")),
    };
    let resp = request(port, method, &path, CONTAINER_ACTION_TIMEOUT).map_err(|e| format!("{method} {path}: {e}"))?;
    match resp.status {
        200..=299 | 304 => Ok(()),
        status => Err(error_message(status, &resp.body)),
    }
}

/// A container id or name is safe to put in a URL path when it uses only these characters.
pub fn valid_container_ref(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// The engine's `{"message": ...}` error text, or the bare status when there is none.
pub fn error_message(status: u16, body: &[u8]) -> String {
    match serde_json::from_slice::<ApiError>(body) {
        Ok(err) => format!("Docker said: {}", err.message),
        Err(_) => format!("Docker answered HTTP {status}"),
    }
}

/// Parse the body of `GET /version`.
pub fn parse_version(body: &[u8]) -> Result<String, String> {
    serde_json::from_slice::<VersionInfo>(body)
        .map(|v| v.version)
        .map_err(|e| format!("version JSON: {e}"))
}

/// Parse the body of `GET /containers/json`.
pub fn parse_containers(body: &[u8]) -> Result<Vec<ContainerSummary>, String> {
    serde_json::from_slice(body).map_err(|e| format!("containers JSON: {e}"))
}

// ---------------------------------------------------------------------------------------------
// Request plumbing for the endpoints below: request bodies, streamed replies, hijacked sockets.
// ---------------------------------------------------------------------------------------------

/// Read timeout between bytes of a streamed reply. An image pull can stay quiet for a while.
pub const STREAM_TIMEOUT: Duration = Duration::from_secs(120);
/// Timeout for a log read. `tail` bounds the size, so this is generous.
pub const LOGS_TIMEOUT: Duration = Duration::from_secs(15);
/// The error text of a stream that the caller cancelled. Compare with `==`: a cancelled build or exec returns
/// exactly this string, and the caller shows it as "cancelled" rather than as a failure.
pub const CANCELLED: &str = "cancelled";
/// How often a cancellable stream read wakes up to ask whether the caller cancelled it.
const CANCEL_POLL: Duration = Duration::from_millis(200);
/// Largest body read by [`request_full`] or an error body: the same cap as [`request`].
const MAX_BODY_BYTES: u64 = MAX_RESPONSE_BYTES as u64;
const MAX_HEADER_LINES: usize = 128;

/// Open a connection to the engine on loopback, with `timeout` for connect, reads and writes.
fn connect(port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&local_addr(port), timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}

/// Write a request head, then `body` if there is one. `headers` are extra `(name, value)` pairs.
/// Unless the caller gives a `Connection` header, the request asks the engine to close afterwards.
fn write_request(
    stream: &mut TcpStream,
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> io::Result<()> {
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: myvm\r\nAccept: application/json\r\n"
    );
    let mut has_connection = false;
    for (name, value) in headers {
        has_connection |= name.eq_ignore_ascii_case("connection");
        let _ = write!(head, "{name}: {value}\r\n");
    }
    match body {
        Some(bytes) => {
            let _ = write!(head, "Content-Length: {}\r\n", bytes.len());
        }
        // A body-less POST still needs an explicit length, or some servers wait for one.
        None if method != "GET" => head.push_str("Content-Length: 0\r\n"),
        None => {}
    }
    if !has_connection {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if let Some(bytes) = body {
        stream.write_all(bytes)?;
    }
    Ok(())
}

/// The status line and the framing headers of a reply.
struct Head {
    status: u16,
    chunked: bool,
    content_length: Option<u64>,
    headers: Vec<(String, String)>,
}

/// Read a reply's status line and headers, leaving the reader positioned at the body.
fn read_head(reader: &mut impl BufRead) -> io::Result<Head> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Err(invalid("engine closed the connection without a reply"));
    }
    let status = parse_status_line(line.trim_end()).map_err(invalid)?;
    let mut head = Head { status, chunked: false, content_length: None, headers: Vec::new() };
    for _ in 0..MAX_HEADER_LINES {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Err(invalid("response headers were cut short"));
        }
        let text = line.trim_end();
        if text.is_empty() {
            return Ok(head);
        }
        if let Some((name, value)) = text.split_once(':') {
            let value = value.trim();
            head.headers.push((name.trim().to_owned(), value.to_owned()));
            if name.eq_ignore_ascii_case("transfer-encoding") {
                head.chunked = value.split(',').any(|t| t.trim().eq_ignore_ascii_case("chunked"));
            } else if name.eq_ignore_ascii_case("content-length") {
                let len = value.parse().map_err(|_| invalid(format!("bad Content-Length '{value}'")))?;
                head.content_length = Some(len);
            }
        }
    }
    Err(invalid("too many response headers"))
}

/// Reads a reply body from the connection, undoing chunked framing or honouring `Content-Length`
/// (or reading to the close when neither is given). It streams: a caller can parse the body while
/// the rest of it is still arriving.
pub struct BodyReader<R = BufReader<TcpStream>> {
    inner: R,
    mode: BodyMode,
    /// Chunked: bytes left in the current chunk. Length: body bytes still to come.
    left: u64,
    done: bool,
}

#[derive(Clone, Copy)]
enum BodyMode {
    Chunked,
    Length,
    UntilClose,
}

impl<R: BufRead> BodyReader<R> {
    fn new(inner: R, head: &Head) -> Self {
        let (mode, left) = if head.chunked {
            (BodyMode::Chunked, 0)
        } else if let Some(len) = head.content_length {
            (BodyMode::Length, len)
        } else {
            (BodyMode::UntilClose, 0)
        };
        Self { inner, mode, left, done: false }
    }

    fn read_chunk_size(&mut self) -> io::Result<u64> {
        let mut line = String::new();
        if self.inner.read_line(&mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "chunked body ended early"));
        }
        let size_text = line.trim().split(';').next().unwrap_or_default().trim();
        u64::from_str_radix(size_text, 16).map_err(|_| invalid(format!("bad chunk size '{size_text}'")))
    }

    /// Skip the trailer section after the last chunk: header lines, then an empty line.
    fn read_trailer(&mut self) -> io::Result<()> {
        loop {
            let mut line = String::new();
            if self.inner.read_line(&mut line)? == 0 || line.trim_end().is_empty() {
                return Ok(());
            }
        }
    }
}

impl<R: BufRead> Read for BodyReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.done {
            return Ok(0);
        }
        match self.mode {
            BodyMode::UntilClose => {
                let n = self.inner.read(buf)?;
                if n == 0 {
                    self.done = true;
                }
                Ok(n)
            }
            BodyMode::Length => {
                if self.left == 0 {
                    self.done = true;
                    return Ok(0);
                }
                let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
                let n = self.inner.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "body is shorter than Content-Length"));
                }
                self.left -= n as u64;
                Ok(n)
            }
            BodyMode::Chunked => {
                if self.left == 0 {
                    let size = self.read_chunk_size()?;
                    if size == 0 {
                        self.read_trailer()?;
                        self.done = true;
                        return Ok(0);
                    }
                    self.left = size;
                }
                let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
                let n = self.inner.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "chunked body ended early"));
                }
                self.left -= n as u64;
                if self.left == 0 {
                    let mut crlf = [0u8; 2];
                    self.inner.read_exact(&mut crlf)?;
                    if crlf != *b"\r\n" {
                        return Err(invalid("chunk data is not followed by CRLF"));
                    }
                }
                Ok(n)
            }
        }
    }
}

/// One request whose whole reply body is read before returning (de-chunked, and capped at 8 MiB).
/// `body` is sent as is; `headers` are extra `(name, value)` pairs.
pub fn request_full(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<HttpResponse> {
    let mut stream = connect(port, timeout)?;
    write_request(&mut stream, port, method, path, headers, body)?;
    let mut reader = BufReader::new(stream);
    let head = read_head(&mut reader)?;
    let mut out = Vec::new();
    let mut body_reader = BodyReader::new(reader, &head);
    body_reader.by_ref().take(MAX_BODY_BYTES + 1).read_to_end(&mut out)?;
    if out.len() as u64 > MAX_BODY_BYTES {
        return Err(invalid("HTTP response is too large"));
    }
    Ok(HttpResponse { status: head.status, body: out, headers: head.headers })
}

/// A `HEAD` request: the status and headers only. The body, which a HEAD reply may announce but does not
/// send, is never read.
fn head_request(port: u16, path: &str, timeout: Duration) -> io::Result<HttpResponse> {
    let mut stream = connect(port, timeout)?;
    write_request(&mut stream, port, "HEAD", path, &[], None)?;
    let mut reader = BufReader::new(stream);
    let head = read_head(&mut reader)?;
    Ok(HttpResponse { status: head.status, body: Vec::new(), headers: head.headers })
}

/// `POST path` with a JSON body; returns the reply without judging its status.
fn post_json(port: u16, path: &str, body: &serde_json::Value, timeout: Duration) -> Result<HttpResponse, String> {
    let bytes = serde_json::to_vec(body).map_err(|e| format!("request JSON: {e}"))?;
    request_full(port, "POST", path, &[("Content-Type", "application/json")], Some(&bytes), timeout)
        .map_err(|e| format!("POST {path}: {e}"))
}

/// Percent-encode everything except unreserved characters (and `keep`).
fn pct_encode(text: &str, keep: &[u8]) -> String {
    let mut out = String::with_capacity(text.len());
    for &b in text.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') || keep.contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Encode a value for a query string.
pub fn encode_query(text: &str) -> String {
    pct_encode(text, &[])
}

/// Encode an image name or id for a URL path: `/`, `:` and `@` stay readable, as the engine expects.
fn encode_path(text: &str) -> String {
    pct_encode(text, b"/:@")
}

/// A host or container port with its protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "tcp" => Some(Self::Tcp),
            "udp" => Some(Self::Udp),
            _ => None,
        }
    }
}

/// Parse a port key such as `80/tcp` (a key without a protocol means TCP).
pub fn parse_port_key(key: &str) -> Option<(u16, Proto)> {
    let (port, proto) = key.split_once('/').unwrap_or((key, "tcp"));
    Some((port.parse().ok()?, Proto::parse(proto)?))
}

/// An image reference split into its parts: `repo`, then either a `tag` or a `digest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    pub repo: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl ImageRef {
    /// The reference as one string: `repo:tag` or `repo@digest` (a missing tag means `latest`).
    pub fn name(&self) -> String {
        match (&self.digest, &self.tag) {
            (Some(digest), _) => format!("{}@{digest}", self.repo),
            (None, Some(tag)) => format!("{}:{tag}", self.repo),
            (None, None) => format!("{}:latest", self.repo),
        }
    }

    /// The query string for `POST /images/create`. A digest goes in `fromImage`; a tag gets its own
    /// `tag` parameter.
    pub fn pull_query(&self) -> String {
        match (&self.digest, &self.tag) {
            (Some(digest), _) => format!("fromImage={}", encode_query(&format!("{}@{digest}", self.repo))),
            (None, tag) => format!(
                "fromImage={}&tag={}",
                encode_query(&self.repo),
                encode_query(tag.as_deref().unwrap_or("latest"))
            ),
        }
    }
}

/// Parse `nginx`, `nginx:alpine`, `quay.io/jupyter/base-notebook:latest`, `user/repo@sha256:...`
/// or `localhost:5000/app`. A tag defaults to `latest` when there is no digest.
pub fn parse_image_ref(text: &str) -> Result<ImageRef, String> {
    let text = text.trim();
    let bad = || format!("'{text}' is not an image name");
    if text.is_empty() || text.chars().any(|c| c.is_whitespace() || matches!(c, '?' | '#' | '"')) {
        return Err(bad());
    }
    let (rest, digest) = match text.split_once('@') {
        Some((rest, digest)) if digest.contains(':') && !digest.ends_with(':') => (rest, Some(digest.to_owned())),
        Some(_) => return Err(bad()),
        None => (text, None),
    };
    let slash = rest.rfind('/');
    // A colon after the last slash is a tag; one before it is a registry port (`localhost:5000`).
    let (repo, tag) = match rest.rfind(':') {
        Some(i) if slash.is_none_or(|s| i > s) => {
            let tag = &rest[i + 1..];
            if tag.is_empty() {
                return Err(bad());
            }
            (&rest[..i], Some(tag.to_owned()))
        }
        _ => (rest, None),
    };
    let repo_ok = !repo.is_empty()
        && repo.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
        && !repo.starts_with('/')
        && !repo.ends_with('/');
    if !repo_ok {
        return Err(bad());
    }
    let tag = if digest.is_some() { None } else { Some(tag.unwrap_or_else(|| "latest".to_owned())) };
    Ok(ImageRef { repo: repo.to_owned(), tag, digest })
}

/// Progress of one pull, for the UI: a status line and an overall fraction when sizes are known.
#[derive(Debug, Clone, PartialEq)]
pub struct PullProgress {
    pub status: String,
    pub fraction: Option<f32>,
    /// Bytes downloaded so far, and the bytes expected, over the layers whose size is known.
    pub done: u64,
    pub total: u64,
}

/// One JSON object of the `POST /images/create` stream.
#[derive(Debug, Deserialize)]
pub struct PullEvent {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "progressDetail", default)]
    progress: Option<ProgressDetail>,
    #[serde(default)]
    error: Option<String>,
    #[serde(rename = "errorDetail", default)]
    error_detail: Option<ErrorDetail>,
}

#[derive(Debug, Deserialize)]
struct ProgressDetail {
    #[serde(default)]
    current: Option<u64>,
    #[serde(default)]
    total: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ErrorDetail {
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Default, Clone, Copy)]
struct Layer {
    current: u64,
    total: u64,
}

/// Folds the events of a pull into [`PullProgress`] values. Only `Downloading` events carry sizes,
/// so only they move a layer's byte count; completion events settle a layer at its full size.
#[derive(Debug, Default)]
pub struct PullTracker {
    layers: BTreeMap<String, Layer>,
}

impl PullTracker {
    /// Apply one event. An event carrying an error becomes `Err` with the engine's message.
    pub fn apply(&mut self, event: PullEvent) -> Result<PullProgress, String> {
        if let Some(message) = event.error_detail.and_then(|d| d.message).or(event.error) {
            return Err(message);
        }
        let status = event.status.unwrap_or_default();
        if let Some(id) = &event.id {
            match status.as_str() {
                "Downloading" => {
                    let layer = self.layers.entry(id.clone()).or_default();
                    if let Some(detail) = &event.progress {
                        if let Some(total) = detail.total {
                            layer.total = total;
                        }
                        if let Some(current) = detail.current {
                            layer.current = current;
                        }
                    }
                }
                "Download complete" | "Pull complete" | "Already exists" => {
                    let layer = self.layers.entry(id.clone()).or_default();
                    if layer.total > 0 {
                        layer.current = layer.total;
                    }
                }
                _ => {}
            }
        }
        let text = match &event.id {
            Some(id) if !status.is_empty() => format!("{id}: {status}"),
            _ => status,
        };
        let (done, total) = self.bytes();
        Ok(PullProgress { status: text, fraction: self.fraction(), done, total })
    }

    /// Bytes done and bytes total, for the layers whose size is known.
    pub fn bytes(&self) -> (u64, u64) {
        self.layers
            .values()
            .filter(|l| l.total > 0)
            .fold((0u64, 0u64), |(d, t), l| (d + l.current.min(l.total), t + l.total))
    }

    /// Bytes done over bytes total. `None` before any size is known.
    pub fn fraction(&self) -> Option<f32> {
        let (done, total) = self.bytes();
        (total > 0).then(|| done as f32 / total as f32)
    }
}

/// Pull `image_ref` (for example `nginx:alpine`) from its registry. `on_progress` gets one call per
/// event of the engine's JSON stream. An error object in the stream, or a non-2xx reply, is `Err`.
pub fn pull_image(port: u16, image_ref: &str, on_progress: &mut dyn FnMut(PullProgress)) -> Result<(), String> {
    let parsed = parse_image_ref(image_ref)?;
    let path = format!("/images/create?{}", parsed.pull_query());
    let mut stream = connect(port, STREAM_TIMEOUT).map_err(|e| format!("POST {path}: {e}"))?;
    write_request(&mut stream, port, "POST", &path, &[], None).map_err(|e| format!("POST {path}: {e}"))?;
    let mut reader = BufReader::new(stream);
    let head = read_head(&mut reader).map_err(|e| format!("POST {path}: {e}"))?;
    let mut body = BodyReader::new(reader, &head);
    if !(200..300).contains(&head.status) {
        let mut bytes = Vec::new();
        body.by_ref().take(MAX_BODY_BYTES).read_to_end(&mut bytes).map_err(|e| format!("POST {path}: {e}"))?;
        return Err(error_message(head.status, &bytes));
    }
    let mut tracker = PullTracker::default();
    for event in serde_json::Deserializer::from_reader(body).into_iter::<PullEvent>() {
        let event = event.map_err(|e| format!("pull stream: {e}"))?;
        on_progress(tracker.apply(event)?);
    }
    Ok(())
}

/// Does the engine have `image_ref` (`GET /images/{name}/json` answers 200)?
pub fn image_exists(port: u16, image_ref: &str) -> bool {
    get(port, &format!("/images/{}/json", encode_path(image_ref)), REQUEST_TIMEOUT).is_ok_and(|r| r.status == 200)
}

/// One JSON object of the `POST /build` stream. Only its text and error fields are read.
#[derive(Debug, Deserialize)]
pub struct BuildEvent {
    /// Build output, such as `Step 2/5 : RUN apk add ...` or a command's own lines.
    #[serde(default)]
    stream: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(rename = "errorDetail", default)]
    error_detail: Option<ErrorDetail>,
    /// `{"ID": "sha256:..."}` near the end of a successful build: the id of the image built.
    #[serde(default)]
    aux: Option<BuildAux>,
}

/// The `aux` object of a build event (the built image's id).
#[derive(Debug, Deserialize)]
struct BuildAux {
    #[serde(rename = "ID", default)]
    id: Option<String>,
}

/// Options of `POST /build` beyond the tag and the build arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BuildOptions {
    /// Build every step again, ignoring the cache (`nocache=1`).
    pub no_cache: bool,
    /// Fetch newer base images first (`pull=1`).
    pub pull: bool,
}

/// The output lines one event of the build stream carries: its `stream` text split at newlines, with
/// blank lines dropped. An event with an `error` or `errorDetail` is `Err` with the engine's message.
/// Other events (such as `aux` with the built image id) carry no output lines.
pub fn build_event_lines(event: &BuildEvent) -> Result<Vec<String>, String> {
    let failure = event.error_detail.as_ref().and_then(|d| d.message.clone()).or_else(|| event.error.clone());
    if let Some(message) = failure {
        return Err(message);
    }
    let text = event.stream.as_deref().unwrap_or_default();
    Ok(text.lines().filter(|line| !line.trim().is_empty()).map(str::to_owned).collect())
}

/// Read a whole `POST /build` stream, passing each output line to `on_line`. Stops at the first event that
/// carries an error. Returns the id of the image the stream names (the last `aux` ID, or the id on a
/// `Successfully built` line), when there is one. `cancel` is checked before each event; when it says so the
/// result is [`CANCELLED`].
fn read_build_stream(
    body: impl Read,
    on_line: &mut dyn FnMut(String),
    cancel: &dyn Fn() -> bool,
) -> Result<Option<String>, String> {
    // The aux id is the full id; a `Successfully built` line has the short one, so the aux id wins.
    let (mut aux_id, mut line_id) = (None, None);
    for event in serde_json::Deserializer::from_reader(body).into_iter::<BuildEvent>() {
        if cancel() {
            return Err(CANCELLED.to_owned());
        }
        let event = match event {
            Ok(event) => event,
            Err(_) if cancel() => return Err(CANCELLED.to_owned()),
            Err(e) => return Err(format!("build stream: {e}")),
        };
        if let Some(id) = event.aux.as_ref().and_then(|aux| aux.id.clone()) {
            aux_id = Some(id);
        }
        for line in build_event_lines(&event)? {
            if let Some(id) = built_image_id(&line) {
                line_id = Some(id);
            }
            on_line(line);
        }
    }
    Ok(aux_id.or(line_id))
}

/// The image id on a `Successfully built <id>` line, if the line is one.
fn built_image_id(line: &str) -> Option<String> {
    line.trim().strip_prefix("Successfully built ").map(|id| id.trim().to_owned()).filter(|id| !id.is_empty())
}

/// Build the image `tag` (for example `myvm/desktop:abc123`) from `context_tar`, a tar archive holding
/// the Dockerfile and the files it copies. Intermediate containers are removed, even when a build
/// fails. `on_line` gets each line of output as the engine streams it. A refused request or an error
/// in the stream is `Err` with the engine's message.
pub fn build_image(port: u16, tag: &str, context_tar: &[u8], on_line: &mut dyn FnMut(String)) -> Result<(), String> {
    build_image_with_args(port, tag, &[], context_tar, on_line)
}

/// [`build_image`] with build arguments: each `(name, value)` is a `--build-arg`, which the Dockerfile
/// reads with `ARG name`. The engine takes them as one JSON object in the `buildargs` query parameter.
pub fn build_image_with_args(
    port: u16,
    tag: &str,
    build_args: &[(&str, &str)],
    context_tar: &[u8],
    on_line: &mut dyn FnMut(String),
) -> Result<(), String> {
    build_stream(port, tag, BuildOptions::default(), build_args, context_tar, on_line, &|| false).map(|_| ())
}

/// The full build: [`build_image_with_args`] with `options` (no cache, pull), a `cancel` check, and the image id
/// the stream names. A cancelled build closes the connection and returns [`CANCELLED`]. The engine stops the
/// build when the client disconnects. A build that ends without naming an image returns `Ok(None)`.
pub fn build_stream(
    port: u16,
    tag: &str,
    options: BuildOptions,
    build_args: &[(&str, &str)],
    context_tar: &[u8],
    on_line: &mut dyn FnMut(String),
    cancel: &dyn Fn() -> bool,
) -> Result<Option<String>, String> {
    if cancel() {
        return Err(CANCELLED.to_owned());
    }
    let path = build_path(tag, build_args, options);
    let failed = |e: io::Error| -> String {
        if cancel() {
            CANCELLED.to_owned()
        } else {
            format!("POST {path}: {e}")
        }
    };
    let mut stream =
        TcpStream::connect_timeout(&local_addr(port), REQUEST_TIMEOUT).map_err(|e| format!("POST {path}: {e}"))?;
    stream.set_read_timeout(Some(CANCEL_POLL)).map_err(|e| format!("POST {path}: {e}"))?;
    stream.set_write_timeout(Some(STREAM_TIMEOUT)).map_err(|e| format!("POST {path}: {e}"))?;
    write_request(&mut stream, port, "POST", &path, &[("Content-Type", "application/x-tar")], Some(context_tar))
        .map_err(failed)?;
    let mut reader = BufReader::new(Polled { stream, cancel, idle: STREAM_TIMEOUT, last: Instant::now() });
    let head = read_head(&mut reader).map_err(failed)?;
    let mut body = BodyReader::new(reader, &head);
    if !(200..300).contains(&head.status) {
        let mut bytes = Vec::new();
        body.by_ref().take(MAX_BODY_BYTES).read_to_end(&mut bytes).map_err(failed)?;
        return Err(error_message(head.status, &bytes));
    }
    read_build_stream(body, on_line, cancel)
}

/// A socket read that wakes every [`CANCEL_POLL`] to ask `cancel`. A read that gets nothing is retried; once
/// `cancel` says so the read fails with an error that [`CANCELLED`] replaces, and a read that gets nothing for
/// `idle` times out. The reader above it never sees a `WouldBlock`, so a half-read line is never lost.
struct Polled<'a> {
    stream: TcpStream,
    cancel: &'a dyn Fn() -> bool,
    idle: Duration,
    last: Instant,
}

impl Read for Polled<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.stream.read(buf) {
                Ok(n) => {
                    self.last = Instant::now();
                    return Ok(n);
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {
                    if (self.cancel)() {
                        return Err(io::Error::other(CANCELLED));
                    }
                    if self.last.elapsed() >= self.idle {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "the engine sent nothing for too long"));
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// The request target of `POST /build`: the tag, the forced removal of intermediate containers, the options,
/// and the build arguments as a JSON object when there are any.
fn build_path(tag: &str, build_args: &[(&str, &str)], options: BuildOptions) -> String {
    let mut path = format!("/build?t={}&rm=1&forcerm=1", encode_query(tag));
    if options.no_cache {
        path.push_str("&nocache=1");
    }
    if options.pull {
        path.push_str("&pull=1");
    }
    if !build_args.is_empty() {
        let map: serde_json::Map<String, serde_json::Value> =
            build_args.iter().map(|(name, value)| ((*name).to_owned(), json!(value))).collect();
        path.push_str("&buildargs=");
        path.push_str(&encode_query(&serde_json::Value::Object(map).to_string()));
    }
    path
}

/// What `GET /images/{name}/json` says about an image, as `myvm` needs it to run one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImageInfo {
    pub id: String,
    pub exposed_ports: Vec<(u16, Proto)>,
    pub env: Vec<String>,
    pub cmd: Vec<String>,
    pub entrypoint: Vec<String>,
    /// Container paths declared as `VOLUME` in the image.
    pub volumes: Vec<String>,
    pub size: u64,
}

#[derive(Deserialize)]
struct InspectImage {
    #[serde(rename = "Id", default)]
    id: String,
    #[serde(rename = "Size", default)]
    size: u64,
    #[serde(rename = "Config", default)]
    config: Option<ImageConfig>,
}

#[derive(Deserialize, Default)]
struct ImageConfig {
    #[serde(rename = "ExposedPorts", default)]
    exposed_ports: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(rename = "Env", default)]
    env: Option<Vec<String>>,
    #[serde(rename = "Cmd", default)]
    cmd: Option<Vec<String>>,
    #[serde(rename = "Entrypoint", default)]
    entrypoint: Option<Vec<String>>,
    #[serde(rename = "Volumes", default)]
    volumes: Option<BTreeMap<String, serde_json::Value>>,
}

/// Parse the body of `GET /images/{name}/json`.
pub fn parse_image_inspect(body: &[u8]) -> Result<ImageInfo, String> {
    let dto: InspectImage = serde_json::from_slice(body).map_err(|e| format!("image JSON: {e}"))?;
    let config = dto.config.unwrap_or_default();
    Ok(ImageInfo {
        id: dto.id,
        exposed_ports: config.exposed_ports.unwrap_or_default().keys().filter_map(|k| parse_port_key(k)).collect(),
        env: config.env.unwrap_or_default(),
        cmd: config.cmd.unwrap_or_default(),
        entrypoint: config.entrypoint.unwrap_or_default(),
        volumes: config.volumes.unwrap_or_default().into_keys().collect(),
        size: dto.size,
    })
}

/// Inspect an image by name or id.
pub fn inspect_image(port: u16, image_ref: &str) -> Result<ImageInfo, String> {
    let path = format!("/images/{}/json", encode_path(image_ref));
    let resp = get(port, &path, REQUEST_TIMEOUT).map_err(|e| format!("GET {path}: {e}"))?;
    if resp.status != 200 {
        return Err(error_message(resp.status, &resp.body));
    }
    parse_image_inspect(&resp.body)
}

/// One image of `GET /images/json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSummary {
    pub id: String,
    /// Tags such as `nginx:alpine`. Untagged images have none.
    pub tags: Vec<String>,
    pub size: u64,
    pub created: i64,
}

#[derive(Deserialize)]
struct ImageListEntry {
    #[serde(rename = "Id", default)]
    id: String,
    #[serde(rename = "RepoTags", default)]
    repo_tags: Option<Vec<String>>,
    #[serde(rename = "Size", default)]
    size: u64,
    #[serde(rename = "Created", default)]
    created: i64,
}

/// Every image on the engine, from `GET /images/json`.
pub fn list_images(port: u16) -> Result<Vec<ImageSummary>, String> {
    let resp = get(port, "/images/json", IMAGE_LIST_TIMEOUT).map_err(|e| format!("GET /images/json: {e}"))?;
    if resp.status != 200 {
        return Err(error_message(resp.status, &resp.body));
    }
    let list: Vec<ImageListEntry> =
        serde_json::from_slice(&resp.body).map_err(|e| format!("images JSON: {e}"))?;
    Ok(list
        .into_iter()
        .map(|e| ImageSummary {
            id: e.id,
            tags: e.repo_tags.unwrap_or_default().into_iter().filter(|t| t != "<none>:<none>").collect(),
            size: e.size,
            created: e.created,
        })
        .collect())
}

/// Remove an image by id or name. `force` removes it even when a stopped container uses it.
pub fn remove_image(port: u16, id: &str, force: bool) -> Result<(), String> {
    let path = format!("/images/{}?force={}", encode_path(id), u8::from(force));
    let resp = request_full(port, "DELETE", &path, &[], None, CONTAINER_ACTION_TIMEOUT)
        .map_err(|e| format!("DELETE {path}: {e}"))?;
    if (200..300).contains(&resp.status) {
        Ok(())
    } else {
        Err(error_message(resp.status, &resp.body))
    }
}

#[derive(Deserialize)]
struct VolumeReply {
    /// `null` for a volume without labels.
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
}

/// The labels of the volume `name`, or `None` when there is no such volume.
pub fn volume_labels(port: u16, name: &str) -> Result<Option<BTreeMap<String, String>>, String> {
    let path = format!("/volumes/{}", encode_path(name));
    let resp = get(port, &path, REQUEST_TIMEOUT).map_err(|e| format!("GET {path}: {e}"))?;
    match resp.status {
        200 => serde_json::from_slice::<VolumeReply>(&resp.body)
            .map(|v| Some(v.labels.unwrap_or_default()))
            .map_err(|e| format!("volume JSON: {e}")),
        404 => Ok(None),
        status => Err(error_message(status, &resp.body)),
    }
}

/// Delete the volume `name` and everything in it. The engine refuses while a container uses it.
pub fn remove_volume(port: u16, name: &str) -> Result<(), String> {
    let path = format!("/volumes/{}", encode_path(name));
    let resp = request(port, "DELETE", &path, CONTAINER_ACTION_TIMEOUT).map_err(|e| format!("DELETE {path}: {e}"))?;
    match resp.status {
        // 404: it is already gone.
        200..=299 | 404 => Ok(()),
        status => Err(error_message(status, &resp.body)),
    }
}

/// A named volume from `GET /volumes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInfo {
    pub name: String,
    pub driver: String,
    /// Labels the volume was created with. A volume without labels has none.
    pub labels: BTreeMap<String, String>,
    pub created_at: Option<String>,
}

#[derive(Deserialize)]
struct VolumeEntry {
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Driver", default)]
    driver: String,
    /// `null` for a volume without labels.
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
    #[serde(rename = "CreatedAt", default)]
    created_at: Option<String>,
}

#[derive(Deserialize)]
struct VolumeList {
    /// `null` when there are no volumes.
    #[serde(rename = "Volumes", default)]
    volumes: Option<Vec<VolumeEntry>>,
}

/// Parse the body of `GET /volumes`, which is `{"Volumes": [...]}` (with `null` for none).
pub fn parse_volume_list(body: &[u8]) -> Result<Vec<VolumeInfo>, String> {
    let list: VolumeList = serde_json::from_slice(body).map_err(|e| format!("volumes JSON: {e}"))?;
    Ok(list
        .volumes
        .unwrap_or_default()
        .into_iter()
        .map(|v| VolumeInfo {
            name: v.name,
            driver: v.driver,
            labels: v.labels.unwrap_or_default(),
            created_at: v.created_at,
        })
        .collect())
}

/// Every named volume on the engine, from `GET /volumes`.
pub fn list_volumes(port: u16) -> Result<Vec<VolumeInfo>, String> {
    let resp = get(port, "/volumes", REQUEST_TIMEOUT).map_err(|e| format!("GET /volumes: {e}"))?;
    if resp.status != 200 {
        return Err(error_message(resp.status, &resp.body));
    }
    parse_volume_list(&resp.body)
}

/// Whether `name` is a valid volume name: a letter or digit first, then letters, digits, `_`, `.` or
/// `-`, and two characters at least (the engine's rule).
pub fn valid_volume_name(name: &str) -> bool {
    name.len() >= 2
        && name.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Create the named volume `name` with `labels` (`POST /volumes/create`). A volume that already exists
/// counts as success: the engine answers 409 for a name in use, and the volume is then left as it is.
pub fn create_volume(port: u16, name: &str, labels: &BTreeMap<String, String>) -> Result<(), String> {
    if !valid_volume_name(name) {
        return Err(format!("'{name}' is not a valid volume name"));
    }
    let resp = post_json(port, "/volumes/create", &json!({"Name": name, "Labels": labels}), REQUEST_TIMEOUT)?;
    if (200..300).contains(&resp.status) {
        return Ok(());
    }
    if resp.status == 409 && volume_labels(port, name)?.is_some() {
        return Ok(());
    }
    Err(error_message(resp.status, &resp.body))
}

/// One hit of `GET /images/search` (Docker Hub).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    pub name: String,
    pub description: String,
    pub stars: u64,
    pub official: bool,
}

#[derive(Deserialize)]
struct SearchEntry {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    star_count: u64,
    #[serde(default)]
    is_official: bool,
}

/// Search the registry for `term`, at most `limit` results.
pub fn search_images(port: u16, term: &str, limit: usize) -> Result<Vec<SearchResult>, String> {
    let path = format!("/images/search?term={}&limit={limit}", encode_query(term));
    let resp = get(port, &path, REQUEST_TIMEOUT).map_err(|e| format!("GET {path}: {e}"))?;
    if resp.status != 200 {
        return Err(error_message(resp.status, &resp.body));
    }
    let list: Vec<SearchEntry> = serde_json::from_slice(&resp.body).map_err(|e| format!("search JSON: {e}"))?;
    Ok(list
        .into_iter()
        .map(|e| SearchResult { name: e.name, description: e.description, stars: e.star_count, official: e.is_official })
        .collect())
}

/// A host port mapping of a container: `host` on the Windows side reaches `container` inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortMap {
    pub host: u16,
    pub container: u16,
    pub proto: Proto,
}

/// Everything `POST /containers/create` needs. Built by [`crate::docker::templates`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContainerSpec {
    pub name: String,
    pub image: String,
    pub cmd: Option<Vec<String>>,
    pub entrypoint: Option<Vec<String>>,
    pub env: Vec<String>,
    /// Allocate a pseudo-terminal for the main process.
    pub tty: bool,
    pub open_stdin: bool,
    pub ports: Vec<PortMap>,
    /// Named volumes: `(volume name, container path)`.
    pub volumes: Vec<(String, String)>,
    /// Labels for the volumes this container creates. A volume that already exists keeps its own.
    pub volume_labels: BTreeMap<String, String>,
    /// Bind mounts: `(path on the engine's filesystem, container path)`. The engine runs in the
    /// MyVM guest, so these are guest paths, such as `/var/run/docker.sock`.
    pub binds: Vec<(String, String)>,
    /// Read-only bind mounts, as `(path on the engine's filesystem, container path)`.
    pub binds_ro: Vec<(String, String)>,
    /// Host device paths passed into the container, such as `/dev/snd`. Each is mounted at the same path with
    /// read, write and mknod permission (`--device`).
    pub devices: Vec<String>,
    /// Run with full privileges (`--privileged`), as the desktop container needs.
    pub privileged: bool,
    /// Network mode, such as `host`. `None` keeps the engine's default bridge network.
    pub network_mode: Option<String>,
    /// PID namespace mode, `host` to see the engine VM's processes (the shares helper needs PID 1). `None` keeps a
    /// private namespace.
    pub pid_mode: Option<String>,
    /// Size of `/dev/shm` in bytes. `None` keeps the engine's default (64 MiB).
    pub shm_size: Option<u64>,
    pub restart_unless_stopped: bool,
    /// Restart only after a failure, at most this many times (`on-failure:N`). A clean exit stays stopped.
    /// Takes precedence over `restart_unless_stopped`, which it replaces when set.
    pub restart_on_failure: Option<u32>,
    pub labels: BTreeMap<String, String>,
}

/// The JSON body of `POST /containers/create`.
pub fn create_body(spec: &ContainerSpec) -> serde_json::Value {
    let mut body = json!({
        "Image": spec.image,
        "Env": spec.env,
        "Tty": spec.tty,
        "OpenStdin": spec.open_stdin,
        "Labels": spec.labels,
    });
    if let Some(cmd) = &spec.cmd {
        body["Cmd"] = json!(cmd);
    }
    if let Some(entrypoint) = &spec.entrypoint {
        body["Entrypoint"] = json!(entrypoint);
    }

    let mut exposed = serde_json::Map::new();
    let mut bindings = serde_json::Map::new();
    for p in &spec.ports {
        let key = format!("{}/{}", p.container, p.proto.as_str());
        exposed.insert(key.clone(), json!({}));
        let entry = bindings.entry(key).or_insert_with(|| json!([]));
        if let Some(list) = entry.as_array_mut() {
            list.push(json!({"HostIp": "0.0.0.0", "HostPort": p.host.to_string()}));
        }
    }
    body["ExposedPorts"] = serde_json::Value::Object(exposed);

    let mut mounts: Vec<serde_json::Value> = spec
        .volumes
        .iter()
        .map(|(name, target)| {
            let mut mount = json!({"Type": "volume", "Source": name, "Target": target});
            if !spec.volume_labels.is_empty() {
                mount["VolumeOptions"] = json!({"Labels": spec.volume_labels});
            }
            mount
        })
        .collect();
    // CreateMountpoint: the engine makes a missing host folder, as `-v` does. Without it a mount whose source
    // is absent fails the create (the dock's /srv/myvm is such a folder on a fresh engine).
    mounts.extend(spec.binds.iter().map(|(source, target)| {
        json!({"Type": "bind", "Source": source, "Target": target, "BindOptions": {"CreateMountpoint": true}})
    }));

    let mut host_config = json!({"PortBindings": bindings, "Mounts": mounts});
    if !spec.binds_ro.is_empty() {
        let ro: Vec<String> = spec.binds_ro.iter().map(|(source, target)| format!("{source}:{target}:ro")).collect();
        host_config["Binds"] = json!(ro);
    }
    if !spec.devices.is_empty() {
        let devices: Vec<serde_json::Value> = spec
            .devices
            .iter()
            .map(|path| json!({"PathOnHost": path, "PathInContainer": path, "CgroupPermissions": "rwm"}))
            .collect();
        host_config["Devices"] = json!(devices);
    }
    if spec.privileged {
        host_config["Privileged"] = json!(true);
    }
    if let Some(mode) = &spec.network_mode {
        host_config["NetworkMode"] = json!(mode);
    }
    if let Some(mode) = &spec.pid_mode {
        host_config["PidMode"] = json!(mode);
    }
    if let Some(bytes) = spec.shm_size {
        host_config["ShmSize"] = json!(bytes);
    }
    if let Some(retries) = spec.restart_on_failure {
        host_config["RestartPolicy"] = json!({"Name": "on-failure", "MaximumRetryCount": retries});
    } else if spec.restart_unless_stopped {
        host_config["RestartPolicy"] = json!({"Name": "unless-stopped"});
    }
    body["HostConfig"] = host_config;
    body
}

#[derive(Deserialize)]
struct IdReply {
    #[serde(rename = "Id")]
    id: String,
}

/// Create a container named `name` from a finished JSON body, as [`create_body`] builds one or as an
/// edited inspect result gives one. Returns its id. The errors are those of [`create_container`].
pub fn create_container_from_body(port: u16, name: &str, body: &serde_json::Value) -> Result<String, String> {
    if !valid_container_ref(name) {
        return Err(format!("'{name}' is not a valid container name"));
    }
    let path = format!("/containers/create?name={}", encode_query(name));
    let resp = post_json(port, &path, body, REQUEST_TIMEOUT)?;
    match resp.status {
        200..=299 => serde_json::from_slice::<IdReply>(&resp.body)
            .map(|r| r.id)
            .map_err(|e| format!("create reply JSON: {e}")),
        409 => Err(format!("a container named '{name}' already exists")),
        404 => Err(format!(
            "image '{}' is not on the engine yet",
            body.get("Image").and_then(serde_json::Value::as_str).unwrap_or_default()
        )),
        status => Err(error_message(status, &resp.body)),
    }
}

/// Create a container from `spec` and return its id. A name that is taken is reported as such.
pub fn create_container(port: u16, spec: &ContainerSpec) -> Result<String, String> {
    create_container_from_body(port, &spec.name, &create_body(spec))
}

/// Container details from `GET /containers/{id}/json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerInfo {
    pub id: String,
    /// Name without the leading slash.
    pub name: String,
    pub image: String,
    /// `created`, `running`, `exited`, ...
    pub state: String,
    pub tty: bool,
    pub labels: BTreeMap<String, String>,
    /// `(host port, container port)` for TCP ports published while the container runs.
    pub published: Vec<(u16, u16)>,
    /// Host ports the container is set up to publish, running or not.
    pub configured_host_ports: Vec<u16>,
}

type PortTable = Option<BTreeMap<String, Option<Vec<HostBinding>>>>;

#[derive(Deserialize)]
struct HostBinding {
    #[serde(rename = "HostPort", default)]
    host_port: String,
}

#[derive(Deserialize)]
struct InspectContainer {
    #[serde(rename = "Id", default)]
    id: String,
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "State", default)]
    state: InspectState,
    #[serde(rename = "Config", default)]
    config: InspectConfig,
    #[serde(rename = "NetworkSettings", default)]
    network: InspectNetwork,
    #[serde(rename = "HostConfig", default)]
    host_config: InspectHostConfig,
}

#[derive(Deserialize, Default)]
struct InspectState {
    #[serde(rename = "Status", default)]
    status: String,
}

#[derive(Deserialize, Default)]
struct InspectConfig {
    #[serde(rename = "Image", default)]
    image: String,
    #[serde(rename = "Tty", default)]
    tty: bool,
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize, Default)]
struct InspectNetwork {
    #[serde(rename = "Ports", default)]
    ports: PortTable,
}

#[derive(Deserialize, Default)]
struct InspectHostConfig {
    #[serde(rename = "PortBindings", default)]
    port_bindings: PortTable,
}

/// Parse the body of `GET /containers/{id}/json`.
pub fn parse_container_inspect(body: &[u8]) -> Result<ContainerInfo, String> {
    let dto: InspectContainer = serde_json::from_slice(body).map_err(|e| format!("container JSON: {e}"))?;
    let mut published = BTreeSet::new();
    for (key, bindings) in dto.network.ports.iter().flatten() {
        let Some((container, Proto::Tcp)) = parse_port_key(key) else { continue };
        for b in bindings.iter().flatten() {
            if let Ok(host) = b.host_port.parse::<u16>() {
                published.insert((host, container));
            }
        }
    }
    let mut configured = BTreeSet::new();
    for bindings in dto.host_config.port_bindings.iter().flat_map(BTreeMap::values) {
        for b in bindings.iter().flatten() {
            if let Ok(host) = b.host_port.parse::<u16>() {
                configured.insert(host);
            }
        }
    }
    Ok(ContainerInfo {
        id: dto.id,
        name: dto.name.trim_start_matches('/').to_owned(),
        image: dto.config.image,
        state: dto.state.status,
        tty: dto.config.tty,
        labels: dto.config.labels.unwrap_or_default(),
        published: published.into_iter().collect(),
        configured_host_ports: configured.into_iter().collect(),
    })
}

/// Inspect a container by id or name.
pub fn inspect_container(port: u16, id: &str) -> Result<ContainerInfo, String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    let path = format!("/containers/{id}/json");
    let resp = get(port, &path, REQUEST_TIMEOUT).map_err(|e| format!("GET {path}: {e}"))?;
    if resp.status != 200 {
        return Err(error_message(resp.status, &resp.body));
    }
    parse_container_inspect(&resp.body)
}

/// Container details as the engine sends them (`GET /containers/{id}/json`), for code that needs more
/// than [`ContainerInfo`] keeps. The edit flow reads the whole document this way.
pub fn inspect_container_raw(port: u16, id: &str) -> Result<serde_json::Value, String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    let path = format!("/containers/{id}/json");
    let resp = get(port, &path, REQUEST_TIMEOUT).map_err(|e| format!("GET {path}: {e}"))?;
    if resp.status != 200 {
        return Err(error_message(resp.status, &resp.body));
    }
    serde_json::from_slice(&resp.body).map_err(|e| format!("container JSON: {e}"))
}

/// Image details as the engine sends them (`GET /images/{name}/json`).
pub fn inspect_image_raw(port: u16, image_ref: &str) -> Result<serde_json::Value, String> {
    let path = format!("/images/{}/json", encode_path(image_ref));
    let resp = get(port, &path, REQUEST_TIMEOUT).map_err(|e| format!("GET {path}: {e}"))?;
    if resp.status != 200 {
        return Err(error_message(resp.status, &resp.body));
    }
    serde_json::from_slice(&resp.body).map_err(|e| format!("image JSON: {e}"))
}

/// Whether a container called `name` (or with that id) exists: `GET /containers/{name}/json` answers
/// 200 when it does and 404 when it does not. Stopped containers count.
pub fn container_exists(port: u16, name: &str) -> Result<bool, String> {
    if !valid_container_ref(name) {
        return Err(format!("'{name}' is not a valid container name"));
    }
    let path = format!("/containers/{name}/json");
    let resp = get(port, &path, REQUEST_TIMEOUT).map_err(|e| format!("GET {path}: {e}"))?;
    match resp.status {
        200 => Ok(true),
        404 => Ok(false),
        status => Err(error_message(status, &resp.body)),
    }
}

/// Stop the container `id`, giving it 10 seconds to exit before the engine kills it
/// (`POST /containers/{id}/stop?t=10`). A container that is already stopped (HTTP 304) is a success.
pub fn stop_container(port: u16, id: &str) -> Result<(), String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    let path = format!("/containers/{id}/stop?t=10");
    let resp = request_full(port, "POST", &path, &[], None, CONTAINER_ACTION_TIMEOUT)
        .map_err(|e| format!("POST {path}: {e}"))?;
    match resp.status {
        200..=299 | 304 => Ok(()),
        status => Err(error_message(status, &resp.body)),
    }
}

/// Rename the container `id` to `new_name` (`POST /containers/{id}/rename?name=`). Both the id and the new
/// name must pass [`valid_container_ref`], so an empty name is refused before any request is sent.
pub fn rename_container(port: u16, id: &str, new_name: &str) -> Result<(), String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    if !valid_container_ref(new_name) {
        return Err(format!("'{new_name}' is not a valid container name"));
    }
    let path = format!("/containers/{id}/rename?name={}", encode_query(new_name));
    let resp = request_full(port, "POST", &path, &[], None, CONTAINER_ACTION_TIMEOUT)
        .map_err(|e| format!("POST {path}: {e}"))?;
    if (200..300).contains(&resp.status) {
        Ok(())
    } else {
        Err(error_message(resp.status, &resp.body))
    }
}

/// Remove the container `id` (`DELETE /containers/{id}?force=&v=0`). `force` removes it while it runs.
/// Anonymous volumes stay (`v=0`), and a container's named volumes are never removed with it. An id that
/// is already gone (HTTP 404) counts as removed.
pub fn remove_container(port: u16, id: &str, force: bool) -> Result<(), String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    let path = format!("/containers/{id}?force={}&v=0", u8::from(force));
    let resp = request_full(port, "DELETE", &path, &[], None, CONTAINER_ACTION_TIMEOUT)
        .map_err(|e| format!("DELETE {path}: {e}"))?;
    match resp.status {
        200..=299 | 404 => Ok(()),
        status => Err(error_message(status, &resp.body)),
    }
}

/// One path that differs between a container and its image, from `GET /containers/{id}/changes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub kind: ChangeKind,
}

/// How a path differs from the image: the engine's `Kind` 0, 1 and 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Modified,
    Added,
    Deleted,
}

#[derive(Deserialize)]
struct RawChange {
    #[serde(rename = "Path", default)]
    path: String,
    #[serde(rename = "Kind", default)]
    kind: u8,
}

/// Parse the body of `GET /containers/{id}/changes`: a list, or `null` when nothing differs from the image.
pub fn parse_changes(body: &[u8]) -> Result<Vec<Change>, String> {
    let raw: Option<Vec<RawChange>> = serde_json::from_slice(body).map_err(|e| format!("changes JSON: {e}"))?;
    raw.unwrap_or_default()
        .into_iter()
        .map(|c| {
            let kind = match c.kind {
                0 => ChangeKind::Modified,
                1 => ChangeKind::Added,
                2 => ChangeKind::Deleted,
                other => return Err(format!("unknown change kind {other} for {}", c.path)),
            };
            Ok(Change { path: c.path, kind })
        })
        .collect()
}

/// What differs between the container `id` and its image (`GET /containers/{id}/changes`).
pub fn container_changes(port: u16, id: &str) -> Result<Vec<Change>, String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    // Walking a large filesystem takes a while, so this has the long timeout.
    let path = format!("/containers/{id}/changes");
    let resp = get(port, &path, CONTAINER_ACTION_TIMEOUT).map_err(|e| format!("GET {path}: {e}"))?;
    if resp.status != 200 {
        return Err(error_message(resp.status, &resp.body));
    }
    parse_changes(&resp.body)
}

/// Counts of the changes between a container and its image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChangeSummary {
    pub added: usize,
    pub modified: usize,
    pub deleted: usize,
}

/// How many changes are additions, modifications and deletions.
pub fn container_changes_summary(changes: &[Change]) -> ChangeSummary {
    let mut summary = ChangeSummary::default();
    for change in changes {
        match change.kind {
            ChangeKind::Added => summary.added += 1,
            ChangeKind::Modified => summary.modified += 1,
            ChangeKind::Deleted => summary.deleted += 1,
        }
    }
    summary
}

/// What `docker commit` needs: the new image's name and tag, its comment and author, whether to pause the
/// container while it is captured, and Dockerfile instructions to apply to the new image (for example
/// `CMD ["sh"]` or `ENV A=1`). An empty `repo` makes a dangling image, which MyVM never asks for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommitSpec {
    pub repo: String,
    pub tag: String,
    pub comment: String,
    pub author: String,
    pub pause: bool,
    pub changes: Vec<String>,
}

/// The request target of `POST /commit` for container `container` and `spec`. Every value is percent-encoded,
/// and each change is its own `changes` parameter.
pub fn commit_path(container: &str, spec: &CommitSpec) -> String {
    let mut path = format!(
        "/commit?container={}&repo={}&tag={}&comment={}&author={}&pause={}",
        encode_query(container),
        encode_query(&spec.repo),
        encode_query(&spec.tag),
        encode_query(&spec.comment),
        encode_query(&spec.author),
        if spec.pause { "true" } else { "false" },
    );
    for change in &spec.changes {
        let _ = write!(path, "&changes={}", encode_query(change));
    }
    path
}

#[derive(Deserialize)]
struct CommitReply {
    #[serde(rename = "Id")]
    id: String,
}

/// Commit container `container` as the image `spec.repo:spec.tag` (`POST /commit`). Returns the new image's id.
/// The container keeps running (or stays stopped); `spec.pause` decides whether it is paused meanwhile. The name
/// and tag are checked first, so an invalid one is refused without a request.
pub fn commit_container(port: u16, container: &str, spec: &CommitSpec) -> Result<String, String> {
    if !valid_container_ref(container) {
        return Err(format!("'{container}' is not a container id"));
    }
    if !valid_image_repo(&spec.repo) {
        return Err(format!("'{}' is not a valid image name", spec.repo));
    }
    if !valid_image_tag(&spec.tag) {
        return Err(format!("'{}' is not a valid image tag", spec.tag));
    }
    let path = commit_path(container, spec);
    let resp = request_full(port, "POST", &path, &[("Content-Type", "application/json")], Some(b"{}"), CONTAINER_ACTION_TIMEOUT)
        .map_err(|e| format!("POST {path}: {e}"))?;
    if !(200..300).contains(&resp.status) {
        return Err(error_message(resp.status, &resp.body));
    }
    serde_json::from_slice::<CommitReply>(&resp.body).map(|r| r.id).map_err(|e| format!("commit JSON: {e}"))
}

/// Whether `text` is a repository name the engine accepts: lowercase path components of letters and digits joined
/// by single `.`, `_` or `-` (`[a-z0-9]+(?:[._-][a-z0-9]+)*`), separated by `/`, with an optional registry host
/// first (a host has a dot or a port, or is `localhost`). The whole name is at most 255 bytes.
pub fn valid_image_repo(text: &str) -> bool {
    if text.is_empty() || text.len() > 255 {
        return false;
    }
    let mut parts: Vec<&str> = text.split('/').collect();
    let has_host = parts.len() > 1 && (parts[0].contains('.') || parts[0].contains(':') || parts[0] == "localhost");
    if has_host && !valid_registry_host(parts[0]) {
        return false;
    }
    if has_host {
        parts.remove(0);
    }
    !parts.is_empty() && parts.iter().all(|part| valid_path_component(part))
}

/// `host` or `host:port`, where the host is dot-separated labels of letters, digits and inner hyphens.
fn valid_registry_host(text: &str) -> bool {
    let (host, port) = match text.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (text, None),
    };
    let port_ok = port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()));
    let label_ok = |label: &str| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    port_ok && !host.is_empty() && host.split('.').all(label_ok)
}

/// One path component: lowercase letters and digits, with single `.`, `_` or `-` between them.
fn valid_path_component(text: &str) -> bool {
    let mut previous_separator = true;
    for b in text.bytes() {
        match b {
            b'a'..=b'z' | b'0'..=b'9' => previous_separator = false,
            b'.' | b'_' | b'-' if !previous_separator => previous_separator = true,
            _ => return false,
        }
    }
    !text.is_empty() && !previous_separator
}

/// Whether `text` is a tag the engine accepts: `[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}`.
pub fn valid_image_tag(text: &str) -> bool {
    let mut bytes = text.bytes();
    let first_ok = bytes.next().is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_');
    first_ok
        && text.len() <= 128
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Header of a `HEAD /containers/{id}/archive` reply: the path's stat, as base64 of a JSON object.
const PATH_STAT_HEADER: &str = "X-Docker-Container-Path-Stat";
/// Go's `os.FileMode` bits, as the engine reports them in a path stat: directory and symbolic link.
const GO_MODE_DIR: u32 = 1 << 31;
const GO_MODE_SYMLINK: u32 = 1 << 27;

/// What a path is inside a container, from `HEAD /containers/{id}/archive?path=`. The path is not followed when
/// it is a symbolic link: the link itself is described.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathStat {
    /// The base name of the path.
    pub name: String,
    pub size: u64,
    /// Permission bits only (`0o777` at most).
    pub mode: u32,
    pub is_dir: bool,
    pub is_symlink: bool,
    /// Where the link points, as the link holds it. Empty unless `is_symlink`.
    pub link_target: String,
}

#[derive(Deserialize)]
struct PathStatJson {
    #[serde(rename = "name", default)]
    name: String,
    #[serde(rename = "size", default)]
    size: u64,
    #[serde(rename = "mode", default)]
    mode: u32,
    #[serde(rename = "linkTarget", default)]
    link_target: String,
}

/// The stat of `path` in container `id`, from `HEAD /containers/{id}/archive?path=`. Works on a stopped
/// container. `Ok(None)` when the engine answers 404, which it does for a missing path and for a missing
/// container alike.
pub fn stat_path(port: u16, id: &str, path: &str) -> Result<Option<PathStat>, String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    let target = format!("/containers/{id}/archive?path={}", encode_query(path));
    let resp = head_request(port, &target, REQUEST_TIMEOUT).map_err(|e| format!("HEAD {target}: {e}"))?;
    if resp.status == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&resp.status) {
        return Err(error_message(resp.status, &resp.body));
    }
    let encoded = resp.header(PATH_STAT_HEADER).ok_or_else(|| "the engine sent no path stat".to_owned())?;
    let json = decode_base64(encoded)?;
    let stat: PathStatJson = serde_json::from_slice(&json).map_err(|e| format!("path stat JSON: {e}"))?;
    Ok(Some(PathStat {
        name: stat.name,
        size: stat.size,
        mode: stat.mode & 0o777,
        is_dir: stat.mode & GO_MODE_DIR != 0,
        is_symlink: stat.mode & GO_MODE_SYMLINK != 0,
        link_target: stat.link_target,
    }))
}

/// The tar archive of `path` in container `id`, from `GET /containers/{id}/archive?path=`: one entry for a
/// file, or the directory and what is under it. Works on a stopped container. The reply is capped at 8 MiB.
pub fn get_archive(port: u16, id: &str, path: &str) -> Result<Vec<u8>, String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    let target = format!("/containers/{id}/archive?path={}", encode_query(path));
    let resp = request_full(port, "GET", &target, &[], None, CONTAINER_ACTION_TIMEOUT)
        .map_err(|e| format!("GET {target}: {e}"))?;
    if !(200..300).contains(&resp.status) {
        return Err(error_message(resp.status, &resp.body));
    }
    Ok(resp.body)
}

/// Unpack the tar archive `tar` into directory `dir` of container `id`, from `PUT /containers/{id}/archive?path=`.
/// The directory must exist. Works on a stopped container. Files take the owner the archive gives them (root).
pub fn put_archive(port: u16, id: &str, dir: &str, tar: &[u8]) -> Result<(), String> {
    put_archive_timeout(port, id, dir, tar, CONTAINER_ACTION_TIMEOUT)
}

/// [`put_archive`] with a timeout of its own, for an archive too big for the default one (a drop of many files).
pub fn put_archive_timeout(port: u16, id: &str, dir: &str, tar: &[u8], timeout: Duration) -> Result<(), String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    let target = format!("/containers/{id}/archive?path={}", encode_query(dir));
    let resp = request_full(port, "PUT", &target, &[("Content-Type", "application/x-tar")], Some(tar), timeout)
    .map_err(|e| format!("PUT {target}: {e}"))?;
    if (200..300).contains(&resp.status) {
        Ok(())
    } else {
        Err(error_message(resp.status, &resp.body))
    }
}

/// The frames of a non-TTY stream as `(stream, payload)`: stream 1 is stdout and 2 is stderr.
///
/// Each frame is an 8-byte header `[stream, 0, 0, 0, size as big-endian u32]` followed by `size` bytes. A
/// truncated payload keeps what arrived, and a truncated header at the very end is dropped. Data that does
/// not start with a frame header is one stdout frame.
fn split_frames(mut data: &[u8]) -> Vec<(u8, &[u8])> {
    let mut frames = Vec::new();
    while !data.is_empty() {
        let stream = data[0];
        let looks_framed = matches!(stream, 0..=2) && data.iter().skip(1).take(3).all(|&b| b == 0);
        if !looks_framed {
            frames.push((1, data));
            break;
        }
        if data.len() < 8 {
            break;
        }
        let size = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
        data = &data[8..];
        let take = size.min(data.len());
        frames.push((stream, &data[..take]));
        data = &data[take..];
    }
    frames
}

/// Split a non-TTY log stream into its payload bytes (stdout and stderr, in arrival order). See
/// [`split_frames`] for the framing. Data without a frame header passes through unchanged.
pub fn demux_frames(data: &[u8]) -> Vec<u8> {
    split_frames(data).into_iter().flat_map(|(_, payload)| payload.iter().copied()).collect()
}

/// Split a non-TTY exec or log stream into stdout and stderr, each in arrival order. Stream 0 (stdin) is
/// not expected in output and is counted as stdout.
pub fn demux_streams(data: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    for (stream, payload) in split_frames(data) {
        if stream == 2 {
            stderr.extend_from_slice(payload);
        } else {
            stdout.extend_from_slice(payload);
        }
    }
    (stdout, stderr)
}

/// The last `tail` lines of a container's output (`0` means all of it), with optional timestamps.
/// Output from a container without a TTY is demultiplexed; a TTY container's output is raw.
/// ANSI escape codes are left in place.
pub fn container_logs(port: u16, id: &str, tail: usize, timestamps: bool) -> Result<String, String> {
    let info = inspect_container(port, id)?;
    let tail_arg = if tail == 0 { "all".to_owned() } else { tail.to_string() };
    let path = format!(
        "/containers/{id}/logs?stdout=1&stderr=1&tail={tail_arg}&timestamps={}",
        u8::from(timestamps)
    );
    let resp = request_full(port, "GET", &path, &[], None, LOGS_TIMEOUT).map_err(|e| format!("GET {path}: {e}"))?;
    if !(200..300).contains(&resp.status) {
        return Err(error_message(resp.status, &resp.body));
    }
    let bytes = if info.tty { resp.body } else { demux_frames(&resp.body) };
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Deserialize)]
struct ExecState {
    #[serde(rename = "Running", default)]
    running: bool,
    /// `null` while the exec is still running.
    #[serde(rename = "ExitCode", default)]
    exit_code: Option<i64>,
}

/// Create an exec instance in container `id` that runs `cmd` with stdin, stdout and stderr
/// attached. Returns the exec id, to pass to [`exec_start_hijacked`].
pub fn exec_create(port: u16, id: &str, cmd: &[String], tty: bool) -> Result<String, String> {
    exec_create_as(port, id, cmd, &[], None, tty)
}

/// [`exec_create`] with `env` (`NAME=value` strings, added to the container's environment) and `user` (such as
/// `root`, or `uid:gid`; `None` keeps the container's user). Empty `env` and `None` user are left out of the body.
pub fn exec_create_as(
    port: u16,
    id: &str,
    cmd: &[String],
    env: &[String],
    user: Option<&str>,
    tty: bool,
) -> Result<String, String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    let mut body = json!({
        "AttachStdin": true,
        "AttachStdout": true,
        "AttachStderr": true,
        "Tty": tty,
        "Cmd": cmd,
    });
    if !env.is_empty() {
        body["Env"] = json!(env);
    }
    if let Some(user) = user {
        body["User"] = json!(user);
    }
    let resp = post_json(port, &format!("/containers/{id}/exec"), &body, REQUEST_TIMEOUT)?;
    if !(200..300).contains(&resp.status) {
        return Err(error_message(resp.status, &resp.body));
    }
    serde_json::from_slice::<IdReply>(&resp.body).map(|r| r.id).map_err(|e| format!("exec JSON: {e}"))
}

/// The exit code of a finished exec instance, or `None` while it is still running.
pub fn exec_exit_code(port: u16, exec_id: &str) -> Result<Option<i64>, String> {
    if !valid_container_ref(exec_id) {
        return Err(format!("'{exec_id}' is not an exec id"));
    }
    let path = format!("/exec/{exec_id}/json");
    let resp = get(port, &path, REQUEST_TIMEOUT).map_err(|e| format!("GET {path}: {e}"))?;
    if resp.status != 200 {
        return Err(error_message(resp.status, &resp.body));
    }
    let state: ExecState = serde_json::from_slice(&resp.body).map_err(|e| format!("exec JSON: {e}"))?;
    Ok(if state.running { None } else { Some(state.exit_code.unwrap_or(0)) })
}

/// Start `cmd` in container `id` as a detached exec instance whose environment is the container's plus
/// `env` (`NAME=value` strings). Nothing is attached, so the program runs on its own and
/// [`exec_exit_code`] reports when it finishes. Returns the exec id.
pub fn exec_start_detached(port: u16, id: &str, cmd: &[String], env: &[String]) -> Result<String, String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    let body = json!({"Cmd": cmd, "Env": env});
    let resp = post_json(port, &format!("/containers/{id}/exec"), &body, REQUEST_TIMEOUT)?;
    if !(200..300).contains(&resp.status) {
        return Err(error_message(resp.status, &resp.body));
    }
    let exec_id = serde_json::from_slice::<IdReply>(&resp.body)
        .map(|r| r.id)
        .map_err(|e| format!("exec JSON: {e}"))?;
    let path = format!("/exec/{exec_id}/start");
    let resp = post_json(port, &path, &json!({"Detach": true, "Tty": false}), REQUEST_TIMEOUT)?;
    if !(200..300).contains(&resp.status) {
        return Err(error_message(resp.status, &resp.body));
    }
    Ok(exec_id)
}

/// A connection hijacked by an exec start with a TTY. Reading yields the program's output;
/// [`HijackedStream::into_parts`] splits off a writer for keystrokes. Bytes that arrived in the same
/// packet as the reply headers are kept, not lost.
pub struct HijackedStream {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl HijackedStream {
    /// The output reader (which still holds any bytes read past the headers) and a writer, a clone
    /// of the same socket.
    pub fn into_parts(self) -> (BufReader<TcpStream>, TcpStream) {
        (self.reader, self.writer)
    }
}

impl Read for HijackedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

/// Start an exec instance and hijack its connection (`POST /exec/{id}/start` with an upgrade).
/// The engine answers `101 UPGRADED` (or `200`), and after that the socket carries the program's
/// raw terminal stream in both directions.
pub fn exec_start_hijacked(port: u16, exec_id: &str, tty: bool) -> Result<HijackedStream, String> {
    if !valid_container_ref(exec_id) {
        return Err(format!("'{exec_id}' is not an exec id"));
    }
    let path = format!("/exec/{exec_id}/start");
    let body = format!(r#"{{"Detach":false,"Tty":{tty}}}"#);
    let mut stream = connect(port, REQUEST_TIMEOUT).map_err(|e| format!("POST {path}: {e}"))?;
    // The session is interactive and may be silent for a long time, so neither reads nor writes
    // time out. The writer half is a clone of this socket and shares these settings.
    stream.set_read_timeout(None).map_err(|e| format!("POST {path}: {e}"))?;
    stream.set_write_timeout(None).map_err(|e| format!("POST {path}: {e}"))?;
    let headers = [("Connection", "Upgrade"), ("Upgrade", "tcp"), ("Content-Type", "application/json")];
    write_request(&mut stream, port, "POST", &path, &headers, Some(body.as_bytes()))
        .map_err(|e| format!("POST {path}: {e}"))?;
    let mut reader = BufReader::new(stream);
    let head = read_head(&mut reader).map_err(|e| format!("POST {path}: {e}"))?;
    if head.status != 101 && head.status != 200 {
        let mut bytes = Vec::new();
        BodyReader::new(reader, &head)
            .take(64 * 1024)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("POST {path}: {e}"))?;
        return Err(error_message(head.status, &bytes));
    }
    let writer = reader.get_ref().try_clone().map_err(|e| format!("exec socket: {e}"))?;
    Ok(HijackedStream { reader, writer })
}

/// Tell an exec instance its terminal size (`POST /exec/{id}/resize?h=&w=`).
pub fn exec_resize(port: u16, exec_id: &str, rows: u16, cols: u16) -> Result<(), String> {
    if !valid_container_ref(exec_id) {
        return Err(format!("'{exec_id}' is not an exec id"));
    }
    let path = format!("/exec/{exec_id}/resize?h={rows}&w={cols}");
    let resp = request_full(port, "POST", &path, &[], None, REQUEST_TIMEOUT).map_err(|e| format!("POST {path}: {e}"))?;
    if (200..300).contains(&resp.status) {
        Ok(())
    } else {
        Err(error_message(resp.status, &resp.body))
    }
}

/// What a command printed, split by stream, and its exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub exit_code: i64,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Most output (stdout and stderr together) that [`exec_capture`] keeps. A command that prints more fails.
pub const EXEC_OUTPUT_MAX: usize = 1 << 20;
/// Most raw stream bytes [`exec_capture`] reads before giving up. Framing adds 8 bytes to each piece of output.
const EXEC_RAW_MAX: usize = 16 << 20;
/// How long [`exec_capture`] waits between asks for the exit code while the command finishes.
const EXIT_POLL: Duration = Duration::from_millis(50);
const EXEC_TIMED_OUT: &str = "the command did not finish in time";

/// Run `cmd` in the running container `id`, without a TTY, and wait for it to finish within `timeout`.
/// Stdout and stderr are captured separately. A container that is not running fails with a message that says
/// so (the engine answers 409). Output over [`EXEC_OUTPUT_MAX`] fails too.
pub fn exec_capture(port: u16, id: &str, cmd: &[String], timeout: Duration) -> Result<ExecOutput, String> {
    exec_capture_as(port, id, cmd, None, timeout)
}

/// [`exec_capture`] as `user` (`None` keeps the container's user).
pub fn exec_capture_as(
    port: u16,
    id: &str,
    cmd: &[String],
    user: Option<&str>,
    timeout: Duration,
) -> Result<ExecOutput, String> {
    exec_capture_env(port, id, cmd, &[], user, timeout)
}

/// [`exec_capture_as`] with `env` (`KEY=value` entries) added to the command's environment. An empty `env` sends no
/// `Env` field, so the command keeps the container's environment.
pub fn exec_capture_env(
    port: u16,
    id: &str,
    cmd: &[String],
    env: &[String],
    user: Option<&str>,
    timeout: Duration,
) -> Result<ExecOutput, String> {
    if !valid_container_ref(id) {
        return Err(format!("'{id}' is not a container id"));
    }
    let deadline = Instant::now() + timeout;
    let body = capture_body(cmd, env, user);
    let resp = post_json(port, &format!("/containers/{id}/exec"), &body, REQUEST_TIMEOUT)?;
    if resp.status == 409 {
        return Err(format!("container '{id}' is not running"));
    }
    if !(200..300).contains(&resp.status) {
        return Err(error_message(resp.status, &resp.body));
    }
    let exec_id =
        serde_json::from_slice::<IdReply>(&resp.body).map(|r| r.id).map_err(|e| format!("exec JSON: {e}"))?;

    let (mut reader, _writer) = exec_start_hijacked(port, &exec_id, false)?.into_parts();
    let raw = read_until_closed(&mut reader, deadline)?;
    let (stdout, stderr) = demux_streams(&raw);
    if stdout.len() + stderr.len() > EXEC_OUTPUT_MAX {
        return Err(format!("the command printed more than {EXEC_OUTPUT_MAX} bytes"));
    }
    let exit_code = wait_for_exit(port, &exec_id, deadline)?;
    Ok(ExecOutput { exit_code, stdout, stderr })
}

/// The JSON body of a non-TTY exec that captures its output: the command, the user when one is given, and the extra
/// environment when there is some.
fn capture_body(cmd: &[String], env: &[String], user: Option<&str>) -> serde_json::Value {
    let mut body = json!({
        "AttachStdin": false,
        "AttachStdout": true,
        "AttachStderr": true,
        "Tty": false,
        "Cmd": cmd,
    });
    if let Some(user) = user {
        body["User"] = json!(user);
    }
    if !env.is_empty() {
        body["Env"] = json!(env);
    }
    body
}

/// Which output stream a piece of an exec's output came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// Bytes of one output stream of an exec, as the engine framed them (not yet split into lines).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamChunk {
    pub stream: Stream,
    pub bytes: Vec<u8>,
}

/// One complete line of output. The text has no line ending. See [`LineSplitter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLine {
    pub stream: Stream,
    pub text: String,
}

/// Most bytes a line may hold before it is passed on without waiting for its newline.
pub const MAX_PARTIAL_LINE: usize = 64 << 10;

/// Demultiplexes the 8-byte-header frames of a non-TTY exec stream, when they arrive in pieces of any size: a
/// header or a payload may be split across any number of [`FrameDecoder::push`] calls. Stream 0 counts as stdout,
/// as in [`demux_streams`]. Data that does not start with a valid header (a TTY stream, or anything else) is not
/// framed: from there on every byte is stdout, which is what [`demux_streams`] does for such data. A header cut
/// off by the end of the stream has no payload, so it is dropped.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    /// The frame being read: its stream, and the payload bytes still to come.
    current: Option<(Stream, usize)>,
    raw: bool,
}

impl FrameDecoder {
    /// Feed the next bytes of the stream. Returns the payload pieces they complete, in order.
    pub fn push(&mut self, data: &[u8]) -> Vec<(Stream, Vec<u8>)> {
        let mut out = Vec::new();
        if self.raw {
            if !data.is_empty() {
                out.push((Stream::Stdout, data.to_vec()));
            }
            return out;
        }
        self.buf.extend_from_slice(data);
        loop {
            if let Some((stream, left)) = self.current {
                if self.buf.is_empty() {
                    break;
                }
                let take = left.min(self.buf.len());
                out.push((stream, self.buf.drain(..take).collect()));
                let left = left - take;
                self.current = (left > 0).then_some((stream, left));
                continue;
            }
            if self.buf.len() < 8 {
                if !header_prefix_ok(&self.buf) {
                    self.go_raw(&mut out);
                }
                break;
            }
            if !header_ok(&self.buf[..8]) {
                self.go_raw(&mut out);
                break;
            }
            let size = u32::from_be_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]) as usize;
            let stream = if self.buf[0] == 2 { Stream::Stderr } else { Stream::Stdout };
            self.buf.drain(..8);
            if size > 0 {
                self.current = Some((stream, size));
            }
        }
        out
    }

    /// Stop framing: the buffered bytes, and every later byte, are stdout.
    fn go_raw(&mut self, out: &mut Vec<(Stream, Vec<u8>)>) {
        self.raw = true;
        if !self.buf.is_empty() {
            out.push((Stream::Stdout, std::mem::take(&mut self.buf)));
        }
    }
}

/// A frame header that is complete: stream 0, 1 or 2, three zero bytes, then the size.
fn header_ok(header: &[u8]) -> bool {
    header[0] <= 2 && header[1..4] == [0, 0, 0]
}

/// The first bytes of a frame header (fewer than 8 so far) that can still become a valid header.
fn header_prefix_ok(bytes: &[u8]) -> bool {
    bytes.first().is_none_or(|&b| b <= 2) && bytes.iter().skip(1).take(3).all(|&b| b == 0)
}

/// Turns chunks of stdout and stderr into complete lines, one stream at a time. A line ends at `\n`; a `\r\n` ending
/// loses its `\r`. A `\r` inside a line is how progress bars redraw in place, so only the last part after the last
/// `\r` is kept. [`LineSplitter::finish`] returns the tail that had no newline. A line longer than
/// [`MAX_PARTIAL_LINE`] is passed on early, so a stream without newlines cannot grow without bound.
#[derive(Debug, Default)]
pub struct LineSplitter {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl LineSplitter {
    /// Add a chunk and return the lines it completes, in order.
    pub fn push(&mut self, chunk: &StreamChunk) -> Vec<OutputLine> {
        let pending = match chunk.stream {
            Stream::Stdout => &mut self.stdout,
            Stream::Stderr => &mut self.stderr,
        };
        pending.extend_from_slice(&chunk.bytes);
        let mut lines = Vec::new();
        while let Some(end) = pending.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = pending.drain(..=end).collect();
            lines.push(OutputLine { stream: chunk.stream, text: progress_text(&raw[..raw.len() - 1]) });
        }
        if pending.len() > MAX_PARTIAL_LINE {
            let raw = std::mem::take(pending);
            lines.push(OutputLine { stream: chunk.stream, text: progress_text(&raw) });
        }
        lines
    }

    /// The unfinished lines of both streams, stdout first. Call once, when the stream ends.
    pub fn finish(&mut self) -> Vec<OutputLine> {
        let mut lines = Vec::new();
        for (stream, pending) in [(Stream::Stdout, &mut self.stdout), (Stream::Stderr, &mut self.stderr)] {
            if !pending.is_empty() {
                lines.push(OutputLine { stream, text: progress_text(&std::mem::take(pending)) });
            }
        }
        lines
    }
}

/// The visible text of one line: without a final `\r`, and after the last `\r` inside it.
fn progress_text(raw: &[u8]) -> String {
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    let visible = match raw.iter().rposition(|&b| b == b'\r') {
        Some(at) => &raw[at + 1..],
        None => raw,
    };
    String::from_utf8_lossy(visible).into_owned()
}

/// How long [`exec_stream`] waits for the exit code after the output ends.
const EXIT_WAIT: Duration = Duration::from_secs(2);

/// Run `cmd` in the running container `id` (as `user`, with `env` added to its environment) and pass each piece of
/// its output to `on_chunk` as it arrives. Returns the exit code. `cancel` is asked before each read, and every
/// `CANCEL_POLL` while the command is silent; when it says so the connection is closed and the result is
/// [`CANCELLED`]. Closing the connection does not stop the command, which may run on until it writes to the
/// closed stream. The exit code is read after the output ends, for up to two seconds.
pub fn exec_stream(
    port: u16,
    id: &str,
    cmd: &[String],
    env: &[String],
    user: Option<&str>,
    on_chunk: &mut dyn FnMut(StreamChunk),
    cancel: &dyn Fn() -> bool,
) -> Result<i64, String> {
    if cancel() {
        return Err(CANCELLED.to_owned());
    }
    let exec_id = exec_create_as(port, id, cmd, env, user, false)?;
    let (mut reader, writer) = exec_start_hijacked(port, &exec_id, false)?.into_parts();
    reader.get_ref().set_read_timeout(Some(CANCEL_POLL)).map_err(|e| format!("exec socket: {e}"))?;
    let mut decoder = FrameDecoder::default();
    let mut chunk = [0u8; 8192];
    let mut last = Instant::now();
    loop {
        if cancel() {
            return Err(CANCELLED.to_owned());
        }
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                last = Instant::now();
                for (stream, bytes) in decoder.push(&chunk[..n]) {
                    on_chunk(StreamChunk { stream, bytes });
                }
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {
                if last.elapsed() >= STREAM_TIMEOUT {
                    return Err(EXEC_TIMED_OUT.to_owned());
                }
            }
            Err(e) => return Err(format!("read exec output: {e}")),
        }
    }
    drop(reader);
    drop(writer);
    wait_for_exit(port, &exec_id, Instant::now() + EXIT_WAIT)
}

/// Read a stream to its end. The engine closes an exec stream when its command exits. Gives up at `deadline`.
fn read_until_closed(reader: &mut BufReader<TcpStream>, deadline: Instant) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(EXEC_TIMED_OUT.to_owned());
        }
        reader.get_ref().set_read_timeout(Some(left)).map_err(|e| format!("exec socket: {e}"))?;
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                out.extend_from_slice(&chunk[..n]);
                if out.len() > EXEC_RAW_MAX {
                    return Err("the command printed too much output".to_owned());
                }
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                return Err(EXEC_TIMED_OUT.to_owned());
            }
            Err(e) => return Err(format!("read exec output: {e}")),
        }
    }
}

/// The exit code of exec `exec_id`, polling until it has one or `deadline` passes.
fn wait_for_exit(port: u16, exec_id: &str, deadline: Instant) -> Result<i64, String> {
    loop {
        if let Some(code) = exec_exit_code(port, exec_id)? {
            return Ok(code);
        }
        if Instant::now() >= deadline {
            return Err(EXEC_TIMED_OUT.to_owned());
        }
        std::thread::sleep(EXIT_POLL);
    }
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Parse a complete HTTP/1.x response from `buf`.
///
/// Returns `Ok(None)` while more bytes are needed. `eof` says the peer has closed the
/// connection, so a body without framing (or a short body) is final.
pub fn parse_response(buf: &[u8], eof: bool) -> Result<Option<HttpResponse>, String> {
    let Some(head_end) = find(buf, b"\r\n\r\n") else {
        return if eof { Err("incomplete response headers".to_owned()) } else { Ok(None) };
    };
    let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| "response headers are not UTF-8".to_owned())?;
    let body = &buf[head_end + 4..];

    let mut lines = head.split("\r\n");
    let status = parse_status_line(lines.next().unwrap_or_default())?;
    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    let mut headers = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        headers.push((name.trim().to_owned(), value.to_owned()));
        if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.split(',').any(|t| t.trim().eq_ignore_ascii_case("chunked"));
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = Some(value.parse().map_err(|_| format!("bad Content-Length '{value}'"))?);
        }
    }

    if chunked {
        return match decode_chunked(body)? {
            Some(bytes) => Ok(Some(HttpResponse { status, body: bytes, headers })),
            None if eof => Err("truncated chunked body".to_owned()),
            None => Ok(None),
        };
    }
    if let Some(len) = content_length {
        if body.len() >= len {
            return Ok(Some(HttpResponse { status, body: body[..len].to_vec(), headers }));
        }
        return if eof {
            Err(format!("body is {} bytes but Content-Length says {len}", body.len()))
        } else {
            Ok(None)
        };
    }
    if eof {
        Ok(Some(HttpResponse { status, body: body.to_vec(), headers }))
    } else {
        Ok(None)
    }
}

/// Decode standard base64 (RFC 4648). Padding is optional and whitespace is ignored. Any other character is an error.
fn decode_base64(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    let mut data_chars = 0usize;
    let mut padding = false;
    for byte in text.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            padding = true;
            continue;
        }
        if padding {
            return Err("base64 data continues after its padding".to_owned());
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            other => return Err(format!("bad base64 character '{}'", char::from(other))),
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        data_chars += 1;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    if data_chars % 4 == 1 {
        return Err("base64 data is cut short".to_owned());
    }
    Ok(out)
}

fn parse_status_line(line: &str) -> Result<u16, String> {
    let mut parts = line.split_whitespace();
    match (parts.next(), parts.next()) {
        (Some(proto), Some(code)) if proto.starts_with("HTTP/") => {
            code.parse::<u16>().map_err(|_| format!("bad status code in '{line}'"))
        }
        _ => Err(format!("bad status line '{line}'")),
    }
}

/// Decode a `Transfer-Encoding: chunked` body. `Ok(None)` means the terminal chunk has not
/// arrived yet. Chunk extensions (`1a;name=value`) and trailers are accepted and ignored.
pub fn decode_chunked(mut data: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = find(data, b"\r\n") else { return Ok(None) };
        let line = std::str::from_utf8(&data[..line_end]).map_err(|_| "chunk size line is not UTF-8".to_owned())?;
        let size_text = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| format!("bad chunk size '{size_text}'"))?;
        data = &data[line_end + 2..];

        if size == 0 {
            // Trailer section: zero or more header lines, then an empty line.
            loop {
                let Some(end) = find(data, b"\r\n") else { return Ok(None) };
                if end == 0 {
                    return Ok(Some(out));
                }
                data = &data[end + 2..];
            }
        }
        if data.len() < size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&data[..size]);
        if &data[size..size + 2] != b"\r\n" {
            return Err("chunk data is not followed by CRLF".to_owned());
        }
        if out.len() > MAX_RESPONSE_BYTES {
            return Err("chunked body is too large".to_owned());
        }
        data = &data[size + 2..];
    }
}

#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
pub mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const JSON: &str = r#"[{"Id":"abc","Ports":[{"PrivatePort":80,"PublicPort":8080,"Type":"tcp"}]}]"#;

    #[test]
    fn container_events_report_one_call_per_burst_and_end_with_the_connection() {
        use std::io::{Read, Write};
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let n = stream.read(&mut request).unwrap();
            let text = String::from_utf8_lossy(&request[..n]).into_owned();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
            // Nothing until something happens, then two events close together, a pause, and one more.
            thread::sleep(Duration::from_millis(100));
            stream.write_all(b"1a\r\n{\"Type\":\"container\"}\n\r\n").unwrap();
            stream.write_all(b"1a\r\n{\"Type\":\"container\"}\n\r\n").unwrap();
            thread::sleep(Duration::from_millis(400));
            stream.write_all(b"1a\r\n{\"Type\":\"container\"}\n\r\n").unwrap();
            thread::sleep(Duration::from_millis(300));
            text
        });
        let mut calls = 0;
        watch_container_events(port, Duration::from_millis(150), &mut || {
            calls += 1;
            true
        })
        .unwrap();
        assert_eq!(calls, 2, "two bursts make two calls");
        let request = server.join().unwrap();
        assert!(request.starts_with("GET /events?filters="), "{request}");
        assert!(request.contains("container"), "only container events are asked for");
    }

    #[test]
    fn container_events_refused_by_the_engine_are_an_error() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 512];
            let _ = stream.read(&mut request);
            stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n").unwrap();
        });
        let error = watch_container_events(port, Duration::from_millis(50), &mut || true).unwrap_err();
        assert!(error.to_string().contains("500"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn content_length_body_is_taken_exactly() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Type: text/plain\r\n\r\nOKignored";
        let r = parse_response(raw, false).unwrap().unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"OK");
    }

    #[test]
    fn incomplete_content_length_body_asks_for_more_until_eof() {
        let partial = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc";
        assert_eq!(parse_response(partial, false).unwrap(), None);
        assert!(parse_response(partial, true).unwrap_err().contains("Content-Length"));
        assert_eq!(parse_response(b"HTTP/1.1 200 OK\r\nCont", false).unwrap(), None);
    }

    #[test]
    fn chunked_body_with_several_chunks_and_extensions() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
            5\r\nhello\r\n\
            6;name=value\r\n world\r\n\
            1a;ignored\r\nabcdefghijklmnopqrstuvwxyz\r\n\
            0\r\n\r\n";
        let r = parse_response(raw, false).unwrap().unwrap();
        let mut want = b"hello world".to_vec();
        want.extend_from_slice(b"abcdefghijklmnopqrstuvwxyz");
        assert_eq!(r.body, want);
    }

    #[test]
    fn chunked_body_waits_for_the_terminal_chunk() {
        let partial = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n";
        assert_eq!(parse_response(partial, false).unwrap(), None);
        assert!(parse_response(partial, true).unwrap_err().contains("truncated"));
        assert!(decode_chunked(b"zz\r\n").is_err());
        assert!(decode_chunked(b"3\r\nabcXY").is_err());
    }

    #[test]
    fn non_200_status_is_returned_with_its_body() {
        let raw = b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\n\r\nboom";
        let r = parse_response(raw, false).unwrap().unwrap();
        assert_eq!(r.status, 500);
        assert_eq!(r.body, b"boom");
        assert!(parse_response(b"FTP/1.0 nope\r\n\r\n", true).is_err());
    }

    #[test]
    fn connection_close_body_ends_at_eof() {
        assert_eq!(parse_response(b"HTTP/1.0 200 OK\r\n\r\nall of it", false).unwrap(), None);
        let r = parse_response(b"HTTP/1.0 200 OK\r\n\r\nall of it", true).unwrap().unwrap();
        assert_eq!(r.body, b"all of it");
    }

    #[test]
    fn version_and_containers_json_parse() {
        assert_eq!(parse_version(br#"{"Version":"29.10.2","ApiVersion":"1.54"}"#).unwrap(), "29.10.2");
        let list = parse_containers(JSON.as_bytes()).unwrap();
        assert_eq!(list[0].ports[0].public_port, Some(8080));
        assert!(parse_containers(b"{not json").is_err());
    }

    /// Serve `responses` (path -> raw HTTP response) on 127.0.0.1 from a background thread.
    fn fake_engine(responses: Vec<(&'static str, Vec<u8>)>) -> u16 {
        recording_engine(responses).0
    }

    /// Like [`fake_engine`], but also records every request line (`METHOD /path HTTP/1.1`).
    fn recording_engine(responses: Vec<(&'static str, Vec<u8>)>) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut req = Vec::new();
                let mut byte = [0u8; 1];
                while !req.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte) {
                        Ok(1) => req.push(byte[0]),
                        _ => break,
                    }
                }
                let line = String::from_utf8_lossy(&req).lines().next().unwrap_or_default().to_owned();
                let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                seen_bg.lock().unwrap().push(line);
                let body = responses
                    .iter()
                    .find(|(p, _)| *p == path.as_str())
                    .map(|(_, b)| b.clone())
                    .unwrap_or_else(|| b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec());
                let _ = stream.write_all(&body);
            }
        });
        (port, seen)
    }

    /// A complete response with a correct `Content-Length`.
    pub fn http(status_line: &str, body: &str) -> Vec<u8> {
        format!("HTTP/1.1 {status_line}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
    }

    #[test]
    fn client_reads_ping_version_and_containers_from_a_fake_engine() {
        let chunked_json = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            JSON.len(),
            JSON
        );
        let port = fake_engine(vec![
            ("/_ping", b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK".to_vec()),
            ("/version", b"HTTP/1.1 200 OK\r\nContent-Length: 21\r\n\r\n{\"Version\":\"29.10.2\"}".to_vec()),
            ("/containers/json", chunked_json.into_bytes()),
        ]);

        assert!(ping(port));
        assert_eq!(version(port).unwrap(), "29.10.2");
        let list = containers(port).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].ports[0].public_port, Some(8080));

        // An unknown path gets a 404: the client reports it, and the readiness probe says no.
        let resp = get(port, "/nope", REQUEST_TIMEOUT).unwrap();
        assert_eq!(resp.status, 404);
        assert!(!(200..300).contains(&get(port, "/nope", REQUEST_TIMEOUT).unwrap().status));
    }

    #[test]
    fn nothing_listening_is_an_error_not_a_hang() {
        // Bind and drop to get a port that is very likely closed.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(!ping(port));
        assert!(version(port).is_err());
    }

    #[test]
    fn all_containers_asks_for_stopped_ones_too_and_reads_the_panel_fields() {
        let list = r#"[{"Id":"c0ffee","Names":["/web"],"Image":"nginx:alpine","State":"running",
            "Status":"Up 3 minutes","Ports":[{"IP":"0.0.0.0","PrivatePort":80,"PublicPort":8080,"Type":"tcp"}]},
            {"Id":"beef","Names":["/old"],"Image":"busybox","State":"exited","Status":"Exited (0) 2 hours ago","Ports":[]}]"#;
        let (port, seen) = recording_engine(vec![("/containers/json?all=1", http("200 OK", list))]);

        let all = all_containers(port).unwrap();
        assert_eq!(seen.lock().unwrap().as_slice(), ["GET /containers/json?all=1 HTTP/1.1"]);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, "c0ffee");
        assert_eq!(all[0].names, vec!["/web".to_owned()]);
        assert_eq!(all[0].image, "nginx:alpine");
        assert_eq!(all[0].state, "running");
        assert_eq!(all[0].status, "Up 3 minutes");
        assert_eq!(all[0].ports[0].public_port, Some(8080));
        assert_eq!(all[1].state, "exited");
    }

    #[test]
    fn container_actions_use_the_documented_endpoints() {
        let (port, seen) = recording_engine(vec![
            ("/containers/web1/start", http("204 No Content", "")),
            ("/containers/web1/stop", http("204 No Content", "")),
            ("/containers/web1/restart", http("204 No Content", "")),
            ("/containers/web1?force=1", http("204 No Content", "")),
        ]);
        container_action(port, "web1", ContainerAction::Start).unwrap();
        container_action(port, "web1", ContainerAction::Stop).unwrap();
        container_action(port, "web1", ContainerAction::Restart).unwrap();
        container_action(port, "web1", ContainerAction::Remove).unwrap();
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [
                "POST /containers/web1/start HTTP/1.1",
                "POST /containers/web1/stop HTTP/1.1",
                "POST /containers/web1/restart HTTP/1.1",
                "DELETE /containers/web1?force=1 HTTP/1.1",
            ]
        );
    }

    #[test]
    fn already_in_the_requested_state_is_not_an_error() {
        let (port, _) = recording_engine(vec![("/containers/web1/start", http("304 Not Modified", ""))]);
        container_action(port, "web1", ContainerAction::Start).unwrap();
    }

    #[test]
    fn container_action_reports_the_engines_message() {
        let (port, _) = recording_engine(vec![(
            "/containers/nope/stop",
            http("404 Not Found", r#"{"message":"No such container: nope"}"#),
        )]);
        let err = container_action(port, "nope", ContainerAction::Stop).unwrap_err();
        assert_eq!(err, "Docker said: No such container: nope");
        assert_eq!(error_message(500, b"not json"), "Docker answered HTTP 500");
    }

    #[test]
    fn container_actions_refuse_ids_that_are_not_safe_in_a_path() {
        // No request is sent: the port is unused, and the error is about the id.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        for bad in ["", "a/b", "a b", "../x", "a?force=1", "a#b"] {
            assert!(container_action(port, bad, ContainerAction::Stop).unwrap_err().contains("not a container id"));
        }
        assert!(valid_container_ref("web-1.prod_2"));
        assert!(!valid_container_ref(&"a".repeat(129)));
    }

    /// Read one request from `stream`: its head as text, and its body (by `Content-Length`).
    fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => break,
            }
        }
        let text = String::from_utf8_lossy(&head).into_owned();
        let len = text
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        let _ = stream.read_exact(&mut body);
        (text, body)
    }

    pub type Recorded = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    /// Like [`recording_engine`], but each route's reply is a list of parts, written one after the
    /// other with a short pause, so the client sees the bytes arrive piecemeal. Records each request's
    /// head text and body.
    pub fn scripted_engine(routes: Vec<(&'static str, Vec<Vec<u8>>)>) -> (u16, Recorded) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Recorded = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (head, body) = read_request(&mut stream);
                let target = head.split_whitespace().nth(1).unwrap_or_default().to_owned();
                let path_only = target.split('?').next().unwrap_or_default().to_owned();
                seen_bg.lock().unwrap().push((head, body));
                let parts = routes
                    .iter()
                    .find(|(p, _)| *p == target)
                    .or_else(|| routes.iter().find(|(p, _)| *p == path_only))
                    .map(|(_, parts)| parts.clone())
                    .unwrap_or_else(|| vec![b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()]);
                for (i, part) in parts.iter().enumerate() {
                    if i > 0 {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    if stream.write_all(part).is_err() {
                        break;
                    }
                }
            }
        });
        (port, seen)
    }

    /// A chunked reply: the head, then each slice as its own chunk, each written separately.
    pub fn chunked_reply(status: &str, chunks: &[&[u8]]) -> Vec<Vec<u8>> {
        let head = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n");
        let mut parts = vec![head.into_bytes()];
        for chunk in chunks {
            let mut part = format!("{:x}\r\n", chunk.len()).into_bytes();
            part.extend_from_slice(chunk);
            part.extend_from_slice(b"\r\n");
            parts.push(part);
        }
        parts.push(b"0\r\n\r\n".to_vec());
        parts
    }

    #[test]
    fn image_refs_parse_into_repo_tag_and_digest() {
        let plain = parse_image_ref("nginx").unwrap();
        assert_eq!((plain.repo.as_str(), plain.tag.as_deref(), plain.digest.as_deref()), ("nginx", Some("latest"), None));
        assert_eq!(parse_image_ref("nginx:alpine").unwrap().name(), "nginx:alpine");
        let quay = parse_image_ref("quay.io/jupyter/base-notebook:latest").unwrap();
        assert_eq!(quay.repo, "quay.io/jupyter/base-notebook");
        let pinned = parse_image_ref("user/repo@sha256:abc123").unwrap();
        assert_eq!(pinned.repo, "user/repo");
        assert_eq!(pinned.tag, None);
        assert_eq!(pinned.name(), "user/repo@sha256:abc123");
        // A colon before the last slash is a registry port, not a tag.
        let registry = parse_image_ref("localhost:5000/app").unwrap();
        assert_eq!((registry.repo.as_str(), registry.tag.as_deref()), ("localhost:5000/app", Some("latest")));
        assert_eq!(parse_image_ref("localhost:5000/app:v2").unwrap().name(), "localhost:5000/app:v2");
        for bad in ["", "  ", "nginx:", "a b", "x?y", "repo@", "/leading"] {
            assert!(parse_image_ref(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn pull_query_puts_digests_in_from_image_and_tags_in_tag() {
        assert_eq!(parse_image_ref("nginx:alpine").unwrap().pull_query(), "fromImage=nginx&tag=alpine");
        assert_eq!(
            parse_image_ref("quay.io/jupyter/base-notebook").unwrap().pull_query(),
            "fromImage=quay.io%2Fjupyter%2Fbase-notebook&tag=latest"
        );
        assert_eq!(parse_image_ref("user/repo@sha256:abc").unwrap().pull_query(), "fromImage=user%2Frepo%40sha256%3Aabc");
    }

    #[test]
    fn pull_streams_objects_split_across_chunks_and_reports_progress() {
        let text = concat!(
            "{\"status\":\"Pulling from library/nginx\",\"id\":\"alpine\"}\r\n",
            "{\"status\":\"Pulling fs layer\",\"progressDetail\":{},\"id\":\"abc\"}\r\n",
            "{\"status\":\"Downloading\",\"progressDetail\":{\"current\":50,\"total\":100},\"id\":\"abc\"}\r\n",
            "{\"status\":\"Pull complete\",\"progressDetail\":{},\"id\":\"abc\"}\r\n",
            "{\"status\":\"Status: Downloaded newer image for nginx:alpine\"}\r\n",
        );
        // 7-byte chunks: every JSON object is cut in several places.
        let chunks: Vec<&[u8]> = text.as_bytes().chunks(7).collect();
        let (port, seen) = scripted_engine(vec![(
            "/images/create?fromImage=nginx&tag=alpine",
            chunked_reply("200 OK", &chunks),
        )]);
        let mut events = Vec::new();
        pull_image(port, "nginx:alpine", &mut |p| events.push(p)).unwrap();

        assert_eq!(events.len(), 5);
        assert_eq!(events[0].status, "alpine: Pulling from library/nginx");
        assert!(events.iter().any(|p| p.fraction == Some(0.5)));
        assert_eq!(events[3].fraction, Some(1.0));
        assert_eq!(events[4].status, "Status: Downloaded newer image for nginx:alpine");
        let recorded = seen.lock().unwrap().clone();
        assert!(recorded[0].0.starts_with("POST /images/create?fromImage=nginx&tag=alpine HTTP/1.1"));
    }

    #[test]
    fn pull_error_object_in_the_stream_is_an_error() {
        let text = "{\"status\":\"Pulling\",\"id\":\"x\"}\r\n\
            {\"errorDetail\":{\"message\":\"pull access denied for private/app\"},\"error\":\"pull access denied\"}\r\n";
        let (port, _) = scripted_engine(vec![(
            "/images/create?fromImage=private%2Fapp&tag=latest",
            chunked_reply("200 OK", &[text.as_bytes()]),
        )]);
        let err = pull_image(port, "private/app", &mut |_| {}).unwrap_err();
        assert_eq!(err, "pull access denied for private/app");
    }

    #[test]
    fn pull_refused_with_an_http_error_reports_the_engines_message() {
        let (port, _) = scripted_engine(vec![(
            "/images/create?fromImage=nope&tag=latest",
            vec![http("404 Not Found", r#"{"message":"manifest unknown"}"#)],
        )]);
        let err = pull_image(port, "nope", &mut |_| {}).unwrap_err();
        assert_eq!(err, "Docker said: manifest unknown");
    }

    #[test]
    fn pull_tracker_weights_layers_by_size_and_ignores_extraction() {
        let ev = |json: &str| serde_json::from_str::<PullEvent>(json).unwrap();
        let mut t = PullTracker::default();
        assert_eq!(t.apply(ev(r#"{"status":"Pulling fs layer","id":"a"}"#)).unwrap().fraction, None);
        assert_eq!(
            t.apply(ev(r#"{"status":"Downloading","progressDetail":{"current":500,"total":1000},"id":"a"}"#)).unwrap().fraction,
            Some(0.5)
        );
        assert_eq!(
            t.apply(ev(r#"{"status":"Downloading","progressDetail":{"current":0,"total":1000},"id":"b"}"#)).unwrap().fraction,
            Some(0.25)
        );
        // Extraction reports its own sizes, which must not move the download fraction.
        t.apply(ev(r#"{"status":"Extracting","progressDetail":{"current":10,"total":1000},"id":"a"}"#)).unwrap();
        assert_eq!(t.apply(ev(r#"{"status":"Pull complete","id":"b"}"#)).unwrap().fraction, Some(0.75));
        let err = t.apply(ev(r#"{"errorDetail":{"message":"disk full"},"error":"disk full"}"#)).unwrap_err();
        assert_eq!(err, "disk full");
    }

    #[test]
    fn demux_splits_stdout_and_stderr_frames_and_keeps_partial_payloads() {
        fn frame(stream: u8, payload: &[u8]) -> Vec<u8> {
            let mut f = vec![stream, 0, 0, 0];
            f.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            f.extend_from_slice(payload);
            f
        }
        let mut data = frame(1, b"out line\n");
        data.extend(frame(2, b"err line\n"));
        assert_eq!(demux_frames(&data), b"out line\nerr line\n");

        // A payload cut short at the end keeps the bytes that arrived; a cut header is dropped.
        let mut cut = frame(1, b"hello");
        cut.truncate(8 + 3);
        assert_eq!(demux_frames(&cut), b"hel");
        let mut partial_header = frame(1, b"ok");
        partial_header.extend_from_slice(&[1, 0, 0]);
        assert_eq!(demux_frames(&partial_header), b"ok");

        // Data without a frame header (a TTY container) passes through unchanged.
        assert_eq!(demux_frames(b"raw tty output\r\n"), b"raw tty output\r\n");
        assert_eq!(demux_frames(b""), b"");
    }

    /// An engine whose container `web` has the given TTY setting and serves `body_chunks` as logs.
    fn logs_engine(tty: bool, body_chunks: &[&[u8]]) -> u16 {
        let inspect = format!(
            r#"{{"Id":"web","Name":"/web","State":{{"Status":"running"}},"Config":{{"Image":"app","Tty":{tty}}}}}"#
        );
        let (port, _) = scripted_engine(vec![
            ("/containers/web/json", vec![http("200 OK", &inspect)]),
            ("/containers/web/logs?stdout=1&stderr=1&tail=50&timestamps=0", chunked_reply("200 OK", body_chunks)),
        ]);
        port
    }

    #[test]
    fn container_logs_demultiplex_unless_the_container_has_a_tty() {
        let mut framed = vec![1, 0, 0, 0, 0, 0, 0, 8];
        framed.extend_from_slice(b"started\n");
        framed.extend_from_slice(&[2, 0, 0, 0, 0, 0, 0, 8]);
        framed.extend_from_slice(b"warning\n");
        // Split into 5-byte chunks so frames straddle chunk boundaries.
        let chunks: Vec<&[u8]> = framed.chunks(5).collect();
        let port = logs_engine(false, &chunks);
        assert_eq!(container_logs(port, "web", 50, false).unwrap(), "started\nwarning\n");

        let port = logs_engine(true, &[b"line one\r\nline two\r\n"]);
        assert_eq!(container_logs(port, "web", 50, false).unwrap(), "line one\r\nline two\r\n");
    }

    #[test]
    fn hijacked_exec_keeps_bytes_that_arrive_with_the_upgrade_reply() {
        // The reply head and the first output bytes come in one packet.
        let reply = b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.raw-stream\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\nhello from the shell\r\n".to_vec();
        let (port, seen) = scripted_engine(vec![("/exec/e1/start", vec![reply])]);
        let mut session = exec_start_hijacked(port, "e1", true).unwrap();
        let mut out = String::new();
        session.read_to_string(&mut out).unwrap();
        assert_eq!(out, "hello from the shell\r\n");

        let recorded = seen.lock().unwrap().clone();
        let (head, body) = &recorded[0];
        assert!(head.starts_with("POST /exec/e1/start HTTP/1.1"));
        assert!(head.contains("Connection: Upgrade") && head.contains("Upgrade: tcp"));
        assert_eq!(body.as_slice(), br#"{"Detach":false,"Tty":true}"#);
    }

    #[test]
    fn hijack_refused_by_the_engine_is_an_error_with_its_message() {
        let (port, _) = scripted_engine(vec![("/exec/gone/start", vec![http("404 Not Found", r#"{"message":"No such exec instance"}"#)])]);
        let err = exec_start_hijacked(port, "gone", false).err().unwrap();
        assert_eq!(err, "Docker said: No such exec instance");
    }

    #[test]
    fn create_posts_ports_volumes_binds_labels_and_restart_policy() {
        let spec = ContainerSpec {
            name: "myvm-nginx".into(),
            image: "nginx:alpine".into(),
            env: vec!["A=1".into()],
            ports: vec![PortMap { host: 8080, container: 80, proto: Proto::Tcp }],
            volumes: vec![("myvm-nginx-data".into(), "/usr/share/nginx/html".into())],
            binds: vec![("/var/run/docker.sock".into(), "/var/run/docker.sock".into())],
            restart_unless_stopped: true,
            labels: BTreeMap::from([("io.myvm.app".to_owned(), "nginx".to_owned())]),
            ..Default::default()
        };
        let (port, seen) = scripted_engine(vec![(
            "/containers/create?name=myvm-nginx",
            vec![http("201 Created", r#"{"Id":"c0ffee","Warnings":[]}"#)],
        )]);
        assert_eq!(create_container(port, &spec).unwrap(), "c0ffee");

        let recorded = seen.lock().unwrap().clone();
        let (head, body) = &recorded[0];
        assert!(head.starts_with("POST /containers/create?name=myvm-nginx HTTP/1.1"));
        let json: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(json["Image"], "nginx:alpine");
        assert_eq!(json["Tty"], false);
        assert_eq!(json["Env"], serde_json::json!(["A=1"]));
        assert_eq!(json["ExposedPorts"]["80/tcp"], serde_json::json!({}));
        assert_eq!(
            json["HostConfig"]["PortBindings"]["80/tcp"][0],
            serde_json::json!({"HostIp": "0.0.0.0", "HostPort": "8080"})
        );
        assert_eq!(
            json["HostConfig"]["Mounts"][0],
            serde_json::json!({"Type": "volume", "Source": "myvm-nginx-data", "Target": "/usr/share/nginx/html"})
        );
        assert_eq!(json["HostConfig"]["Mounts"][1]["Type"], "bind");
        assert_eq!(json["HostConfig"]["RestartPolicy"]["Name"], "unless-stopped");
        assert_eq!(json["Labels"]["io.myvm.app"], "nginx");
        assert!(json.get("Cmd").is_none(), "no Cmd unless the spec sets one");
    }

    #[test]
    fn devices_are_passed_read_write_and_mknod_only_when_listed() {
        let with = ContainerSpec { name: "d".into(), image: "x".into(), devices: vec!["/dev/snd".into()], ..Default::default() };
        assert_eq!(
            create_body(&with)["HostConfig"]["Devices"],
            serde_json::json!([{"PathOnHost": "/dev/snd", "PathInContainer": "/dev/snd", "CgroupPermissions": "rwm"}])
        );
        let without = ContainerSpec { name: "d".into(), image: "x".into(), ..Default::default() };
        assert!(create_body(&without)["HostConfig"].get("Devices").is_none(), "no devices key without devices");
    }

    #[test]
    fn restart_on_failure_replaces_unless_stopped_and_a_plain_spec_has_no_policy() {
        let on_failure = ContainerSpec {
            name: "myvm-dock".into(),
            image: "myvm/dock:abc".into(),
            restart_on_failure: Some(5),
            ..Default::default()
        };
        let body = create_body(&on_failure);
        assert_eq!(body["HostConfig"]["RestartPolicy"], serde_json::json!({"Name": "on-failure", "MaximumRetryCount": 5}));

        // Both set: the retry policy wins, so a closed window is not restarted by "unless-stopped".
        let both = ContainerSpec { restart_unless_stopped: true, ..on_failure.clone() };
        assert_eq!(create_body(&both)["HostConfig"]["RestartPolicy"]["Name"], "on-failure");

        let plain = ContainerSpec { name: "p".into(), image: "alpine".into(), ..Default::default() };
        assert!(create_body(&plain)["HostConfig"].get("RestartPolicy").is_none());
    }

    #[test]
    fn volume_labels_tell_a_missing_volume_from_one_without_labels() {
        let (port, _) = scripted_engine(vec![
            ("/volumes/kept", vec![http("200 OK", r#"{"Name":"kept","Labels":{"io.myvm.secret":"s3"}}"#)]),
            ("/volumes/plain", vec![http("200 OK", r#"{"Name":"plain","Labels":null}"#)]),
            ("/volumes/none", vec![http("404 Not Found", r#"{"message":"no such volume"}"#)]),
        ]);
        assert_eq!(volume_labels(port, "kept").unwrap().unwrap()["io.myvm.secret"], "s3");
        assert_eq!(volume_labels(port, "plain").unwrap(), Some(BTreeMap::new()));
        assert_eq!(volume_labels(port, "none").unwrap(), None);
    }

    #[test]
    fn create_body_sets_pid_mode_only_when_asked() {
        let host_pid = ContainerSpec { name: "h".into(), image: "alpine:3.25".into(), pid_mode: Some("host".into()), ..Default::default() };
        assert_eq!(create_body(&host_pid)["HostConfig"]["PidMode"], "host");
        let private = ContainerSpec { name: "p".into(), image: "alpine:3.25".into(), ..Default::default() };
        assert!(create_body(&private)["HostConfig"].get("PidMode").is_none(), "no PidMode key by default");
    }

    #[test]
    fn create_body_carries_privileged_host_network_shm_and_read_only_binds() {
        let spec = ContainerSpec {
            name: "myvm-desktop".into(),
            image: "myvm/desktop:abc123".into(),
            binds_ro: vec![("/lib/modules".into(), "/lib/modules".into())],
            privileged: true,
            network_mode: Some("host".into()),
            shm_size: Some(1 << 30),
            restart_unless_stopped: true,
            ..Default::default()
        };
        let body = create_body(&spec);
        // Golden: the whole HostConfig for this spec, so a renamed key or a changed unit fails here.
        assert_eq!(
            body["HostConfig"],
            serde_json::json!({
                "PortBindings": {},
                "Mounts": [],
                "Binds": ["/lib/modules:/lib/modules:ro"],
                "Privileged": true,
                "NetworkMode": "host",
                "ShmSize": 1_073_741_824u64,
                "RestartPolicy": {"Name": "unless-stopped"},
            })
        );
        assert_eq!(body["Image"], "myvm/desktop:abc123");
    }

    #[test]
    fn plain_specs_send_none_of_the_new_host_settings() {
        let body = create_body(&ContainerSpec { name: "web".into(), image: "nginx".into(), ..Default::default() });
        for key in ["Privileged", "NetworkMode", "ShmSize", "Binds"] {
            assert!(body["HostConfig"].get(key).is_none(), "{key} must be absent unless the spec sets it");
        }
        // Read-only and read-write binds are kept apart: the rw list stays in Mounts.
        let mixed = create_body(&ContainerSpec {
            binds: vec![("/rw".into(), "/mnt/rw".into())],
            binds_ro: vec![("/ro".into(), "/mnt/ro".into())],
            ..Default::default()
        });
        assert_eq!(
            mixed["HostConfig"]["Mounts"][0],
            serde_json::json!({"Type": "bind", "Source": "/rw", "Target": "/mnt/rw", "BindOptions": {"CreateMountpoint": true}})
        );
        assert_eq!(mixed["HostConfig"]["Binds"], serde_json::json!(["/ro:/mnt/ro:ro"]));
    }

    #[test]
    fn build_posts_the_context_tar_and_streams_its_output_lines() {
        let context = b"not really a tar, but the bytes must arrive unchanged".to_vec();
        let reply = concat!(
            "{\"stream\":\"Step 1/2 : FROM alpine:3.25\\n\"}\n",
            "{\"stream\":\" ---\\u003e 0a1b2c3d4e5f\\n\"}\n",
            "{\"aux\":{\"ID\":\"sha256:0a1b2c3d4e5f\"}}\n",
            "{\"stream\":\"Successfully tagged myvm/desktop:abc123\\n\"}\n",
        );
        let (port, seen) = scripted_engine(vec![(
            "/build?t=myvm%2Fdesktop%3Aabc123&rm=1&forcerm=1",
            chunked_reply("200 OK", &[reply.as_bytes()]),
        )]);
        let mut lines = Vec::new();
        build_image(port, "myvm/desktop:abc123", &context, &mut |l| lines.push(l)).unwrap();
        assert_eq!(
            lines,
            vec!["Step 1/2 : FROM alpine:3.25", " ---> 0a1b2c3d4e5f", "Successfully tagged myvm/desktop:abc123"]
        );

        let recorded = seen.lock().unwrap().clone();
        let (head, body) = &recorded[0];
        assert!(head.starts_with("POST /build?t=myvm%2Fdesktop%3Aabc123&rm=1&forcerm=1 HTTP/1.1"), "{head}");
        assert!(head.contains("Content-Type: application/x-tar"), "{head}");
        assert_eq!(body, &context);
    }

    #[test]
    fn build_error_in_the_stream_is_an_error_and_stops_the_output() {
        let reply = concat!(
            "{\"stream\":\"Step 2/3 : RUN apk add --no-cache nope\\n\"}\n",
            "{\"errorDetail\":{\"code\":1,\"message\":\"The command '/bin/sh -c apk add nope' returned a non-zero code: 1\"},",
            "\"error\":\"The command '/bin/sh -c apk add nope' returned a non-zero code: 1\"}\n",
            "{\"stream\":\"never shown\\n\"}\n",
        );
        let (port, _) = scripted_engine(vec![(
            "/build?t=myvm%2Fdesktop%3Abad&rm=1&forcerm=1",
            chunked_reply("200 OK", &[reply.as_bytes()]),
        )]);
        let mut lines = Vec::new();
        let err = build_image(port, "myvm/desktop:bad", b"ctx", &mut |l| lines.push(l)).unwrap_err();
        assert_eq!(err, "The command '/bin/sh -c apk add nope' returned a non-zero code: 1");
        assert_eq!(lines, vec!["Step 2/3 : RUN apk add --no-cache nope"]);
    }

    #[test]
    fn build_refused_by_the_engine_reports_its_message() {
        let (port, _) = scripted_engine(vec![(
            "/build?t=myvm%2Fdesktop%3Anope&rm=1&forcerm=1",
            vec![http("400 Bad Request", r#"{"message":"Cannot locate specified Dockerfile: Dockerfile"}"#)],
        )]);
        let err = build_image(port, "myvm/desktop:nope", b"", &mut |_| {}).unwrap_err();
        assert_eq!(err, "Docker said: Cannot locate specified Dockerfile: Dockerfile");
    }

    #[test]
    fn build_path_carries_build_args_as_one_json_object_only_when_there_are_some() {
        let plain = BuildOptions::default();
        assert_eq!(build_path("myvm/desktop:abc", &[], plain), "/build?t=myvm%2Fdesktop%3Aabc&rm=1&forcerm=1");
        assert_eq!(
            build_path("myvm/dock:abc", &[("BASE", "myvm/desktop:def")], plain),
            "/build?t=myvm%2Fdock%3Aabc&rm=1&forcerm=1&buildargs=%7B%22BASE%22%3A%22myvm%2Fdesktop%3Adef%22%7D"
        );
    }

    #[test]
    fn build_with_args_sends_the_arguments_in_the_query() {
        let path = "/build?t=myvm%2Fdock%3Aabc&rm=1&forcerm=1&buildargs=%7B%22BASE%22%3A%22myvm%2Fdesktop%3Adef%22%7D";
        let reply = "{\"stream\":\"Step 1/3 : ARG BASE\\n\"}\n";
        let (port, seen) = scripted_engine(vec![(path, chunked_reply("200 OK", &[reply.as_bytes()]))]);
        let mut lines = Vec::new();
        build_image_with_args(port, "myvm/dock:abc", &[("BASE", "myvm/desktop:def")], b"ctx", &mut |l| lines.push(l))
            .unwrap();
        assert_eq!(lines, vec!["Step 1/3 : ARG BASE"]);
        let recorded = seen.lock().unwrap().clone();
        assert!(recorded[0].0.starts_with(&format!("POST {path} HTTP/1.1")), "{}", recorded[0].0);
    }

    #[test]
    fn build_event_lines_split_text_and_skip_blank_and_aux_events() {
        let text = BuildEvent {
            stream: Some("one\n\n  \ntwo\r\n".to_owned()),
            error: None,
            error_detail: None,
            aux: None,
        };
        assert_eq!(build_event_lines(&text).unwrap(), vec!["one", "two"]);

        let aux: BuildEvent = serde_json::from_str(r#"{"aux":{"ID":"sha256:abc"}}"#).unwrap();
        assert!(build_event_lines(&aux).unwrap().is_empty());

        // An error without errorDetail (older engines) is still an error.
        let bare: BuildEvent = serde_json::from_str(r#"{"error":"no space left on device"}"#).unwrap();
        assert_eq!(build_event_lines(&bare).unwrap_err(), "no space left on device");
    }

    #[test]
    fn build_stream_reads_objects_that_arrive_one_after_another() {
        let stream = concat!(
            "{\"stream\":\"Step 1/3 : FROM alpine:3.25\\n\"}\n",
            "{\"stream\":\" ---\\u003e 0a1b2c3d4e5f\\n\"}\n",
            "{\"stream\":\"\\n\"}\n",
            "{\"aux\":{\"ID\":\"sha256:0a1b2c3d4e5f\"}}\n",
            "{\"stream\":\"Successfully built 0a1b2c3d4e5f\\n\"}\n",
        );
        let mut lines = Vec::new();
        let id = read_build_stream(stream.as_bytes(), &mut |l| lines.push(l), &|| false).unwrap();
        assert_eq!(id.as_deref(), Some("sha256:0a1b2c3d4e5f"));
        assert_eq!(
            lines,
            vec!["Step 1/3 : FROM alpine:3.25", " ---> 0a1b2c3d4e5f", "Successfully built 0a1b2c3d4e5f"]
        );
        // A cut-off object is a stream error, not a silent success.
        let cut = read_build_stream("{\"stream\":\"Step".as_bytes(), &mut |_| {}, &|| false);
        assert!(cut.unwrap_err().starts_with("build stream:"));
    }

    #[test]
    fn detached_exec_sends_its_command_and_env_then_starts_detached() {
        let (port, seen) = scripted_engine(vec![
            ("/containers/myvm-desktop/exec", vec![http("201 Created", r#"{"Id":"e1f2"}"#)]),
            ("/exec/e1f2/start", vec![b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec()]),
        ]);
        let cmd = vec!["foot".to_owned(), "-e".to_owned(), "docker".to_owned()];
        let env = vec!["XDG_RUNTIME_DIR=/run/myvm/wl".to_owned()];
        assert_eq!(exec_start_detached(port, "myvm-desktop", &cmd, &env).unwrap(), "e1f2");

        let recorded = seen.lock().unwrap().clone();
        assert!(recorded[0].0.starts_with("POST /containers/myvm-desktop/exec HTTP/1.1"));
        let create: serde_json::Value = serde_json::from_slice(&recorded[0].1).unwrap();
        assert_eq!(create["Cmd"], serde_json::json!(["foot", "-e", "docker"]));
        assert_eq!(create["Env"], serde_json::json!(["XDG_RUNTIME_DIR=/run/myvm/wl"]));
        assert!(recorded[1].0.starts_with("POST /exec/e1f2/start HTTP/1.1"));
        let start: serde_json::Value = serde_json::from_slice(&recorded[1].1).unwrap();
        assert_eq!(start, serde_json::json!({"Detach": true, "Tty": false}));

        assert!(exec_start_detached(port, "bad/name", &cmd, &env).is_err(), "container refs are checked");
    }

    #[test]
    fn create_reports_a_taken_name_clearly() {
        let spec = ContainerSpec { name: "myvm-web".into(), image: "nginx".into(), ..Default::default() };
        let (port, _) = scripted_engine(vec![(
            "/containers/create?name=myvm-web",
            vec![http("409 Conflict", r#"{"message":"Conflict. The container name is already in use"}"#)],
        )]);
        assert_eq!(create_container(port, &spec).unwrap_err(), "a container named 'myvm-web' already exists");
    }

    #[test]
    fn image_inspect_exists_and_list_read_the_engine_replies() {
        let image = r#"{"Id":"sha256:abc","Size":123,"Config":{"ExposedPorts":{"80/tcp":{}},"Env":["PATH=/usr/bin"],"Cmd":["nginx","-g","daemon off;"],"Entrypoint":null,"Volumes":{"/data":{}}}}"#;
        let list = r#"[{"Id":"sha256:abc","RepoTags":["nginx:alpine"],"Size":123,"Created":1700000000},{"Id":"sha256:def","RepoTags":null,"Size":5,"Created":1}]"#;
        let (port, seen) = scripted_engine(vec![
            ("/images/nginx:alpine/json", vec![http("200 OK", image)]),
            ("/images/missing:1/json", vec![http("404 Not Found", r#"{"message":"No such image"}"#)]),
            ("/images/json", vec![http("200 OK", list)]),
        ]);
        let info = inspect_image(port, "nginx:alpine").unwrap();
        assert_eq!(info.exposed_ports, vec![(80, Proto::Tcp)]);
        assert_eq!(info.cmd, vec!["nginx", "-g", "daemon off;"]);
        assert!(info.entrypoint.is_empty());
        assert_eq!(info.volumes, vec!["/data"]);
        assert!(image_exists(port, "nginx:alpine"));
        assert!(!image_exists(port, "missing:1"));
        let images = list_images(port).unwrap();
        assert_eq!(images[0].tags, vec!["nginx:alpine"]);
        assert!(images[1].tags.is_empty());
        assert_eq!(images[0].created, 1_700_000_000);
        assert!(seen.lock().unwrap().iter().any(|(h, _)| h.starts_with("GET /images/nginx:alpine/json")));
    }

    #[test]
    fn remove_and_search_use_the_documented_endpoints() {
        let (port, seen) = scripted_engine(vec![
            ("/images/sha256:abc?force=1", vec![http("200 OK", r#"[{"Untagged":"nginx:alpine"}]"#)]),
            (
                "/images/search?term=redis%20server&limit=2",
                vec![http(
                    "200 OK",
                    r#"[{"name":"redis","description":"Redis in memory","star_count":12000,"is_official":true},{"name":"u/redis","description":"","star_count":3,"is_official":false}]"#,
                )],
            ),
        ]);
        remove_image(port, "sha256:abc", true).unwrap();
        let hits = search_images(port, "redis server", 2).unwrap();
        assert_eq!(
            hits[0],
            SearchResult { name: "redis".into(), description: "Redis in memory".into(), stars: 12000, official: true }
        );
        assert!(!hits[1].official);
        let lines: Vec<String> =
            seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap_or_default().to_owned()).collect();
        assert_eq!(
            lines,
            [
                "DELETE /images/sha256:abc?force=1 HTTP/1.1",
                "GET /images/search?term=redis%20server&limit=2 HTTP/1.1"
            ]
        );
    }

    #[test]
    fn inspect_container_reads_publishing_tty_and_labels() {
        let body = r#"{"Id":"c1","Name":"/web","State":{"Status":"running"},"Config":{"Image":"nginx:alpine","Tty":true,"Labels":{"io.myvm.app":"nginx"}},"NetworkSettings":{"Ports":{"80/tcp":[{"HostIp":"0.0.0.0","HostPort":"8080"},{"HostIp":"::","HostPort":"8080"}],"443/tcp":null}},"HostConfig":{"PortBindings":{"80/tcp":[{"HostIp":"0.0.0.0","HostPort":"8080"}],"5432/tcp":[{"HostIp":"","HostPort":"5432"}]}}}"#;
        let (port, _) = scripted_engine(vec![("/containers/web/json", vec![http("200 OK", body)])]);
        let info = inspect_container(port, "web").unwrap();
        assert_eq!(info.name, "web");
        assert!(info.tty);
        assert_eq!(info.state, "running");
        assert_eq!(info.labels["io.myvm.app"], "nginx");
        assert_eq!(info.published, vec![(8080, 80)]);
        assert_eq!(info.configured_host_ports, vec![5432, 8080]);
    }

    #[test]
    fn a_running_exec_reports_no_exit_code_even_when_the_engine_sends_null() {
        let (port, _seen) = scripted_engine(vec![(
            "/exec/e1/json",
            vec![http("200 OK", r#"{"Running":true,"ExitCode":null}"#)],
        )]);
        assert_eq!(exec_exit_code(port, "e1").unwrap(), None);
    }

    #[test]
    fn exec_create_resize_and_exit_code_use_the_documented_endpoints() {
        let (port, seen) = scripted_engine(vec![
            ("/containers/web/exec", vec![http("201 Created", r#"{"Id":"e1"}"#)]),
            ("/exec/e1/resize?h=40&w=120", vec![http("200 OK", "")]),
            ("/exec/e1/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":3}"#)]),
        ]);
        assert_eq!(exec_create(port, "web", &["sh".to_owned()], true).unwrap(), "e1");
        exec_resize(port, "e1", 40, 120).unwrap();
        assert_eq!(exec_exit_code(port, "e1").unwrap(), Some(3));

        let recorded = seen.lock().unwrap().clone();
        let body: serde_json::Value = serde_json::from_slice(&recorded[0].1).unwrap();
        assert_eq!(body["Tty"], true);
        assert_eq!(body["Cmd"], serde_json::json!(["sh"]));
        assert_eq!(body["AttachStdin"], true);
        assert!(recorded[1].0.starts_with("POST /exec/e1/resize?h=40&w=120 HTTP/1.1"));
    }

    #[test]
    fn container_list_reads_labels_and_the_container_side_of_each_port() {
        let body = br#"[{"Id":"abc","Names":["/web"],"Image":"nginx:alpine","State":"running","Status":"Up 1 minute",
            "Ports":[{"IP":"0.0.0.0","PrivatePort":80,"PublicPort":8080,"Type":"tcp"},{"PrivatePort":53,"Type":"udp"}],
            "Labels":{"io.myvm.app":"nginx","io.myvm.open":"browser:http:80:/"}}]"#;
        let list = parse_containers(body).unwrap();
        let web = &list[0];
        assert_eq!(web.labels.get("io.myvm.app").map(String::as_str), Some("nginx"));
        assert_eq!(web.ports[0].private_port, Some(80));
        assert_eq!(web.ports[0].public_port, Some(8080));
        assert_eq!(web.ports[1].public_port, None);
        assert_eq!(web.ports[1].private_port, Some(53));

        let bare = parse_containers(br#"[{"Id":"x","Names":[],"Image":"busybox","State":"exited"}]"#).unwrap();
        assert!(bare[0].labels.is_empty(), "a container without labels reads as none");
    }

    #[test]
    fn pull_progress_reports_bytes_and_a_fraction() {
        let mut tracker = PullTracker::default();
        let event = |json: &str| serde_json::from_str::<PullEvent>(json).unwrap();
        tracker
            .apply(event(r#"{"status":"Downloading","id":"l1","progressDetail":{"current":512,"total":1024}}"#))
            .unwrap();
        let progress = tracker
            .apply(event(r#"{"status":"Downloading","id":"l2","progressDetail":{"current":0,"total":1024}}"#))
            .unwrap();
        assert_eq!((progress.done, progress.total), (512, 2048));
        assert_eq!(progress.fraction, Some(0.25));
    }

    #[test]
    fn port_keys_and_query_encoding() {
        assert_eq!(parse_port_key("80/tcp"), Some((80, Proto::Tcp)));
        assert_eq!(parse_port_key("53/udp"), Some((53, Proto::Udp)));
        assert_eq!(parse_port_key("8080"), Some((8080, Proto::Tcp)));
        assert_eq!(parse_port_key("x/tcp"), None);
        assert_eq!(parse_port_key("80/sctp"), None);
        assert_eq!(encode_query("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
        assert_eq!(encode_path("quay.io/jupyter/base-notebook:latest"), "quay.io/jupyter/base-notebook:latest");
    }
    fn unused_port() -> u16 {
        TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn create_from_body_posts_the_body_unchanged_and_names_a_missing_image() {
        let body = serde_json::json!({"Image": "nginx:alpine", "Env": ["A=1"], "HostConfig": {"Memory": 5}});
        let (port, seen) = scripted_engine(vec![(
            "/containers/create?name=web",
            vec![http("201 Created", r#"{"Id":"c9","Warnings":[]}"#)],
        )]);
        assert_eq!(create_container_from_body(port, "web", &body).unwrap(), "c9");
        let recorded = seen.lock().unwrap().clone();
        assert!(recorded[0].0.starts_with("POST /containers/create?name=web HTTP/1.1"));
        let sent: serde_json::Value = serde_json::from_slice(&recorded[0].1).unwrap();
        assert_eq!(sent, body);

        assert!(create_container_from_body(unused_port(), "a/b", &body)
            .unwrap_err()
            .contains("not a valid container name"));
        let (port, _) = scripted_engine(vec![(
            "/containers/create?name=x",
            vec![http("404 Not Found", r#"{"message":"no such image"}"#)],
        )]);
        let missing = serde_json::json!({"Image": "missing:1"});
        assert_eq!(create_container_from_body(port, "x", &missing).unwrap_err(), "image 'missing:1' is not on the engine yet");
    }

    #[test]
    fn rename_posts_the_new_name_and_refuses_bad_names_without_a_request() {
        let (port, seen) = scripted_engine(vec![
            ("/containers/old1/rename?name=app-2", vec![http("204 No Content", "")]),
            ("/containers/old2/rename?name=taken", vec![http("409 Conflict", r#"{"message":"Conflict. The container name is already in use"}"#)]),
        ]);
        rename_container(port, "old1", "app-2").unwrap();
        let recorded = seen.lock().unwrap().clone();
        assert!(recorded[0].0.starts_with("POST /containers/old1/rename?name=app-2 HTTP/1.1"));
        assert!(recorded[0].0.contains("Content-Length: 0"), "a body-less POST still sends a length");
        assert_eq!(
            rename_container(port, "old2", "taken").unwrap_err(),
            "Docker said: Conflict. The container name is already in use"
        );

        let unused = unused_port();
        assert!(rename_container(unused, "old1", "").unwrap_err().contains("not a valid container name"));
        assert!(rename_container(unused, "a b", "x").unwrap_err().contains("not a container id"));
        assert_eq!(seen.lock().unwrap().len(), 2, "the refused calls sent nothing");
    }

    #[test]
    fn stop_and_remove_use_their_documented_urls_and_accept_states_already_reached() {
        let (port, seen) = scripted_engine(vec![
            ("/containers/web/stop?t=10", vec![http("204 No Content", "")]),
            ("/containers/idle/stop?t=10", vec![http("304 Not Modified", "")]),
            ("/containers/web?force=1&v=0", vec![http("204 No Content", "")]),
            ("/containers/gone?force=0&v=0", vec![http("404 Not Found", r#"{"message":"No such container"}"#)]),
        ]);
        stop_container(port, "web").unwrap();
        stop_container(port, "idle").unwrap();
        remove_container(port, "web", true).unwrap();
        remove_container(port, "gone", false).unwrap();
        let lines: Vec<String> =
            seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap_or_default().to_owned()).collect();
        assert_eq!(
            lines,
            [
                "POST /containers/web/stop?t=10 HTTP/1.1",
                "POST /containers/idle/stop?t=10 HTTP/1.1",
                "DELETE /containers/web?force=1&v=0 HTTP/1.1",
                "DELETE /containers/gone?force=0&v=0 HTTP/1.1",
            ]
        );
        assert!(stop_container(unused_port(), "a/b").unwrap_err().contains("not a container id"));
        assert!(remove_container(unused_port(), "", true).unwrap_err().contains("not a container id"));
    }

    #[test]
    fn raw_inspects_return_the_engines_json_and_container_exists_tells_404_apart() {
        let (port, seen) = scripted_engine(vec![
            ("/containers/web/json", vec![http("200 OK", r#"{"Id":"c1","Config":{"Image":"nginx:alpine"}}"#)]),
            ("/images/nginx:alpine/json", vec![http("200 OK", r#"{"Id":"sha256:1","Config":{"Cmd":["nginx"]}}"#)]),
            ("/containers/gone/json", vec![http("404 Not Found", r#"{"message":"No such container: gone"}"#)]),
            ("/containers/bad/json", vec![http("500 Internal Server Error", r#"{"message":"boom"}"#)]),
        ]);
        let container = inspect_container_raw(port, "web").unwrap();
        assert_eq!(container["Config"]["Image"], "nginx:alpine");
        assert_eq!(inspect_image_raw(port, "nginx:alpine").unwrap()["Config"]["Cmd"][0], "nginx");
        assert!(container_exists(port, "web").unwrap());
        assert!(!container_exists(port, "gone").unwrap());
        assert_eq!(container_exists(port, "bad").unwrap_err(), "Docker said: boom");
        assert!(inspect_container_raw(port, "a/b").unwrap_err().contains("not a container id"));
        assert!(container_exists(port, "").unwrap_err().contains("not a valid container name"));
        let lines: Vec<String> =
            seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap_or_default().to_owned()).collect();
        assert_eq!(lines[0], "GET /containers/web/json HTTP/1.1");
        assert_eq!(lines[1], "GET /images/nginx:alpine/json HTTP/1.1");
    }

    #[test]
    fn changes_read_their_kinds_and_treat_null_as_nothing_changed() {
        let body = r#"[{"Path":"/etc/nginx/nginx.conf","Kind":0},{"Path":"/var/log/app.log","Kind":1},{"Path":"/tmp/old","Kind":2}]"#;
        let (port, seen) = scripted_engine(vec![
            ("/containers/web/changes", vec![http("200 OK", body)]),
            ("/containers/idle/changes", vec![http("200 OK", "null")]),
        ]);
        assert_eq!(
            container_changes(port, "web").unwrap(),
            vec![
                Change { path: "/etc/nginx/nginx.conf".into(), kind: ChangeKind::Modified },
                Change { path: "/var/log/app.log".into(), kind: ChangeKind::Added },
                Change { path: "/tmp/old".into(), kind: ChangeKind::Deleted },
            ]
        );
        assert!(container_changes(port, "idle").unwrap().is_empty());
        assert!(seen.lock().unwrap()[0].0.starts_with("GET /containers/web/changes HTTP/1.1"));
        assert!(parse_changes(br#"[{"Path":"/x","Kind":9}]"#).unwrap_err().contains("unknown change kind 9"));
    }

    #[test]
    fn volume_list_reads_labels_and_treats_null_as_none() {
        let body = r#"{"Volumes":[{"Name":"myvm-nginx-data","Driver":"local","Labels":{"io.myvm.app":"nginx"},"CreatedAt":"2026-12-18T03:36:00Z","Mountpoint":"/var/lib/docker/volumes/x/_data"},{"Name":"bare","Driver":"local","Labels":null,"CreatedAt":null}],"Warnings":null}"#;
        let (port, seen) = scripted_engine(vec![("/volumes", vec![http("200 OK", body)])]);
        let volumes = list_volumes(port).unwrap();
        assert_eq!(volumes[0].name, "myvm-nginx-data");
        assert_eq!(volumes[0].labels["io.myvm.app"], "nginx");
        assert_eq!(volumes[0].created_at.as_deref(), Some("2026-12-18T03:36:00Z"));
        assert!(volumes[1].labels.is_empty());
        assert_eq!(volumes[1].created_at, None);
        assert!(parse_volume_list(br#"{"Volumes":null,"Warnings":null}"#).unwrap().is_empty());
        assert!(seen.lock().unwrap()[0].0.starts_with("GET /volumes HTTP/1.1"));
    }

    #[test]
    fn create_volume_posts_name_and_labels_and_accepts_one_that_exists() {
        let labels = BTreeMap::from([("io.myvm.app".to_owned(), "nginx".to_owned())]);
        let (port, seen) = scripted_engine(vec![(
            "/volumes/create",
            vec![http("201 Created", r#"{"Name":"data-1","Driver":"local"}"#)],
        )]);
        create_volume(port, "data-1", &labels).unwrap();
        let recorded = seen.lock().unwrap().clone();
        assert!(recorded[0].0.starts_with("POST /volumes/create HTTP/1.1"));
        let sent: serde_json::Value = serde_json::from_slice(&recorded[0].1).unwrap();
        assert_eq!(sent, serde_json::json!({"Name": "data-1", "Labels": {"io.myvm.app": "nginx"}}));

        // A name in use by a volume that exists is success.
        let (port, _) = scripted_engine(vec![
            ("/volumes/create", vec![http("409 Conflict", r#"{"message":"volume name in use"}"#)]),
            ("/volumes/data-1", vec![http("200 OK", r#"{"Name":"data-1","Labels":null}"#)]),
        ]);
        create_volume(port, "data-1", &BTreeMap::new()).unwrap();

        // A 409 with no such volume is an error with the engine's message.
        let (port, _) = scripted_engine(vec![
            ("/volumes/create", vec![http("409 Conflict", r#"{"message":"volume name in use"}"#)]),
            ("/volumes/data-1", vec![http("404 Not Found", r#"{"message":"no such volume"}"#)]),
        ]);
        assert_eq!(create_volume(port, "data-1", &BTreeMap::new()).unwrap_err(), "Docker said: volume name in use");
        assert!(create_volume(port, "x/y", &labels).unwrap_err().contains("not a valid volume name"));
    }

    /// Path stats as the engine sends them: base64 of the JSON for a file, a directory and a link.
    const FILE_STAT: &str = "eyJuYW1lIjoiaG9zdHMiLCJzaXplIjo0MiwibW9kZSI6NDIwLCJtdGltZSI6IjIwMjYtMTItMTlUMDA6MDA6MDBaIiwibGlua1RhcmdldCI6IiJ9";
    const DIR_STAT: &str = "eyJuYW1lIjoid2ViIiwic2l6ZSI6NDA5NiwibW9kZSI6MjE0NzQ4NDE0MSwibXRpbWUiOiIyMDI2LTEyLTE5VDAwOjAwOjAwWiIsImxpbmtUYXJnZXQiOiIifQ==";
    const LINK_STAT: &str = "eyJuYW1lIjoibGF0ZXN0Iiwic2l6ZSI6NSwibW9kZSI6MTM0MjE4MjM5LCJtdGltZSI6IjIwMjYtMTItMTlUMDA6MDA6MDBaIiwibGlua1RhcmdldCI6Ii9ldGMvaG9zdHMifQ==";

    #[test]
    fn response_headers_are_kept_in_order_and_found_without_regard_to_case() {
        let raw = b"HTTP/1.1 200 OK\r\nX-Thing:  spaced \r\nContent-Length: 2\r\n\r\nok";
        let resp = parse_response(raw, false).unwrap().unwrap();
        assert_eq!(resp.headers[0], ("X-Thing".to_owned(), "spaced".to_owned()));
        assert_eq!(resp.header("x-thing"), Some("spaced"));
        assert_eq!(resp.header("CONTENT-LENGTH"), Some("2"));
        assert_eq!(resp.header("missing"), None);
        assert_eq!(resp.body, b"ok");
    }

    #[test]
    fn base64_decodes_the_rfc_vectors_with_or_without_padding() {
        let vectors = [("", ""), ("Zg==", "f"), ("Zg", "f"), ("Zm8=", "fo"), ("Zm9v", "foo"), ("Zm9vYmFy", "foobar"), ("Zm9v\nYmFy", "foobar")];
        for (text, bytes) in vectors {
            assert_eq!(decode_base64(text).unwrap(), bytes.as_bytes(), "{text:?}");
        }
        assert!(decode_base64("Zm9v!").unwrap_err().contains("bad base64 character"));
        assert!(decode_base64("Z").unwrap_err().contains("cut short"));
        assert!(decode_base64("Zg==Zg").unwrap_err().contains("padding"));
    }

    /// A HEAD reply carrying a path stat in its header, and no body.
    fn stat_reply(encoded: &str) -> Vec<u8> {
        format!("HTTP/1.1 200 OK\r\n{PATH_STAT_HEADER}: {encoded}\r\nContent-Length: 0\r\n\r\n").into_bytes()
    }

    #[test]
    fn stat_path_reads_the_path_stat_header_and_maps_the_go_mode_bits() {
        let (port, seen) = scripted_engine(vec![
            ("/containers/web/archive?path=%2Fetc%2Fhosts", vec![stat_reply(FILE_STAT)]),
            ("/containers/web/archive?path=%2Fsrv%2Fweb", vec![stat_reply(DIR_STAT)]),
            ("/containers/web/archive?path=%2Fetc%2Flatest", vec![stat_reply(LINK_STAT)]),
        ]);
        let file = stat_path(port, "web", "/etc/hosts").unwrap().unwrap();
        assert_eq!(
            file,
            PathStat { name: "hosts".into(), size: 42, mode: 0o644, is_dir: false, is_symlink: false, link_target: String::new() }
        );
        let dir = stat_path(port, "web", "/srv/web").unwrap().unwrap();
        assert!(dir.is_dir && !dir.is_symlink);
        assert_eq!(dir.mode, 0o755);
        let link = stat_path(port, "web", "/etc/latest").unwrap().unwrap();
        assert!(link.is_symlink && !link.is_dir);
        assert_eq!(link.link_target, "/etc/hosts");
        assert_eq!(link.mode, 0o777);
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert_eq!(heads[0], "HEAD /containers/web/archive?path=%2Fetc%2Fhosts HTTP/1.1");
    }

    #[test]
    fn stat_path_is_none_for_a_404_and_an_error_for_other_failures() {
        let (port, _) = scripted_engine(vec![
            ("/containers/web/archive?path=%2Fnope", vec![b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()]),
            ("/containers/web/archive?path=%2Fbusy", vec![b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".to_vec()]),
            ("/containers/web/archive?path=%2Fnoheader", vec![http("200 OK", "")]),
        ]);
        assert_eq!(stat_path(port, "web", "/nope").unwrap(), None);
        assert_eq!(stat_path(port, "web", "/busy").unwrap_err(), "Docker answered HTTP 500");
        assert!(stat_path(port, "web", "/noheader").unwrap_err().contains("no path stat"));
        assert!(stat_path(port, "../x", "/a").unwrap_err().contains("not a container id"));
    }

    #[test]
    fn a_stat_header_that_is_not_base64_is_an_error() {
        let reply = format!("HTTP/1.1 200 OK\r\n{PATH_STAT_HEADER}: !!\r\nContent-Length: 0\r\n\r\n").into_bytes();
        let (port, _) = scripted_engine(vec![("/containers/web/archive?path=%2Fx", vec![reply])]);
        assert!(stat_path(port, "web", "/x").unwrap_err().contains("bad base64"));
    }

    #[test]
    fn get_archive_returns_the_tar_bytes_and_put_archive_sends_them_unchanged() {
        let mut builder = crate::tar::TarBuilder::new();
        builder.add_file("hosts", 0o644, b"127.0.0.1 localhost\n").unwrap();
        let archive = builder.finish();
        let mut reply = format!("HTTP/1.1 200 OK\r\nContent-Type: application/x-tar\r\nContent-Length: {}\r\n\r\n", archive.len())
            .into_bytes();
        reply.extend_from_slice(&archive);
        let (port, seen) = scripted_engine(vec![
            ("/containers/web/archive?path=%2Fetc%2Fhosts", vec![reply]),
            ("/containers/web/archive?path=%2Fsrv%2Fmyvm", vec![http("200 OK", "")]),
            ("/containers/web/archive?path=%2Fnone", vec![http("404 Not Found", r#"{"message":"no such directory"}"#)]),
        ]);
        assert_eq!(get_archive(port, "web", "/etc/hosts").unwrap(), archive);
        put_archive(port, "web", "/srv/myvm", &archive).unwrap();
        assert_eq!(put_archive(port, "web", "/none", &archive).unwrap_err(), "Docker said: no such directory");
        let recorded = seen.lock().unwrap().clone();
        let (head, body) = &recorded[1];
        assert!(head.starts_with("PUT /containers/web/archive?path=%2Fsrv%2Fmyvm HTTP/1.1"), "{head}");
        assert!(head.to_ascii_lowercase().contains("content-type: application/x-tar"), "{head}");
        assert_eq!(body, &archive, "the tar goes out unchanged");
    }

    /// A framed exec or log stream: `(stream, payload)` pairs with their 8-byte headers.
    fn framed(parts: &[(u8, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (stream, payload) in parts {
            out.extend_from_slice(&[*stream, 0, 0, 0]);
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            out.extend_from_slice(payload);
        }
        out
    }

    /// The 101 reply that starts an exec stream, followed by `body`.
    fn upgraded(body: &[u8]) -> Vec<u8> {
        let mut reply = b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.raw-stream\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n".to_vec();
        reply.extend_from_slice(body);
        reply
    }

    #[test]
    fn exec_capture_splits_stdout_from_stderr_and_reads_the_exit_code() {
        let stream = framed(&[(1, b"hello\n"), (2, b"warn\n"), (1, b"bye\n")]);
        let (port, seen) = scripted_engine(vec![
            ("/containers/web/exec", vec![http("201 Created", r#"{"Id":"e1"}"#)]),
            ("/exec/e1/start", vec![upgraded(&stream)]),
            ("/exec/e1/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":3}"#)]),
        ]);
        let out = exec_capture(port, "web", &["ls".to_owned(), "/x".to_owned()], REQUEST_TIMEOUT).unwrap();
        assert_eq!(out, ExecOutput { exit_code: 3, stdout: b"hello\nbye\n".to_vec(), stderr: b"warn\n".to_vec() });
        let recorded = seen.lock().unwrap().clone();
        let create: serde_json::Value = serde_json::from_slice(&recorded[0].1).unwrap();
        assert_eq!(
            create,
            serde_json::json!({"AttachStdin": false, "AttachStdout": true, "AttachStderr": true, "Tty": false, "Cmd": ["ls", "/x"]})
        );
        assert!(recorded[1].0.starts_with("POST /exec/e1/start HTTP/1.1"), "{}", recorded[1].0);
    }

    #[test]
    fn exec_capture_reports_a_stopped_container_as_not_running() {
        let (port, _) = scripted_engine(vec![(
            "/containers/web/exec",
            vec![http("409 Conflict", r#"{"message":"Container web is not running"}"#)],
        )]);
        let err = exec_capture(port, "web", &["ls".to_owned()], REQUEST_TIMEOUT).unwrap_err();
        assert_eq!(err, "container 'web' is not running");
    }

    #[test]
    fn exec_capture_refuses_output_over_the_cap() {
        let big = vec![b'x'; EXEC_OUTPUT_MAX + 1];
        let stream = framed(&[(1, &big)]);
        let (port, _) = scripted_engine(vec![
            ("/containers/web/exec", vec![http("201 Created", r#"{"Id":"e2"}"#)]),
            ("/exec/e2/start", vec![upgraded(&stream)]),
        ]);
        let err = exec_capture(port, "web", &["cat".to_owned()], REQUEST_TIMEOUT).unwrap_err();
        assert!(err.contains("more than"), "{err}");
    }

    #[test]
    fn a_stream_that_never_closes_times_out_at_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.write_all(&upgraded(b"partial"));
            std::thread::sleep(Duration::from_secs(3));
        });
        let mut reader = BufReader::new(TcpStream::connect(("127.0.0.1", port)).unwrap());
        let err = read_until_closed(&mut reader, Instant::now() + Duration::from_millis(200)).unwrap_err();
        assert_eq!(err, EXEC_TIMED_OUT);
    }

    #[test]
    fn demux_streams_keeps_stdout_and_stderr_apart_and_keeps_cut_payloads() {
        let data = framed(&[(1, b"out1"), (2, b"err1"), (1, b"out2")]);
        assert_eq!(demux_streams(&data), (b"out1out2".to_vec(), b"err1".to_vec()));
        let mut cut = framed(&[(2, b"hello")]);
        cut.truncate(8 + 2);
        assert_eq!(demux_streams(&cut), (vec![], b"he".to_vec()));
        assert_eq!(demux_streams(b"raw"), (b"raw".to_vec(), vec![]), "no frame header: stdout");
        assert_eq!(demux_frames(&framed(&[(1, b"a"), (2, b"b")])), b"ab".to_vec());
    }

    fn sample_commit() -> CommitSpec {
        CommitSpec {
            repo: "myvm/rtest-img".to_owned(),
            tag: "t1".to_owned(),
            comment: "a & b = c #1 ü".to_owned(),
            author: "Ann Lee <a@b>".to_owned(),
            pause: true,
            changes: vec!["CMD [\"a\",\"b\"]".to_owned(), "ENV A=1".to_owned()],
        }
    }

    #[test]
    fn commit_path_encodes_every_value_and_repeats_each_change() {
        assert_eq!(
            commit_path("web", &sample_commit()),
            "/commit?container=web&repo=myvm%2Frtest-img&tag=t1&comment=a%20%26%20b%20%3D%20c%20%231%20%C3%BC\
             &author=Ann%20Lee%20%3Ca%40b%3E&pause=true&changes=CMD%20%5B%22a%22%2C%22b%22%5D&changes=ENV%20A%3D1"
        );
        let unpaused = CommitSpec { pause: false, changes: vec![], ..sample_commit() };
        assert!(commit_path("web", &unpaused).ends_with("&pause=false"), "{}", commit_path("web", &unpaused));
    }

    #[test]
    fn commit_container_posts_the_query_and_reads_the_new_image_id() {
        let path = "/commit?container=web&repo=myvm%2Frtest-img&tag=t1&comment=&author=&pause=true";
        let (port, seen) = scripted_engine(vec![(path, vec![http("201 Created", r#"{"Id":"sha256:0a1b2c"}"#)])]);
        let spec = CommitSpec { comment: String::new(), author: String::new(), changes: vec![], ..sample_commit() };
        assert_eq!(commit_container(port, "web", &spec).unwrap(), "sha256:0a1b2c");
        let recorded = seen.lock().unwrap().clone();
        assert!(recorded[0].0.starts_with(&format!("POST {path} HTTP/1.1")), "{}", recorded[0].0);
        assert_eq!(recorded[0].1, b"{}");
    }

    #[test]
    fn commit_errors_carry_the_engine_message_and_bad_names_are_refused_without_a_request() {
        let (port, _) = scripted_engine(vec![(
            "/commit",
            vec![http("404 Not Found", r#"{"message":"No such container: web"}"#)],
        )]);
        assert_eq!(commit_container(port, "web", &sample_commit()).unwrap_err(), "Docker said: No such container: web");
        let (port, _) = scripted_engine(vec![("/commit", vec![http("409 Conflict", r#"{"message":"paused"}"#)])]);
        assert_eq!(commit_container(port, "web", &sample_commit()).unwrap_err(), "Docker said: paused");

        // No request is sent: the port is unused, and the error names the bad part.
        let unused = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let bad_repo = CommitSpec { repo: "Bad Name".to_owned(), ..sample_commit() };
        assert!(commit_container(unused, "web", &bad_repo).unwrap_err().contains("not a valid image name"));
        let bad_tag = CommitSpec { tag: String::new(), ..sample_commit() };
        assert!(commit_container(unused, "web", &bad_tag).unwrap_err().contains("not a valid image tag"));
        assert!(commit_container(unused, "a/b", &sample_commit()).unwrap_err().contains("not a container id"));
    }

    #[test]
    fn image_repo_names_follow_the_reference_grammar() {
        for ok in ["nginx", "myvm/rtest-img", "localhost:5000/app", "registry.example.com/team/app", "a.b-c/d_e", "x1"] {
            assert!(valid_image_repo(ok), "{ok} should be valid");
        }
        let long = "a".repeat(256);
        for bad in ["", "Upper/case", "a..b", "-lead", "trail-/x", "a/", "/a", "a//b", "a b", "host:/x", "a:b/c", ".a", long.as_str()] {
            assert!(!valid_image_repo(bad), "{bad} should be refused");
        }
    }

    #[test]
    fn image_tags_follow_the_reference_grammar() {
        for ok in ["t1", "latest", "_x", "v1.2-rc", "A".repeat(128).as_str()] {
            assert!(valid_image_tag(ok), "{ok} should be valid");
        }
        for bad in ["", "-x", ".x", "a b", "a/b", "a:b", "é", "a".repeat(129).as_str()] {
            assert!(!valid_image_tag(bad), "{bad} should be refused");
        }
    }

    #[test]
    fn capture_body_adds_env_and_user_only_when_given() {
        let cmd = ["docker".to_owned(), "compose".to_owned()];
        let bare = capture_body(&cmd, &[], None);
        assert_eq!(bare["Cmd"], json!(["docker", "compose"]));
        assert!(bare.get("Env").is_none() && bare.get("User").is_none(), "{bare}");

        let env = vec!["COMPOSE_ANSI=never".to_owned()];
        let full = capture_body(&cmd, &env, Some("root"));
        assert_eq!(full["Env"], json!(["COMPOSE_ANSI=never"]));
        assert_eq!(full["User"], json!("root"));
        assert_eq!(full["AttachStdout"], json!(true));
    }

    #[test]
    fn exec_create_as_adds_env_and_user_only_when_given() {
        let (port, seen) = scripted_engine(vec![("/containers/web/exec", vec![http("201 Created", r#"{"Id":"e9"}"#)])]);
        let env = vec!["A=1".to_owned()];
        assert_eq!(exec_create_as(port, "web", &["ls".to_owned()], &env, Some("root"), false).unwrap(), "e9");
        assert_eq!(exec_create(port, "web", &["ls".to_owned()], false).unwrap(), "e9");
        let recorded = seen.lock().unwrap().clone();
        let with: serde_json::Value = serde_json::from_slice(&recorded[0].1).unwrap();
        assert_eq!(with["Env"], json!(["A=1"]));
        assert_eq!(with["User"], json!("root"));
        let without: serde_json::Value = serde_json::from_slice(&recorded[1].1).unwrap();
        assert!(without.get("Env").is_none() && without.get("User").is_none(), "{without}");
    }

    #[test]
    fn exec_capture_as_sends_the_user() {
        let stream = framed(&[(1, b"ok\n")]);
        let (port, seen) = scripted_engine(vec![
            ("/containers/web/exec", vec![http("201 Created", r#"{"Id":"e3"}"#)]),
            ("/exec/e3/start", vec![upgraded(&stream)]),
            ("/exec/e3/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":0}"#)]),
        ]);
        let out = exec_capture_as(port, "web", &["id".to_owned()], Some("root"), REQUEST_TIMEOUT).unwrap();
        assert_eq!(out.stdout, b"ok\n".to_vec());
        let create: serde_json::Value = serde_json::from_slice(&seen.lock().unwrap()[0].1).unwrap();
        assert_eq!(create["User"], json!("root"));
    }

    /// Serve one connection per request: `/exec/e1/start` gets `start_reply` and then stays open for a while,
    /// and other paths get a `201` with the exec id `e1`, or a `200` exit code.
    fn holding_exec_engine(start_reply: Vec<u8>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let start_reply = start_reply.clone();
                std::thread::spawn(move || {
                    let (head, _) = read_request(&mut stream);
                    let target = head.split_whitespace().nth(1).unwrap_or_default().to_owned();
                    if target == "/exec/e1/start" {
                        let _ = stream.write_all(&start_reply);
                        std::thread::sleep(Duration::from_secs(5));
                    } else if target.starts_with("/containers/") {
                        let _ = stream.write_all(&http("201 Created", r#"{"Id":"e1"}"#));
                    } else {
                        let _ = stream.write_all(&http("200 OK", r#"{"Running":false,"ExitCode":0}"#));
                    }
                });
            }
        });
        port
    }

    #[test]
    fn exec_stream_passes_each_piece_on_and_returns_the_exit_code() {
        let frames = framed(&[(1, b"hello\n"), (2, b"warn\n"), (1, b"bye\n")]);
        // The reply head and the first bytes come first, then the rest in pieces that split a header.
        let parts = vec![upgraded(&frames[..3]), frames[3..11].to_vec(), frames[11..].to_vec()];
        let (port, seen) = scripted_engine(vec![
            ("/containers/web/exec", vec![http("201 Created", r#"{"Id":"e1"}"#)]),
            ("/exec/e1/start", parts),
            ("/exec/e1/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":4}"#)]),
        ]);
        let mut chunks = Vec::new();
        let code = exec_stream(
            port,
            "web",
            &["sh".to_owned()],
            &["A=1".to_owned()],
            Some("root"),
            &mut |c| chunks.push(c),
            &|| false,
        )
        .unwrap();
        assert_eq!(code, 4);
        let stdout: Vec<u8> = chunks.iter().filter(|c| c.stream == Stream::Stdout).flat_map(|c| c.bytes.clone()).collect();
        let stderr: Vec<u8> = chunks.iter().filter(|c| c.stream == Stream::Stderr).flat_map(|c| c.bytes.clone()).collect();
        assert_eq!(stdout, b"hello\nbye\n");
        assert_eq!(stderr, b"warn\n");
        let create: serde_json::Value = serde_json::from_slice(&seen.lock().unwrap()[0].1).unwrap();
        assert_eq!(create["User"], json!("root"));
        assert_eq!(create["Env"], json!(["A=1"]));
    }

    #[test]
    fn exec_stream_checks_cancel_first_and_stops_with_the_marker_mid_stream() {
        // Nothing is sent when cancel is already set.
        let unused = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert_eq!(exec_stream(unused, "web", &[], &[], None, &mut |_| {}, &|| true).unwrap_err(), CANCELLED);

        // The command writes one line and then goes quiet. Cancel is asked after a few polls.
        let frame = framed(&[(1, b"one\n")]);
        let port = holding_exec_engine(upgraded(&frame));
        let calls = std::cell::Cell::new(0u32);
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() > 4
        };
        let mut got = Vec::new();
        let err = exec_stream(port, "web", &["tail".to_owned()], &[], None, &mut |c| got.push(c.bytes), &cancel)
            .unwrap_err();
        assert_eq!(err, CANCELLED);
        assert_eq!(got, vec![b"one\n".to_vec()], "the output before the cancel was delivered");
    }

    #[test]
    fn frame_decoder_gives_the_same_bytes_whatever_the_split_point() {
        let stream = framed(&[(1, b"out1"), (2, b"err"), (0, b"in"), (1, b""), (2, b"!")]);
        let expected_out = b"out1in".to_vec();
        let expected_err = b"err!".to_vec();
        for cut in 0..=stream.len() {
            let mut decoder = FrameDecoder::default();
            let mut out = Vec::new();
            let mut err = Vec::new();
            for piece in [&stream[..cut], &stream[cut..]] {
                for (kind, bytes) in decoder.push(piece) {
                    match kind {
                        Stream::Stdout => out.extend(bytes),
                        Stream::Stderr => err.extend(bytes),
                    }
                }
            }
            assert_eq!((out, err), (expected_out.clone(), expected_err.clone()), "cut at {cut}");
        }
    }

    #[test]
    fn frame_decoder_matches_demux_streams_under_random_chunking() {
        let stream = framed(&[(1, b"alpha\n"), (2, b"beta"), (1, &[7u8; 300]), (2, b"gamma\n"), (1, b"d")]);
        let (want_out, want_err) = demux_streams(&stream);
        // A small linear congruence generator: the same chunk sizes every run.
        let mut seed: u32 = 12345;
        for _ in 0..50 {
            let mut decoder = FrameDecoder::default();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let mut at = 0;
            while at < stream.len() {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let size = 1 + (seed >> 16) as usize % 9;
                let end = (at + size).min(stream.len());
                for (kind, bytes) in decoder.push(&stream[at..end]) {
                    match kind {
                        Stream::Stdout => out.extend(bytes),
                        Stream::Stderr => err.extend(bytes),
                    }
                }
                at = end;
            }
            assert_eq!((out.clone(), err.clone()), (want_out.clone(), want_err.clone()));
        }
    }

    #[test]
    fn frame_decoder_passes_unframed_data_through_as_stdout() {
        let mut plain = FrameDecoder::default();
        assert_eq!(plain.push(b"raw text"), vec![(Stream::Stdout, b"raw text".to_vec())]);
        assert_eq!(plain.push(b" more"), vec![(Stream::Stdout, b" more".to_vec())], "stays raw");

        // A valid stdout header followed by a header that is not valid: the bad one is raw from its start.
        let mut bad = FrameDecoder::default();
        let mut data = framed(&[(1, b"ok")]);
        data.extend_from_slice(&[1, 0, 5, 0, 0, 0, 0, 1, b'x']);
        let pieces = bad.push(&data);
        assert_eq!(pieces[0], (Stream::Stdout, b"ok".to_vec()));
        let rest: Vec<u8> = pieces[1..].iter().flat_map(|(_, b)| b.clone()).collect();
        assert_eq!(rest, vec![1, 0, 5, 0, 0, 0, 0, 1, b'x']);
        // And a header cut off at the end is held, not passed on as text.
        let mut partial = FrameDecoder::default();
        assert!(partial.push(&[1, 0, 0]).is_empty());
        assert_eq!(partial.push(&[0, 0, 0, 0, 2, b'h', b'i']), vec![(Stream::Stdout, b"hi".to_vec())]);
    }

    #[test]
    fn line_splitter_joins_chunks_and_drops_the_carriage_return_of_crlf() {
        let mut lines = LineSplitter::default();
        let chunk = |stream, bytes: &[u8]| StreamChunk { stream, bytes: bytes.to_vec() };
        assert_eq!(lines.push(&chunk(Stream::Stdout, b"a\nb\r")), vec![OutputLine { stream: Stream::Stdout, text: "a".into() }]);
        assert_eq!(lines.push(&chunk(Stream::Stdout, b"\nc")), vec![OutputLine { stream: Stream::Stdout, text: "b".into() }]);
        assert_eq!(lines.finish(), vec![OutputLine { stream: Stream::Stdout, text: "c".into() }]);
        assert!(lines.finish().is_empty(), "nothing is left after finish");
    }

    #[test]
    fn line_splitter_keeps_the_last_part_of_a_carriage_return_progress_line() {
        let mut lines = LineSplitter::default();
        let chunk = |stream, bytes: &[u8]| StreamChunk { stream, bytes: bytes.to_vec() };
        assert_eq!(
            lines.push(&chunk(Stream::Stderr, b"10%\r20%\r30%\n")),
            vec![OutputLine { stream: Stream::Stderr, text: "30%".into() }]
        );
        assert!(lines.push(&chunk(Stream::Stderr, b"x\r40%")).is_empty());
        assert_eq!(lines.finish(), vec![OutputLine { stream: Stream::Stderr, text: "40%".into() }]);
        assert_eq!(
            lines.push(&chunk(Stream::Stdout, b"\r\n")),
            vec![OutputLine { stream: Stream::Stdout, text: String::new() }],
            "an empty CRLF line is kept"
        );
    }

    #[test]
    fn line_splitter_keeps_the_streams_apart_and_passes_on_a_very_long_line() {
        let mut lines = LineSplitter::default();
        let out = lines.push(&StreamChunk { stream: Stream::Stdout, bytes: b"a".to_vec() });
        assert!(out.is_empty());
        let err = lines.push(&StreamChunk { stream: Stream::Stderr, bytes: b"b\n".to_vec() });
        assert_eq!(err, vec![OutputLine { stream: Stream::Stderr, text: "b".into() }]);
        assert_eq!(lines.finish(), vec![OutputLine { stream: Stream::Stdout, text: "a".into() }]);

        let long = StreamChunk { stream: Stream::Stdout, bytes: vec![b'x'; MAX_PARTIAL_LINE + 1] };
        let passed = lines.push(&long);
        assert_eq!(passed.len(), 1);
        assert_eq!(passed[0].text.len(), MAX_PARTIAL_LINE + 1);
    }

    #[test]
    fn changes_are_counted_by_kind() {
        let change = |kind| Change { path: "/x".to_owned(), kind };
        let list = [change(ChangeKind::Added), change(ChangeKind::Added), change(ChangeKind::Modified), change(ChangeKind::Deleted)];
        assert_eq!(container_changes_summary(&list), ChangeSummary { added: 2, modified: 1, deleted: 1 });
        assert_eq!(container_changes_summary(&[]), ChangeSummary::default());
    }

    #[test]
    fn build_with_no_cache_and_pull_puts_them_in_the_query() {
        let options = BuildOptions { no_cache: true, pull: true };
        assert_eq!(build_path("myvm/x:t", &[], options), "/build?t=myvm%2Fx%3At&rm=1&forcerm=1&nocache=1&pull=1");
        assert_eq!(
            build_path("myvm/x:t", &[], BuildOptions { no_cache: false, pull: true }),
            "/build?t=myvm%2Fx%3At&rm=1&forcerm=1&pull=1"
        );
    }

    #[test]
    fn build_stream_returns_the_image_id_from_the_aux_event_or_the_successfully_built_line() {
        let body = concat!(
            "{\"stream\":\"Step 1/1 : FROM alpine:3.25\\n\"}\n",
            "{\"stream\":\"Successfully built 0a1b2c3d4e5f\\n\"}\n",
            "{\"aux\":{\"ID\":\"sha256:feed\"}}\n",
        );
        let (port, seen) = scripted_engine(vec![("/build", chunked_reply("200 OK", &[body.as_bytes()]))]);
        let mut lines = Vec::new();
        let id = build_stream(
            port,
            "myvm/x:t",
            BuildOptions { no_cache: true, pull: false },
            &[],
            b"ctx",
            &mut |l| lines.push(l),
            &|| false,
        )
        .unwrap();
        assert_eq!(id.as_deref(), Some("sha256:feed"), "the aux id is the last one named");
        assert_eq!(lines.len(), 2);
        assert!(seen.lock().unwrap()[0].0.contains("nocache=1"));

        let only_line = "{\"stream\":\"Successfully built 99ff\\n\"}\n";
        let (port, _) = scripted_engine(vec![("/build", chunked_reply("200 OK", &[only_line.as_bytes()]))]);
        assert_eq!(build_stream(port, "myvm/x:t", BuildOptions::default(), &[], b"", &mut |_| {}, &|| false).unwrap().as_deref(), Some("99ff"));

        let none = "{\"stream\":\"hi\\n\"}\n";
        let (port, _) = scripted_engine(vec![("/build", chunked_reply("200 OK", &[none.as_bytes()]))]);
        assert_eq!(build_stream(port, "myvm/x:t", BuildOptions::default(), &[], b"", &mut |_| {}, &|| false).unwrap(), None);
    }

    #[test]
    fn a_cancelled_build_closes_the_connection_and_returns_the_marker() {
        // The engine streams one line, then goes quiet (the server holds the connection).
        let line = "{\"stream\":\"Step 1/2 : RUN sleep 99\\n\"}\n";
        let mut reply = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        reply.extend_from_slice(format!("{:x}\r\n{line}\r\n", line.len()).as_bytes());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request(&mut stream);
            let _ = stream.write_all(&reply);
            std::thread::sleep(Duration::from_secs(5));
        });
        let calls = std::cell::Cell::new(0u32);
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() > 4
        };
        let mut lines = Vec::new();
        let err = build_stream(port, "myvm/x:t", BuildOptions::default(), &[], b"ctx", &mut |l| lines.push(l), &cancel)
            .unwrap_err();
        assert_eq!(err, CANCELLED);
        assert_eq!(lines, vec!["Step 1/2 : RUN sleep 99".to_owned()]);
    }

    #[test]
    fn volume_names_follow_the_engine_rule() {
        for ok in ["data", "my-vol_1.x", "9lives"] {
            assert!(valid_volume_name(ok), "{ok} should be valid");
        }
        for bad in ["", "x", "-lead", ".lead", "has space", "a/b", "a:b"] {
            assert!(!valid_volume_name(bad), "{bad} should be refused");
        }
    }
}
