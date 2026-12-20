//! Docker Compose in the dock (doc section 3.9, phase 2b slice D1): project storage under `/srv/myvm/compose`, a light
//! linter for the YAML, the argument builder, the streamed and captured runners, the parsers for `ps` and `config`, and
//! the session state of a running action.
//!
//! Compose runs inside the dock container. `docker compose` is executed through the exec API with `DOCKER_HOST` set to
//! the engine's TCP port, so the same code works from the Windows manager and from the Linux dock. Files are kept with the
//! files engine, the way Dockerfile projects are (see [`crate::dockerfile`]); deleting runs `rm` as root through
//! [`RootExec`]. Nothing here builds a shell string: commands are argv, and every path is built from validated parts.
//!
//! Stopping a streamed action (cancel) closes the connection to the exec. The engine does not stop the command, so
//! `docker compose up` may keep going in the dock after a cancel. The UI must say so.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::Value;

use crate::api::{self, ExecOutput, LineSplitter, OutputLine, PathStat, Stream, StreamChunk};
use crate::common::{DEFAULT_API_PORT, DOCK_CONTAINER};
use crate::dockerfile::{self, RootExec};
use crate::files::{self, FileData, FileEngine, FileError, MAX_TEXT_BYTES};
use crate::log_buffer::LogBuffer;

/// Where projects live. The dock binds `/srv/myvm` at the same path, so a relative bind in a compose file resolves on the
/// engine's own filesystem to the same folder.
pub const COMPOSE_DIR: &str = "/srv/myvm/compose";
/// The main compose file. It is always active and always first.
pub const MAIN_FILE: &str = "compose.yaml";
/// The environment file that compose reads from the project folder.
pub const ENV_FILE: &str = ".env";
/// The file that holds the ordered list of active override files.
pub const SETTINGS_FILE: &str = "myvm-compose.json";
/// Longest project name: a lowercase letter or digit, then up to 62 letters, digits, `_` and `-`.
pub const PROJECT_NAME_MAX: usize = 63;
/// Longest file name, extension included.
pub const FILE_NAME_MAX: usize = 64;
/// How long a `config` or `ps` capture may take.
pub const CAPTURE_TIMEOUT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------------------------
// Names and paths
// ---------------------------------------------------------------------------------------------

/// Whether `name` is a valid project name: a lowercase letter or digit first, then up to 62 of lowercase letters, digits,
/// `_` and `-`. Compose names have no dots.
pub fn valid_project_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name.len() <= PROJECT_NAME_MAX
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// Whether `name` is a compose file name: `[A-Za-z0-9][A-Za-z0-9._-]{0,63}` ending in `.yml` or `.yaml`, and no `..`
/// anywhere. `compose.yaml` passes too; see [`valid_override_name`].
pub fn valid_file_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
        && name.len() <= FILE_NAME_MAX
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !name.contains("..")
        && (name.ends_with(".yml") || name.ends_with(".yaml"))
}

/// Whether `name` can name an override file: a valid file name that is not the main file.
pub fn valid_override_name(name: &str) -> bool {
    name != MAIN_FILE && valid_file_name(name)
}

/// The folder of project `name`, after the name is checked.
pub fn project_dir(name: &str) -> Result<String, ProjectError> {
    if !valid_project_name(name) {
        return Err(ProjectError::InvalidProjectName(name.to_owned()));
    }
    Ok(format!("{COMPOSE_DIR}/{name}"))
}

/// The path of `file` in project `name`, after both names are checked. A file is a compose file, the `.env` file, or
/// the settings file.
pub fn file_path(name: &str, file: &str) -> Result<String, ProjectError> {
    let dir = project_dir(name)?;
    if file == ENV_FILE || file == SETTINGS_FILE || valid_file_name(file) {
        Ok(format!("{dir}/{file}"))
    } else {
        Err(ProjectError::InvalidFileName(file.to_owned()))
    }
}

/// A project name that is not in `existing`, made from `base` by the same rule as Dockerfile projects. The result is
/// also a valid compose project name.
pub fn unique_project_name(existing: &[String], base: &str) -> String {
    dockerfile::unique_project_name(existing, base)
}

// ---------------------------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------------------------

/// Why a project operation failed. The UI words it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectError {
    /// The name is not a valid project name.
    InvalidProjectName(String),
    /// The name is not a compose file name (or is the settings or environment name where it is not allowed).
    InvalidFileName(String),
    /// The same override file is listed twice.
    DuplicateFile(String),
    /// No project folder of that name.
    NotFound,
    /// The project has no such file.
    FileNotFound,
    /// A project or file of that name already exists.
    AlreadyExists,
    /// The main compose file cannot be deleted.
    MainFileProtected,
    /// A project template has no main compose file.
    MissingMain,
    /// The project folder has no `compose.yaml`, so compose cannot read it.
    Broken,
    /// The files engine refused the file operation.
    Storage(FileError),
    /// The engine failed. The text is the engine's.
    Engine(String),
}

/// A project folder seen in the listing. A broken project has no `compose.yaml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEntry {
    pub name: String,
    pub broken: bool,
}

/// One file of a project and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectFile {
    pub name: String,
    pub text: String,
}

/// A project as stored. `files` is the main file first, then the override files by name. `active_overrides` is the
/// settings' list, in order, with the names that do not exist (or are not override files) dropped. `env` is the text of
/// `.env` when the file exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeProject {
    pub name: String,
    pub files: Vec<ProjectFile>,
    pub active_overrides: Vec<String>,
    pub env: Option<String>,
}

/// A starter project or override file. `id` is stable (the UI keys on it); `title_key` is the string key of its title.
/// A project template holds the main file (and `.env`); an override template holds one override file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeTemplate {
    pub id: &'static str,
    pub title_key: &'static str,
    pub files: Vec<ProjectFile>,
}

/// The engine message of a failed stat or read, as a storage error.
fn engine_error(message: String) -> ProjectError {
    ProjectError::Storage(FileError::Engine(message))
}

/// What is at `path`, not following a final symbolic link. `None` when nothing is.
fn stat_of(engine: &dyn FileEngine, path: &str) -> Result<Option<PathStat>, ProjectError> {
    engine.stat(DOCK_CONTAINER, path).map_err(engine_error)
}

/// Whether `path` is a folder.
fn is_folder(engine: &dyn FileEngine, path: &str) -> Result<bool, ProjectError> {
    Ok(stat_of(engine, path)?.is_some_and(|stat| stat.is_dir))
}

/// The file at `path` as it is now, or `None` when it does not exist.
fn current(engine: &dyn FileEngine, path: &str) -> Result<Option<FileData>, ProjectError> {
    match files::read_file(engine, DOCK_CONTAINER, path, MAX_TEXT_BYTES) {
        Ok(data) => Ok(Some(data)),
        Err(FileError::NotFound) => Ok(None),
        Err(error) => Err(ProjectError::Storage(error)),
    }
}

/// Write `text` to `path` with the base's mode and line endings. The folders are made when they are missing.
fn write_text(engine: &dyn FileEngine, path: &str, base: Option<&FileData>, text: &str) -> Result<(), ProjectError> {
    files::write_file(engine, DOCK_CONTAINER, path, base, text, true).map_err(ProjectError::Storage)
}

/// A file name a project may hold as a compose or environment file: the main file, `.env`, or an override.
fn check_content_name(file: &str) -> Result<(), ProjectError> {
    if file == MAIN_FILE || file == ENV_FILE || valid_override_name(file) {
        Ok(())
    } else {
        Err(ProjectError::InvalidFileName(file.to_owned()))
    }
}

/// The projects in the dock, in listing order. A folder whose name is not a valid project name is skipped, and so is a
/// file in the folder. A folder without `compose.yaml` is listed as broken. A missing projects folder is an empty list.
pub fn list_projects(engine: &dyn FileEngine) -> Result<Vec<ProjectEntry>, ProjectError> {
    let entries = match files::list_dir(engine, DOCK_CONTAINER, COMPOSE_DIR) {
        Ok(entries) => entries,
        Err(FileError::NotFound) => return Ok(Vec::new()),
        Err(error) => return Err(ProjectError::Storage(error)),
    };
    let mut projects = Vec::new();
    for entry in entries.iter().filter(|e| e.is_dir && valid_project_name(&e.name)) {
        let main = format!("{COMPOSE_DIR}/{}/{MAIN_FILE}", entry.name);
        let has_main = stat_of(engine, &main)?.is_some_and(|stat| !stat.is_dir);
        projects.push(ProjectEntry { name: entry.name.clone(), broken: !has_main });
    }
    Ok(projects)
}

/// Read project `name`: its main file, its override files, `.env` and the active list. A folder without `compose.yaml`
/// is [`ProjectError::Broken`].
pub fn load_project(engine: &dyn FileEngine, name: &str) -> Result<ComposeProject, ProjectError> {
    let dir = project_dir(name)?;
    let listing = match files::list_dir(engine, DOCK_CONTAINER, &dir) {
        Ok(entries) => entries,
        Err(FileError::NotFound) => return Err(ProjectError::NotFound),
        Err(error) => return Err(ProjectError::Storage(error)),
    };
    let names: BTreeSet<String> = listing.iter().filter(|e| !e.is_dir).map(|e| e.name.clone()).collect();
    if !names.contains(MAIN_FILE) {
        return Err(ProjectError::Broken);
    }
    let overrides: Vec<String> = names.iter().filter(|n| valid_override_name(n.as_str())).cloned().collect();
    let mut project_files = vec![read_project_file(engine, name, MAIN_FILE)?];
    for file in &overrides {
        project_files.push(read_project_file(engine, name, file)?);
    }
    let env = if names.contains(ENV_FILE) { Some(read_project_file(engine, name, ENV_FILE)?.text) } else { None };
    let settings = current(engine, &format!("{dir}/{SETTINGS_FILE}"))?.map(|data| data.text).unwrap_or_default();
    let active_overrides = active_from_settings(&parse_settings(&settings), &overrides);
    Ok(ComposeProject { name: name.to_owned(), files: project_files, active_overrides, env })
}

/// Read one file of project `name`; a missing file is [`ProjectError::FileNotFound`].
fn read_project_file(engine: &dyn FileEngine, name: &str, file: &str) -> Result<ProjectFile, ProjectError> {
    let path = file_path(name, file)?;
    match files::read_file(engine, DOCK_CONTAINER, &path, MAX_TEXT_BYTES) {
        Ok(data) => Ok(ProjectFile { name: file.to_owned(), text: data.text }),
        Err(FileError::NotFound) => Err(ProjectError::FileNotFound),
        Err(error) => Err(ProjectError::Storage(error)),
    }
}

/// The active list from the settings text: the names of the settings that are override files present in the folder,
/// in settings order, each once.
fn active_from_settings(names: &[String], overrides: &[String]) -> Vec<String> {
    let mut active: Vec<String> = Vec::new();
    for name in names {
        if overrides.contains(name) && !active.contains(name) {
            active.push(name.clone());
        }
    }
    active
}

/// The settings file's text for the active list. Settings that cannot be read are an empty list (nothing active).
pub fn settings_text(active: &[String]) -> String {
    let body = serde_json::json!({ "active_overrides": active });
    format!("{}\n", serde_json::to_string_pretty(&body).unwrap_or_default())
}

/// The override names in the settings text, in order. Text that is not the settings format gives an empty list.
pub fn parse_settings(text: &str) -> Vec<String> {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| value.get("active_overrides").and_then(Value::as_array).cloned())
        .map(|items| items.iter().filter_map(|item| item.as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

/// Create project `name` from `template`: each of its files, and an empty settings file. Refused when the name is not
/// valid, when the template has no main file, or when the project folder already exists.
pub fn create_project(engine: &dyn FileEngine, name: &str, template: &ComposeTemplate) -> Result<(), ProjectError> {
    let dir = project_dir(name)?;
    if !template.files.iter().any(|file| file.name == MAIN_FILE) {
        return Err(ProjectError::MissingMain);
    }
    for file in &template.files {
        check_content_name(&file.name)?;
    }
    if stat_of(engine, &dir)?.is_some() {
        return Err(ProjectError::AlreadyExists);
    }
    for file in &template.files {
        write_text(engine, &file_path(name, &file.name)?, None, &file.text)?;
    }
    write_text(engine, &format!("{dir}/{SETTINGS_FILE}"), None, &settings_text(&[]))
}

/// Save `text` as file `file` of project `name` (the main file, `.env` or an override). The file is created when it
/// does not exist, and an existing one keeps its mode and line endings. The project folder must exist.
pub fn save_file(engine: &dyn FileEngine, name: &str, file: &str, text: &str) -> Result<(), ProjectError> {
    let dir = project_dir(name)?;
    check_content_name(file)?;
    if !is_folder(engine, &dir)? {
        return Err(ProjectError::NotFound);
    }
    let path = file_path(name, file)?;
    let base = current(engine, &path)?;
    write_text(engine, &path, base.as_ref(), text)
}

/// Add override file `file_name` to project `name` with `text`. It is not active until [`save_settings`] lists it.
/// Refused when the name is not an override name, when the project is missing, or when the file exists already.
pub fn add_override(engine: &dyn FileEngine, name: &str, file_name: &str, text: &str) -> Result<(), ProjectError> {
    let dir = project_dir(name)?;
    if !valid_override_name(file_name) {
        return Err(ProjectError::InvalidFileName(file_name.to_owned()));
    }
    if !is_folder(engine, &dir)? {
        return Err(ProjectError::NotFound);
    }
    let path = file_path(name, file_name)?;
    if stat_of(engine, &path)?.is_some() {
        return Err(ProjectError::AlreadyExists);
    }
    write_text(engine, &path, None, text)
}

/// Check an active list: every name is an override name, and none is listed twice.
fn check_active_list(active: &[String]) -> Result<(), ProjectError> {
    for (index, file) in active.iter().enumerate() {
        if !valid_override_name(file) {
            return Err(ProjectError::InvalidFileName(file.clone()));
        }
        if active[..index].contains(file) {
            return Err(ProjectError::DuplicateFile(file.clone()));
        }
    }
    Ok(())
}

/// Save the ordered list of active override files. Each must exist in the project. Files that are not listed are
/// inactive.
pub fn save_settings(engine: &dyn FileEngine, name: &str, active: &[String]) -> Result<(), ProjectError> {
    let dir = project_dir(name)?;
    check_active_list(active)?;
    if !is_folder(engine, &dir)? {
        return Err(ProjectError::NotFound);
    }
    for file in active {
        if stat_of(engine, &format!("{dir}/{file}"))?.is_none() {
            return Err(ProjectError::FileNotFound);
        }
    }
    write_text(engine, &format!("{dir}/{SETTINGS_FILE}"), None, &settings_text(active))
}

/// Run `rm` with `flags` and `path` as root in the dock. A failure gives the command's error text.
fn root_rm(root: &dyn RootExec, flags: &[&str], path: &str) -> Result<(), ProjectError> {
    let mut cmd: Vec<String> = vec!["rm".to_owned()];
    cmd.extend(flags.iter().map(|flag| (*flag).to_owned()));
    cmd.push("--".to_owned());
    cmd.push(path.to_owned());
    let out = root.exec_root(DOCK_CONTAINER, &cmd).map_err(ProjectError::Engine)?;
    if out.exit_code == 0 {
        Ok(())
    } else {
        Err(ProjectError::Engine(String::from_utf8_lossy(&out.stderr).trim().to_owned()))
    }
}

/// Delete file `file` of project `name` as root, since the files are root-owned. An override is also removed from the
/// active list. The main file cannot be deleted.
pub fn delete_file(engine: &dyn FileEngine, root: &dyn RootExec, name: &str, file: &str) -> Result<(), ProjectError> {
    let dir = project_dir(name)?;
    if file == MAIN_FILE {
        return Err(ProjectError::MainFileProtected);
    }
    check_content_name(file)?;
    let path = file_path(name, file)?;
    if stat_of(engine, &path)?.is_none() {
        return Err(ProjectError::FileNotFound);
    }
    root_rm(root, &["-f"], &path)?;
    if valid_override_name(file) {
        let settings_path = format!("{dir}/{SETTINGS_FILE}");
        let active = parse_settings(&current(engine, &settings_path)?.map(|d| d.text).unwrap_or_default());
        let kept: Vec<String> = active.iter().filter(|n| n.as_str() != file).cloned().collect();
        if kept.len() != active.len() {
            write_text(engine, &settings_path, None, &settings_text(&kept))?;
        }
    }
    Ok(())
}

/// Delete project `name`: its folder and everything in it, as root in the dock. Stop its containers first; this does not.
pub fn delete_project(root: &dyn RootExec, name: &str) -> Result<(), ProjectError> {
    let dir = project_dir(name)?;
    root_rm(root, &["-rf"], &dir)
}

// ---------------------------------------------------------------------------------------------
// Templates
// ---------------------------------------------------------------------------------------------

/// The service an override template (which is written for a service called `app`) should name, so that the
/// override fits the project it is added to: the first service of the main file, or `app` when there is none.
pub fn first_service(main_text: &str) -> Option<String> {
    let mut in_services = false;
    for line in main_text.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() || trimmed.trim_start().starts_with('#') {
            continue;
        }
        let indent = trimmed.len() - trimmed.trim_start().len();
        if indent == 0 {
            in_services = trimmed == "services:";
            continue;
        }
        if in_services {
            let key = trimmed.trim_start();
            if let Some(name) = key.strip_suffix(':').filter(|n| {
                !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
            }) {
                return Some(name.to_owned());
            }
        }
    }
    None
}

/// An override template's text with its placeholder service `app` replaced by `service`.
pub fn retarget_override(text: &str, service: &str) -> String {
    text.lines()
        .map(|line| if line == "  app:" { format!("  {service}:") } else { line.to_owned() })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

/// The starter projects and override files. Each main file lints clean, and so does each override.
pub fn templates() -> Vec<ComposeTemplate> {
    vec![
        ComposeTemplate {
            id: "web-database",
            title_key: "compose.template.web_database",
            files: vec![
                file(MAIN_FILE, WEB_DATABASE_YAML),
                file(ENV_FILE, WEB_DATABASE_ENV),
            ],
        },
        ComposeTemplate {
            id: "single-service",
            title_key: "compose.template.single_service",
            files: vec![file(MAIN_FILE, SINGLE_SERVICE_YAML)],
        },
        ComposeTemplate {
            id: "override-port",
            title_key: "compose.override.port",
            files: vec![file("port.yaml", OVERRIDE_PORT_YAML)],
        },
        ComposeTemplate {
            id: "override-env",
            title_key: "compose.override.env",
            files: vec![file("env.yaml", OVERRIDE_ENV_YAML)],
        },
        ComposeTemplate {
            id: "override-config",
            title_key: "compose.override.config",
            files: vec![file("config.yaml", OVERRIDE_CONFIG_YAML)],
        },
    ]
}

fn file(name: &str, text: &str) -> ProjectFile {
    ProjectFile { name: name.to_owned(), text: text.to_owned() }
}

const WEB_DATABASE_YAML: &str = concat!(
    "services:\n",
    "  web:\n",
    "    image: nginx:alpine\n",
    "    ports:\n",
    "      - \"8080:80\"\n",
    "    depends_on:\n",
    "      - db\n",
    "    restart: unless-stopped\n",
    "  db:\n",
    "    image: postgres:16-alpine\n",
    "    environment:\n",
    "      POSTGRES_USER: ${POSTGRES_USER}\n",
    "      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD}\n",
    "      POSTGRES_DB: ${POSTGRES_DB}\n",
    "    volumes:\n",
    "      - db-data:/var/lib/postgresql/data\n",
    "    restart: unless-stopped\n",
    "\n",
    "volumes:\n",
    "  db-data:\n",
);

const WEB_DATABASE_ENV: &str = concat!(
    "POSTGRES_USER=app\n",
    "POSTGRES_PASSWORD=change-me\n",
    "POSTGRES_DB=app\n",
);

const SINGLE_SERVICE_YAML: &str = concat!(
    "services:\n",
    "  app:\n",
    "    image: nginx:alpine\n",
    "    ports:\n",
    "      - \"8081:80\"\n",
    "    restart: unless-stopped\n",
);

const OVERRIDE_PORT_YAML: &str = concat!(
    "# Replaces the published ports of app. !override needs Compose 2.24 or newer.\n",
    "services:\n",
    "  app:\n",
    "    ports: !override\n",
    "      - \"8082:80\"\n",
);

const OVERRIDE_ENV_YAML: &str = concat!(
    "services:\n",
    "  app:\n",
    "    environment:\n",
    "      LOG_LEVEL: debug\n",
    "      FEATURE_FLAG: \"on\"\n",
);

const OVERRIDE_CONFIG_YAML: &str = concat!(
    "# Needs config/app.conf next to compose.yaml. Create that file first.\n",
    "services:\n",
    "  app:\n",
    "    volumes:\n",
    "      - ./config/app.conf:/etc/app/app.conf:ro\n",
);

// ---------------------------------------------------------------------------------------------
// Linter (light: not a YAML parser)
// ---------------------------------------------------------------------------------------------

/// What the light linter found. Only [`YamlLintKind::ObsoleteVersion`] is information; the others are problems.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YamlLintKind {
    /// The file is empty or only blank.
    Empty,
    /// A line is indented with a tab. YAML forbids tabs for indentation.
    TabIndent,
    /// A main file has no top-level `services:` key.
    NoServices,
    /// A top-level key is written twice. The text is the key.
    DuplicateKey(String),
    /// A top-level `version:` key, which Compose ignores and warns about. Information only.
    ObsoleteVersion,
}

/// One finding and the line it is on (counted from 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintIssue {
    pub line: usize,
    pub kind: YamlLintKind,
}

impl LintIssue {
    /// Whether the issue is only information.
    pub fn is_info(&self) -> bool {
        matches!(self.kind, YamlLintKind::ObsoleteVersion)
    }
}

/// The key of a top-level line such as `services:` or `"x": 1`, or `None` when the line is not a `key: value` line.
/// A colon counts only when a space or the end of the line follows it, so `http://x` is not a key.
fn top_level_key(body: &str) -> Option<String> {
    let mut search = 0;
    while let Some(offset) = body[search..].find(':') {
        let at = search + offset;
        let after = &body[at + 1..];
        if after.is_empty() || after.starts_with(' ') {
            let key = body[..at].trim().trim_matches(['"', '\'']);
            return (!key.is_empty()).then(|| key.to_owned());
        }
        search = at + 1;
    }
    None
}

/// Check YAML text for the mistakes that are easy to see without a parser: an empty file, tabs used for indentation,
/// a main file with no `services:` key, a top-level key written twice, and the obsolete `version:` key. This is not
/// YAML validation; `docker compose config` is the real check. Flow-style documents (whole file on one line) are not
/// understood, so `services:` inside one is reported missing.
pub fn lint_yaml(text: &str, main: bool) -> Vec<LintIssue> {
    if text.trim().is_empty() {
        return vec![LintIssue { line: 1, kind: YamlLintKind::Empty }];
    }
    let mut issues = Vec::new();
    let mut keys: BTreeSet<String> = BTreeSet::new();
    let mut has_services = false;
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let body = raw.trim_start_matches([' ', '\t']);
        if body.is_empty() {
            continue;
        }
        let indent = &raw[..raw.len() - body.len()];
        if indent.contains('\t') {
            issues.push(LintIssue { line, kind: YamlLintKind::TabIndent });
        }
        if !indent.is_empty() || body.starts_with(['#', '-']) {
            continue;
        }
        let Some(key) = top_level_key(body) else { continue };
        if key == "services" {
            has_services = true;
        }
        if key == "version" {
            issues.push(LintIssue { line, kind: YamlLintKind::ObsoleteVersion });
        }
        if !keys.insert(key.clone()) {
            issues.push(LintIssue { line, kind: YamlLintKind::DuplicateKey(key) });
        }
    }
    if main && !has_services {
        issues.push(LintIssue { line: 1, kind: YamlLintKind::NoServices });
    }
    issues
}

// ---------------------------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------------------------

/// Whether `up` pulls images first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullPolicy {
    Missing,
    Always,
    Never,
}

impl PullPolicy {
    fn flag(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Always => "always",
            Self::Never => "never",
        }
    }
}

/// Whether `up` recreates containers whose configuration did not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recreate {
    /// Compose decides: recreate only what changed.
    Auto,
    /// `--force-recreate`.
    Force,
    /// `--no-recreate`: start what exists, create what does not.
    Never,
}

/// One compose action and its options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeAction {
    Up { build: bool, pull: PullPolicy, recreate: Recreate, remove_orphans: bool },
    Down { volumes: bool, remove_orphans: bool },
    Stop,
    Start,
    Restart,
    Pull,
    Ps,
    Config { quiet: bool },
    Logs { tail: u32 },
}

/// The argv of compose action `action` in project `project`, with the override files `active_files` (names, in order)
/// after the main file. The result starts with `docker compose`, and the subcommand follows the `-f` flags. The flag
/// `--progress plain` comes before the subcommand for `up`, `down` and `pull`. Names are checked, so a bad one is an
/// error and not a command.
pub fn compose_argv(project: &str, active_files: &[String], action: &ComposeAction) -> Result<Vec<String>, ProjectError> {
    let dir = project_dir(project)?;
    let mut argv = vec![
        "docker".to_owned(),
        "compose".to_owned(),
        "--project-name".to_owned(),
        project.to_owned(),
        "--project-directory".to_owned(),
        dir.clone(),
        "-f".to_owned(),
        format!("{dir}/{MAIN_FILE}"),
    ];
    for (index, file) in active_files.iter().enumerate() {
        if !valid_override_name(file) {
            return Err(ProjectError::InvalidFileName(file.clone()));
        }
        if active_files[..index].contains(file) {
            return Err(ProjectError::DuplicateFile(file.clone()));
        }
        argv.push("-f".to_owned());
        argv.push(format!("{dir}/{file}"));
    }
    let (progress, args) = action_args(action);
    if progress {
        argv.push("--progress".to_owned());
        argv.push("plain".to_owned());
    }
    argv.extend(args);
    Ok(argv)
}

/// The subcommand and its arguments, and whether the action takes the global `--progress plain` flag.
fn action_args(action: &ComposeAction) -> (bool, Vec<String>) {
    let mut args: Vec<String> = Vec::new();
    let progress = match *action {
        ComposeAction::Up { build, pull, recreate, remove_orphans } => {
            args.extend(["up", "-d", "--no-color", "--pull"].map(str::to_owned));
            args.push(pull.flag().to_owned());
            if build {
                args.push("--build".to_owned());
            }
            match recreate {
                Recreate::Auto => {}
                Recreate::Force => args.push("--force-recreate".to_owned()),
                Recreate::Never => args.push("--no-recreate".to_owned()),
            }
            if remove_orphans {
                args.push("--remove-orphans".to_owned());
            }
            true
        }
        ComposeAction::Down { volumes, remove_orphans } => {
            args.push("down".to_owned());
            if volumes {
                args.push("--volumes".to_owned());
            }
            if remove_orphans {
                args.push("--remove-orphans".to_owned());
            }
            true
        }
        ComposeAction::Stop => {
            args.push("stop".to_owned());
            false
        }
        ComposeAction::Start => {
            args.push("start".to_owned());
            false
        }
        ComposeAction::Restart => {
            args.push("restart".to_owned());
            false
        }
        ComposeAction::Pull => {
            args.push("pull".to_owned());
            true
        }
        ComposeAction::Ps => {
            args.extend(["ps", "--all", "--format", "json"].map(str::to_owned));
            false
        }
        ComposeAction::Config { quiet } => {
            args.push("config".to_owned());
            if quiet {
                args.push("--quiet".to_owned());
            }
            false
        }
        ComposeAction::Logs { tail } => {
            args.extend(["logs", "--no-color", "--tail"].map(str::to_owned));
            args.push(tail.to_string());
            false
        }
    };
    (progress, args)
}

/// The environment for every compose command. The engine is reached over TCP inside the dock, colour and menus are
/// off, and `HOME` is `/tmp`, since the dock's own home may not be writable and compose wants a cache folder.
pub fn compose_env() -> Vec<String> {
    vec![
        format!("DOCKER_HOST=tcp://127.0.0.1:{DEFAULT_API_PORT}"),
        "COMPOSE_ANSI=never".to_owned(),
        "COMPOSE_MENU=false".to_owned(),
        "NO_COLOR=1".to_owned(),
        "HOME=/tmp".to_owned(),
    ]
}

// ---------------------------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------------------------

/// The calls a compose run needs. Each returns the engine's message on failure.
pub trait ComposeEngine {
    /// Run `argv` in the dock with `env` added, passing each piece of output to `on_chunk` as it arrives. Returns the
    /// exit code. `cancel` is checked as the output arrives; when it says so the result is [`api::CANCELLED`], and the
    /// command may keep running in the dock.
    fn stream(
        &self,
        argv: &[String],
        env: &[String],
        on_chunk: &mut dyn FnMut(StreamChunk),
        cancel: &dyn Fn() -> bool,
    ) -> Result<i64, String>;
    /// Run `argv` in the dock with `env` added, and return its output split by stream.
    fn capture(&self, argv: &[String], env: &[String]) -> Result<ExecOutput, String>;
    /// The dock's state, such as `running`.
    fn dock_state(&self) -> Result<String, String>;
}

/// The real engine: compose runs in the dock container through the exec API on `127.0.0.1:port`.
pub struct Live {
    pub port: u16,
}

impl ComposeEngine for Live {
    fn stream(
        &self,
        argv: &[String],
        env: &[String],
        on_chunk: &mut dyn FnMut(StreamChunk),
        cancel: &dyn Fn() -> bool,
    ) -> Result<i64, String> {
        api::exec_stream(self.port, DOCK_CONTAINER, argv, env, None, on_chunk, cancel)
    }

    fn capture(&self, argv: &[String], env: &[String]) -> Result<ExecOutput, String> {
        api::exec_capture_env(self.port, DOCK_CONTAINER, argv, env, None, CAPTURE_TIMEOUT)
    }

    fn dock_state(&self) -> Result<String, String> {
        api::inspect_container(self.port, DOCK_CONTAINER).map(|info| info.state)
    }
}

/// The kind of one output line, from [`classify_line`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// A status line of a resource, such as `Container web  Started`.
    Progress,
    /// An error line.
    Error,
    /// A warning line.
    Warning,
    /// Anything else.
    Plain,
}

/// One complete line of compose output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeLine {
    pub stream: Stream,
    pub text: String,
    pub kind: LineKind,
}

/// The words that end a progress line of a resource (`Container web  Started`).
const PROGRESS_WORDS: [&str; 13] = [
    "Created", "Started", "Removed", "Stopped", "Running", "Healthy", "Waiting", "Starting", "Stopping", "Removing", "Pulling",
    "Pulled", "Built",
];
/// The resource words that start a progress line.
const RESOURCE_WORDS: [&str; 4] = ["Container", "Network", "Volume", "Image"];

/// Whether `text` is a progress line: a resource word first and a progress word after it, a service with a progress
/// word last (`web Pulling`), or a layer that finished pulling.
fn is_progress(text: &str) -> bool {
    let body = text.trim_start_matches(|c: char| !c.is_alphanumeric());
    let words: Vec<&str> = body.split_whitespace().collect();
    let Some(first) = words.first() else { return false };
    if RESOURCE_WORDS.contains(first) && words.iter().skip(1).any(|w| PROGRESS_WORDS.contains(w)) {
        return true;
    }
    let layer_done = body.ends_with("Pull complete") || body.ends_with("Download complete");
    layer_done || (words.len() >= 2 && words.last().is_some_and(|w| PROGRESS_WORDS.contains(w)))
}

/// Classify one line of output. Errors are checked first, then warnings, then progress.
pub fn classify_line(text: &str) -> LineKind {
    let lower = text.to_ascii_lowercase();
    if text.contains("Error")
        || text.contains("error:")
        || lower.contains("no such")
        || lower.contains("denied")
        || lower.contains("failed to")
    {
        LineKind::Error
    } else if text.contains("WARN") || lower.contains("warning") {
        LineKind::Warning
    } else if is_progress(text) {
        LineKind::Progress
    } else {
        LineKind::Plain
    }
}

/// Why a compose action did not finish cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeError {
    /// The dock is not running, so there is nothing to run compose in.
    DockNotRunning,
    /// The engine failed. The text is its message.
    Engine(String),
    /// The user cancelled. The command may still be running in the dock.
    Cancelled,
    /// Compose exited with a non-zero code. `last_error_line` is the last error line it printed, if any.
    Failed { exit_code: i64, last_error_line: Option<String> },
    /// The action's names were not valid, so no command was run.
    Invalid(ProjectError),
}

/// A finished action with exit code 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunOutcome {
    pub exit_code: i64,
}

/// Turns the chunks of a run into lines, classifies them, and remembers the last error line.
#[derive(Debug, Default)]
struct Relay {
    splitter: LineSplitter,
    last_error: Option<String>,
}

impl Relay {
    fn chunk(&mut self, chunk: StreamChunk, on_line: &mut dyn FnMut(ComposeLine)) {
        for line in self.splitter.push(&chunk) {
            self.emit(line, on_line);
        }
    }

    fn finish(&mut self, on_line: &mut dyn FnMut(ComposeLine)) {
        for line in self.splitter.finish() {
            self.emit(line, on_line);
        }
    }

    fn emit(&mut self, line: OutputLine, on_line: &mut dyn FnMut(ComposeLine)) {
        let kind = classify_line(&line.text);
        if kind == LineKind::Error {
            self.last_error = Some(line.text.clone());
        }
        on_line(ComposeLine { stream: line.stream, text: line.text, kind });
    }
}

/// Run compose action `action` for project `project` with the override files `active_files`, passing each classified
/// line to `on_line` as it arrives. The dock must be running. A non-zero exit is [`ComposeError::Failed`]; a cancel is
/// [`ComposeError::Cancelled`] (the command may keep running in the dock).
pub fn run_action(
    engine: &dyn ComposeEngine,
    project: &str,
    active_files: &[String],
    action: &ComposeAction,
    on_line: &mut dyn FnMut(ComposeLine),
    cancel: &dyn Fn() -> bool,
) -> Result<RunOutcome, ComposeError> {
    match engine.dock_state() {
        Ok(state) if state == "running" => {}
        Ok(_) => return Err(ComposeError::DockNotRunning),
        Err(message) => return Err(ComposeError::Engine(message)),
    }
    let argv = compose_argv(project, active_files, action).map_err(ComposeError::Invalid)?;
    let env = compose_env();
    let mut relay = Relay::default();
    let result = engine.stream(&argv, &env, &mut |chunk| relay.chunk(chunk, &mut *on_line), cancel);
    relay.finish(on_line);
    match result {
        Ok(0) => Ok(RunOutcome { exit_code: 0 }),
        Ok(exit_code) => Err(ComposeError::Failed { exit_code, last_error_line: relay.last_error }),
        Err(message) if message == api::CANCELLED => Err(ComposeError::Cancelled),
        Err(message) => Err(ComposeError::Engine(message)),
    }
}

/// Where a compose action is.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ComposePhase {
    #[default]
    Idle,
    /// The action is running.
    Running(ComposeAction),
    /// The action finished with this exit code (0).
    Done(i64),
    /// The action failed, or was cancelled.
    Failed(ComposeError),
}

/// The state of one compose action and its output log (the newest lines, as the install log keeps them).
#[derive(Debug, Clone, Default)]
pub struct ComposeSession {
    phase: ComposePhase,
    log: LogBuffer<ComposeLine>,
}

impl ComposeSession {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn phase(&self) -> &ComposePhase {
        &self.phase
    }

    pub fn log(&self) -> &LogBuffer<ComposeLine> {
        &self.log
    }

    pub fn is_running(&self) -> bool {
        matches!(self.phase, ComposePhase::Running(_))
    }

    /// Start `action` and clear the log. Refused while an action runs; returns whether it started.
    pub fn start(&mut self, action: ComposeAction) -> bool {
        if self.is_running() {
            return false;
        }
        self.log.clear();
        self.phase = ComposePhase::Running(action);
        true
    }

    /// Add an output line.
    pub fn line(&mut self, line: ComposeLine) {
        self.log.push(line);
    }

    /// The action ended. Only while running: success goes to `Done`, an error to `Failed`. Returns whether it applied.
    pub fn finished(&mut self, result: Result<RunOutcome, ComposeError>) -> bool {
        if !self.is_running() {
            return false;
        }
        self.phase = match result {
            Ok(outcome) => ComposePhase::Done(outcome.exit_code),
            Err(error) => ComposePhase::Failed(error),
        };
        true
    }
}

// ---------------------------------------------------------------------------------------------
// Parsers and captured commands
// ---------------------------------------------------------------------------------------------

/// One service's container as `ps` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServiceStatus {
    pub service: String,
    pub name: String,
    pub state: String,
    pub health: String,
    pub status_text: String,
    pub image: String,
    pub ports: Vec<String>,
}

/// The counts that the window shows for a project.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectSummary {
    pub running: usize,
    pub total: usize,
    /// True when there is at least one service and all of them run.
    pub all_running: bool,
    pub any_exited: bool,
    pub unhealthy: usize,
}

/// A problem from `docker compose config`: the line in the YAML when the error names one, and the message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposeProblem {
    pub line: Option<u32>,
    pub text: String,
}

/// The merged result of the files, and the warnings compose printed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MergedPreview {
    pub yaml: String,
    pub warnings: Vec<String>,
}

/// One port of a publisher as `ps` reports it: `ip:published->target/proto`, or `target/proto` when it is not published.
fn publisher_port(publisher: &Value) -> Option<String> {
    let published = publisher.get("PublishedPort").and_then(Value::as_u64).unwrap_or(0);
    let target = publisher.get("TargetPort").and_then(Value::as_u64).unwrap_or(0);
    if published == 0 && target == 0 {
        return None;
    }
    let protocol = publisher.get("Protocol").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or("tcp");
    if published == 0 {
        return Some(format!("{target}/{protocol}"));
    }
    let ip = publisher.get("URL").and_then(Value::as_str).filter(|u| !u.is_empty()).unwrap_or("0.0.0.0");
    Some(format!("{ip}:{published}->{target}/{protocol}"))
}

/// The ports of one `ps` object: the `Publishers` array when it has entries (each port once), else the `Ports` text split
/// at its commas.
fn ports_of(value: &Value) -> Vec<String> {
    let mut ports: Vec<String> = Vec::new();
    for publisher in value.get("Publishers").and_then(Value::as_array).into_iter().flatten() {
        if let Some(port) = publisher_port(publisher).filter(|port| !ports.contains(port)) {
            ports.push(port);
        }
    }
    if ports.is_empty() {
        let text = value.get("Ports").and_then(Value::as_str).unwrap_or_default();
        ports.extend(text.split(',').map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned));
    }
    ports
}

/// A text field of a `ps` object, or empty when it is missing.
fn text_field(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn service_status(value: &Value) -> ServiceStatus {
    ServiceStatus {
        service: text_field(value, "Service"),
        name: text_field(value, "Name"),
        state: text_field(value, "State").to_ascii_lowercase(),
        health: text_field(value, "Health").to_ascii_lowercase(),
        status_text: text_field(value, "Status"),
        image: text_field(value, "Image"),
        ports: ports_of(value),
    }
}

/// Parse the output of `docker compose ps --format json`. Both shapes are read: one JSON object per line (current
/// versions) and a single JSON array (older ones). Lines that are not objects are skipped, and missing fields are empty.
pub fn parse_ps_json(text: &str) -> Vec<ServiceStatus> {
    let trimmed = text.trim();
    let objects: Vec<Value> = if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<Value>>(trimmed).unwrap_or_default()
    } else {
        trimmed
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
            .filter(Value::is_object)
            .collect()
    };
    objects.iter().filter(|value| value.is_object()).map(service_status).collect()
}

/// The counts for a project's services.
pub fn summarize(services: &[ServiceStatus]) -> ProjectSummary {
    let running = services.iter().filter(|s| s.state == "running").count();
    let total = services.len();
    ProjectSummary {
        running,
        total,
        all_running: total > 0 && running == total,
        any_exited: services.iter().any(|s| s.state == "exited"),
        unhealthy: services.iter().filter(|s| s.health == "unhealthy").count(),
    }
}

/// A line `line N: message` (after `yaml: ` or at the start) as its number and message.
fn yaml_line(line: &str) -> Option<(u32, String)> {
    let start = line.find("line ")?;
    let before = &line[..start];
    if !before.is_empty() && !before.ends_with([' ', ':']) {
        return None;
    }
    let after = &line[start + "line ".len()..];
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    let number: u32 = digits.parse().ok()?;
    let rest = after[digits.len()..].strip_prefix(':')?;
    Some((number, rest.trim().to_owned()))
}

/// The line with a leading `Error: ` or Docker's `Error response from daemon: ` removed.
fn strip_error_prefix(line: &str) -> &str {
    for prefix in ["Error response from daemon: ", "Error: ", "error: "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return rest;
        }
    }
    line
}

/// Read the error text of a failed `docker compose config`. A YAML error names its line (`yaml: line 12: ...`); a schema
/// error comes after `validating <file>: `; anything else is the first line with its error prefix removed. Empty
/// output gives empty text.
pub fn parse_config_problem(stderr: &str) -> ComposeProblem {
    let lines: Vec<&str> = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if let Some((line, text)) = lines.iter().find_map(|l| yaml_line(l)) {
        return ComposeProblem { line: Some(line), text };
    }
    if let Some(rest) = lines.iter().find_map(|l| l.strip_prefix("validating ")) {
        let text = rest.split_once(": ").map_or(rest, |(_, message)| message);
        return ComposeProblem { line: None, text: text.to_owned() };
    }
    let text = lines.first().map_or("", |first| strip_error_prefix(first));
    ComposeProblem { line: None, text: text.to_owned() }
}

/// The merged YAML of the project's files (`docker compose config`), with the warnings compose printed. A failure is
/// the parsed problem. An engine failure is the engine's text, and an invalid name (which the UI avoids) is its debug
/// text.
pub fn merged_preview(
    engine: &dyn ComposeEngine,
    project: &str,
    active_files: &[String],
) -> Result<MergedPreview, ComposeProblem> {
    let argv = compose_argv(project, active_files, &ComposeAction::Config { quiet: false })
        .map_err(|error| ComposeProblem { line: None, text: format!("{error:?}") })?;
    let out = engine.capture(&argv, &compose_env()).map_err(|text| ComposeProblem { line: None, text })?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.exit_code != 0 {
        return Err(parse_config_problem(&stderr));
    }
    Ok(MergedPreview {
        yaml: String::from_utf8_lossy(&out.stdout).into_owned(),
        warnings: stderr.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect(),
    })
}

/// The services of a project (`docker compose ps --all`), as [`parse_ps_json`] reads them.
pub fn fetch_status(
    engine: &dyn ComposeEngine,
    project: &str,
    active_files: &[String],
) -> Result<Vec<ServiceStatus>, ComposeError> {
    let argv = compose_argv(project, active_files, &ComposeAction::Ps).map_err(ComposeError::Invalid)?;
    let out = engine.capture(&argv, &compose_env()).map_err(ComposeError::Engine)?;
    if out.exit_code != 0 {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let last_error_line = stderr.lines().map(str::trim).rfind(|l| !l.is_empty()).map(str::to_owned);
        return Err(ComposeError::Failed { exit_code: out.exit_code, last_error_line });
    }
    Ok(parse_ps_json(&String::from_utf8_lossy(&out.stdout)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tar::{self, EntryKind, TarBuilder, UnpackLimits};
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    // -----------------------------------------------------------------------------------------
    // A fake dock: folders, files, the archives it receives, and the root commands it runs.
    // -----------------------------------------------------------------------------------------

    struct Dock {
        dirs: RefCell<BTreeSet<String>>,
        files: RefCell<BTreeMap<String, String>>,
        root_cmds: RefCell<Vec<Vec<String>>>,
        root_exit: i64,
    }

    impl Dock {
        fn new() -> Self {
            Self {
                dirs: RefCell::new(BTreeSet::new()),
                files: RefCell::new(BTreeMap::new()),
                root_cmds: RefCell::new(Vec::new()),
                root_exit: 0,
            }
        }

        /// A dock with project `name` in its folder, holding `files` (name and text).
        fn with_project(name: &str, files: &[(&str, &str)]) -> Self {
            let dock = Self::new();
            dock.make_dirs(&format!("{COMPOSE_DIR}/{name}"));
            for (file, text) in files {
                dock.files.borrow_mut().insert(format!("{COMPOSE_DIR}/{name}/{file}"), (*text).to_owned());
            }
            dock
        }

        /// Add `path` and its parents as folders.
        fn make_dirs(&self, path: &str) {
            let mut current = String::new();
            for part in path.split('/').filter(|p| !p.is_empty()) {
                current = format!("{current}/{part}");
                self.dirs.borrow_mut().insert(current.clone());
            }
        }

        fn file(&self, path: &str) -> Option<String> {
            self.files.borrow().get(path).cloned()
        }
    }

    impl FileEngine for Dock {
        fn state(&self, _container: &str) -> Result<String, String> {
            Ok("running".to_owned())
        }

        fn stat(&self, _container: &str, path: &str) -> Result<Option<PathStat>, String> {
            if self.dirs.borrow().contains(path) {
                return Ok(Some(PathStat {
                    name: files::basename(path).to_owned(),
                    size: 4096,
                    mode: 0o755,
                    is_dir: true,
                    is_symlink: false,
                    link_target: String::new(),
                }));
            }
            Ok(self.files.borrow().get(path).map(|text| PathStat {
                name: files::basename(path).to_owned(),
                size: text.len() as u64,
                mode: 0o644,
                is_dir: false,
                is_symlink: false,
                link_target: String::new(),
            }))
        }

        fn get_archive(&self, _container: &str, path: &str) -> Result<Vec<u8>, String> {
            let text = self.file(path).ok_or("no such file")?;
            let mut tar = TarBuilder::new();
            tar.add_file(files::basename(path), 0o644, text.as_bytes())?;
            Ok(tar.finish())
        }

        fn put_archive(&self, _container: &str, dir: &str, archive: &[u8]) -> Result<(), String> {
            for entry in tar::unpack(archive, UnpackLimits::default()).map_err(|e| e.to_string())? {
                let path = files::join_path(dir, &entry.path);
                match entry.kind {
                    EntryKind::Dir => self.make_dirs(&path),
                    EntryKind::File => {
                        self.files.borrow_mut().insert(path, String::from_utf8_lossy(&entry.data).into_owned());
                    }
                    EntryKind::Symlink { .. } => {}
                }
            }
            Ok(())
        }

        fn exec(&self, _container: &str, cmd: &[String]) -> Result<ExecOutput, String> {
            // Only `ls -1Ap -- <dir>` is needed: the children of a folder, folders marked with a slash.
            let path = cmd.last().cloned().unwrap_or_default();
            if cmd.first().map(String::as_str) != Some("ls") {
                return Ok(ExecOutput { exit_code: 127, stdout: vec![], stderr: b"unknown".to_vec() });
            }
            if !self.dirs.borrow().contains(&path) {
                return Ok(ExecOutput {
                    exit_code: 2,
                    stdout: vec![],
                    stderr: b"ls: No such file or directory\n".to_vec(),
                });
            }
            let mut out = String::new();
            for dir in self.dirs.borrow().iter().filter(|d| files::parent_dir(d) == path) {
                out.push_str(&format!("{}/\n", files::basename(dir)));
            }
            for file in self.files.borrow().keys().filter(|f| files::parent_dir(f) == path) {
                out.push_str(&format!("{}\n", files::basename(file)));
            }
            Ok(ExecOutput { exit_code: 0, stdout: out.into_bytes(), stderr: vec![] })
        }
    }

    impl RootExec for Dock {
        /// Runs `rm` for real on the fake: `-rf` removes a folder and its contents, `-f` one file.
        fn exec_root(&self, _container: &str, cmd: &[String]) -> Result<ExecOutput, String> {
            self.root_cmds.borrow_mut().push(cmd.to_vec());
            if self.root_exit != 0 {
                return Ok(ExecOutput { exit_code: self.root_exit, stdout: vec![], stderr: b"busy\n".to_vec() });
            }
            let path = cmd.last().cloned().unwrap_or_default();
            if cmd.iter().any(|a| a == "-rf") {
                let inside = |p: &str| p == path || p.starts_with(&format!("{path}/"));
                self.dirs.borrow_mut().retain(|d| !inside(d));
                self.files.borrow_mut().retain(|f, _| !inside(f));
            } else {
                self.files.borrow_mut().remove(&path);
            }
            Ok(ExecOutput { exit_code: 0, stdout: vec![], stderr: vec![] })
        }
    }

    fn app_dir() -> String {
        format!("{COMPOSE_DIR}/app")
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    // -----------------------------------------------------------------------------------------
    // Names and paths
    // -----------------------------------------------------------------------------------------

    #[test]
    fn project_names_are_lowercase_without_dots() {
        for ok in ["app", "my-app_2", "9lives", "a"] {
            assert!(valid_project_name(ok), "{ok} should be valid");
        }
        let long = "a".repeat(PROJECT_NAME_MAX + 1);
        for bad in ["", "-app", "_app", "App", "my.app", "a b", "../x", "a/b", long.as_str()] {
            assert!(!valid_project_name(bad), "{bad} should be refused");
        }
    }

    #[test]
    fn file_names_are_compose_yaml_names_and_never_contain_dots_dots() {
        for ok in ["compose.yaml", "port.yml", "override-2.v1.yaml", "a.yaml"] {
            assert!(valid_file_name(ok), "{ok} should be valid");
        }
        let long = format!("{}.yaml", "a".repeat(FILE_NAME_MAX));
        for bad in ["../x.yaml", "a..yaml", "..yaml", "x/y.yaml", ".env", "-x.yaml", "x.json", "x", "x.yaml.bak", long.as_str()] {
            assert!(!valid_file_name(bad), "{bad} should be refused");
        }
        assert!(valid_override_name("port.yaml"));
        assert!(!valid_override_name(MAIN_FILE), "compose.yaml is never an override");
    }

    #[test]
    fn paths_are_built_only_from_valid_parts() {
        assert_eq!(project_dir("app").unwrap(), "/srv/myvm/compose/app");
        assert_eq!(file_path("app", MAIN_FILE).unwrap(), "/srv/myvm/compose/app/compose.yaml");
        assert_eq!(file_path("app", ENV_FILE).unwrap(), "/srv/myvm/compose/app/.env");
        assert_eq!(file_path("app", "port.yaml").unwrap(), "/srv/myvm/compose/app/port.yaml");
        assert_eq!(
            file_path("app", "../x.yaml"),
            Err(ProjectError::InvalidFileName("../x.yaml".to_owned()))
        );
        assert_eq!(file_path("..", MAIN_FILE), Err(ProjectError::InvalidProjectName("..".to_owned())));
        assert_eq!(project_dir("a/b"), Err(ProjectError::InvalidProjectName("a/b".to_owned())));
    }

    #[test]
    fn unique_names_are_valid_compose_names() {
        let existing = names(&["app", "app-2"]);
        assert_eq!(unique_project_name(&existing, "app"), "app-3");
        assert_eq!(unique_project_name(&[], "My Stack!"), "my-stack");
        assert_eq!(unique_project_name(&[], "!!!"), "project");
        assert!(valid_project_name(&unique_project_name(&[], &"Q".repeat(200))));
    }

    // -----------------------------------------------------------------------------------------
    // Storage
    // -----------------------------------------------------------------------------------------

    #[test]
    fn the_project_list_marks_a_folder_without_compose_yaml_as_broken() {
        let dock = Dock::with_project("app", &[(MAIN_FILE, "services: {}\n")]);
        dock.make_dirs(&format!("{COMPOSE_DIR}/notes"));
        dock.make_dirs(&format!("{COMPOSE_DIR}/Not Valid"));
        dock.files.borrow_mut().insert(format!("{COMPOSE_DIR}/stray.yaml"), "x".into());
        let listed = list_projects(&dock).unwrap();
        assert_eq!(
            listed,
            vec![
                ProjectEntry { name: "app".into(), broken: false },
                ProjectEntry { name: "notes".into(), broken: true },
            ]
        );
        assert_eq!(list_projects(&Dock::new()).unwrap(), Vec::new(), "no projects folder yet is empty");
    }

    #[test]
    fn loading_reads_main_first_then_overrides_then_env_and_keeps_only_listed_active_files() {
        let settings = settings_text(&names(&["zeta.yaml", "ghost.yaml", "compose.yaml", "alpha.yaml", "zeta.yaml"]));
        let dock = Dock::with_project(
            "app",
            &[
                (MAIN_FILE, "services: {}\n"),
                ("zeta.yaml", "services: {}\n"),
                ("alpha.yaml", "services: {}\n"),
                (ENV_FILE, "A=1\n"),
                (SETTINGS_FILE, settings.as_str()),
            ],
        );
        let project = load_project(&dock, "app").unwrap();
        let order: Vec<&str> = project.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(order, [MAIN_FILE, "alpha.yaml", "zeta.yaml"]);
        assert_eq!(project.active_overrides, names(&["zeta.yaml", "alpha.yaml"]), "ghost and compose.yaml are dropped");
        assert_eq!(project.env.as_deref(), Some("A=1\n"));
    }

    #[test]
    fn a_file_missing_from_the_settings_is_inactive_and_bad_settings_mean_nothing_active() {
        let dock = Dock::with_project("app", &[(MAIN_FILE, "x"), ("a.yaml", "x"), (SETTINGS_FILE, "{not json")]);
        let project = load_project(&dock, "app").unwrap();
        assert!(project.active_overrides.is_empty());
        assert_eq!(project.env, None);
        let no_settings = Dock::with_project("app", &[(MAIN_FILE, "x"), ("a.yaml", "x")]);
        assert!(load_project(&no_settings, "app").unwrap().active_overrides.is_empty());
    }

    #[test]
    fn loading_refuses_a_missing_project_and_a_broken_one() {
        let dock = Dock::with_project("app", &[("a.yaml", "x")]);
        assert_eq!(load_project(&dock, "app"), Err(ProjectError::Broken));
        assert_eq!(load_project(&dock, "nope"), Err(ProjectError::NotFound));
        assert_eq!(load_project(&dock, "../x"), Err(ProjectError::InvalidProjectName("../x".to_owned())));
    }

    #[test]
    fn settings_round_trip_and_parse_only_the_list() {
        let text = settings_text(&names(&["a.yaml", "b.yml"]));
        assert_eq!(parse_settings(&text), names(&["a.yaml", "b.yml"]));
        assert_eq!(parse_settings(""), Vec::<String>::new());
        assert_eq!(parse_settings("{\"active_overrides\": [1, \"x.yaml\"]}"), names(&["x.yaml"]));
    }

    #[test]
    fn create_writes_each_template_file_and_an_empty_settings_file() {
        let dock = Dock::new();
        let tpl = ComposeTemplate {
            id: "t",
            title_key: "t",
            files: vec![
                ProjectFile { name: MAIN_FILE.into(), text: "services: {}\n".into() },
                ProjectFile { name: ENV_FILE.into(), text: "A=1\n".into() },
            ],
        };
        create_project(&dock, "app", &tpl).unwrap();
        assert_eq!(dock.file(&format!("{}/{MAIN_FILE}", app_dir())).as_deref(), Some("services: {}\n"));
        assert_eq!(dock.file(&format!("{}/{ENV_FILE}", app_dir())).as_deref(), Some("A=1\n"));
        assert_eq!(parse_settings(&dock.file(&format!("{}/{SETTINGS_FILE}", app_dir())).unwrap()), Vec::<String>::new());
        assert_eq!(create_project(&dock, "app", &tpl), Err(ProjectError::AlreadyExists));
        assert_eq!(create_project(&dock, "../x", &tpl), Err(ProjectError::InvalidProjectName("../x".to_owned())));
        assert_eq!(create_project(&dock, "other", &template_without_main()), Err(ProjectError::MissingMain));
        assert!(dock.file(&format!("{COMPOSE_DIR}/other/{SETTINGS_FILE}")).is_none(), "a refused create writes nothing");
    }

    fn template_without_main() -> ComposeTemplate {
        ComposeTemplate {
            id: "x",
            title_key: "x",
            files: vec![ProjectFile { name: "port.yaml".into(), text: "services: {}\n".into() }],
        }
    }

    #[test]
    fn save_file_updates_an_existing_file_and_refuses_the_settings_name_and_a_missing_project() {
        let dock = Dock::with_project("app", &[(MAIN_FILE, "old\n")]);
        save_file(&dock, "app", MAIN_FILE, "new\n").unwrap();
        assert_eq!(load_project(&dock, "app").unwrap().files[0].text, "new\n");
        assert_eq!(
            save_file(&dock, "app", SETTINGS_FILE, "{}"),
            Err(ProjectError::InvalidFileName(SETTINGS_FILE.to_owned())),
            "settings are saved by save_settings"
        );
        assert_eq!(save_file(&dock, "nope", MAIN_FILE, "x"), Err(ProjectError::NotFound));
        assert_eq!(save_file(&dock, "app", "../x.yaml", "x"), Err(ProjectError::InvalidFileName("../x.yaml".into())));
    }

    #[test]
    fn an_override_template_is_retargeted_to_the_first_service_of_the_main_file() {
        let main = "# comment\nname: x\nservices:\n  web:\n    image: nginx\n  db:\n    image: pg\n";
        assert_eq!(first_service(main), Some("web".to_owned()));
        assert_eq!(first_service("services: {}\n"), None);
        assert_eq!(first_service("volumes:\n  v:\nservices:\n  api:\n    image: x\n"), Some("api".to_owned()));
        let port = retarget_override(OVERRIDE_PORT_YAML, "web");
        assert!(port.contains("\n  web:\n") && !port.contains("\n  app:\n"));
        assert!(port.contains("Replaces the published ports of app"), "comments are left alone");
        assert!(lint_yaml(&port, false).is_empty());
    }

    #[test]
    fn add_override_creates_a_new_file_and_refuses_the_main_name_and_an_existing_one() {
        let dock = Dock::with_project("app", &[(MAIN_FILE, "services: {}\n")]);
        add_override(&dock, "app", "port.yaml", "services: {}\n").unwrap();
        assert!(dock.file(&format!("{}/port.yaml", app_dir())).is_some());
        assert_eq!(add_override(&dock, "app", "port.yaml", "x"), Err(ProjectError::AlreadyExists));
        assert_eq!(
            add_override(&dock, "app", MAIN_FILE, "x"),
            Err(ProjectError::InvalidFileName(MAIN_FILE.to_owned())),
            "a second compose.yaml is never an override"
        );
        assert_eq!(add_override(&dock, "app", "../x.yaml", "x"), Err(ProjectError::InvalidFileName("../x.yaml".into())));
        assert_eq!(add_override(&dock, "nope", "a.yaml", "x"), Err(ProjectError::NotFound));
    }

    #[test]
    fn save_settings_lists_existing_overrides_and_refuses_bad_or_missing_ones() {
        let dock = Dock::with_project("app", &[(MAIN_FILE, "x"), ("a.yaml", "x"), ("b.yaml", "x")]);
        save_settings(&dock, "app", &names(&["b.yaml", "a.yaml"])).unwrap();
        assert_eq!(load_project(&dock, "app").unwrap().active_overrides, names(&["b.yaml", "a.yaml"]));
        assert_eq!(
            save_settings(&dock, "app", &names(&[MAIN_FILE])),
            Err(ProjectError::InvalidFileName(MAIN_FILE.into()))
        );
        assert_eq!(
            save_settings(&dock, "app", &names(&["a.yaml", "a.yaml"])),
            Err(ProjectError::DuplicateFile("a.yaml".into()))
        );
        assert_eq!(save_settings(&dock, "app", &names(&["gone.yaml"])), Err(ProjectError::FileNotFound));
        assert_eq!(save_settings(&dock, "nope", &[]), Err(ProjectError::NotFound));
    }

    #[test]
    fn delete_file_removes_as_root_and_drops_an_override_from_the_active_list() {
        let settings = settings_text(&names(&["a.yaml", "b.yaml"]));
        let dock = Dock::with_project(
            "app",
            &[(MAIN_FILE, "x"), ("a.yaml", "x"), ("b.yaml", "x"), (SETTINGS_FILE, settings.as_str())],
        );
        delete_file(&dock, &dock, "app", "a.yaml").unwrap();
        assert!(dock.file(&format!("{}/a.yaml", app_dir())).is_none());
        assert_eq!(dock.root_cmds.borrow()[0], ["rm", "-f", "--", "/srv/myvm/compose/app/a.yaml"]);
        let project = load_project(&dock, "app").unwrap();
        assert_eq!(project.active_overrides, names(&["b.yaml"]));
    }

    #[test]
    fn delete_file_refuses_the_main_file_missing_files_and_bad_names_without_a_command() {
        let dock = Dock::with_project("app", &[(MAIN_FILE, "x")]);
        assert_eq!(delete_file(&dock, &dock, "app", MAIN_FILE), Err(ProjectError::MainFileProtected));
        assert_eq!(delete_file(&dock, &dock, "app", "gone.yaml"), Err(ProjectError::FileNotFound));
        assert_eq!(delete_file(&dock, &dock, "app", "../x.yaml"), Err(ProjectError::InvalidFileName("../x.yaml".into())));
        assert_eq!(delete_file(&dock, &dock, "../x", "a.yaml"), Err(ProjectError::InvalidProjectName("../x".into())));
        assert!(dock.root_cmds.borrow().is_empty());
    }

    #[test]
    fn delete_project_runs_rm_as_root_on_the_project_folder_and_reports_failures() {
        let dock = Dock::with_project("app", &[(MAIN_FILE, "x"), ("a.yaml", "x")]);
        delete_project(&dock, "app").unwrap();
        assert_eq!(dock.root_cmds.borrow()[0], ["rm", "-rf", "--", "/srv/myvm/compose/app"]);
        assert_eq!(load_project(&dock, "app"), Err(ProjectError::NotFound));
        assert_eq!(delete_project(&dock, "../x"), Err(ProjectError::InvalidProjectName("../x".into())));
        assert_eq!(dock.root_cmds.borrow().len(), 1, "a bad name runs nothing");

        let failing = Dock { root_exit: 1, ..Dock::new() };
        assert_eq!(delete_project(&failing, "app"), Err(ProjectError::Engine("busy".into())));
    }

    // -----------------------------------------------------------------------------------------
    // Templates and the linter
    // -----------------------------------------------------------------------------------------

    #[test]
    fn every_template_lints_clean_and_has_a_valid_shape() {
        let all = templates();
        let mut ids: Vec<&str> = all.iter().map(|t| t.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), all.len(), "template ids are unique");
        for template in &all {
            let is_project = template.files.iter().any(|f| f.name == MAIN_FILE);
            for file in &template.files {
                if file.name == MAIN_FILE {
                    assert!(lint_yaml(&file.text, true).is_empty(), "{} main: {:?}", template.id, lint_yaml(&file.text, true));
                } else if file.name == ENV_FILE {
                    assert!(is_project, "{}: .env only comes with a project", template.id);
                } else {
                    assert!(valid_override_name(&file.name), "{} override name {}", template.id, file.name);
                    assert!(lint_yaml(&file.text, false).is_empty(), "{}: {:?}", template.id, lint_yaml(&file.text, false));
                }
            }
        }
        assert_eq!(all.iter().filter(|t| t.files.iter().any(|f| f.name == MAIN_FILE)).count(), 2);
        assert_eq!(all.len(), 5, "two projects and three overrides");
    }

    #[test]
    fn the_linter_finds_tabs_empty_files_missing_services_and_duplicate_keys() {
        let kinds = |text: &str, main: bool| -> Vec<(usize, YamlLintKind)> {
            lint_yaml(text, main).into_iter().map(|i| (i.line, i.kind)).collect()
        };
        assert_eq!(kinds("  \n\n", true), vec![(1, YamlLintKind::Empty)]);
        assert_eq!(kinds("services:\n\tapp:\n", true), vec![(2, YamlLintKind::TabIndent)]);
        assert_eq!(kinds("services:\n  app:\n    command: \"a\tb\"\n", true), vec![], "a tab inside a value is fine");
        assert_eq!(kinds("name: x\n", true), vec![(1, YamlLintKind::NoServices)]);
        assert_eq!(kinds("name: x\n", false), vec![], "override files need no services key");
        assert_eq!(
            kinds("services: {}\nvolumes: {}\nservices: {}\n", true),
            vec![(3, YamlLintKind::DuplicateKey("services".into()))]
        );
    }

    #[test]
    fn the_obsolete_version_key_is_information_and_a_trailing_key_at_the_end_is_fine() {
        let issues = lint_yaml("version: '3'\nservices:\n  app:\n    image: x\nvolumes:\n", true);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].is_info(), "{issues:?}");
        assert_eq!(issues[0].kind, YamlLintKind::ObsoleteVersion);
        assert!(lint_yaml("services:\n  app:\n    image: x\nnetworks:", true).is_empty());
    }

    #[test]
    fn the_linter_ignores_comments_blank_lines_and_urls() {
        let text = "# a comment with a\ttab\n\nservices:\n  app:\n    image: \"http://x\"\n";
        assert!(lint_yaml(text, true).is_empty(), "{:?}", lint_yaml(text, true));
    }

    // -----------------------------------------------------------------------------------------
    // Argument builder
    // -----------------------------------------------------------------------------------------

    fn argv(active: &[&str], action: ComposeAction) -> Vec<String> {
        compose_argv("app", &names(active), &action).unwrap()
    }

    fn head(files: &[&str]) -> Vec<String> {
        let mut out: Vec<String> = names(&[
            "docker", "compose", "--project-name", "app", "--project-directory", "/srv/myvm/compose/app", "-f",
            "/srv/myvm/compose/app/compose.yaml",
        ]);
        for file in files {
            out.push("-f".to_owned());
            out.push(format!("/srv/myvm/compose/app/{file}"));
        }
        out
    }

    #[test]
    fn up_with_default_options_uses_plain_progress_and_detached_mode() {
        let up = ComposeAction::Up {
            build: false,
            pull: PullPolicy::Missing,
            recreate: Recreate::Auto,
            remove_orphans: false,
        };
        let mut expected = head(&[]);
        expected.extend(names(&["--progress", "plain", "up", "-d", "--no-color", "--pull", "missing"]));
        assert_eq!(argv(&[], up), expected);
    }

    #[test]
    fn several_override_files_keep_their_order_after_the_main_file() {
        let up = ComposeAction::Up {
            build: true,
            pull: PullPolicy::Always,
            recreate: Recreate::Force,
            remove_orphans: true,
        };
        let mut expected = head(&["port.yaml", "env.yaml", "b.yml"]);
        expected.extend(names(&[
            "--progress", "plain", "up", "-d", "--no-color", "--pull", "always", "--build", "--force-recreate",
            "--remove-orphans",
        ]));
        assert_eq!(argv(&["port.yaml", "env.yaml", "b.yml"], up), expected);
    }

    #[test]
    fn up_can_refuse_to_recreate() {
        let up = ComposeAction::Up {
            build: false,
            pull: PullPolicy::Never,
            recreate: Recreate::Never,
            remove_orphans: false,
        };
        let args = argv(&[], up);
        assert_eq!(args[args.len() - 3..].to_vec(), names(&["--pull", "never", "--no-recreate"]));
    }

    #[test]
    fn down_adds_volumes_only_when_asked() {
        let mut plain = head(&[]);
        plain.extend(names(&["--progress", "plain", "down"]));
        assert_eq!(argv(&[], ComposeAction::Down { volumes: false, remove_orphans: false }), plain);

        let mut full = head(&[]);
        full.extend(names(&["--progress", "plain", "down", "--volumes", "--remove-orphans"]));
        assert_eq!(argv(&[], ComposeAction::Down { volumes: true, remove_orphans: true }), full);
    }

    #[test]
    fn the_other_actions_build_their_subcommands() {
        let tail = |action: ComposeAction| argv(&[], action)[8..].to_vec();
        assert_eq!(tail(ComposeAction::Stop), names(&["stop"]));
        assert_eq!(tail(ComposeAction::Start), names(&["start"]));
        assert_eq!(tail(ComposeAction::Restart), names(&["restart"]));
        assert_eq!(tail(ComposeAction::Pull), names(&["--progress", "plain", "pull"]));
        assert_eq!(tail(ComposeAction::Ps), names(&["ps", "--all", "--format", "json"]));
        assert_eq!(tail(ComposeAction::Config { quiet: false }), names(&["config"]));
        assert_eq!(tail(ComposeAction::Config { quiet: true }), names(&["config", "--quiet"]));
        assert_eq!(tail(ComposeAction::Logs { tail: 50 }), names(&["logs", "--no-color", "--tail", "50"]));
    }

    #[test]
    fn bad_or_duplicate_override_names_are_refused_before_any_command() {
        let up = ComposeAction::Up { build: false, pull: PullPolicy::Missing, recreate: Recreate::Auto, remove_orphans: false };
        assert_eq!(
            compose_argv("app", &names(&["compose.yaml"]), &up),
            Err(ProjectError::InvalidFileName("compose.yaml".into()))
        );
        assert_eq!(
            compose_argv("app", &names(&["../x.yaml"]), &up),
            Err(ProjectError::InvalidFileName("../x.yaml".into()))
        );
        assert_eq!(
            compose_argv("app", &names(&["a.yaml", "a.yaml"]), &up),
            Err(ProjectError::DuplicateFile("a.yaml".into()))
        );
        assert_eq!(compose_argv("../x", &[], &up), Err(ProjectError::InvalidProjectName("../x".into())));
    }

    #[test]
    fn the_compose_environment_points_at_the_engine_and_turns_colour_off() {
        assert_eq!(
            compose_env(),
            names(&[
                "DOCKER_HOST=tcp://127.0.0.1:2375",
                "COMPOSE_ANSI=never",
                "COMPOSE_MENU=false",
                "NO_COLOR=1",
                "HOME=/tmp",
            ])
        );
    }

    // -----------------------------------------------------------------------------------------
    // Classification and the run
    // -----------------------------------------------------------------------------------------

    #[test]
    fn lines_are_classified_as_progress_errors_warnings_or_plain() {
        for progress in [
            "Container myproj-web-1  Started",
            " ✔ Container myproj-web-1  Created",
            "Network myproj_default  Created",
            "Container myproj-web-1  Removing",
            "web Pulling",
            "2d1a3c Pull complete",
        ] {
            assert_eq!(classify_line(progress), LineKind::Progress, "{progress}");
        }
        for error in [
            "Container myproj-web-1  Error",
            "Error response from daemon: no such image: nope",
            "error: services.web.ports must be a list",
            "denied: requested access to the resource is denied",
            "failed to solve: nginx:nope",
        ] {
            assert_eq!(classify_line(error), LineKind::Error, "{error}");
        }
        assert_eq!(classify_line("WARN[0000] the attribute `version` is obsolete"), LineKind::Warning);
        assert_eq!(classify_line("level=warning msg=\"x\""), LineKind::Warning);
        assert_eq!(classify_line("Pulling fs layer"), LineKind::Plain);
        assert_eq!(classify_line("hello world"), LineKind::Plain);
    }

    /// A fake engine: the dock state, the chunks a run streams, its exit code, and what it captures.
    struct FakeEngine {
        state: Result<String, String>,
        chunks: Vec<StreamChunk>,
        exit: i64,
        stream_error: Option<String>,
        capture: Result<ExecOutput, String>,
        seen: RefCell<Vec<Vec<String>>>,
    }

    impl FakeEngine {
        fn running() -> Self {
            Self {
                state: Ok("running".to_owned()),
                chunks: Vec::new(),
                exit: 0,
                stream_error: None,
                capture: Ok(ExecOutput { exit_code: 0, stdout: vec![], stderr: vec![] }),
                seen: RefCell::new(Vec::new()),
            }
        }
    }

    impl ComposeEngine for FakeEngine {
        fn stream(
            &self,
            argv: &[String],
            _env: &[String],
            on_chunk: &mut dyn FnMut(StreamChunk),
            cancel: &dyn Fn() -> bool,
        ) -> Result<i64, String> {
            self.seen.borrow_mut().push(argv.to_vec());
            if let Some(error) = &self.stream_error {
                return Err(error.clone());
            }
            for chunk in &self.chunks {
                if cancel() {
                    return Err(api::CANCELLED.to_owned());
                }
                on_chunk(chunk.clone());
            }
            Ok(self.exit)
        }

        fn capture(&self, argv: &[String], _env: &[String]) -> Result<ExecOutput, String> {
            self.seen.borrow_mut().push(argv.to_vec());
            self.capture.clone()
        }

        fn dock_state(&self) -> Result<String, String> {
            self.state.clone()
        }
    }

    fn out(stream: Stream, text: &str) -> StreamChunk {
        StreamChunk { stream, bytes: text.as_bytes().to_vec() }
    }

    fn up_action() -> ComposeAction {
        ComposeAction::Up { build: false, pull: PullPolicy::Missing, recreate: Recreate::Auto, remove_orphans: false }
    }

    #[test]
    fn a_run_streams_classified_lines_even_when_a_line_is_split_across_chunks() {
        let engine = FakeEngine {
            chunks: vec![out(Stream::Stdout, "Container web  Sta"), out(Stream::Stdout, "rted\nweb Pulling\n")],
            ..FakeEngine::running()
        };
        let mut lines = Vec::new();
        let result = run_action(&engine, "app", &[], &up_action(), &mut |l| lines.push(l), &|| false);
        assert_eq!(result, Ok(RunOutcome { exit_code: 0 }));
        let texts: Vec<(&str, LineKind)> = lines.iter().map(|l| (l.text.as_str(), l.kind)).collect();
        assert_eq!(texts, vec![("Container web  Started", LineKind::Progress), ("web Pulling", LineKind::Progress)]);
        assert!(engine.seen.borrow()[0].contains(&"up".to_owned()));
    }

    #[test]
    fn a_non_zero_exit_is_failed_with_the_last_error_line() {
        let engine = FakeEngine {
            chunks: vec![
                out(Stream::Stderr, "Error response from daemon: no such image: nope\n"),
                out(Stream::Stdout, "Container web  Starting\nlast words"),
            ],
            exit: 1,
            ..FakeEngine::running()
        };
        let mut lines = Vec::new();
        let result = run_action(&engine, "app", &[], &up_action(), &mut |l| lines.push(l), &|| false);
        assert_eq!(
            result,
            Err(ComposeError::Failed {
                exit_code: 1,
                last_error_line: Some("Error response from daemon: no such image: nope".to_owned()),
            })
        );
        assert_eq!(lines.last().map(|l| l.text.as_str()), Some("last words"), "the unfinished tail is flushed");
    }

    #[test]
    fn a_run_refuses_a_stopped_dock_and_an_unknown_state_is_not_treated_as_running() {
        let stopped = FakeEngine { state: Ok("exited".into()), ..FakeEngine::running() };
        assert_eq!(
            run_action(&stopped, "app", &[], &up_action(), &mut |_| {}, &|| false),
            Err(ComposeError::DockNotRunning)
        );
        assert!(stopped.seen.borrow().is_empty(), "nothing runs in a stopped dock");

        let broken = FakeEngine { state: Err("no socket".into()), ..FakeEngine::running() };
        assert_eq!(
            run_action(&broken, "app", &[], &up_action(), &mut |_| {}, &|| false),
            Err(ComposeError::Engine("no socket".into()))
        );
    }

    #[test]
    fn cancel_and_engine_errors_are_reported_as_such() {
        let chunks = vec![out(Stream::Stdout, "a\n")];
        let cancelled = FakeEngine { chunks: chunks.clone(), ..FakeEngine::running() };
        assert_eq!(
            run_action(&cancelled, "app", &[], &up_action(), &mut |_| {}, &|| true),
            Err(ComposeError::Cancelled)
        );
        let failing = FakeEngine { stream_error: Some("read exec output: reset".into()), ..FakeEngine::running() };
        assert_eq!(
            run_action(&failing, "app", &[], &up_action(), &mut |_| {}, &|| false),
            Err(ComposeError::Engine("read exec output: reset".into()))
        );
    }

    #[test]
    fn a_run_with_a_bad_override_name_runs_no_command() {
        let engine = FakeEngine::running();
        let result = run_action(&engine, "app", &names(&["compose.yaml"]), &up_action(), &mut |_| {}, &|| false);
        assert_eq!(result, Err(ComposeError::Invalid(ProjectError::InvalidFileName("compose.yaml".into()))));
        assert!(engine.seen.borrow().is_empty());
    }

    #[test]
    fn a_session_moves_from_idle_to_running_to_done_or_failed() {
        let mut session = ComposeSession::new();
        assert_eq!(session.phase(), &ComposePhase::Idle);
        assert!(!session.finished(Ok(RunOutcome { exit_code: 0 })), "nothing to finish while idle");
        assert!(session.start(ComposeAction::Ps));
        assert!(!session.start(ComposeAction::Pull), "a second start is refused while running");
        session.line(ComposeLine { stream: Stream::Stdout, text: "x".into(), kind: LineKind::Plain });
        assert!(session.finished(Ok(RunOutcome { exit_code: 0 })));
        assert_eq!(session.phase(), &ComposePhase::Done(0));
        assert_eq!(session.log().len(), 1, "the log stays after the run");

        assert!(session.start(ComposeAction::Stop));
        assert_eq!(session.log().len(), 0, "a new run clears the log");
        assert!(session.finished(Err(ComposeError::Cancelled)));
        assert_eq!(session.phase(), &ComposePhase::Failed(ComposeError::Cancelled));
        assert!(session.start(ComposeAction::Restart), "a failed run can be started again");
    }

    // -----------------------------------------------------------------------------------------
    // Parsers
    // -----------------------------------------------------------------------------------------

    const PS_LINES: &str = concat!(
        r#"{"ID":"3f1c9a2b7d10","Name":"demo-web-1","Command":"\"/docker-entrypoint.…\"","Project":"demo","Service":"web","State":"running","Health":"","ExitCode":0,"Publishers":[{"URL":"0.0.0.0","TargetPort":80,"PublishedPort":18095,"Protocol":"tcp"},{"URL":"::","TargetPort":80,"PublishedPort":18095,"Protocol":"tcp"}],"Status":"Up 3 seconds","Image":"nginx:alpine","RunningFor":"3 seconds ago","Ports":"0.0.0.0:18095->80/tcp, [::]:18095->80/tcp"}"#,
        "\n",
        r#"{"ID":"9a0e7c1d5b22","Name":"demo-db-1","Project":"demo","Service":"db","State":"exited","Health":"","ExitCode":1,"Publishers":[{"URL":"","TargetPort":5432,"PublishedPort":0,"Protocol":"tcp"}],"Status":"Exited (1) 2 seconds ago","Image":"postgres:16-alpine"}"#,
        "\n",
    );

    #[test]
    fn ps_lines_are_parsed_with_publishers_as_ports() {
        let services = parse_ps_json(PS_LINES);
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].service, "web");
        assert_eq!(services[0].name, "demo-web-1");
        assert_eq!(services[0].state, "running");
        assert_eq!(services[0].status_text, "Up 3 seconds");
        assert_eq!(services[0].image, "nginx:alpine");
        assert_eq!(services[0].ports, names(&["0.0.0.0:18095->80/tcp", ":::18095->80/tcp"]));
        assert_eq!(services[1].ports, names(&["5432/tcp"]), "an unpublished port has no host part");
    }

    #[test]
    fn a_json_array_gives_the_same_services() {
        let array = format!("[{}]", PS_LINES.trim().replace("}\n{", "},{"));
        assert_eq!(parse_ps_json(&array), parse_ps_json(PS_LINES));
    }

    #[test]
    fn ports_fall_back_to_the_ports_text_and_missing_fields_are_empty() {
        let text = r#"{"Service":"api","Ports":"0.0.0.0:8080->80/tcp, [::]:8080->80/tcp"}"#;
        let services = parse_ps_json(text);
        assert_eq!(services[0].ports, names(&["0.0.0.0:8080->80/tcp", "[::]:8080->80/tcp"]));
        assert_eq!(services[0].state, "");
        assert_eq!(services[0].name, "");
        assert_eq!(services[0].health, "");
    }

    #[test]
    fn garbage_and_empty_ps_output_give_no_services() {
        assert!(parse_ps_json("").is_empty());
        assert!(parse_ps_json("not json\n[oops").is_empty());
        let mixed = format!("not json\n{}", PS_LINES.lines().next().unwrap());
        assert_eq!(parse_ps_json(&mixed).len(), 1, "a bad line is skipped, the good one kept");
    }

    #[test]
    fn the_summary_counts_running_exited_and_unhealthy_services() {
        let mut services = parse_ps_json(PS_LINES);
        assert_eq!(
            summarize(&services),
            ProjectSummary { running: 1, total: 2, all_running: false, any_exited: true, unhealthy: 0 }
        );
        services[1].state = "running".into();
        services[1].health = "unhealthy".into();
        let summary = summarize(&services);
        assert!(summary.all_running);
        assert_eq!(summary.unhealthy, 1);
        assert!(!summarize(&[]).all_running, "no services is not all running");
    }

    #[test]
    fn config_errors_name_their_line_or_their_message() {
        assert_eq!(
            parse_config_problem("yaml: line 12: mapping values are not allowed in this context\n"),
            ComposeProblem { line: Some(12), text: "mapping values are not allowed in this context".into() }
        );
        assert_eq!(
            parse_config_problem("validating /srv/myvm/compose/demo/compose.yaml: services.web.ports must be a list\n"),
            ComposeProblem { line: None, text: "services.web.ports must be a list".into() }
        );
        assert_eq!(
            parse_config_problem("Error: no configuration file provided\n"),
            ComposeProblem { line: None, text: "no configuration file provided".into() }
        );
        assert_eq!(parse_config_problem(""), ComposeProblem::default());
    }

    #[test]
    fn merged_preview_returns_the_yaml_and_the_warnings() {
        let engine = FakeEngine {
            capture: Ok(ExecOutput {
                exit_code: 0,
                stdout: b"services:\n  app:\n    image: nginx:alpine\n".to_vec(),
                stderr: b"WARN the attribute `version` is obsolete\n".to_vec(),
            }),
            ..FakeEngine::running()
        };
        let preview = merged_preview(&engine, "app", &[]).unwrap();
        assert!(preview.yaml.contains("nginx:alpine"));
        assert_eq!(preview.warnings, names(&["WARN the attribute `version` is obsolete"]));
    }

    #[test]
    fn a_failed_config_is_the_parsed_problem_and_an_engine_failure_is_its_text() {
        let bad = FakeEngine {
            capture: Ok(ExecOutput {
                exit_code: 1,
                stdout: vec![],
                stderr: b"yaml: line 3: did not find expected key\n".to_vec(),
            }),
            ..FakeEngine::running()
        };
        assert_eq!(
            merged_preview(&bad, "app", &[]),
            Err(ComposeProblem { line: Some(3), text: "did not find expected key".into() })
        );
        let down = FakeEngine { capture: Err("container not running".into()), ..FakeEngine::running() };
        assert_eq!(
            merged_preview(&down, "app", &[]),
            Err(ComposeProblem { line: None, text: "container not running".into() })
        );
    }

    #[test]
    fn fetch_status_parses_ps_and_reports_the_last_error_line() {
        let ok = FakeEngine {
            capture: Ok(ExecOutput { exit_code: 0, stdout: PS_LINES.as_bytes().to_vec(), stderr: vec![] }),
            ..FakeEngine::running()
        };
        assert_eq!(fetch_status(&ok, "app", &[]).unwrap().len(), 2);

        let failed = FakeEngine {
            capture: Ok(ExecOutput {
                exit_code: 1,
                stdout: vec![],
                stderr: b"first\n\nlast problem\n".to_vec(),
            }),
            ..FakeEngine::running()
        };
        assert_eq!(
            fetch_status(&failed, "app", &[]),
            Err(ComposeError::Failed { exit_code: 1, last_error_line: Some("last problem".into()) })
        );
    }
}
