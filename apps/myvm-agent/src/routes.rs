//! The endpoints: which request goes where, the bearer-token check, and the handlers. The handlers ask the [`Host`]
//! for desktop actions and turn the answers into JSON or PNG replies. Everything here is tested with a fake host.
//!
//! | Method and path | What it does |
//! |---|---|
//! | `GET /health` | `{"ok":true,"version":...}`, no token |
//! | `GET /screenshot[?w=N]` | PNG of the output, scaled to `N` pixels wide |
//! | `GET /windows` | `{"windows":[{"app_id","title"}]}` |
//! | `POST /launch` | `{"argv":[...]}` starts an app detached; `{"pid":N}` |
//! | `GET /clipboard` | `{"text":...}` |
//! | `POST /clipboard` | `{"text":...}` replaces the clipboard |
//! | `POST /mode` | `{"width":W,"height":H}` sets the first output's custom mode |

use std::io::Read;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::host::{Host, HostError};
use crate::http::{Head, Response, read_body, read_head};
use crate::parse;

/// The agent's version, reported by `/health`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The endpoints the agent serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Health,
    Screenshot,
    Windows,
    Launch,
    ClipboardGet,
    ClipboardSet,
    Mode,
}

impl Route {
    /// Whether the endpoint reads a request body.
    pub fn needs_body(self) -> bool {
        matches!(self, Self::Launch | Self::ClipboardSet | Self::Mode)
    }

    /// Whether the endpoint needs the bearer token. Only `/health` does not.
    pub fn needs_token(self) -> bool {
        self != Self::Health
    }
}

/// Match a method and a path to an endpoint. An unknown path is 404; a known path with another method is 405 with
/// an `Allow` header.
pub fn route(method: &str, path: &str) -> Result<Route, Response> {
    let (allowed, found) = match path {
        "/health" => ("GET", Route::Health),
        "/screenshot" => ("GET", Route::Screenshot),
        "/windows" => ("GET", Route::Windows),
        "/launch" => ("POST", Route::Launch),
        "/mode" => ("POST", Route::Mode),
        "/clipboard" => {
            return match method {
                "GET" => Ok(Route::ClipboardGet),
                "POST" => Ok(Route::ClipboardSet),
                _ => Err(method_not_allowed("GET, POST")),
            };
        }
        _ => return Err(Response::error(404, "no such endpoint")),
    };
    if method == allowed { Ok(found) } else { Err(method_not_allowed(allowed)) }
}

fn method_not_allowed(allow: &'static str) -> Response {
    Response::error(405, format!("use {allow} for this endpoint")).with_header("Allow", allow)
}

/// Compare two byte strings without stopping at the first difference. The lengths may show; the contents do not.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The agent's state: the token it checks, and the host it acts through.
pub struct App {
    token: String,
    host: Arc<dyn Host>,
}

impl App {
    pub fn new(token: String, host: Arc<dyn Host>) -> Self {
        Self { token, host }
    }

    /// Whether the request carries `Authorization: Bearer <token>` with the right token.
    pub fn authorized(&self, head: &Head) -> bool {
        let Some(value) = head.header("authorization") else { return false };
        let Some(given) = value.strip_prefix("Bearer ") else { return false };
        constant_time_eq(given.trim().as_bytes(), self.token.as_bytes())
    }

    /// Read one request from `reader` and produce its reply. Order: the route (404 or 405), the token (401), the
    /// body (411 or 413, then its size), and the handler. The reader is the connection, already bounded in time.
    pub fn process<R: Read>(&self, reader: &mut R) -> Response {
        let (head, rest) = match read_head(reader) {
            Ok(parts) => parts,
            Err(e) => return e.into_response(),
        };
        let route = match route(&head.method, &head.path) {
            Ok(route) => route,
            Err(resp) => return resp,
        };
        if route.needs_token() && !self.authorized(&head) {
            return Response::error(401, "missing or wrong bearer token").with_header("WWW-Authenticate", "Bearer");
        }
        let body = if route.needs_body() {
            if head.content_length.is_none() {
                return Response::error(411, "this endpoint needs a Content-Length header");
            }
            match read_body(reader, &head, rest) {
                Ok(body) => body,
                Err(e) => return e.into_response(),
            }
        } else {
            Vec::new()
        };
        self.dispatch(route, &head, &body)
    }

    fn dispatch(&self, route: Route, head: &Head, body: &[u8]) -> Response {
        match route {
            Route::Health => Response::json(200, &json!({ "ok": true, "version": VERSION })),
            Route::Screenshot => self.screenshot(head),
            Route::Windows => self.windows(),
            Route::Launch => self.launch(body),
            Route::ClipboardGet => self.clipboard_get(),
            Route::ClipboardSet => self.clipboard_set(body),
            Route::Mode => self.mode(body),
        }
    }

    fn screenshot(&self, head: &Head) -> Response {
        let scale = match head.query_value("w") {
            None => None,
            Some(text) => {
                let target: u32 = match text.parse() {
                    Ok(w) if (1..=parse::MODE_MAX).contains(&w) => w,
                    _ => return Response::error(400, format!("w must be a width of 1 to {} pixels", parse::MODE_MAX)),
                };
                let current = match self.current_size() {
                    Ok((width, _)) => width,
                    Err(resp) => return resp,
                };
                Some(parse::scale_for(target, current))
            }
        };
        match self.host.screenshot(scale) {
            Ok(png) => Response::png(png),
            Err(e) => host_error(e),
        }
    }

    fn windows(&self) -> Response {
        match self.host.windows_text() {
            Ok(text) => {
                let windows: Vec<Value> = parse::parse_lswt(&text)
                    .into_iter()
                    .map(|w| json!({ "app_id": w.app_id, "title": w.title }))
                    .collect();
                Response::json(200, &json!({ "windows": windows }))
            }
            Err(e) => host_error(e),
        }
    }

    fn launch(&self, body: &[u8]) -> Response {
        let argv = match parse::parse_launch_body(body).and_then(|argv| parse::validate_argv(&argv).map(|()| argv)) {
            Ok(argv) => argv,
            Err(message) => return Response::error(400, message),
        };
        if !self.host.executable_found(&argv[0]) {
            return Response::error(400, format!("'{}' is not an executable on the desktop", argv[0]));
        }
        match self.host.launch(&argv) {
            Ok(pid) => Response::json(200, &json!({ "pid": pid })),
            Err(e) => host_error(e),
        }
    }

    fn clipboard_get(&self) -> Response {
        if !self.host.clipboard_enabled() {
            return clipboard_off();
        }
        match self.host.clipboard_get() {
            Ok(bytes) => Response::json(200, &json!({ "text": String::from_utf8_lossy(&bytes) })),
            Err(e) => host_error(e),
        }
    }

    fn clipboard_set(&self, body: &[u8]) -> Response {
        if !self.host.clipboard_enabled() {
            return clipboard_off();
        }
        let text = match parse::parse_clipboard_body(body) {
            Ok(text) => text,
            Err(message) => {
                let status = if message.starts_with("the text is over") { 413 } else { 400 };
                return Response::error(status, message);
            }
        };
        match self.host.clipboard_set(text.as_bytes()) {
            Ok(()) => Response::json(200, &json!({ "ok": true, "bytes": text.len() })),
            Err(e) => host_error(e),
        }
    }

    fn mode(&self, body: &[u8]) -> Response {
        let (width, height) = match parse::parse_mode_body(body) {
            Ok(mode) => mode,
            Err(message) => return Response::error(400, message),
        };
        let outputs = match self.outputs() {
            Ok(outputs) => outputs,
            Err(resp) => return resp,
        };
        let Some(name) = parse::first_output_name(&outputs).map(str::to_owned) else {
            return Response::error(500, "no output was found on the desktop");
        };
        match self.host.set_mode(&name, width, height) {
            Ok(()) => Response::json(200, &json!({ "ok": true, "output": name, "width": width, "height": height })),
            Err(e) => host_error(e),
        }
    }

    fn outputs(&self) -> Result<Vec<parse::Output>, Response> {
        match self.host.outputs_text() {
            Ok(text) => Ok(parse::parse_outputs(&text)),
            Err(e) => Err(host_error(e)),
        }
    }

    fn current_size(&self) -> Result<(u32, u32), Response> {
        let outputs = self.outputs()?;
        parse::current_size(&outputs).ok_or_else(|| Response::error(500, "no output has a current mode"))
    }
}

fn clipboard_off() -> Response {
    Response::error(403, "the clipboard is off for this desktop (the clipboard.off flag is set)")
}

/// The reply for a failed host action: a timeout is 504, an oversized output 413, anything else 500.
fn host_error(e: HostError) -> Response {
    match e {
        HostError::Timeout => Response::error(504, "the desktop tool did not finish in time"),
        HostError::TooLarge => Response::error(413, "the desktop returned more data than the limit"),
        HostError::Failed(message) => Response::error(500, message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::fake::FakeHost;
    use std::sync::Mutex;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
    const WINDOWS: &str = "foot\tfoot\nFirefox\tfirefox\n";
    const OUTPUTS: &str = "Virtual-1 \"x\"\n  Modes:\n    1280x800 px, 60.000 Hz\n    1600x1000 px, 60.000 Hz (current)\n";

    fn app_with(host: FakeHost) -> (App, Arc<FakeHost>) {
        let host = Arc::new(host);
        let shared: Arc<dyn Host> = host.clone();
        (App::new(TOKEN.to_owned(), shared), host)
    }

    fn default_host() -> FakeHost {
        FakeHost {
            screenshot_png: b"\x89PNG-bytes".to_vec(),
            windows: WINDOWS.to_owned(),
            outputs: OUTPUTS.to_owned(),
            executables: vec!["foot".to_owned(), "/usr/bin/true".to_owned()],
            ..FakeHost::default()
        }
    }

    /// One raw request through the whole pipeline.
    fn send(app: &App, raw: &[u8]) -> Response {
        app.process(&mut &raw[..])
    }

    fn req(method: &str, target: &str, token: Option<&str>, body: &str) -> Vec<u8> {
        let mut out = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
        if let Some(token) = token {
            out.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if method == "POST" || !body.is_empty() {
            out.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        out.push_str("\r\n");
        out.push_str(body);
        out.into_bytes()
    }

    fn body_json(resp: &Response) -> Value {
        serde_json::from_slice(&resp.body).unwrap_or_else(|e| panic!("not JSON ({e}): {:?}", resp.body))
    }

    fn error_text(resp: &Response) -> String {
        body_json(resp)["error"].as_str().unwrap_or_default().to_owned()
    }

    #[test]
    fn health_needs_no_token_and_reports_the_version() {
        let (app, _) = app_with(default_host());
        let resp = send(&app, &req("GET", "/health", None, ""));
        assert_eq!(resp.status, 200);
        assert_eq!(body_json(&resp), json!({ "ok": true, "version": VERSION }));
    }

    #[test]
    fn a_missing_wrong_or_malformed_token_is_unauthorized() {
        let (app, _) = app_with(default_host());
        let missing = send(&app, &req("GET", "/windows", None, ""));
        assert_eq!(missing.status, 401);
        assert!(missing.headers.iter().any(|(n, v)| *n == "WWW-Authenticate" && v == "Bearer"));
        assert_eq!(send(&app, &req("GET", "/windows", Some("nope"), "")).status, 401);
        assert_eq!(send(&app, &req("GET", "/windows", Some(&TOKEN[..10]), "")).status, 401, "a prefix is not the token");
        let no_scheme = format!("GET /windows HTTP/1.1\r\nAuthorization: {TOKEN}\r\n\r\n");
        assert_eq!(send(&app, no_scheme.as_bytes()).status, 401);
        let right = send(&app, &req("GET", "/windows", Some(TOKEN), ""));
        assert_eq!(right.status, 200);
    }

    #[test]
    fn the_token_is_compared_in_constant_time_and_by_value() {
        assert!(constant_time_eq(b"same", b"same"));
        assert!(!constant_time_eq(b"same", b"sama"));
        assert!(!constant_time_eq(b"same", b"sam"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn an_unknown_path_is_404_and_a_wrong_method_is_405_with_allow() {
        let (app, _) = app_with(default_host());
        assert_eq!(send(&app, &req("GET", "/nope", Some(TOKEN), "")).status, 404);
        let wrong = send(&app, &req("POST", "/windows", Some(TOKEN), "{}"));
        assert_eq!(wrong.status, 405);
        assert!(wrong.headers.iter().any(|(n, v)| *n == "Allow" && v == "GET"));
        let launch = send(&app, &req("GET", "/launch", Some(TOKEN), ""));
        assert_eq!(launch.status, 405);
        let clip = send(&app, &req("DELETE", "/clipboard", Some(TOKEN), ""));
        assert_eq!(clip.status, 405);
        assert!(clip.headers.iter().any(|(n, v)| *n == "Allow" && v == "GET, POST"));
    }

    #[test]
    fn a_request_over_the_head_limit_is_refused_before_routing() {
        let (app, _) = app_with(default_host());
        let mut raw = b"GET /health HTTP/1.1\r\nX-Pad: ".to_vec();
        raw.extend(std::iter::repeat_n(b'a', crate::http::MAX_HEAD_BYTES));
        raw.extend_from_slice(b"\r\n\r\n");
        assert_eq!(send(&app, &raw).status, 431);
    }

    #[test]
    fn a_body_over_the_limit_is_413_and_a_body_endpoint_without_length_is_411() {
        let (app, _) = app_with(default_host());
        let big = format!(
            "POST /clipboard HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: {}\r\n\r\n",
            crate::http::MAX_BODY_BYTES + 1
        );
        assert_eq!(send(&app, big.as_bytes()).status, 413);
        let no_length = format!("POST /mode HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\n\r\n");
        assert_eq!(send(&app, no_length.as_bytes()).status, 411);
    }

    #[test]
    fn malformed_json_is_400_on_every_body_endpoint() {
        let (app, _) = app_with(default_host());
        for target in ["/launch", "/mode", "/clipboard"] {
            let resp = send(&app, &req("POST", target, Some(TOKEN), "{not json"));
            assert_eq!(resp.status, 400, "{target}");
            assert!(error_text(&resp).contains("not JSON"), "{target}: {}", error_text(&resp));
        }
    }

    #[test]
    fn a_screenshot_returns_the_png_and_a_width_scales_it() {
        let (app, host) = app_with(default_host());
        let resp = send(&app, &req("GET", "/screenshot", Some(TOKEN), ""));
        assert_eq!(resp.status, 200);
        assert_eq!(resp.content_type, "image/png");
        assert_eq!(resp.body, b"\x89PNG-bytes");

        let scaled = send(&app, &req("GET", "/screenshot?w=800", Some(TOKEN), ""));
        assert_eq!(scaled.status, 200);
        let scales = host.scales.lock().unwrap().clone();
        assert_eq!(scales[0], None);
        assert!((scales[1].unwrap() - 0.5).abs() < 1e-9, "800 over the current 1600 is 0.5");
    }

    #[test]
    fn a_bad_screenshot_width_is_400_and_a_host_timeout_is_504() {
        let (app, _) = app_with(default_host());
        assert_eq!(send(&app, &req("GET", "/screenshot?w=0", Some(TOKEN), "")).status, 400);
        assert_eq!(send(&app, &req("GET", "/screenshot?w=abc", Some(TOKEN), "")).status, 400);
        assert_eq!(send(&app, &req("GET", "/screenshot?w=9000", Some(TOKEN), "")).status, 400);

        let slow = FakeHost { screenshot_error: Some(HostError::Timeout), outputs: OUTPUTS.into(), ..FakeHost::default() };
        let (app, _) = app_with(slow);
        assert_eq!(send(&app, &req("GET", "/screenshot", Some(TOKEN), "")).status, 504);
    }

    #[test]
    fn windows_come_back_as_app_id_and_title_pairs() {
        let (app, _) = app_with(default_host());
        let resp = send(&app, &req("GET", "/windows", Some(TOKEN), ""));
        assert_eq!(resp.status, 200);
        assert_eq!(
            body_json(&resp),
            json!({ "windows": [
                { "app_id": "foot", "title": "foot" },
                { "app_id": "firefox", "title": "Firefox" }
            ] })
        );
    }

    #[test]
    fn launch_runs_a_listed_program_with_its_arguments() {
        let (app, host) = app_with(default_host());
        let resp = send(&app, &req("POST", "/launch", Some(TOKEN), r#"{"argv":["foot","-e","sh"]}"#));
        assert_eq!(resp.status, 200);
        assert_eq!(body_json(&resp), json!({ "pid": 4242 }));
        assert_eq!(host.launched.lock().unwrap()[0], ["foot", "-e", "sh"]);
    }

    #[test]
    fn launch_refuses_bad_argv_and_unknown_programs_before_spawning() {
        let (app, host) = app_with(default_host());
        let cases = [
            (r#"{"argv":[]}"#, "empty"),
            (r#"{"argv":["./foot"]}"#, "bare program name"),
            (r#"{"argv":["sh;rm"]}"#, "bare program name"),
            (r#"{"argv":["foot", 7]}"#, "string"),
            (r#"{"argv":["nothere"]}"#, "not an executable"),
            (r#"{"argv":["/usr/bin/missing"]}"#, "not an executable"),
        ];
        for (body, expect) in cases {
            let resp = send(&app, &req("POST", "/launch", Some(TOKEN), body));
            assert_eq!(resp.status, 400, "{body}");
            assert!(error_text(&resp).contains(expect), "{body}: {}", error_text(&resp));
        }
        let long = format!(r#"{{"argv":["foot","{}"]}}"#, "x".repeat(4097));
        assert_eq!(send(&app, &req("POST", "/launch", Some(TOKEN), &long)).status, 400);
        let many: Vec<String> = std::iter::once("\"foot\"".to_owned()).chain((0..32).map(|_| "\"a\"".to_owned())).collect();
        let many = format!(r#"{{"argv":[{}]}}"#, many.join(","));
        assert_eq!(send(&app, &req("POST", "/launch", Some(TOKEN), &many)).status, 400);
        assert!(host.launched.lock().unwrap().is_empty(), "nothing was started");
    }

    #[test]
    fn clipboard_reads_and_writes_text_when_it_is_on() {
        let (app, host) = app_with(FakeHost { clipboard: Mutex::new(b"hi there".to_vec()), ..default_host() });
        let got = send(&app, &req("GET", "/clipboard", Some(TOKEN), ""));
        assert_eq!(body_json(&got), json!({ "text": "hi there" }));
        let set = send(&app, &req("POST", "/clipboard", Some(TOKEN), r#"{"text":"from host\n"}"#));
        assert_eq!(set.status, 200);
        assert_eq!(*host.clipboard.lock().unwrap(), b"from host\n");
    }

    #[test]
    fn clipboard_text_over_the_limit_is_413() {
        let (app, _) = app_with(default_host());
        let big = format!(r#"{{"text":"{}"}}"#, "a".repeat(parse::CLIPBOARD_MAX_BYTES + 1));
        assert_eq!(send(&app, &req("POST", "/clipboard", Some(TOKEN), &big)).status, 413);
    }

    #[test]
    fn the_clipboard_answers_403_when_the_flag_is_set() {
        let (app, host) = app_with(FakeHost { clipboard_off: true, ..default_host() });
        assert_eq!(send(&app, &req("GET", "/clipboard", Some(TOKEN), "")).status, 403);
        assert_eq!(send(&app, &req("POST", "/clipboard", Some(TOKEN), r#"{"text":"x"}"#)).status, 403);
        assert!(host.clipboard.lock().unwrap().is_empty(), "nothing was copied");
    }

    #[test]
    fn mode_sets_the_first_output_and_validates_the_size() {
        let (app, host) = app_with(default_host());
        let resp = send(&app, &req("POST", "/mode", Some(TOKEN), r#"{"width":1280,"height":800}"#));
        assert_eq!(resp.status, 200);
        assert_eq!(body_json(&resp)["output"], "Virtual-1");
        assert_eq!(*host.modes.lock().unwrap(), vec![("Virtual-1".to_owned(), 1280, 800)]);

        for body in [r#"{"width":319,"height":800}"#, r#"{"width":800,"height":8193}"#, r#"{"width":800}"#] {
            assert_eq!(send(&app, &req("POST", "/mode", Some(TOKEN), body)).status, 400, "{body}");
        }
        assert_eq!(host.modes.lock().unwrap().len(), 1, "invalid sizes change nothing");
    }

    #[test]
    fn mode_without_an_output_is_500() {
        let (app, _) = app_with(FakeHost { outputs: String::new(), ..FakeHost::default() });
        let resp = send(&app, &req("POST", "/mode", Some(TOKEN), r#"{"width":800,"height":600}"#));
        assert_eq!(resp.status, 500);
    }

    #[test]
    fn every_route_is_listed_once_in_the_table() {
        assert_eq!(route("GET", "/health"), Ok(Route::Health));
        assert_eq!(route("GET", "/screenshot"), Ok(Route::Screenshot));
        assert_eq!(route("GET", "/clipboard"), Ok(Route::ClipboardGet));
        assert_eq!(route("POST", "/clipboard"), Ok(Route::ClipboardSet));
        assert!(Route::Launch.needs_body() && Route::Mode.needs_body() && !Route::Windows.needs_body());
        assert!(!Route::Health.needs_token() && Route::Screenshot.needs_token());
    }
}
