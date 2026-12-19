//! Dockerfiles in the dock (doc section 3.9, phase 2b slice C1): projects kept under `/srv/myvm/dockerfiles`, starter
//! templates, a linter for the common mistakes, the base images a file pulls, and the build of a Dockerfile into an
//! image with its output streamed.
//!
//! A build sends only the Dockerfile as its context, so a `COPY` or `ADD` of a local file cannot work and the linter says
//! so. Projects are stored with the files engine in the dock's container (`myvm-dock`). The dock runs unprivileged, so a
//! project's files are root-owned, and deleting one runs `rm` as root through [`RootExec`].


use crate::api::{self, BuildOptions, ExecOutput};
use crate::appimage::context_tar;
use crate::common::DOCK_CONTAINER;
use crate::files::{self, FileEngine, FileError, MAX_TEXT_BYTES};
use crate::log_buffer::LogBuffer;
use crate::pkgmgr::{self, PkgError};

/// Where the dock keeps its Dockerfile projects: one folder per project.
pub const PROJECTS_DIR: &str = "/srv/myvm/dockerfiles";
/// The file name inside a project folder.
pub const DOCKERFILE: &str = "Dockerfile";
/// Longest project name.
pub const PROJECT_NAME_MAX: usize = 63;
/// Longest name that [`unique_project_name`] proposes from text, before any number.
const PROPOSED_NAME_MAX: usize = 60;

/// A saved Dockerfile: its folder name and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerfileProject {
    pub name: String,
    pub text: String,
}

/// Why a project operation failed. The UI words it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectError {
    /// The name is not `[a-z0-9][a-z0-9_.-]{0,62}`.
    InvalidName(String),
    /// No project of that name.
    NotFound,
    /// The files engine refused the file operation.
    Storage(FileError),
    /// The engine failed while deleting. The text is the engine's.
    Engine(String),
}

/// Whether `name` is a valid project name: a lowercase letter or digit first, then up to 62 of letters, digits, `_`,
/// `.` and `-`.
pub fn valid_project_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let first_ok = bytes.next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    first_ok
        && name.len() <= PROJECT_NAME_MAX
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-'))
}

/// The path of project `name`'s Dockerfile on the dock, after the name is checked.
pub fn project_path(name: &str) -> Result<String, ProjectError> {
    if !valid_project_name(name) {
        return Err(ProjectError::InvalidName(name.to_owned()));
    }
    Ok(format!("{PROJECTS_DIR}/{name}/{DOCKERFILE}"))
}

/// A project name that is not in `existing`: `base` made valid (lowercase, other characters as `-`, no leading or
/// trailing `-`), then `base-2`, `base-3`, ... until it is free.
pub fn unique_project_name(existing: &[String], base: &str) -> String {
    let mapped: String = base
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { '-' })
        .collect();
    let cut: String = mapped.trim_matches('-').chars().take(PROPOSED_NAME_MAX).collect();
    let stem = match cut.trim_end_matches('-') {
        "" => "project".to_owned(),
        text => text.to_owned(),
    };
    let mut candidate = stem.clone();
    let mut number = 2;
    while existing.contains(&candidate) {
        candidate = format!("{stem}-{number}");
        number += 1;
    }
    candidate
}

/// The project names in the dock, in listing order. A folder whose name is not a valid project name is skipped, and a
/// missing projects folder is an empty list.
pub fn list_projects(engine: &dyn FileEngine) -> Result<Vec<String>, ProjectError> {
    match files::list_dir(engine, DOCK_CONTAINER, PROJECTS_DIR) {
        Ok(entries) => Ok(entries
            .into_iter()
            .filter(|e| e.is_dir && valid_project_name(&e.name))
            .map(|e| e.name)
            .collect()),
        Err(FileError::NotFound) => Ok(Vec::new()),
        Err(error) => Err(ProjectError::Storage(error)),
    }
}

/// Read project `name`.
pub fn load_project(engine: &dyn FileEngine, name: &str) -> Result<DockerfileProject, ProjectError> {
    let path = project_path(name)?;
    match files::read_file(engine, DOCK_CONTAINER, &path, MAX_TEXT_BYTES) {
        Ok(file) => Ok(DockerfileProject { name: name.to_owned(), text: file.text }),
        Err(FileError::NotFound) => Err(ProjectError::NotFound),
        Err(error) => Err(ProjectError::Storage(error)),
    }
}

/// Save `text` as project `name`, creating its folder when it does not exist. An existing file keeps its mode.
pub fn save_project(engine: &dyn FileEngine, name: &str, text: &str) -> Result<(), ProjectError> {
    let path = project_path(name)?;
    files::write_file(engine, DOCK_CONTAINER, &path, None, text, true).map_err(ProjectError::Storage)
}

/// Run a command as root in the dock. Deleting a project needs it, since its files are root-owned.
pub trait RootExec {
    fn exec_root(&self, container: &str, cmd: &[String]) -> Result<ExecOutput, String>;
}

/// The real engine, reached on `127.0.0.1:port`.
pub struct RootLive {
    pub port: u16,
}

impl RootExec for RootLive {
    fn exec_root(&self, container: &str, cmd: &[String]) -> Result<ExecOutput, String> {
        api::exec_capture_as(self.port, container, cmd, Some("root"), files::EXEC_TIMEOUT)
    }
}

/// Delete project `name`: its folder and everything in it, removed as root in the dock. A name that is not valid is
/// refused without a command.
pub fn delete_project(exec: &dyn RootExec, name: &str) -> Result<(), ProjectError> {
    let path = project_path(name)?;
    let dir = path.trim_end_matches(&format!("/{DOCKERFILE}")).to_owned();
    let cmd = ["rm".to_owned(), "-rf".to_owned(), "--".to_owned(), dir];
    let out = exec.exec_root(DOCK_CONTAINER, &cmd).map_err(ProjectError::Engine)?;
    if out.exit_code == 0 {
        Ok(())
    } else {
        Err(ProjectError::Engine(String::from_utf8_lossy(&out.stderr).trim().to_owned()))
    }
}

/// A starter Dockerfile. `id` is stable (the UI keys on it); `title_key` is the string key of its title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerfileTemplate {
    pub id: &'static str,
    pub title_key: &'static str,
    pub text: String,
}

/// The starter templates. Each one lints clean.
pub fn templates() -> Vec<DockerfileTemplate> {
    vec![
        DockerfileTemplate {
            id: "alpine",
            title_key: "dockerfile.template.alpine",
            text: "FROM alpine:3.25\nRUN apk add --no-cache curl jq\n".to_owned(),
        },
        DockerfileTemplate {
            id: "debian-slim",
            title_key: "dockerfile.template.debian",
            text: "FROM debian:bookworm-slim\n\
                   RUN apt-get update \\\n \
                   && apt-get install -y --no-install-recommends curl \\\n \
                   && rm -rf /var/lib/apt/lists/*\n"
                .to_owned(),
        },
        DockerfileTemplate {
            id: "node",
            title_key: "dockerfile.template.node",
            text: "FROM node:22-alpine\nWORKDIR /app\nCMD [\"node\", \"--version\"]\n".to_owned(),
        },
        DockerfileTemplate {
            id: "python",
            title_key: "dockerfile.template.python",
            text: "FROM python:3.13-alpine\nWORKDIR /app\nCMD [\"python3\", \"--version\"]\n".to_owned(),
        },
    ]
}

/// The Alpine template with `packages` in its `apk add` line. Each name is checked first, so the line holds only valid
/// names.
pub fn alpine_with_packages(packages: &[String]) -> Result<String, PkgError> {
    pkgmgr::check_packages(packages)?;
    Ok(format!("FROM alpine:3.25\nRUN apk add --no-cache {}\n", packages.join(" ")))
}

/// A file that starts from `image` (an existing image or tag). `None` when the name is empty or has a space or a control
/// character in it, since either would break the `FROM` line.
pub fn derive_template(image: &str) -> Option<DockerfileTemplate> {
    if image.is_empty() || image.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control()) {
        return None;
    }
    Some(DockerfileTemplate {
        id: "derive",
        title_key: "dockerfile.template.derive",
        text: format!("FROM {image}\n# Add the steps you need below, for example:\n# RUN apk add --no-cache curl\n"),
    })
}

/// What the linter found wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LintKind {
    /// There is no `FROM` at all, so there is no base image.
    NoFrom,
    /// An instruction other than `ARG` comes before the first `FROM`.
    FromNotFirst,
    /// An instruction word the Dockerfile format does not have. The text is the word, upper-cased.
    UnknownInstruction(String),
    /// An instruction with no arguments. The text is the instruction word, upper-cased.
    EmptyInstruction(String),
    /// A line ends with `\` but the file ends first.
    UnterminatedContinuation,
    /// A `COPY` or `ADD` of a local path. The build context holds only the Dockerfile, so the file is not there.
    CopyNeedsContext,
}

/// One problem and the line it is on (counted from 1; a continued instruction is on the line it starts on).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintIssue {
    pub line: usize,
    pub kind: LintKind,
}

/// The instruction words of the Dockerfile format.
const INSTRUCTIONS: &[&str] = &[
    "ADD", "ARG", "CMD", "COPY", "ENTRYPOINT", "ENV", "EXPOSE", "FROM", "HEALTHCHECK", "LABEL", "MAINTAINER", "ONBUILD",
    "RUN", "SHELL", "STOPSIGNAL", "USER", "VOLUME", "WORKDIR",
];

/// An instruction after its continuation lines are joined: the line it starts on, and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Logical {
    line: usize,
    text: String,
}

/// Join the continued lines of `text`. Blank lines and comments are skipped, also inside a continuation (as Docker
/// does). Returns the instructions, and the start line of a continuation that the file ends in, if there is one.
fn logical_lines(text: &str) -> (Vec<Logical>, Option<usize>) {
    let mut out = Vec::new();
    let mut current: Option<Logical> = None;
    for (index, raw) in text.lines().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (body, continued) = match trimmed.strip_suffix('\\') {
            Some(body) => (body.trim_end(), true),
            None => (trimmed, false),
        };
        let entry = current.get_or_insert_with(|| Logical { line: index + 1, text: String::new() });
        if !entry.text.is_empty() && !body.is_empty() {
            entry.text.push(' ');
        }
        entry.text.push_str(body);
        if !continued {
            out.extend(current.take());
        }
    }
    let open = current.map(|entry| entry.line);
    (out, open)
}

/// The instruction word (upper-cased) and its arguments.
fn split_instruction(text: &str) -> (String, &str) {
    let (word, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    (word.to_ascii_uppercase(), rest.trim())
}

/// The `COPY` or `ADD` arguments, read as the JSON array form or as plain words, and whether a `--from=` flag names a stage
/// or image. The sources are the words before the destination, without flags.
fn copy_sources(args: &str) -> (bool, Vec<String>) {
    let words: Vec<String> = if args.starts_with('[') {
        serde_json::from_str::<Vec<String>>(args).unwrap_or_default()
    } else {
        args.split_whitespace().map(str::to_owned).collect()
    };
    let from_stage = words.iter().any(|w| w.starts_with("--from"));
    let mut sources: Vec<String> = words.into_iter().filter(|w| !w.starts_with("--")).collect();
    sources.pop();
    (from_stage, sources)
}

fn is_url(text: &str) -> bool {
    text.starts_with("http://") || text.starts_with("https://")
}

/// Check `text` for the mistakes that stop a build or make it do nothing. The issues come in file order.
pub fn lint(text: &str) -> Vec<LintIssue> {
    let (instructions, open) = logical_lines(text);
    let mut issues = Vec::new();
    if let Some(line) = open {
        issues.push(LintIssue { line, kind: LintKind::UnterminatedContinuation });
    }
    let has_from = instructions.iter().any(|i| split_instruction(&i.text).0 == "FROM");
    if !has_from {
        let line = instructions.first().map_or(1, |i| i.line);
        issues.push(LintIssue { line, kind: LintKind::NoFrom });
    }
    // Only the first instruction that comes before the first FROM is reported (ARG is allowed there).
    let mut seen_from = false;
    let mut reported_order = false;
    for instruction in &instructions {
        let (word, args) = split_instruction(&instruction.text);
        let line = instruction.line;
        if !INSTRUCTIONS.contains(&word.as_str()) {
            issues.push(LintIssue { line, kind: LintKind::UnknownInstruction(word) });
            continue;
        }
        if args.is_empty() {
            issues.push(LintIssue { line, kind: LintKind::EmptyInstruction(word.clone()) });
        }
        if word == "FROM" {
            seen_from = true;
        } else if word != "ARG" && has_from && !seen_from && !reported_order {
            issues.push(LintIssue { line, kind: LintKind::FromNotFirst });
            reported_order = true;
        }
        if matches!(word.as_str(), "COPY" | "ADD") && !args.is_empty() {
            let (from_stage, sources) = copy_sources(args);
            // A source that is a URL (ADD only) is fetched, not read from the context.
            let local = sources.iter().any(|s| !(word == "ADD" && is_url(s)));
            if !from_stage && local && !sources.is_empty() {
                issues.push(LintIssue { line, kind: LintKind::CopyNeedsContext });
            }
        }
    }
    issues
}

/// The base images a Dockerfile pulls, in order and without repeats: the image of each `FROM` that is not `scratch`,
/// not a stage name declared by an earlier `AS`, and not a variable. A `--platform=` flag is skipped.
pub fn parse_froms(text: &str) -> Vec<String> {
    let (instructions, _) = logical_lines(text);
    let mut stages: Vec<String> = Vec::new();
    let mut images: Vec<String> = Vec::new();
    for instruction in &instructions {
        let (word, args) = split_instruction(&instruction.text);
        if word != "FROM" {
            continue;
        }
        let words: Vec<&str> = args.split_whitespace().filter(|w| !w.starts_with("--")).collect();
        let Some(image) = words.first().copied() else { continue };
        // A stage name counts only for FROMs after the one that declares it, so the check comes before the new name.
        let is_stage = stages.contains(&image.to_ascii_lowercase());
        if image != "scratch" && !is_stage && !image.contains('$') && !images.iter().any(|i| i == image) {
            images.push(image.to_owned());
        }
        if let Some(name) = words.iter().position(|w| w.eq_ignore_ascii_case("AS")).and_then(|pos| words.get(pos + 1)) {
            stages.push(name.to_ascii_lowercase());
        }
    }
    images
}

/// A build request: the tag to make, the Dockerfile's text, and the options.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuildForm {
    /// The image name and tag, such as `myvm/app:1`. The tag is `latest` when left out.
    pub tag: String,
    /// The saved project this text came from, if any (for the UI).
    pub project_name: Option<String>,
    pub text: String,
    pub no_cache: bool,
    pub pull: bool,
}

/// Why a build did not produce an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildFailure {
    /// The tag is not a valid image name and tag.
    InvalidTag,
    /// The Dockerfile is empty.
    EmptyDockerfile,
    /// The user cancelled. The engine stops the build when the connection closes.
    Cancelled,
    /// The build ended without naming an image.
    NoImageId,
    /// The engine failed. The text is the engine's message.
    Engine(String),
}

/// Whether `tag` is a repository with an optional `:tag`, both valid. The last `:` after the last `/` starts the tag.
pub fn valid_build_tag(tag: &str) -> bool {
    let last_slash = tag.rfind('/').map_or(0, |i| i + 1);
    let (repo, image_tag) = match tag[last_slash..].rfind(':') {
        Some(i) => (&tag[..last_slash + i], Some(&tag[last_slash + i + 1..])),
        None => (tag, None),
    };
    api::valid_image_repo(repo) && image_tag.is_none_or(api::valid_image_tag)
}

/// Check a build form before it is sent: a valid tag and a Dockerfile with some text.
pub fn check_build_form(form: &BuildForm) -> Result<(), BuildFailure> {
    if !valid_build_tag(&form.tag) {
        return Err(BuildFailure::InvalidTag);
    }
    if form.text.trim().is_empty() {
        return Err(BuildFailure::EmptyDockerfile);
    }
    Ok(())
}

/// Build the form's Dockerfile into its tag on the engine at `port`. The context is a tar with the Dockerfile only.
/// `on_line` gets each line of output as it arrives, and `cancel` is checked while it arrives. The image id comes from
/// the stream when the build names it.
pub fn run_build(
    port: u16,
    form: &BuildForm,
    on_line: &mut dyn FnMut(String),
    cancel: &dyn Fn() -> bool,
) -> Result<String, BuildFailure> {
    check_build_form(form)?;
    let context = context_tar(&form.text);
    let options = BuildOptions { no_cache: form.no_cache, pull: form.pull };
    match api::build_stream(port, &form.tag, options, &[], &context, on_line, cancel) {
        Ok(Some(id)) => Ok(id),
        Ok(None) => Err(BuildFailure::NoImageId),
        Err(message) if message == api::CANCELLED => Err(BuildFailure::Cancelled),
        Err(message) => Err(BuildFailure::Engine(message)),
    }
}

/// Where a build is.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BuildPhase {
    /// Editing; the build can start when the form checks.
    #[default]
    Editing,
    /// The build is running.
    Building,
    /// The image was built.
    Done { tag: String, image_id: String },
    /// The build failed or was cancelled.
    Failed(BuildFailure),
}

/// The state of the build box: the form, the phase, and the log (the newest lines, kept as the install log keeps them).
#[derive(Debug, Clone, Default)]
pub struct BuildSession {
    form: BuildForm,
    phase: BuildPhase,
    log: LogBuffer<String>,
}

impl BuildSession {
    pub fn new(form: BuildForm) -> Self {
        Self { form, phase: BuildPhase::Editing, log: LogBuffer::default() }
    }

    pub fn form(&self) -> &BuildForm {
        &self.form
    }

    pub fn phase(&self) -> &BuildPhase {
        &self.phase
    }

    pub fn log(&self) -> &LogBuffer<String> {
        &self.log
    }

    /// Change the form. Not while a build runs; returns whether the change was made.
    pub fn edit(&mut self, change: impl FnOnce(&mut BuildForm)) -> bool {
        if matches!(self.phase, BuildPhase::Building) {
            return false;
        }
        change(&mut self.form);
        true
    }

    /// Whether a build can start: none is running, and the form checks.
    pub fn can_run(&self) -> bool {
        !matches!(self.phase, BuildPhase::Building) && check_build_form(&self.form).is_ok()
    }

    /// Start a build: clears the log and returns the form to run. Refused while one runs, and when the form does not check.
    pub fn start(&mut self) -> Result<BuildForm, BuildFailure> {
        if matches!(self.phase, BuildPhase::Building) {
            return Err(BuildFailure::Engine("a build is already running".to_owned()));
        }
        check_build_form(&self.form)?;
        self.log.clear();
        self.phase = BuildPhase::Building;
        Ok(self.form.clone())
    }

    /// Add an output line. Lines are kept in every phase.
    pub fn line(&mut self, line: String) {
        self.log.push(line);
    }

    /// The build ended. Only while `Building`: an image id goes to `Done`, an error to `Failed`.
    pub fn finished(&mut self, result: Result<String, BuildFailure>) {
        if matches!(self.phase, BuildPhase::Building) {
            self.phase = match result {
                Ok(image_id) => BuildPhase::Done { tag: self.form.tag.clone(), image_id },
                Err(failure) => BuildPhase::Failed(failure),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::{chunked_reply, scripted_engine};
    use crate::api::PathStat;
    use crate::tar::{self, TarBuilder, UnpackLimits};
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};

    fn kinds(text: &str) -> Vec<(usize, LintKind)> {
        lint(text).into_iter().map(|i| (i.line, i.kind)).collect()
    }

    #[test]
    fn project_names_follow_the_folder_rule() {
        for ok in ["app", "my-app_2.v1", "9lives", "a"] {
            assert!(valid_project_name(ok), "{ok} should be valid");
        }
        let long = "a".repeat(PROJECT_NAME_MAX + 1);
        for bad in ["", "-app", ".app", "App", "a b", "a/b", "a:b", long.as_str()] {
            assert!(!valid_project_name(bad), "{bad} should be refused");
        }
        assert_eq!(project_path("app").unwrap(), "/srv/myvm/dockerfiles/app/Dockerfile");
        assert_eq!(project_path("../x"), Err(ProjectError::InvalidName("../x".to_owned())));
    }

    #[test]
    fn unique_names_are_valid_and_numbered_past_taken_ones() {
        let existing = vec!["app".to_owned(), "app-2".to_owned()];
        assert_eq!(unique_project_name(&existing, "app"), "app-3");
        assert_eq!(unique_project_name(&existing, "New Dock!"), "new-dock");
        assert_eq!(unique_project_name(&[], "--x"), "x");
        assert_eq!(unique_project_name(&[], "!!!"), "project");
        assert!(valid_project_name(&unique_project_name(&[], &"Q".repeat(200))));
    }

    /// The dock's files for the storage tests: folders and files (their text), the uploads it received, and the
    /// commands it was asked to run as root.
    struct Dock {
        dirs: RefCell<BTreeSet<String>>,
        files: RefCell<BTreeMap<String, String>>,
        uploads: RefCell<Vec<String>>,
        removed: RefCell<Vec<Vec<String>>>,
        delete_exit: i64,
    }

    impl Dock {
        fn new() -> Self {
            Self {
                dirs: RefCell::new(BTreeSet::from(["/".to_owned()])),
                files: RefCell::new(BTreeMap::new()),
                uploads: RefCell::new(Vec::new()),
                removed: RefCell::new(Vec::new()),
                delete_exit: 0,
            }
        }

        /// A dock with the projects folder and one project `name` holding `text`.
        fn with_project(name: &str, text: &str) -> Self {
            let dock = Self::new();
            dock.make_dirs(&format!("{PROJECTS_DIR}/{name}"));
            dock.files.borrow_mut().insert(format!("{PROJECTS_DIR}/{name}/{DOCKERFILE}"), text.to_owned());
            dock
        }

        /// Add `path` and its parents as folders, as `mkdir -p` does.
        fn make_dirs(&self, path: &str) {
            let mut current = String::new();
            for part in path.split('/').filter(|p| !p.is_empty()) {
                current = format!("{current}/{part}");
                self.dirs.borrow_mut().insert(current.clone());
            }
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
            let files = self.files.borrow();
            let text = files.get(path).ok_or("no such file")?;
            let mut tar = TarBuilder::new();
            tar.add_file(files::basename(path), 0o644, text.as_bytes())?;
            Ok(tar.finish())
        }

        fn put_archive(&self, _container: &str, dir: &str, archive: &[u8]) -> Result<(), String> {
            self.uploads.borrow_mut().push(dir.to_owned());
            for entry in tar::unpack(archive, UnpackLimits::default()).map_err(|e| e.to_string())? {
                let path = files::join_path(dir, &entry.path);
                let text = String::from_utf8_lossy(&entry.data).into_owned();
                self.files.borrow_mut().insert(path, text);
            }
            Ok(())
        }

        fn exec(&self, _container: &str, cmd: &[String]) -> Result<ExecOutput, String> {
            let path = cmd.last().cloned().unwrap_or_default();
            match cmd.first().map(String::as_str) {
                Some("mkdir") => {
                    self.make_dirs(&path);
                    Ok(ExecOutput { exit_code: 0, stdout: vec![], stderr: vec![] })
                }
                Some("ls") => {
                    // `ls -1Ap`: each child, with a slash after a folder.
                    let mut out = String::new();
                    for dir in self.dirs.borrow().iter().filter(|d| files::parent_dir(d) == path && d.as_str() != "/") {
                        out.push_str(&format!("{}/\n", files::basename(dir)));
                    }
                    for file in self.files.borrow().keys().filter(|f| files::parent_dir(f) == path) {
                        out.push_str(&format!("{}\n", files::basename(file)));
                    }
                    Ok(ExecOutput { exit_code: 0, stdout: out.into_bytes(), stderr: vec![] })
                }
                _ => Ok(ExecOutput { exit_code: 127, stdout: vec![], stderr: b"unknown".to_vec() }),
            }
        }
    }

    impl RootExec for Dock {
        fn exec_root(&self, _container: &str, cmd: &[String]) -> Result<ExecOutput, String> {
            self.removed.borrow_mut().push(cmd.to_vec());
            Ok(ExecOutput { exit_code: self.delete_exit, stdout: vec![], stderr: b"busy\n".to_vec() })
        }
    }

    #[test]
    fn save_creates_the_folder_and_load_reads_the_text_back() {
        let dock = Dock::new();
        save_project(&dock, "app", "FROM alpine\n").unwrap();
        // The folders are made by the archive itself (the engine unpacks it as root), so nothing runs in the dock.
        assert_eq!(dock.uploads.borrow().len(), 1, "one archive carries the folder and the file");
        assert_eq!(
            load_project(&dock, "app").unwrap(),
            DockerfileProject { name: "app".into(), text: "FROM alpine\n".into() }
        );
        assert_eq!(load_project(&dock, "nope"), Err(ProjectError::NotFound));
        assert_eq!(save_project(&dock, "BAD", "x"), Err(ProjectError::InvalidName("BAD".into())));
    }

    #[test]
    fn saving_again_replaces_the_text() {
        let dock = Dock::with_project("app", "FROM a\n");
        save_project(&dock, "app", "FROM b\n").unwrap();
        assert_eq!(load_project(&dock, "app").unwrap().text, "FROM b\n");
    }

    #[test]
    fn the_project_list_is_the_valid_folders_and_a_missing_folder_is_empty() {
        let dock = Dock::with_project("zeta", "FROM x\n");
        dock.make_dirs(&format!("{PROJECTS_DIR}/alpha"));
        dock.make_dirs(&format!("{PROJECTS_DIR}/Not Valid"));
        dock.files.borrow_mut().insert(format!("{PROJECTS_DIR}/notes.txt"), "x".into());
        assert_eq!(list_projects(&dock).unwrap(), vec!["alpha".to_owned(), "zeta".to_owned()]);
        assert_eq!(list_projects(&Dock::new()).unwrap(), Vec::<String>::new(), "no projects folder yet");
    }

    #[test]
    fn delete_runs_rm_as_root_on_the_project_folder_and_reports_failures() {
        let dock = Dock::with_project("app", "FROM a\n");
        delete_project(&dock, "app").unwrap();
        assert_eq!(dock.removed.borrow()[0], ["rm", "-rf", "--", "/srv/myvm/dockerfiles/app"]);
        assert_eq!(delete_project(&dock, "../x"), Err(ProjectError::InvalidName("../x".into())));
        assert_eq!(dock.removed.borrow().len(), 1, "a bad name runs nothing");

        let mut failing = Dock::new();
        failing.delete_exit = 1;
        assert_eq!(delete_project(&failing, "app"), Err(ProjectError::Engine("busy".into())));
    }

    #[test]
    fn every_template_lints_clean_and_its_base_is_listed() {
        for template in templates() {
            assert!(lint(&template.text).is_empty(), "{}: {:?}", template.id, lint(&template.text));
            assert!(!parse_froms(&template.text).is_empty(), "{} has a base image", template.id);
            assert!(template.title_key.starts_with("dockerfile.template."), "{}", template.title_key);
        }
        let ids: Vec<&str> = templates().iter().map(|t| t.id).collect();
        assert_eq!(ids, ["alpine", "debian-slim", "node", "python"]);
    }

    #[test]
    fn the_alpine_template_and_the_derive_template_fill_in_their_values() {
        assert_eq!(
            alpine_with_packages(&["jq".to_owned(), "curl".to_owned()]).unwrap(),
            "FROM alpine:3.25\nRUN apk add --no-cache jq curl\n"
        );
        assert_eq!(alpine_with_packages(&["-x".to_owned()]), Err(PkgError::BadName("-x".to_owned())));
        assert_eq!(alpine_with_packages(&[]), Err(PkgError::NoPackages));

        let derived = derive_template("myvm/app:t1").unwrap();
        assert!(derived.text.starts_with("FROM myvm/app:t1\n"));
        assert!(lint(&derived.text).is_empty(), "{:?}", lint(&derived.text));
        assert_eq!(derive_template(""), None);
        assert_eq!(derive_template("bad image"), None);
    }

    #[test]
    fn a_plain_file_lints_clean() {
        assert!(kinds("FROM alpine:3.25\nRUN echo hi\nCMD [\"sh\"]\n").is_empty());
    }

    #[test]
    fn a_file_without_from_is_flagged_once_at_its_first_line() {
        assert_eq!(kinds("RUN echo hi\n"), vec![(1, LintKind::NoFrom)], "no FROM only, not also FromNotFirst");
        assert_eq!(kinds("# only a comment\n"), vec![(1, LintKind::NoFrom)]);
        assert_eq!(kinds("ARG V=1\n"), vec![(1, LintKind::NoFrom)]);
    }

    #[test]
    fn an_instruction_before_the_first_from_is_flagged_but_arg_is_not() {
        assert!(kinds("ARG V=1\nFROM alpine\n").is_empty());
        assert_eq!(kinds("RUN echo hi\nFROM alpine\n"), vec![(1, LintKind::FromNotFirst)]);
        assert_eq!(kinds("ARG V\nRUN x\nRUN y\nFROM a\n"), vec![(2, LintKind::FromNotFirst)], "only the first one");
    }

    #[test]
    fn unknown_and_empty_instructions_are_flagged_and_case_does_not_matter() {
        assert_eq!(kinds("FROM a\nrun echo\nFOO bar\n"), vec![(3, LintKind::UnknownInstruction("FOO".into()))]);
        assert_eq!(kinds("from alpine\nrun\n"), vec![(2, LintKind::EmptyInstruction("RUN".into()))]);
        assert_eq!(kinds("FROM\n"), vec![(1, LintKind::EmptyInstruction("FROM".into()))]);
    }

    #[test]
    fn continuations_join_lines_and_a_dangling_one_is_flagged() {
        let joined = "FROM alpine\nRUN apk add \\\n  curl \\\n  jq\nCMD [\"sh\"]\n";
        assert!(kinds(joined).is_empty(), "{:?}", kinds(joined));
        assert_eq!(kinds("FROM a\nRUN x \\\n"), vec![(2, LintKind::UnterminatedContinuation)]);
        // Comments and blanks inside a continuation are dropped, as Docker does.
        assert!(kinds("FROM a\nRUN x \\\n# note\n\n  y\n").is_empty());
        // A continued instruction is reported on the line it starts on.
        assert_eq!(kinds("FROM a\n\nFOO \\\n  bar\n"), vec![(3, LintKind::UnknownInstruction("FOO".into()))]);
    }

    #[test]
    fn a_parser_directive_is_a_comment() {
        assert!(kinds("# syntax=docker/dockerfile:1\n# escape=`\nFROM alpine\n").is_empty());
    }

    #[test]
    fn copy_and_add_of_local_paths_need_a_context_but_stage_copies_and_urls_do_not() {
        assert_eq!(kinds("FROM a\nCOPY app /srv\n"), vec![(2, LintKind::CopyNeedsContext)]);
        assert_eq!(kinds("FROM a\nADD ./x.tar /x/\n"), vec![(2, LintKind::CopyNeedsContext)]);
        assert_eq!(kinds("FROM a\nCOPY [\"a b\", \"/dst/\"]\n"), vec![(2, LintKind::CopyNeedsContext)]);
        assert!(kinds("FROM a\nCOPY --from=build /x /y\n").is_empty());
        assert!(kinds("FROM a\nCOPY --chown=app --from=build /x /y\n").is_empty());
        assert!(kinds("FROM a\nADD https://example.com/f.tgz /tmp/\n").is_empty());
        assert_eq!(kinds("FROM a\nCOPY https://example.com/f /tmp/\n"), vec![(2, LintKind::CopyNeedsContext)], "COPY does not fetch URLs");
    }

    #[test]
    fn multi_stage_files_list_each_pulled_base_once() {
        let text = "FROM golang:1.22 AS build\nRUN go build\nFROM alpine:3.25\nCOPY --from=build /x /y\n\
                    FROM alpine:3.25\nFROM build AS again\nFROM scratch\n";
        assert_eq!(parse_froms(text), vec!["golang:1.22", "alpine:3.25"]);
        assert!(lint(text).is_empty(), "{:?}", lint(text));
        assert_eq!(parse_froms("FROM --platform=linux/amd64 alpine AS a\nFROM A\n"), vec!["alpine"]);
        assert_eq!(parse_froms("FROM alpine AS alpine\n"), vec!["alpine"], "a name is not a stage of its own FROM");
        assert_eq!(parse_froms("FROM $BASE\nFROM x\n"), vec!["x"], "a variable is not a name");
        assert!(parse_froms("RUN x\n").is_empty());
    }

    #[test]
    fn build_tags_take_an_optional_tag_and_both_parts_are_checked() {
        for ok in ["myvm/app", "myvm/app:1", "localhost:5000/app:v2", "app", "x.y/z_1:a-b"] {
            assert!(valid_build_tag(ok), "{ok} should be valid");
        }
        for bad in ["", "App", "myvm/app:", "myvm/app:-x", "a b", "a//b"] {
            assert!(!valid_build_tag(bad), "{bad} should be refused");
        }
    }

    fn form(tag: &str, text: &str) -> BuildForm {
        BuildForm { tag: tag.into(), text: text.into(), ..BuildForm::default() }
    }

    #[test]
    fn a_build_streams_its_lines_sends_only_the_dockerfile_and_returns_the_image_id() {
        let body = concat!(
            "{\"stream\":\"Step 1/2 : FROM alpine:3.25\\n\"}\n",
            "{\"stream\":\"Successfully built 0a1b2c\\n\"}\n",
            "{\"aux\":{\"ID\":\"sha256:0a1b2c3d\"}}\n",
        );
        let (port, seen) = scripted_engine(vec![("/build", chunked_reply("200 OK", &[body.as_bytes()]))]);
        let mut lines = Vec::new();
        let id = run_build(
            port,
            &BuildForm { no_cache: true, ..form("myvm/app:1", "FROM alpine:3.25\nRUN true\n") },
            &mut |l| lines.push(l),
            &|| false,
        )
        .unwrap();
        assert_eq!(id, "sha256:0a1b2c3d");
        assert_eq!(lines.len(), 2);
        let recorded = seen.lock().unwrap().clone();
        assert!(recorded[0].0.starts_with("POST /build?t=myvm%2Fapp%3A1&rm=1&forcerm=1&nocache=1"), "{}", recorded[0].0);
        let entries = tar::read_back(&recorded[0].1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "Dockerfile");
        assert_eq!(entries[0].2, b"FROM alpine:3.25\nRUN true\n".to_vec());
    }

    #[test]
    fn a_build_that_names_no_image_or_fails_reports_it_typed() {
        let (port, _) = scripted_engine(vec![("/build", chunked_reply("200 OK", &[b"{\"stream\":\"hi\\n\"}\n"]))]);
        assert_eq!(run_build(port, &form("myvm/app", "FROM a\n"), &mut |_| {}, &|| false), Err(BuildFailure::NoImageId));
        let failing = b"{\"errorDetail\":{\"message\":\"no such package\"}}\n";
        let (port, _) = scripted_engine(vec![("/build", chunked_reply("200 OK", &[failing]))]);
        assert_eq!(
            run_build(port, &form("myvm/app", "FROM a\n"), &mut |_| {}, &|| false),
            Err(BuildFailure::Engine("no such package".into()))
        );
    }

    #[test]
    fn a_form_that_does_not_check_is_refused_without_a_request() {
        let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert_eq!(run_build(unused, &form("Bad Tag", "FROM a\n"), &mut |_| {}, &|| false), Err(BuildFailure::InvalidTag));
        assert_eq!(
            run_build(unused, &form("myvm/app", "  \n"), &mut |_| {}, &|| false),
            Err(BuildFailure::EmptyDockerfile)
        );
    }

    #[test]
    fn the_build_session_walks_edit_build_and_done() {
        let mut session = BuildSession::new(form("myvm/app:1", "FROM alpine\n"));
        assert_eq!(session.phase(), &BuildPhase::Editing);
        assert!(session.can_run());
        let sent = session.start().unwrap();
        assert_eq!(sent.tag, "myvm/app:1");
        assert_eq!(session.phase(), &BuildPhase::Building);
        assert!(!session.can_run(), "no second build while one runs");
        assert!(!session.edit(|f| f.text.clear()), "the form is frozen while building");
        assert!(session.start().is_err());
        session.line("Step 1/1".into());
        session.finished(Ok("sha256:abc".into()));
        assert_eq!(session.phase(), &BuildPhase::Done { tag: "myvm/app:1".into(), image_id: "sha256:abc".into() });
        assert_eq!(session.log().len(), 1);
    }

    #[test]
    fn a_failed_or_cancelled_build_can_be_edited_and_run_again() {
        let mut session = BuildSession::new(form("myvm/app:1", "FROM alpine\n"));
        session.start().unwrap();
        session.finished(Err(BuildFailure::Cancelled));
        assert_eq!(session.phase(), &BuildPhase::Failed(BuildFailure::Cancelled));
        assert!(session.edit(|f| f.no_cache = true));
        assert!(session.can_run());
        session.start().unwrap();
        assert!(session.log().is_empty(), "a new build starts with an empty log");
    }

    #[test]
    fn an_empty_or_badly_tagged_form_cannot_start() {
        let mut session = BuildSession::new(form("myvm/app:1", ""));
        assert!(!session.can_run());
        assert_eq!(session.start(), Err(BuildFailure::EmptyDockerfile));
        assert_eq!(session.phase(), &BuildPhase::Editing);
        session.edit(|f| f.text = "FROM a\n".into());
        session.edit(|f| f.tag = "A B".into());
        assert_eq!(session.start(), Err(BuildFailure::InvalidTag));
    }
}
