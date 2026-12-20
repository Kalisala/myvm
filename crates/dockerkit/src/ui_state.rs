//! Pure state behind the "Run a container" window, the container table and the logs windows.
//!
//! Nothing here touches egui or the engine. The UI feeds events in (a pull progress line, a typed
//! query, a click on Open, a reply from the engine) and reads decisions out, so the rules are
//! unit-tested here.

use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

use super::api::{self, ContainerSpec, PortEntry, PortMap, Proto, SearchResult};
use super::desktop_access::apply_desktop_access;
use super::run::{self, RunProgress};
use super::templates::{self, AppLaunch, AppTemplate, Open, WEB_PORTS};

/// Category headers of the app gallery, in display order. The desktop apps come first.
pub const CATEGORIES: &[&str] = &["Desktop", "Web", "Programming", "Databases", "Tools", "Linux"];

/// The apps shown as quick-pick tiles on an empty container list: catalogue id and tile caption.
pub const QUICK_PICKS: &[(&str, &str)] =
    &[("nginx", "Web server"), ("python", "Python"), ("jupyter", "Jupyter notebook"), ("ubuntu", "Ubuntu shell")];

/// Label that names the catalogue app a container was started from.
pub const LABEL_APP: &str = "io.myvm.app";
/// Label with the title of a container's image, for images run from "Any image".
pub const LABEL_TITLE: &str = "io.myvm.title";
/// Label with how the Open button works (see [`Open::to_label`]).
pub const LABEL_OPEN: &str = "io.myvm.open";

/// How long the search box must be still before a search is sent.
pub const SEARCH_DELAY: Duration = Duration::from_millis(400);
/// How often a container's logs are re-read while its window is open.
pub const LOGS_REFRESH: Duration = Duration::from_secs(2);
/// Lines of a container's output shown in its logs window.
pub const LOGS_TAIL: usize = 500;

// ----- run progress ------------------------------------------------------------------------------

/// Where a start is, in the words the user sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStage {
    Preparing,
    Downloading,
    Starting,
    Waiting,
    Done,
    Failed,
}

/// The progress of one start: download, create and start, wait for the app, then done or failed.
#[derive(Debug, Clone, PartialEq)]
pub struct RunState {
    pub stage: RunStage,
    /// The engine's latest pull status line, such as `abc123: Downloading`.
    pub status: String,
    /// Bytes downloaded and expected, over the layers whose size is known.
    pub bytes: (u64, u64),
    pub fraction: Option<f32>,
    /// The error, once the run has failed.
    pub error: Option<String>,
}

impl Default for RunState {
    fn default() -> Self {
        Self { stage: RunStage::Preparing, status: String::new(), bytes: (0, 0), fraction: None, error: None }
    }
}

impl RunState {
    /// Fold one progress event into the state. Nothing changes once the run is done or failed.
    pub fn apply(&mut self, event: &RunProgress) {
        if !self.is_active() {
            return;
        }
        match event {
            RunProgress::Pull(p) => {
                self.stage = RunStage::Downloading;
                self.status = p.status.clone();
                self.fraction = p.fraction;
                self.bytes = (p.done, p.total);
            }
            RunProgress::Info(_) => {
                if self.stage != RunStage::Waiting {
                    self.stage = RunStage::Starting;
                }
            }
            RunProgress::Waiting => self.stage = RunStage::Waiting,
        }
    }

    pub fn finish_ok(&mut self) {
        self.stage = RunStage::Done;
        self.fraction = None;
    }

    pub fn finish_err(&mut self, message: impl Into<String>) {
        self.stage = RunStage::Failed;
        self.fraction = None;
        self.error = Some(message.into());
    }

    /// Still running (not done, not failed).
    pub fn is_active(&self) -> bool {
        !matches!(self.stage, RunStage::Done | RunStage::Failed)
    }

    /// The stage in plain words.
    #[allow(dead_code)]
    pub fn label(&self) -> &'static str {
        match self.stage {
            RunStage::Preparing => "Getting ready",
            RunStage::Downloading => "Downloading the app",
            RunStage::Starting => "Starting the app",
            RunStage::Waiting => "Waiting for the app to answer",
            RunStage::Done => "Ready",
            RunStage::Failed => "Could not start",
        }
    }

    /// "120 of 450 MiB" while downloading a known size.
    #[allow(dead_code)]
    pub fn size_text(&self) -> Option<String> {
        let (done, total) = self.bytes;
        (self.stage == RunStage::Downloading && total > 0)
            .then(|| format!("{} of {} MiB", done >> 20, total >> 20))
    }
}

// ----- search ------------------------------------------------------------------------------------

/// Waits until the search box has been still for [`SEARCH_DELAY`], then gives the query to search
/// for, once per distinct query.
#[derive(Debug, Default)]
pub struct SearchDebounce {
    text: String,
    edited_at: Option<Instant>,
    issued: Option<String>,
}

impl SearchDebounce {
    /// The search box reads `text` at `now`. Surrounding spaces do not count as an edit.
    pub fn edit(&mut self, text: &str, now: Instant) {
        let trimmed = text.trim();
        if trimmed != self.text {
            self.text = trimmed.to_owned();
            self.edited_at = Some(now);
        }
    }

    /// The query to search for now, if the box has been still long enough and the query differs
    /// from the last one sent. Empty text never searches.
    pub fn due(&mut self, now: Instant) -> Option<String> {
        let edited = self.edited_at?;
        if now.saturating_duration_since(edited) < SEARCH_DELAY {
            return None;
        }
        self.edited_at = None;
        if self.text.is_empty() || self.issued.as_deref() == Some(self.text.as_str()) {
            return None;
        }
        self.issued = Some(self.text.clone());
        Some(self.text.clone())
    }

    /// How long until [`due`](Self::due) could return a query, so the UI can wake up then.
    pub fn wake_in(&self, now: Instant) -> Option<Duration> {
        let edited = self.edited_at?;
        Some(SEARCH_DELAY.saturating_sub(now.saturating_duration_since(edited)))
    }

}

/// The hits of the latest search. A reply for an older query is dropped, so a slow search cannot
/// overwrite the results of a newer one.
#[allow(dead_code)]
#[derive(Debug, Default)]
pub struct SearchResults {
    latest: Option<String>,
    pub hits: Vec<SearchResult>,
    pub error: Option<String>,
    pub loading: bool,
}

#[allow(dead_code)]
impl SearchResults {
    /// A search for `term` was started.
    pub fn start(&mut self, term: &str) {
        self.latest = Some(term.to_owned());
        self.loading = true;
        self.error = None;
    }

    /// A search for `term` finished. Returns `false` (and changes nothing) when a newer search has
    /// replaced it.
    pub fn finish(&mut self, term: &str, reply: Result<Vec<SearchResult>, String>) -> bool {
        if self.latest.as_deref() != Some(term) {
            return false;
        }
        self.loading = false;
        match reply {
            Ok(hits) => {
                self.hits = hits;
                self.error = None;
            }
            Err(e) => {
                self.hits.clear();
                self.error = Some(e);
            }
        }
        true
    }

    /// Forget the query and its hits (the search box was emptied).
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

// ----- ports and environment ---------------------------------------------------------------------

/// One host↔container port pair as typed in the form. Both fields are text until they are checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortRow {
    pub host: String,
    pub container: String,
}

impl PortRow {
    pub fn new(host: u16, container: u16) -> Self {
        Self { host: host.to_string(), container: container.to_string() }
    }

    /// Both fields empty. Blank rows are ignored, so a freshly added row does not block Run.
    pub fn is_blank(&self) -> bool {
        self.host.trim().is_empty() && self.container.trim().is_empty()
    }
}

fn parse_port(text: &str) -> Option<u16> {
    text.trim().parse::<u16>().ok().filter(|p| *p >= 1)
}

/// One message per row: `None` for a row that is fine (or blank). A host port that an earlier row
/// already uses is an error on the later row.
pub fn check_port_rows(rows: &[PortRow]) -> Vec<Option<String>> {
    let mut seen = HashSet::new();
    rows.iter()
        .map(|row| {
            if row.is_blank() {
                return None;
            }
            let Some(host) = parse_port(&row.host) else {
                return Some("Windows port must be a number from 1 to 65535".to_owned());
            };
            if parse_port(&row.container).is_none() {
                return Some("App port must be a number from 1 to 65535".to_owned());
            }
            if !seen.insert(host) {
                return Some(format!("Windows port {host} is already used by another row"));
            }
            None
        })
        .collect()
}

/// The port mappings for the rows, or the first problem found. Blank rows are skipped.
pub fn parse_port_rows(rows: &[PortRow]) -> Result<Vec<PortMap>, String> {
    if let Some(Some(problem)) = check_port_rows(rows).into_iter().find(Option::is_some) {
        return Err(problem);
    }
    Ok(rows
        .iter()
        .filter(|r| !r.is_blank())
        .filter_map(|r| {
            Some(PortMap { host: parse_port(&r.host)?, container: parse_port(&r.container)?, proto: Proto::Tcp })
        })
        .collect())
}

/// One environment variable as typed in the form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvRow {
    pub key: String,
    pub value: String,
}

impl EnvRow {
    /// Split a `KEY=value` string (a variable without `=` gets an empty value).
    pub fn from_env(entry: &str) -> Self {
        match entry.split_once('=') {
            Some((key, value)) => Self { key: key.to_owned(), value: value.to_owned() },
            None => Self { key: entry.to_owned(), value: String::new() },
        }
    }

    fn is_blank(&self) -> bool {
        self.key.trim().is_empty() && self.value.is_empty()
    }
}

fn valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// One message per row, as for ports. Blank rows are fine.
pub fn check_env_rows(rows: &[EnvRow]) -> Vec<Option<String>> {
    rows.iter()
        .map(|row| {
            if row.is_blank() {
                None
            } else if row.key.trim().is_empty() {
                Some("Enter a name for this variable".to_owned())
            } else if !valid_env_key(row.key.trim()) {
                Some("Names use letters, digits and _ only, and cannot start with a digit".to_owned())
            } else {
                None
            }
        })
        .collect()
}

/// The `KEY=value` strings for the rows, or the first problem found. Blank rows are skipped.
pub fn parse_env_rows(rows: &[EnvRow]) -> Result<Vec<String>, String> {
    if let Some(Some(problem)) = check_env_rows(rows).into_iter().find(Option::is_some) {
        return Err(problem);
    }
    Ok(rows.iter().filter(|r| !r.is_blank()).map(|r| format!("{}={}", r.key.trim(), r.value)).collect())
}

// ----- Any image draft ---------------------------------------------------------------------------

/// The "Any image" form: the image, its container name, ports, environment, and whether the
/// container keeps running. `base` holds the defaults MyVM worked out by reading the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageDraft {
    pub image: String,
    pub name: String,
    pub ports: Vec<PortRow>,
    pub env: Vec<EnvRow>,
    /// Give the container a terminal so a shell or interpreter stays up.
    pub keep_running: bool,
    /// The defaults from reading the image (open action, volumes, command), once known.
    pub base: Option<AppLaunch>,
    /// The user has edited a field, so reading the image later does not overwrite it.
    pub touched: bool,
    /// Show the container's windows on the MyVM desktop. The container then gets the desktop's socket,
    /// environment and shared memory (see [`apply_desktop_access`]). The caller sets it when the desktop is on.
    pub desktop: bool,
}

impl ImageDraft {
    /// A draft for `image` before it has been read. Ports and environment are not known yet.
    pub fn pending(image: &str) -> Self {
        let image = image.trim().to_owned();
        let name = format!("myvm-{}", templates::name_stem(&image));
        Self {
            image,
            name,
            ports: Vec::new(),
            env: Vec::new(),
            keep_running: false,
            base: None,
            touched: false,
            desktop: false,
        }
    }

    /// Fold in the defaults from reading the image (see [`templates::custom_spec`]). Fields the user
    /// has already edited are kept.
    pub fn apply_detection(&mut self, launch: AppLaunch) {
        if !self.touched {
            self.name = launch.container.name.clone();
            self.ports = launch.container.ports.iter().map(|p| PortRow::new(p.host, p.container)).collect();
            // The image sets its own PATH anyway, and nobody wants to edit it here.
            let shown = launch.container.env.iter().filter(|e| !e.starts_with("PATH="));
            self.env = shown.map(|e| EnvRow::from_env(e)).collect();
            self.keep_running = launch.container.tty;
        }
        self.base = Some(launch);
    }

    /// Whether the image has been read.
    pub fn is_detected(&self) -> bool {
        self.base.is_some()
    }

    /// The launch this draft describes, or the reason it cannot run.
    pub fn to_launch(&self) -> Result<AppLaunch, String> {
        let image = self.image.trim();
        if image.is_empty() {
            return Err("Choose an image first, for example nginx:alpine.".to_owned());
        }
        let reference = api::parse_image_ref(image).map_err(|e| format!("'{image}' is not an image name: {e}"))?;
        let name = self.name.trim();
        if !api::valid_container_ref(name) {
            return Err(format!("'{name}' is not a valid container name. Use letters, digits, '-', '_' or '.'."));
        }
        let ports = parse_port_rows(&self.ports)?;
        let env = parse_env_rows(&self.env)?;

        let mut launch = self.base.clone().unwrap_or_else(|| AppLaunch {
            container: ContainerSpec::default(),
            open: Open::None,
            hint: None,
            build: None,
        });
        let container = &mut launch.container;
        // Volumes carry the container's name, so a renamed container never shares another's data.
        for (volume, _) in &mut container.volumes {
            if let Some(rest) = volume.strip_prefix(&container.name) {
                *volume = format!("{name}{rest}");
            }
        }
        container.name = name.to_owned();
        container.image = reference.name();
        container.ports = ports;
        container.env = env;
        container.tty = self.keep_running;
        container.open_stdin = self.keep_running;
        container.restart_unless_stopped = true;
        container.labels.insert(LABEL_APP.to_owned(), "custom".to_owned());
        container.labels.insert(LABEL_TITLE.to_owned(), image.to_owned());
        container.labels.insert(LABEL_OPEN.to_owned(), launch.open.to_label());
        launch.hint = None;
        if self.desktop {
            apply_desktop_access(&mut launch.container, true);
        }
        Ok(launch)
    }
}

// ----- Open action -------------------------------------------------------------------------------

/// What the Open button does for a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenAction {
    /// Open this address in the browser.
    Browser(String),
    /// Open a terminal in the container: the given program, or the container's default shell.
    Shell(Option<Vec<String>>),
    /// Show the desktop window, where the app draws.
    Desktop,
    /// Nothing to open, but this address connects to the app. The button copies it.
    Copy(String),
    /// Nothing to open; the text says what to do instead.
    Unavailable(String),
}

fn is_tcp(port: &PortEntry) -> bool {
    port.kind.is_empty() || port.kind == "tcp"
}

/// The host port that publishes container port `container_port`, when one does.
fn published_host_port(ports: &[PortEntry], container_port: u16) -> Option<u16> {
    ports
        .iter()
        .find(|p| is_tcp(p) && p.private_port == Some(container_port))
        .and_then(|p| p.public_port)
}

/// `https` for the usual TLS web ports, `http` for the rest.
pub fn web_scheme(container_port: u16) -> &'static str {
    if matches!(container_port, 443 | 9443) { "https" } else { "http" }
}

/// The first published TCP port that is a common web port: `(host port, container port)`.
fn published_web_port(ports: &[PortEntry]) -> Option<(u16, u16)> {
    ports.iter().filter(|p| is_tcp(p)).find_map(|p| match (p.public_port, p.private_port) {
        (Some(host), Some(container)) if WEB_PORTS.contains(&container) => Some((host, container)),
        _ => None,
    })
}

/// How the Open button behaves for a container with these labels and published ports.
///
/// A container started by MyVM carries its open action in the `io.myvm.open` label. Any other
/// container opens in the browser when it publishes a common web port, and otherwise in a shell.
pub fn resolve_open(labels: &BTreeMap<String, String>, ports: &[PortEntry]) -> OpenAction {
    match labels.get(LABEL_OPEN).and_then(|text| Open::from_label(text)) {
        Some(Open::Browser { container_port, scheme, path }) => match published_host_port(ports, container_port) {
            Some(host) => OpenAction::Browser(run::browser_url(&scheme, host, &path)),
            None => OpenAction::Unavailable("This app's web port is not published, so there is nothing to open.".into()),
        },
        Some(Open::Shell { cmd }) => OpenAction::Shell(Some(cmd).filter(|c| !c.is_empty())),
        Some(Open::Desktop { .. }) => OpenAction::Desktop,
        Some(Open::None) => match labels.get(templates::LABEL_CONNECT) {
            Some(address) => OpenAction::Copy(address.clone()),
            None => OpenAction::Unavailable("Connect with the details shown when this app started.".into()),
        },
        None => match published_web_port(ports) {
            Some((host, container)) => {
                OpenAction::Browser(run::browser_url(web_scheme(container), host, "/"))
            }
            None => OpenAction::Shell(None),
        },
    }
}

/// The catalogue app a container was started from, as its title. `None` for images run from
/// "Any image" and for containers MyVM did not start.
#[allow(dead_code)]
pub fn app_title(labels: &BTreeMap<String, String>) -> Option<&'static str> {
    labels.get(LABEL_APP).and_then(|id| templates::find(id)).map(|t| t.title)
}

/// Small badge on a gallery card: how the app opens once it runs.
#[allow(dead_code)]
pub fn open_badge(t: &AppTemplate) -> Option<&'static str> {
    match t.open {
        templates::OpenSpec::Browser { .. } => Some("Opens in browser"),
        templates::OpenSpec::Shell { .. } => Some("Opens a terminal"),
        templates::OpenSpec::Desktop { .. } => Some("Opens on the desktop"),
        templates::OpenSpec::None => t.connection_hint.map(|_| "Connection details"),
    }
}

// ----- logs windows ------------------------------------------------------------------------------

/// The containers that have a logs window open, in the order they were opened.
#[derive(Debug, Default)]
pub struct LogsRegistry {
    entries: Vec<(String, String)>,
}

impl LogsRegistry {
    /// Open a logs window for container `id`. Returns `false` when one is already open.
    pub fn open(&mut self, id: &str, name: &str) -> bool {
        if self.is_open(id) {
            return false;
        }
        self.entries.push((id.to_owned(), name.to_owned()));
        true
    }

    pub fn close(&mut self, id: &str) {
        self.entries.retain(|(open, _)| open != id);
    }

    pub fn is_open(&self, id: &str) -> bool {
        self.entries.iter().any(|(open, _)| open == id)
    }

}

/// Whether a logs window last read at `last` is due for a fresh read at `now`.
pub fn logs_refresh_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= LOGS_REFRESH)
}

// ----- images ------------------------------------------------------------------------------------

/// The name to show for an image: its first tag, or a short id.
pub fn image_label(tags: &[String], id: &str) -> String {
    tags.first().cloned().unwrap_or_else(|| short_id(id))
}

/// The short form of an image id (`sha256:` and the first twelve characters).
pub fn short_id(id: &str) -> String {
    let bare = id.strip_prefix("sha256:").unwrap_or(id);
    bare.chars().take(12).collect()
}

/// The reference to delete an image by: its first tag, or its id.
pub fn delete_target(tags: &[String], id: &str) -> String {
    tags.first().cloned().unwrap_or_else(|| id.to_owned())
}

/// "412 MB" style size for an image.
pub fn size_mib(bytes: u64) -> String {
    format!("{} MB", bytes >> 20)
}

/// A container status text with its uptime taken out, for deciding whether the container list changed. `Up 12 seconds`
/// becomes `Up`, and `Up 3 minutes (healthy)` becomes `Up (healthy)`, so the health state still counts. The uptime
/// changes every second for a young container, and that alone must not repaint the list. Other texts are returned as
/// they are.
pub fn status_without_uptime(status: &str) -> String {
    match status.strip_prefix("Up ") {
        None => status.to_owned(),
        Some(rest) => match rest.find(" (") {
            Some(at) => format!("Up {}", &rest[at + 1..]),
            None => "Up".to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ImageInfo, Proto as P};
    use crate::templates::{Open as O, Taken};

    fn t0() -> Instant {
        Instant::now()
    }

    fn published(host: u16, container: u16) -> PortEntry {
        PortEntry { public_port: Some(host), private_port: Some(container), kind: "tcp".into() }
    }

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    #[test]
    fn run_state_follows_download_start_wait_and_done() {
        let mut state = RunState::default();
        assert_eq!(state.label(), "Getting ready");
        state.apply(&RunProgress::Info("Downloading nginx:alpine".into()));
        assert_eq!(state.stage, RunStage::Starting);
        state.apply(&RunProgress::Pull(api::PullProgress {
            status: "abc: Downloading".into(),
            fraction: Some(0.5),
            done: 5 << 20,
            total: 10 << 20,
        }));
        assert_eq!(state.stage, RunStage::Downloading);
        assert_eq!(state.fraction, Some(0.5));
        assert_eq!(state.size_text().as_deref(), Some("5 of 10 MiB"));
        state.apply(&RunProgress::Info("Starting myvm-nginx".into()));
        assert_eq!(state.stage, RunStage::Starting);
        assert_eq!(state.size_text(), None);
        state.apply(&RunProgress::Waiting);
        assert_eq!(state.label(), "Waiting for the app to answer");
        // A status line while waiting does not move the stage back.
        state.apply(&RunProgress::Info("localhost:8080 is not answering yet".into()));
        assert_eq!(state.stage, RunStage::Waiting);
        state.finish_ok();
        assert!(!state.is_active());
        assert_eq!(state.label(), "Ready");
    }

    #[test]
    fn a_failed_run_is_terminal_and_keeps_its_error() {
        let mut state = RunState::default();
        state.finish_err("myvm-redis stopped right after starting");
        assert_eq!(state.stage, RunStage::Failed);
        assert_eq!(state.error.as_deref(), Some("myvm-redis stopped right after starting"));
        state.apply(&RunProgress::Waiting);
        assert_eq!(state.stage, RunStage::Failed, "events after a failure change nothing");
    }

    #[test]
    fn debounce_waits_for_quiet_then_issues_each_query_once() {
        let start = t0();
        let mut debounce = SearchDebounce::default();
        debounce.edit("py", start);
        assert_eq!(debounce.due(start + Duration::from_millis(100)), None, "still typing");
        debounce.edit("pyt", start + Duration::from_millis(200));
        // 400 ms after the last keystroke, not after the first one.
        assert_eq!(debounce.due(start + Duration::from_millis(500)), None);
        assert_eq!(debounce.due(start + Duration::from_millis(600)).as_deref(), Some("pyt"));
        assert_eq!(debounce.due(start + Duration::from_secs(5)), None, "the same query is not sent twice");
    }

    #[test]
    fn debounce_ignores_blank_text_and_surrounding_spaces() {
        let start = t0();
        let mut debounce = SearchDebounce::default();
        debounce.edit("   ", start);
        assert_eq!(debounce.due(start + Duration::from_secs(1)), None);
        debounce.edit("  postgres  ", start);
        assert_eq!(debounce.due(start + Duration::from_secs(1)).as_deref(), Some("postgres"));
        // Typing the same text again is not an edit, so nothing new is due.
        debounce.edit("postgres", start + Duration::from_secs(2));
        assert_eq!(debounce.due(start + Duration::from_secs(4)), None);
    }

    #[test]
    fn debounce_reports_when_to_wake_up() {
        let start = t0();
        let mut debounce = SearchDebounce::default();
        assert_eq!(debounce.wake_in(start), None);
        debounce.edit("node", start);
        assert_eq!(debounce.wake_in(start + Duration::from_millis(100)), Some(Duration::from_millis(300)));
        assert_eq!(debounce.wake_in(start + Duration::from_secs(1)), Some(Duration::ZERO));
    }

    #[test]
    fn search_results_drop_replies_for_an_older_query() {
        let hit = |name: &str| SearchResult { name: name.into(), description: String::new(), stars: 1, official: false };
        let mut results = SearchResults::default();
        results.start("py");
        results.start("python");
        assert!(!results.finish("py", Ok(vec![hit("pypy")])), "the slow reply for 'py' is stale");
        assert!(results.loading);
        assert!(results.hits.is_empty());
        assert!(results.finish("python", Ok(vec![hit("python")])));
        assert!(!results.loading);
        assert_eq!(results.hits[0].name, "python");
        results.start("post");
        assert!(results.finish("post", Err("engine said no".into())));
        assert_eq!(results.error.as_deref(), Some("engine said no"));
        assert!(results.hits.is_empty());
        results.clear();
        assert!(!results.finish("post", Ok(Vec::new())), "cleared results accept nothing");
    }

    #[test]
    fn port_rows_must_be_ports_and_host_ports_must_be_unique() {
        let rows = vec![
            PortRow { host: "8080".into(), container: "80".into() },
            PortRow { host: "0".into(), container: "80".into() },
            PortRow { host: "70000".into(), container: "80".into() },
            PortRow { host: "8080".into(), container: "81".into() },
            PortRow { host: "9000".into(), container: "x".into() },
            PortRow { host: "".into(), container: "5432".into() },
        ];
        let problems = check_port_rows(&rows);
        assert_eq!(problems[0], None);
        assert!(problems[1].as_deref().unwrap().starts_with("Windows port"));
        assert!(problems[2].as_deref().unwrap().starts_with("Windows port"));
        assert!(problems[3].as_deref().unwrap().contains("already used"));
        assert!(problems[4].as_deref().unwrap().starts_with("App port"));
        assert!(problems[5].as_deref().unwrap().starts_with("Windows port"));
        assert!(parse_port_rows(&rows).is_err());
    }

    #[test]
    fn blank_port_rows_are_skipped_and_good_rows_become_tcp_mappings() {
        let rows = vec![PortRow::default(), PortRow { host: " 8080 ".into(), container: "80".into() }];
        assert_eq!(check_port_rows(&rows), vec![None, None]);
        let ports = parse_port_rows(&rows).unwrap();
        assert_eq!(ports, vec![PortMap { host: 8080, container: 80, proto: P::Tcp }]);
        assert!(parse_port_rows(&[]).unwrap().is_empty());
    }

    #[test]
    fn same_container_port_on_two_host_ports_is_allowed() {
        let rows = vec![PortRow::new(8080, 80), PortRow::new(8081, 80)];
        assert_eq!(parse_port_rows(&rows).unwrap().len(), 2);
    }

    #[test]
    fn env_rows_need_valid_names_and_become_key_value_strings() {
        let rows = vec![
            EnvRow::default(),
            EnvRow { key: "POSTGRES_PASSWORD".into(), value: "s3cret=x".into() },
            EnvRow { key: "1BAD".into(), value: "v".into() },
            EnvRow { key: "".into(), value: "orphan".into() },
            EnvRow { key: "A B".into(), value: "v".into() },
        ];
        let problems = check_env_rows(&rows);
        assert_eq!(problems[0], None);
        assert_eq!(problems[1], None);
        assert!(problems[2].as_deref().unwrap().contains("cannot start with a digit"));
        assert!(problems[3].as_deref().unwrap().starts_with("Enter a name"));
        assert!(problems[4].is_some());
        assert!(parse_env_rows(&rows).is_err());
        let good = vec![EnvRow { key: "TZ".into(), value: "UTC".into() }, EnvRow::from_env("EMPTY=")];
        assert_eq!(parse_env_rows(&good).unwrap(), vec!["TZ=UTC".to_owned(), "EMPTY=".to_owned()]);
        assert_eq!(EnvRow::from_env("NO_VALUE"), EnvRow { key: "NO_VALUE".into(), value: String::new() });
    }

    fn shell_info() -> ImageInfo {
        ImageInfo { cmd: vec!["python3".into()], ..Default::default() }
    }

    #[test]
    fn detection_fills_an_untouched_draft_and_keeps_a_touched_one() {
        let info = ImageInfo {
            exposed_ports: vec![(80, P::Tcp)],
            env: vec!["MODE=dev".into()],
            ..Default::default()
        };
        let taken = Taken::default();

        let mut fresh = ImageDraft::pending("nginx:alpine");
        assert!(!fresh.is_detected());
        assert!(fresh.ports.is_empty());
        fresh.apply_detection(templates::custom_spec("nginx:alpine", &info, &taken));
        assert!(fresh.is_detected());
        assert_eq!(fresh.ports.len(), 1);
        assert_eq!(fresh.ports[0].container, "80");
        assert_eq!(fresh.env, vec![EnvRow { key: "MODE".into(), value: "dev".into() }]);
        assert!(!fresh.keep_running, "a web server does not keep a terminal");

        let mut edited = ImageDraft::pending("nginx:alpine");
        edited.ports = vec![PortRow::new(9999, 80)];
        edited.touched = true;
        edited.apply_detection(templates::custom_spec("nginx:alpine", &info, &taken));
        assert_eq!(edited.ports, vec![PortRow::new(9999, 80)], "the user's port survives detection");
        assert!(edited.is_detected());
    }

    #[test]
    fn the_desktop_flag_gives_a_draft_the_desktop_access_and_only_then() {
        use crate::desktop_access::{APP_RUN_DIR, APP_SHM_BYTES, APP_XDG_RUNTIME_DIR, LABEL_DESKTOP, RUN_VOLUME};

        let info = ImageInfo { exposed_ports: vec![(80, P::Tcp)], ..Default::default() };
        let mut draft = ImageDraft::pending("nginx:alpine");
        assert!(!draft.desktop, "the flag is off until the caller turns it on");
        draft.apply_detection(templates::custom_spec("nginx:alpine", &info, &Taken::default()));

        let off = draft.to_launch().unwrap();
        assert!(!off.container.labels.contains_key(LABEL_DESKTOP));
        assert!(off.container.volumes.iter().all(|(_, target)| target != APP_RUN_DIR));
        assert!(off.container.env.iter().all(|e| !e.starts_with("XDG_RUNTIME_DIR=")));
        assert_eq!(off.container.shm_size, None);

        draft.desktop = true;
        let on = draft.to_launch().unwrap();
        assert_eq!(on.container.labels.get(LABEL_DESKTOP).map(String::as_str), Some("1"));
        assert!(on.container.volumes.contains(&(RUN_VOLUME.to_owned(), APP_RUN_DIR.to_owned())));
        assert!(on.container.env.contains(&format!("XDG_RUNTIME_DIR={APP_XDG_RUNTIME_DIR}")));
        assert_eq!(on.container.shm_size, Some(APP_SHM_BYTES));
        assert_eq!(on.open, off.open, "the open action stays the image's own");
        assert_eq!(on.container.image, off.container.image);
        assert_eq!(on.container.ports, off.container.ports);
    }

    #[test]
    fn a_draft_with_no_ports_and_a_shell_keeps_running() {
        let mut draft = ImageDraft::pending("python:3-alpine");
        draft.apply_detection(templates::custom_spec("python:3-alpine", &shell_info(), &Taken::default()));
        assert!(draft.keep_running, "an interpreter image gets a terminal");
        let launch = draft.to_launch().unwrap();
        assert!(launch.container.tty && launch.container.open_stdin);
        assert_eq!(launch.open, O::Shell { cmd: vec!["python3".into()] });
        assert_eq!(launch.container.labels.get(LABEL_OPEN).map(String::as_str), Some("shell:[\"python3\"]"));
        assert_eq!(launch.container.labels.get(LABEL_APP).map(String::as_str), Some("custom"));
        assert_eq!(launch.container.labels.get(LABEL_TITLE).map(String::as_str), Some("python:3-alpine"));
    }

    #[test]
    fn draft_to_launch_checks_the_image_the_name_and_the_rows() {
        let mut draft = ImageDraft::pending("  ");
        assert!(draft.to_launch().unwrap_err().contains("Choose an image"));

        draft.image = "nginx:alpine".into();
        draft.name = "bad name!".into();
        assert!(draft.to_launch().unwrap_err().contains("not a valid container name"));

        draft.name = "web-1".into();
        draft.ports = vec![PortRow::new(8080, 80)];
        draft.env = vec![EnvRow { key: "TZ".into(), value: "UTC".into() }];
        let launch = draft.to_launch().unwrap();
        assert_eq!(launch.container.name, "web-1");
        assert_eq!(launch.container.image, "nginx:alpine");
        assert_eq!(launch.container.ports, vec![PortMap { host: 8080, container: 80, proto: P::Tcp }]);
        assert_eq!(launch.container.env, vec!["TZ=UTC".to_owned()]);
        assert!(launch.container.restart_unless_stopped);
        assert_eq!(launch.hint, None);
        assert_eq!(launch.container.labels.get(LABEL_OPEN).map(String::as_str), Some("none"));

        draft.ports = vec![PortRow { host: "x".into(), container: "80".into() }];
        assert!(draft.to_launch().is_err());
    }

    #[test]
    fn renaming_a_draft_renames_its_volumes() {
        let info = ImageInfo { volumes: vec!["/data".into()], ..Default::default() };
        let mut draft = ImageDraft::pending("redis:alpine");
        draft.apply_detection(templates::custom_spec("redis:alpine", &info, &Taken::default()));
        draft.name = "cache".into();
        assert_eq!(draft.to_launch().unwrap().container.volumes, vec![("cache-volume1".to_owned(), "/data".to_owned())]);
    }

    #[test]
    fn a_draft_for_an_unparseable_image_is_refused() {
        let mut draft = ImageDraft::pending("nginx");
        draft.image = "Not A Valid Ref!!".into();
        assert!(draft.to_launch().unwrap_err().contains("is not an image name"));
    }

    #[test]
    fn open_uses_the_app_label_for_browser_and_shell_apps() {
        let ports = vec![published(8080, 80)];
        let web = labels(&[(LABEL_OPEN, "browser:http:80:/")]);
        assert_eq!(resolve_open(&web, &ports), OpenAction::Browser("http://localhost:8080/".into()));

        let jupyter = labels(&[(LABEL_OPEN, "browser:http:8888:/lab")]);
        assert!(matches!(resolve_open(&jupyter, &ports), OpenAction::Unavailable(_)), "8888 is not published");
        let jupyter_ports = vec![published(8891, 8888)];
        assert_eq!(resolve_open(&jupyter, &jupyter_ports), OpenAction::Browser("http://localhost:8891/lab".into()));

        let py = labels(&[(LABEL_OPEN, "shell:[\"python3\"]")]);
        assert_eq!(resolve_open(&py, &[]), OpenAction::Shell(Some(vec!["python3".into()])));
        let gui = BTreeMap::from([(LABEL_OPEN.to_owned(), Open::Desktop { cmd: vec!["firefox".into()] }.to_label())]);
        assert_eq!(resolve_open(&gui, &[]), OpenAction::Desktop);
        let bare_shell = labels(&[(LABEL_OPEN, "shell:[]")]);
        assert_eq!(resolve_open(&bare_shell, &[]), OpenAction::Shell(None), "an empty command means the default shell");

        let saved = labels(&[(LABEL_OPEN, "none"), (templates::LABEL_CONNECT, "redis://localhost:6379")]);
        assert_eq!(resolve_open(&saved, &[]), OpenAction::Copy("redis://localhost:6379".into()));
        let db = labels(&[(LABEL_OPEN, "none")]);
        assert!(matches!(resolve_open(&db, &[]), OpenAction::Unavailable(text) if text.contains("Connect")));
    }

    #[test]
    fn open_falls_back_to_a_web_port_or_a_shell_without_a_label() {
        let web = vec![PortEntry { public_port: Some(3000), private_port: Some(3000), kind: "tcp".into() }];
        assert_eq!(resolve_open(&BTreeMap::new(), &web), OpenAction::Browser("http://localhost:3000/".into()));
        let tls = vec![published(9443, 9443)];
        assert_eq!(resolve_open(&BTreeMap::new(), &tls), OpenAction::Browser("https://localhost:9443/".into()));
        let db = vec![published(5432, 5432)];
        assert_eq!(resolve_open(&BTreeMap::new(), &db), OpenAction::Shell(None));
        let udp = vec![PortEntry { public_port: Some(53), private_port: Some(80), kind: "udp".into() }];
        assert_eq!(resolve_open(&BTreeMap::new(), &udp), OpenAction::Shell(None), "UDP is not a web port");
    }

    #[test]
    fn titles_and_badges_follow_the_catalogue() {
        let labels_nginx = labels(&[(LABEL_APP, "nginx"), (LABEL_OPEN, "browser:http:80:/")]);
        assert_eq!(app_title(&labels_nginx), Some("Web server (nginx)"));
        assert_eq!(app_title(&labels(&[(LABEL_APP, "custom")])), None);
        assert_eq!(app_title(&BTreeMap::new()), None);

        assert_eq!(open_badge(templates::find("nginx").unwrap()), Some("Opens in browser"));
        assert_eq!(open_badge(templates::find("python").unwrap()), Some("Opens a terminal"));
        assert_eq!(open_badge(templates::find("postgres").unwrap()), Some("Connection details"));
        assert_eq!(open_badge(templates::find("alpine").unwrap()), Some("Opens a terminal"));
    }

    #[test]
    fn categories_and_quick_picks_all_exist_in_the_catalogue() {
        for t in templates::CATALOGUE {
            assert!(CATEGORIES.contains(&t.category), "{} has an unknown category", t.id);
        }
        for (id, _) in QUICK_PICKS {
            assert!(templates::find(id).is_some(), "quick pick {id} is not in the catalogue");
        }
        assert_eq!(QUICK_PICKS.len(), 4);
        assert_eq!(CATEGORIES[0], "Desktop", "the desktop apps come first in the gallery");
    }

    #[test]
    fn logs_registry_opens_each_container_once_and_closes_it() {
        let mut logs = LogsRegistry::default();
        assert!(logs.open("a1", "web"));
        assert!(logs.open("b2", "db"));
        assert!(!logs.open("a1", "web"), "a second window for the same container is not opened");
        assert!(logs.is_open("a1") && logs.is_open("b2"));
        logs.close("a1");
        assert!(!logs.is_open("a1"));
        assert!(logs.is_open("b2"));
        logs.close("missing");
        assert!(logs.is_open("b2"), "closing an unknown container changes nothing");
    }

    #[test]
    fn logs_refresh_every_two_seconds_and_immediately_at_first() {
        let start = t0();
        assert!(logs_refresh_due(None, start));
        assert!(!logs_refresh_due(Some(start), start + Duration::from_millis(1999)));
        assert!(logs_refresh_due(Some(start), start + LOGS_REFRESH));
    }

    #[test]
    fn image_names_prefer_a_tag_then_a_short_id() {
        let tags = vec!["nginx:alpine".to_owned()];
        assert_eq!(image_label(&tags, "sha256:0123456789abcdef"), "nginx:alpine");
        assert_eq!(image_label(&[], "sha256:0123456789abcdef"), "0123456789ab");
        assert_eq!(delete_target(&tags, "sha256:0123"), "nginx:alpine");
        assert_eq!(delete_target(&[], "sha256:0123"), "sha256:0123");
        assert_eq!(short_id("plainid"), "plainid");
        assert_eq!(size_mib(450 << 20), "450 MB");
    }

    #[test]
    fn the_uptime_is_taken_out_of_a_status_but_the_health_is_kept() {
        assert_eq!(status_without_uptime("Up 12 seconds"), "Up");
        assert_eq!(status_without_uptime("Up 13 seconds"), "Up");
        assert_eq!(status_without_uptime("Up About a minute"), "Up");
        assert_eq!(status_without_uptime("Up Less than a second"), "Up");
        assert_eq!(status_without_uptime("Up 3 minutes (healthy)"), "Up (healthy)");
        assert_eq!(status_without_uptime("Up 2 hours (unhealthy)"), "Up (unhealthy)");
        assert_eq!(status_without_uptime("Up 5 seconds (health: starting)"), "Up (health: starting)");
        assert_eq!(status_without_uptime("Exited (0) 5 seconds ago"), "Exited (0) 5 seconds ago");
        assert_eq!(status_without_uptime("Created"), "Created");
        assert_eq!(status_without_uptime(""), "");
    }
}
