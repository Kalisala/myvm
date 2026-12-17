//! Minimal HTTP/1.1 client for the Docker Engine API, spoken over plain TCP to
//! `127.0.0.1:<port>` (the NAT forward of the engine's `-H tcp://0.0.0.0:2375`).
//!
//! The client sends `Connection: close`, reads until the response is complete (by
//! `Content-Length`, by the terminal chunk of a `chunked` body, or by EOF), and decodes
//! the body. The parsing functions take bytes, so they are unit-testable without a socket.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::time::Duration;

use serde::Deserialize;

/// Connect, read and write timeout for ordinary API calls.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// Connect, read and write timeout for the readiness probe (`/_ping`).
pub const PING_TIMEOUT: Duration = Duration::from_secs(1);
/// Responses larger than this are refused; the Docker list and version endpoints are far smaller.
const MAX_RESPONSE_BYTES: usize = 8 << 20;

/// A parsed HTTP response with the body already de-chunked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// One entry of the `Ports` array in `GET /containers/json` (other keys are ignored).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PortEntry {
    /// Host port the engine bound, when the container port is published.
    #[serde(rename = "PublicPort", default)]
    pub public_port: Option<u16>,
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
}

/// A container action the manager's Docker panel can request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerAction {
    Start,
    Stop,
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
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.split(',').any(|t| t.trim().eq_ignore_ascii_case("chunked"));
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = Some(value.parse().map_err(|_| format!("bad Content-Length '{value}'"))?);
        }
    }

    if chunked {
        return match decode_chunked(body)? {
            Some(bytes) => Ok(Some(HttpResponse { status, body: bytes })),
            None if eof => Err("truncated chunked body".to_owned()),
            None => Ok(None),
        };
    }
    if let Some(len) = content_length {
        if body.len() >= len {
            return Ok(Some(HttpResponse { status, body: body[..len].to_vec() }));
        }
        return if eof {
            Err(format!("body is {} bytes but Content-Length says {len}", body.len()))
        } else {
            Ok(None)
        };
    }
    if eof {
        Ok(Some(HttpResponse { status, body: body.to_vec() }))
    } else {
        Ok(None)
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const JSON: &str = r#"[{"Id":"abc","Ports":[{"PrivatePort":80,"PublicPort":8080,"Type":"tcp"}]}]"#;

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
    fn http(status_line: &str, body: &str) -> Vec<u8> {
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
            ("/containers/web1?force=1", http("204 No Content", "")),
        ]);
        container_action(port, "web1", ContainerAction::Start).unwrap();
        container_action(port, "web1", ContainerAction::Stop).unwrap();
        container_action(port, "web1", ContainerAction::Remove).unwrap();
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [
                "POST /containers/web1/start HTTP/1.1",
                "POST /containers/web1/stop HTTP/1.1",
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
}
