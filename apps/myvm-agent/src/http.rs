//! HTTP/1.1 request reading and response writing for the agent, with the limits of the design: the request
//! line and headers in at most [`MAX_HEAD_BYTES`], a body in at most [`MAX_BODY_BYTES`], and every reply closes the
//! connection. Chunked request bodies are refused. The reader is any `Read`, so the parsing is tested on bytes.

use std::io::{self, Read, Write};
use std::time::Instant;

use serde_json::{Value, json};

/// The request line and the headers together may be this long (the blank line that ends them included).
pub const MAX_HEAD_BYTES: usize = 8 * 1024;
/// A request body may be this long.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;
/// Most header lines a request may carry.
const MAX_HEADERS: usize = 64;

/// A request head: the method, the path and query, the headers, and the declared body length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub content_length: Option<usize>,
}

impl Head {
    /// The first header with this name (case-insensitive), trimmed.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// The value of `key` in the query string (`w` in `/screenshot?w=800`), when present.
    pub fn query_value(&self, key: &str) -> Option<&str> {
        self.query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v)
    }
}

/// Why a request could not be read. Each one maps to the status the client gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// The client closed the connection before it sent anything. Nothing is answered.
    Closed,
    /// The request took longer than the read timeout.
    Timeout,
    /// The head is larger than [`MAX_HEAD_BYTES`].
    HeadTooLarge,
    /// The declared body is larger than [`MAX_BODY_BYTES`].
    BodyTooLarge,
    /// A body endpoint got no `Content-Length`.
    LengthRequired,
    /// A feature the agent does not implement (chunked bodies).
    Unsupported(String),
    /// The bytes are not a request this agent understands.
    Malformed(String),
}

impl ReadError {
    /// The HTTP status for this error.
    pub fn status(&self) -> u16 {
        match self {
            Self::Closed | Self::Malformed(_) => 400,
            Self::Timeout => 408,
            Self::LengthRequired => 411,
            Self::BodyTooLarge => 413,
            Self::HeadTooLarge => 431,
            Self::Unsupported(_) => 501,
        }
    }

    /// The reply for this error.
    pub fn into_response(self) -> Response {
        let message = match &self {
            Self::Closed => "no request was sent".to_owned(),
            Self::Timeout => "the request took too long".to_owned(),
            Self::HeadTooLarge => format!("the request head is larger than {MAX_HEAD_BYTES} bytes"),
            Self::BodyTooLarge => format!("the request body is larger than {MAX_BODY_BYTES} bytes"),
            Self::LengthRequired => "this endpoint needs a Content-Length header".to_owned(),
            Self::Unsupported(what) | Self::Malformed(what) => what.clone(),
        };
        Response::error(self.status(), message)
    }
}

/// A reader that gives up once `until` has passed. The socket's own read timeout bounds each read; this bounds the
/// whole request, so a client that trickles bytes cannot hold a connection open.
pub struct Deadline<R> {
    pub inner: R,
    pub until: Instant,
}

impl<R: Read> Read for Deadline<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if Instant::now() >= self.until {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the request took too long"));
        }
        self.inner.read(buf)
    }
}

/// One read from `reader`, with timeouts and interrupts mapped to [`ReadError`]. A zero-byte read is a request that
/// ended early.
fn read_some<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize, ReadError> {
    loop {
        match reader.read(buf) {
            Ok(0) => return Err(ReadError::Malformed("the request ended early".to_owned())),
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {
                return Err(ReadError::Timeout);
            }
            Err(_) => return Err(ReadError::Malformed("the connection failed".to_owned())),
        }
    }
}

/// Read the request line and headers. Returns the head and whatever body bytes came with them.
pub fn read_head<R: Read>(reader: &mut R) -> Result<(Head, Vec<u8>), ReadError> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = find(&buf, b"\r\n\r\n") {
            if end + 4 > MAX_HEAD_BYTES {
                return Err(ReadError::HeadTooLarge);
            }
            let head = parse_head(&buf[..end])?;
            return Ok((head, buf[end + 4..].to_vec()));
        }
        if buf.len() >= MAX_HEAD_BYTES {
            return Err(ReadError::HeadTooLarge);
        }
        if buf.is_empty() {
            // Distinguish "nothing sent" (a probe that closed) from a request cut short.
            let n = match reader.read(&mut chunk) {
                Ok(0) => return Err(ReadError::Closed),
                Ok(n) => n,
                Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {
                    return Err(ReadError::Timeout);
                }
                Err(_) => return Err(ReadError::Closed),
            };
            buf.extend_from_slice(&chunk[..n]);
            continue;
        }
        let n = read_some(reader, &mut chunk)?;
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Read the body of a request whose head is `head`, starting with the bytes `rest` that came with the head. The
/// declared length is checked against [`MAX_BODY_BYTES`] before anything is read.
pub fn read_body<R: Read>(reader: &mut R, head: &Head, mut rest: Vec<u8>) -> Result<Vec<u8>, ReadError> {
    let len = head.content_length.unwrap_or(0);
    if len > MAX_BODY_BYTES {
        return Err(ReadError::BodyTooLarge);
    }
    rest.truncate(len);
    let mut chunk = [0u8; 8192];
    while rest.len() < len {
        let want = (len - rest.len()).min(chunk.len());
        let n = read_some(reader, &mut chunk[..want])?;
        rest.extend_from_slice(&chunk[..n]);
    }
    Ok(rest)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Parse the bytes before the blank line: the request line, then the headers.
fn parse_head(bytes: &[u8]) -> Result<Head, ReadError> {
    let text = std::str::from_utf8(bytes).map_err(|_| ReadError::Malformed("the request head is not text".to_owned()))?;
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let parts: Vec<&str> = request_line.split(' ').collect();
    let [method, target, version] = parts[..] else {
        return Err(ReadError::Malformed("the request line is not METHOD TARGET VERSION".to_owned()));
    };
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(ReadError::Malformed("the method is not an HTTP method".to_owned()));
    }
    if !version.starts_with("HTTP/1.") {
        return Err(ReadError::Malformed("only HTTP/1.x is supported".to_owned()));
    }
    if !target.starts_with('/') {
        return Err(ReadError::Malformed("the target must be an absolute path".to_owned()));
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    for line in lines {
        if headers.len() >= MAX_HEADERS {
            return Err(ReadError::Malformed("too many headers".to_owned()));
        }
        let (name, value) =
            line.split_once(':').ok_or_else(|| ReadError::Malformed("a header line has no colon".to_owned()))?;
        if name.is_empty() || name.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(ReadError::Malformed("a header name is empty or has a space".to_owned()));
        }
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(ReadError::Unsupported("chunked and other transfer codings are not supported".to_owned()));
        }
        if name.eq_ignore_ascii_case("content-length") {
            let parsed: usize =
                value.parse().map_err(|_| ReadError::Malformed("Content-Length is not a number".to_owned()))?;
            if content_length.is_some_and(|prev| prev != parsed) {
                return Err(ReadError::Malformed("two different Content-Length headers".to_owned()));
            }
            content_length = Some(parsed);
        }
        headers.push((name.to_owned(), value.to_owned()));
    }
    Ok(Head {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
        headers,
        content_length,
    })
}

/// A reply: a status, a content type, optional extra headers, and the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// A JSON reply.
    pub fn json(status: u16, value: &Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            headers: Vec::new(),
            body: serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()),
        }
    }

    /// The error reply: `{"error": "..."}` with `status`.
    pub fn error(status: u16, message: impl Into<String>) -> Self {
        Self::json(status, &json!({ "error": message.into() }))
    }

    /// A PNG image reply.
    pub fn png(body: Vec<u8>) -> Self {
        Self { status: 200, content_type: "image/png", headers: Vec::new(), body }
    }

    /// The same reply with one more header.
    pub fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

/// The reason phrase for a status code the agent uses.
pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

/// Write `resp` as an HTTP/1.1 reply that closes the connection.
pub fn write_response<W: Write>(out: &mut W, resp: &Response) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason(resp.status));
    head.push_str(&format!("Content-Type: {}\r\n", resp.content_type));
    head.push_str(&format!("Content-Length: {}\r\n", resp.body.len()));
    head.push_str("Cache-Control: no-store\r\nConnection: close\r\n");
    for (name, value) in &resp.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    out.write_all(head.as_bytes())?;
    out.write_all(&resp.body)?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn head_of(raw: &[u8]) -> Result<(Head, Vec<u8>), ReadError> {
        read_head(&mut &raw[..])
    }

    #[test]
    fn a_get_head_parses_path_query_and_headers() {
        let (head, rest) = head_of(b"GET /screenshot?w=800 HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer t\r\n\r\n").unwrap();
        assert_eq!(head.method, "GET");
        assert_eq!(head.path, "/screenshot");
        assert_eq!(head.query_value("w"), Some("800"));
        assert_eq!(head.header("authorization"), Some("Bearer t"), "header names are case-insensitive");
        assert_eq!(head.content_length, None);
        assert!(rest.is_empty());
    }

    #[test]
    fn body_bytes_that_arrive_with_the_head_are_kept() {
        let raw = b"POST /mode HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello";
        let (head, rest) = head_of(raw).unwrap();
        assert_eq!(head.content_length, Some(5));
        assert_eq!(read_body(&mut &b""[..], &head, rest).unwrap(), b"hello");
    }

    #[test]
    fn a_body_is_read_in_full_and_a_short_one_is_refused() {
        let head = Head {
            method: "POST".into(),
            path: "/x".into(),
            query: String::new(),
            headers: vec![],
            content_length: Some(10),
        };
        assert_eq!(read_body(&mut &b"0123456789"[..], &head, Vec::new()).unwrap(), b"0123456789");
        let err = read_body(&mut &b"012"[..], &head, Vec::new()).unwrap_err();
        assert!(matches!(err, ReadError::Malformed(_)), "{err:?}");
    }

    #[test]
    fn an_oversized_body_is_refused_before_it_is_read() {
        let head = Head {
            method: "POST".into(),
            path: "/x".into(),
            query: String::new(),
            headers: vec![],
            content_length: Some(MAX_BODY_BYTES + 1),
        };
        assert_eq!(read_body(&mut &b""[..], &head, Vec::new()).unwrap_err(), ReadError::BodyTooLarge);
        assert_eq!(ReadError::BodyTooLarge.status(), 413);
    }

    #[test]
    fn a_head_over_the_limit_is_refused() {
        let mut raw = b"GET /health HTTP/1.1\r\nX-Pad: ".to_vec();
        raw.extend(std::iter::repeat_n(b'a', MAX_HEAD_BYTES));
        raw.extend_from_slice(b"\r\n\r\n");
        assert_eq!(head_of(&raw).unwrap_err(), ReadError::HeadTooLarge);
        assert_eq!(ReadError::HeadTooLarge.status(), 431);
    }

    #[test]
    fn a_head_that_never_ends_is_refused_at_the_limit() {
        let raw = vec![b'a'; MAX_HEAD_BYTES + 100];
        assert_eq!(head_of(&raw).unwrap_err(), ReadError::HeadTooLarge);
    }

    #[test]
    fn malformed_request_lines_and_headers_are_refused() {
        for raw in [
            &b"GET /health\r\n\r\n"[..],
            b"get /health HTTP/1.1\r\n\r\n",
            b"GET health HTTP/1.1\r\n\r\n",
            b"GET /health HTTP/2\r\n\r\n",
            b"GET /health HTTP/1.1\r\nNoColon\r\n\r\n",
            b"GET /health HTTP/1.1\r\nBad Name: x\r\n\r\n",
            b"POST /x HTTP/1.1\r\nContent-Length: ten\r\n\r\n",
            b"POST /x HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
        ] {
            let err = head_of(raw).unwrap_err();
            assert_eq!(err.status(), 400, "{}: {err:?}", String::from_utf8_lossy(raw));
        }
    }

    #[test]
    fn chunked_bodies_are_not_supported() {
        let err = head_of(b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap_err();
        assert_eq!(err.status(), 501);
    }

    #[test]
    fn nothing_sent_is_a_closed_connection_and_a_cut_head_is_malformed() {
        assert_eq!(head_of(b"").unwrap_err(), ReadError::Closed);
        assert_eq!(head_of(b"GET /hea").unwrap_err().status(), 400);
    }

    #[test]
    fn a_deadline_that_has_passed_stops_the_read() {
        let mut past = Deadline { inner: &b"abc"[..], until: Instant::now() };
        let mut buf = [0u8; 3];
        assert_eq!(past.read(&mut buf).unwrap_err().kind(), io::ErrorKind::TimedOut);
        let mut later = Deadline { inner: &b"abc"[..], until: Instant::now() + Duration::from_secs(60) };
        assert_eq!(later.read(&mut buf).unwrap(), 3);
    }

    #[test]
    fn a_response_is_written_with_length_and_close() {
        let resp = Response::error(404, "no such endpoint").with_header("Allow", "GET");
        let mut out = Vec::new();
        write_response(&mut out, &resp).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 404 Not Found\r\n"), "{text}");
        assert!(text.contains("Content-Type: application/json\r\n"));
        assert!(text.contains("Connection: close\r\n"));
        assert!(text.contains("Allow: GET\r\n"));
        assert!(text.ends_with("{\"error\":\"no such endpoint\"}"), "{text}");
    }
}
