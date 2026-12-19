//! Packages inside a running container (doc section 3.9, phase 2b slice C1): find the container's package manager,
//! check the package names, build the argument list of each install step, and run the steps as root with their
//! output streamed. The commands are argument lists, never a shell string with user text in it.
//!
//! Detection reads `/etc/os-release` (through the files engine) and falls back to probing for the managers
//! (`command -v`). [`PkgEngine`] runs one step; [`Live`] is the real engine and the tests use a fake. [`InstallSession`]
//! is the state of the install box: detecting, ready, running, done or failed, with the log of output lines.

use std::collections::BTreeMap;

use crate::api::{self, OutputLine, StreamChunk};
use crate::files::{self, FileEngine};
use crate::log_buffer::LogBuffer;

/// Where the container's OS is described.
pub const OS_RELEASE: &str = "/etc/os-release";
/// Largest `os-release` file read. The real one is a few hundred bytes.
const OS_RELEASE_MAX: u64 = 64 << 10;
/// Longest package name accepted.
pub const MAX_PACKAGE_LEN: usize = 128;
/// The environment that stops `apt-get` from asking questions.
const APT_ENV: &str = "DEBIAN_FRONTEND=noninteractive";
/// The managers the probe looks for, in the order they are preferred when several are present.
const PROBE_ORDER: &[&str] = &["apk", "apt-get", "dnf", "yum", "zypper"];

/// A package manager that can install into a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    Apk,
    AptGet,
    Dnf,
    Yum,
    Zypper,
}

impl Manager {
    /// The program name, which is also what the probe looks for.
    pub fn name(self) -> &'static str {
        match self {
            Self::Apk => "apk",
            Self::AptGet => "apt-get",
            Self::Dnf => "dnf",
            Self::Yum => "yum",
            Self::Zypper => "zypper",
        }
    }
}

/// Why a package operation failed. The UI words it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PkgError {
    /// The container is not running, so nothing can run in it.
    NotRunning,
    /// No package manager was found in the container.
    NoManager,
    /// A package name that is not safe to pass to a package manager (see [`validate_package`]).
    BadName(String),
    /// No package was named.
    NoPackages,
    /// The install box is not in the state the call needs (for example, no manager was detected yet).
    NotReady,
    /// Step `step_index` (counted from 0) exited with `exit_code`. The steps after it did not run.
    StepFailed { step_index: usize, exit_code: i64 },
    /// The user cancelled. The steps that finished before it stay done.
    Cancelled,
    /// The engine failed in a way the other variants do not cover. The text is the engine's.
    Engine(String),
}

/// What `/etc/os-release` says the distribution is, mapped to the manager it uses. `ID` is tried first, then each
/// word of `ID_LIKE`. A Fedora-family system maps to [`Manager::Dnf`]; [`detect`] changes that to `yum` when only
/// yum is present.
pub fn detect_from_os_release(text: &str) -> Option<Manager> {
    let fields = parse_os_release(text);
    let id = fields.get("ID").map(String::as_str).unwrap_or_default();
    let like = fields.get("ID_LIKE").map(String::as_str).unwrap_or_default();
    std::iter::once(id).chain(like.split_whitespace()).find_map(manager_for_id)
}

/// `KEY=value` lines, with surrounding quotes removed from the value. Blank lines and `#` comments are skipped.
fn parse_os_release(text: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
            fields.insert(key.trim().to_owned(), value.to_owned());
        }
    }
    fields
}

fn manager_for_id(id: &str) -> Option<Manager> {
    match id {
        "alpine" => Some(Manager::Apk),
        "debian" | "ubuntu" | "raspbian" | "kali" | "linuxmint" => Some(Manager::AptGet),
        "fedora" | "rhel" | "centos" | "rocky" | "almalinux" | "amzn" => Some(Manager::Dnf),
        "sles" | "sled" => Some(Manager::Zypper),
        other if other.starts_with("opensuse") => Some(Manager::Zypper),
        _ => None,
    }
}

/// The manager a container uses: from `/etc/os-release` when it names one that is installed, otherwise the first of
/// [`PROBE_ORDER`] that the container has. The container must be running, because the probe runs a command in it.
pub fn detect(engine: &dyn FileEngine, container: &str) -> Result<Manager, PkgError> {
    let state = engine.state(container).map_err(PkgError::Engine)?;
    if state != "running" {
        return Err(PkgError::NotRunning);
    }
    let from_release = files::read_file(engine, container, OS_RELEASE, OS_RELEASE_MAX)
        .ok()
        .and_then(|file| detect_from_os_release(&file.text));
    let present = probe(engine, container)?;
    let has = |name: &str| present.iter().any(|p| p.as_str() == name);
    let from_probe = || PROBE_ORDER.iter().find_map(|&name| has(name).then(|| manager_named(name)).flatten());
    match from_release {
        Some(Manager::Dnf | Manager::Yum) => {
            if has("dnf") {
                Ok(Manager::Dnf)
            } else if has("yum") {
                Ok(Manager::Yum)
            } else {
                from_probe().ok_or(PkgError::NoManager)
            }
        }
        Some(manager) if has(manager.name()) => Ok(manager),
        _ => from_probe().ok_or(PkgError::NoManager),
    }
}

/// The manager programs present in the container, by name, from one `sh` run that prints each present name.
fn probe(engine: &dyn FileEngine, container: &str) -> Result<Vec<String>, PkgError> {
    let script = PROBE_ORDER
        .iter()
        .map(|name| format!("command -v {name} >/dev/null 2>&1 && echo {name}"))
        .collect::<Vec<_>>()
        .join("; ");
    let out = engine.exec(container, &["sh".to_owned(), "-c".to_owned(), script]).map_err(PkgError::Engine)?;
    Ok(String::from_utf8_lossy(&out.stdout).lines().map(|line| line.trim().to_owned()).collect())
}

fn manager_named(name: &str) -> Option<Manager> {
    match name {
        "apk" => Some(Manager::Apk),
        "apt-get" => Some(Manager::AptGet),
        "dnf" => Some(Manager::Dnf),
        "yum" => Some(Manager::Yum),
        "zypper" => Some(Manager::Zypper),
        _ => None,
    }
}

/// Whether `name` is a package name that is safe to pass to a manager: 1 to [`MAX_PACKAGE_LEN`] bytes of ASCII
/// letters and digits and `.+-_:=@/~`, not starting with `-` (so it cannot be read as an option). No whitespace.
pub fn validate_package(name: &str) -> Result<(), PkgError> {
    let len_ok = (1..=MAX_PACKAGE_LEN).contains(&name.len());
    let chars_ok = name.bytes().all(|b| b.is_ascii_alphanumeric() || b".+-_:=@/~".contains(&b));
    if len_ok && chars_ok && !name.starts_with('-') {
        Ok(())
    } else {
        Err(PkgError::BadName(name.to_owned()))
    }
}

/// Check every name, and that there is at least one.
pub fn check_packages(packages: &[String]) -> Result<(), PkgError> {
    if packages.is_empty() {
        return Err(PkgError::NoPackages);
    }
    packages.iter().try_for_each(|name| validate_package(name))
}

/// Split the text of a package box on whitespace and commas. Empty pieces are dropped, repeats are removed, and the
/// first occurrence keeps its place.
pub fn parse_package_list(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for piece in text.split(|c: char| c.is_whitespace() || c == ',').filter(|p| !p.is_empty()) {
        if !out.iter().any(|existing| existing == piece) {
            out.push(piece.to_owned());
        }
    }
    out
}

/// Why the package box cannot start an install, judged from its text: nothing named, or the first name that is not safe.
/// `None` when the text names at least one package and every name is valid. The window shows it as the user types.
pub fn draft_problem(text: &str) -> Option<PkgError> {
    check_packages(&parse_package_list(text)).err()
}

/// One command of an install or removal: its argument list (program first) and the extra `NAME=value` environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallStep {
    pub argv: Vec<String>,
    pub env: Vec<String>,
}

fn step(argv: &[&str], packages: &[String], env: &[&str]) -> InstallStep {
    let mut words: Vec<String> = argv.iter().map(|word| (*word).to_owned()).collect();
    words.push("--".to_owned());
    words.extend(packages.iter().cloned());
    InstallStep { argv: words, env: env.iter().map(|e| (*e).to_owned()).collect() }
}

/// The steps that install `packages` with `manager`. APK needs no refresh. APT refreshes its index first, then installs
/// without recommended packages and with no questions. The package names must already be checked by
/// [`check_packages`]: they are placed after `--`, so none of them is read as an option.
pub fn install_commands(manager: Manager, packages: &[String]) -> Vec<InstallStep> {
    match manager {
        Manager::Apk => vec![step(&["apk", "add", "--no-cache"], packages, &[])],
        Manager::AptGet => vec![
            InstallStep { argv: vec!["apt-get".to_owned(), "update".to_owned()], env: vec![APT_ENV.to_owned()] },
            step(&["apt-get", "install", "-y", "--no-install-recommends"], packages, &[APT_ENV]),
        ],
        Manager::Dnf => vec![step(&["dnf", "install", "-y"], packages, &[])],
        Manager::Yum => vec![step(&["yum", "install", "-y"], packages, &[])],
        Manager::Zypper => vec![step(&["zypper", "--non-interactive", "install"], packages, &[])],
    }
}

/// The steps that remove `packages`, in the same form as [`install_commands`].
pub fn remove_commands(manager: Manager, packages: &[String]) -> Vec<InstallStep> {
    match manager {
        Manager::Apk => vec![step(&["apk", "del"], packages, &[])],
        Manager::AptGet => vec![step(&["apt-get", "remove", "-y"], packages, &[APT_ENV])],
        Manager::Dnf => vec![step(&["dnf", "remove", "-y"], packages, &[])],
        Manager::Yum => vec![step(&["yum", "remove", "-y"], packages, &[])],
        Manager::Zypper => vec![step(&["zypper", "--non-interactive", "remove"], packages, &[])],
    }
}

/// The engine calls an install needs. [`FileEngine`] is for detection; [`PkgEngine::run_step`] runs one step.
pub trait PkgEngine: FileEngine {
    /// Run `step` as root in the running container `container`, passing each piece of its output to `on_chunk`
    /// as it arrives, and return its exit code. `cancel` is checked as the output arrives; when it says so the
    /// result is [`api::CANCELLED`].
    fn run_step(
        &self,
        container: &str,
        step: &InstallStep,
        on_chunk: &mut dyn FnMut(StreamChunk),
        cancel: &dyn Fn() -> bool,
    ) -> Result<i64, String>;
}

/// The real engine, reached on `127.0.0.1:port`.
pub struct Live {
    pub port: u16,
}

impl FileEngine for Live {
    fn state(&self, container: &str) -> Result<String, String> {
        files::Live { port: self.port }.state(container)
    }

    fn stat(&self, container: &str, path: &str) -> Result<Option<api::PathStat>, String> {
        files::Live { port: self.port }.stat(container, path)
    }

    fn get_archive(&self, container: &str, path: &str) -> Result<Vec<u8>, String> {
        files::Live { port: self.port }.get_archive(container, path)
    }

    fn put_archive(&self, container: &str, dir: &str, tar: &[u8]) -> Result<(), String> {
        files::Live { port: self.port }.put_archive(container, dir, tar)
    }

    fn exec(&self, container: &str, cmd: &[String]) -> Result<api::ExecOutput, String> {
        files::Live { port: self.port }.exec(container, cmd)
    }
}

impl PkgEngine for Live {
    fn run_step(
        &self,
        container: &str,
        step: &InstallStep,
        on_chunk: &mut dyn FnMut(StreamChunk),
        cancel: &dyn Fn() -> bool,
    ) -> Result<i64, String> {
        api::exec_stream(self.port, container, &step.argv, &step.env, Some("root"), on_chunk, cancel)
    }
}

/// What a finished install did: how many steps ran, and the exit code of the last one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    pub steps_run: usize,
    pub exit_code: i64,
}

/// Check the names, then run the install steps for `manager` in `container`. Output lines go to `on_line` as they
/// complete. The first step with a non-zero exit stops the run with [`PkgError::StepFailed`].
pub fn run_install(
    engine: &dyn PkgEngine,
    container: &str,
    manager: Manager,
    packages: &[String],
    on_line: &mut dyn FnMut(OutputLine),
    cancel: &dyn Fn() -> bool,
) -> Result<InstallOutcome, PkgError> {
    check_packages(packages)?;
    run_steps(engine, container, &install_commands(manager, packages), on_line, cancel)
}

/// Run `steps` in order, as [`run_install`] does after it has built them.
pub fn run_steps(
    engine: &dyn PkgEngine,
    container: &str,
    steps: &[InstallStep],
    on_line: &mut dyn FnMut(OutputLine),
    cancel: &dyn Fn() -> bool,
) -> Result<InstallOutcome, PkgError> {
    let mut steps_run = 0;
    let mut exit_code = 0;
    for (step_index, step) in steps.iter().enumerate() {
        if cancel() {
            return Err(PkgError::Cancelled);
        }
        let mut lines = api::LineSplitter::default();
        let result = engine.run_step(
            container,
            step,
            &mut |chunk| {
                for line in lines.push(&chunk) {
                    on_line(line);
                }
            },
            cancel,
        );
        for line in lines.finish() {
            on_line(line);
        }
        exit_code = match result {
            Ok(code) => code,
            Err(message) if message == api::CANCELLED => return Err(PkgError::Cancelled),
            Err(message) => return Err(PkgError::Engine(message)),
        };
        if exit_code != 0 {
            return Err(PkgError::StepFailed { step_index, exit_code });
        }
        steps_run += 1;
    }
    Ok(InstallOutcome { steps_run, exit_code })
}

/// Where the install box is.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    /// Reading the container's OS and probing its managers.
    Detecting,
    /// A manager was found; packages can be installed.
    Ready { manager: Manager },
    /// The install steps are running.
    Running,
    /// The install finished. [`InstallSession::can_commit`] is true.
    Done(InstallOutcome),
    /// Detection or the install failed.
    Failed(PkgError),
}

/// The state of the install box: its phase, and the log of output lines (the newest
/// [`crate::log_buffer::LOG_CAP`] are kept). Every step helper is a no-op outside the phase it needs, and says so
/// by its return value.
#[derive(Debug, Clone, Default)]
pub struct InstallSession {
    phase: Phase,
    log: LogBuffer<OutputLine>,
}

impl InstallSession {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn log(&self) -> &LogBuffer<OutputLine> {
        &self.log
    }

    /// The manager, once one is detected (in `Ready`, `Running` or `Done`).
    pub fn manager(&self) -> Option<Manager> {
        match self.phase() {
            Phase::Ready { manager } => Some(*manager),
            _ => None,
        }
    }

    /// Start detection. Allowed from `Idle`, `Ready` and `Failed` (a retry). Returns whether it started.
    pub fn start_detect(&mut self) -> bool {
        if matches!(self.phase(), Phase::Idle | Phase::Ready { .. } | Phase::Failed(_)) {
            self.phase = Phase::Detecting;
            true
        } else {
            false
        }
    }

    /// Detection ended. Only while `Detecting`.
    pub fn detected(&mut self, result: Result<Manager, PkgError>) {
        if matches!(self.phase(), Phase::Detecting) {
            self.phase = match result {
                Ok(manager) => Phase::Ready { manager },
                Err(error) => Phase::Failed(error),
            };
        }
    }

    /// Check the names and start an install with the steps for the detected manager. Clears the log and moves to
    /// `Running`. Returns the steps to run. Needs `Ready`; a bad name or an empty list is returned as is, and the
    /// phase stays `Ready`.
    pub fn start_install(&mut self, packages: &[String]) -> Result<(Manager, Vec<InstallStep>), PkgError> {
        let Phase::Ready { manager } = *self.phase() else {
            return Err(PkgError::NotReady);
        };
        check_packages(packages)?;
        self.log.clear();
        self.phase = Phase::Running;
        Ok((manager, install_commands(manager, packages)))
    }

    /// Add an output line to the log. Lines are kept in every phase.
    pub fn line(&mut self, line: OutputLine) {
        self.log.push(line);
    }

    /// The install ended. Only while `Running`: success goes to `Done`, an error to `Failed`.
    pub fn finished(&mut self, result: Result<InstallOutcome, PkgError>) {
        if matches!(self.phase(), Phase::Running) {
            self.phase = match result {
                Ok(outcome) => Phase::Done(outcome),
                Err(error) => Phase::Failed(error),
            };
        }
    }

    /// The install box is ready to install (a manager was found and nothing is running).
    pub fn can_install(&self) -> bool {
        matches!(self.phase(), Phase::Ready { .. })
    }

    /// The container can be committed: an install finished successfully.
    pub fn can_commit(&self) -> bool {
        matches!(self.phase(), Phase::Done(_))
    }

    /// An install of the packages in `text` can start: the box is ready and the text names valid packages only.
    pub fn can_start(&self, text: &str) -> bool {
        self.can_install() && draft_problem(text).is_none()
    }

    /// The running install can be cancelled. Cancelling only closes the output stream (see `api::exec_stream`).
    pub fn can_cancel(&self) -> bool {
        matches!(self.phase(), Phase::Running)
    }

    /// After an install ended (done or failed), go back to `Ready` with `manager`, so more packages can be installed in the
    /// same container. The log stays until the next install starts. Returns whether it moved.
    pub fn ready_again(&mut self, manager: Manager) -> bool {
        if matches!(self.phase(), Phase::Done(_) | Phase::Failed(_)) {
            self.phase = Phase::Ready { manager };
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::{http, scripted_engine};
    use crate::api::{ExecOutput, PathStat, Stream};
    use crate::tar::TarBuilder;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    const ALPINE: &str = "NAME=\"Alpine Linux\"\nID=alpine\nVERSION_ID=3.25.0\nPRETTY_NAME=\"Alpine Linux v3.25\"\n";
    const UBUNTU: &str = "ID=ubuntu\nID_LIKE=debian\nNAME=\"Ubuntu\"\n";
    const FEDORA: &str = "# comment\nID=fedora\n";
    const LEAP: &str = "ID=\"opensuse-leap\"\nID_LIKE=\"suse opensuse\"\n";

    #[test]
    fn os_release_maps_ids_and_id_like_to_managers() {
        assert_eq!(detect_from_os_release(ALPINE), Some(Manager::Apk));
        assert_eq!(detect_from_os_release(UBUNTU), Some(Manager::AptGet), "ID_LIKE is used when ID is not known");
        assert_eq!(detect_from_os_release(FEDORA), Some(Manager::Dnf));
        assert_eq!(detect_from_os_release(LEAP), Some(Manager::Zypper));
        assert_eq!(detect_from_os_release("ID=rhel\n"), Some(Manager::Dnf));
        assert_eq!(detect_from_os_release("ID=debian\n"), Some(Manager::AptGet));
        assert_eq!(detect_from_os_release("ID=sles\n"), Some(Manager::Zypper));
        assert_eq!(detect_from_os_release("ID=arch\n"), None);
        assert_eq!(detect_from_os_release(""), None);
    }

    #[test]
    fn manager_names_are_the_program_names() {
        let names: Vec<&str> = [Manager::Apk, Manager::AptGet, Manager::Dnf, Manager::Yum, Manager::Zypper]
            .iter()
            .map(|m| m.name())
            .collect();
        assert_eq!(names, ["apk", "apt-get", "dnf", "yum", "zypper"]);
    }

    #[test]
    fn package_names_are_checked_and_options_are_refused() {
        for ok in ["jq", "libc6:amd64", "py3-pip", "nginx=1.25", "a.b+c_d", "user@host", "~1.0", "x/y", "a"] {
            assert!(validate_package(ok).is_ok(), "{ok} should be valid");
        }
        let max = "a".repeat(MAX_PACKAGE_LEN);
        assert!(validate_package(&max).is_ok());
        for bad in ["", "-y", "--force", "a b", "a\tb", "a;rm", "a$b", "a\"b", "é", &"a".repeat(MAX_PACKAGE_LEN + 1)] {
            assert_eq!(validate_package(bad), Err(PkgError::BadName(bad.to_owned())), "{bad:?} should be refused");
        }
        assert_eq!(check_packages(&[]), Err(PkgError::NoPackages));
        assert_eq!(check_packages(&names(&["jq", "-x"])), Err(PkgError::BadName("-x".to_owned())));
    }

    #[test]
    fn package_lists_split_on_spaces_and_commas_without_repeats() {
        assert_eq!(parse_package_list("jq, curl  jq,\tnano\n"), names(&["jq", "curl", "nano"]));
        assert!(parse_package_list(" , \n").is_empty());
    }

    #[test]
    fn install_commands_put_the_names_after_double_dash_and_refresh_apt_first() {
        let pkgs = names(&["jq", "curl"]);
        assert_eq!(
            install_commands(Manager::Apk, &pkgs),
            vec![InstallStep { argv: names(&["apk", "add", "--no-cache", "--", "jq", "curl"]), env: vec![] }]
        );
        let apt = install_commands(Manager::AptGet, &pkgs);
        assert_eq!(apt[0], InstallStep { argv: names(&["apt-get", "update"]), env: names(&[APT_ENV]) });
        assert_eq!(
            apt[1],
            InstallStep {
                argv: names(&["apt-get", "install", "-y", "--no-install-recommends", "--", "jq", "curl"]),
                env: names(&[APT_ENV]),
            }
        );
        assert_eq!(
            install_commands(Manager::Dnf, &pkgs)[0].argv,
            names(&["dnf", "install", "-y", "--", "jq", "curl"])
        );
        assert_eq!(install_commands(Manager::Yum, &pkgs)[0].argv, names(&["yum", "install", "-y", "--", "jq", "curl"]));
        assert_eq!(
            install_commands(Manager::Zypper, &pkgs)[0].argv,
            names(&["zypper", "--non-interactive", "install", "--", "jq", "curl"])
        );
    }

    #[test]
    fn remove_commands_match_the_install_form() {
        let pkgs = names(&["jq"]);
        assert_eq!(remove_commands(Manager::Apk, &pkgs)[0].argv, names(&["apk", "del", "--", "jq"]));
        let apt = remove_commands(Manager::AptGet, &pkgs);
        assert_eq!(apt.len(), 1, "no index refresh for a removal");
        assert_eq!(apt[0].argv, names(&["apt-get", "remove", "-y", "--", "jq"]));
        assert_eq!(apt[0].env, names(&[APT_ENV]));
        assert_eq!(remove_commands(Manager::Dnf, &pkgs)[0].argv, names(&["dnf", "remove", "-y", "--", "jq"]));
        assert_eq!(remove_commands(Manager::Yum, &pkgs)[0].argv, names(&["yum", "remove", "-y", "--", "jq"]));
        assert_eq!(
            remove_commands(Manager::Zypper, &pkgs)[0].argv,
            names(&["zypper", "--non-interactive", "remove", "--", "jq"])
        );
    }

    /// An in-memory container for detection and installs: a few files, a state, the answer to the probe, and a
    /// script of step results.
    /// One scripted step: the chunks it streams and its exit code, or an engine error.
    type ScriptedStep = Result<(Vec<StreamChunk>, i64), String>;

    struct Fake {
        state: String,
        files: BTreeMap<String, String>,
        probe: Result<String, String>,
        script: RefCell<VecDeque<ScriptedStep>>,
        ran: RefCell<Vec<InstallStep>>,
    }

    impl Fake {
        fn new(state: &str) -> Self {
            Self {
                state: state.to_owned(),
                files: BTreeMap::new(),
                probe: Ok(String::new()),
                script: RefCell::new(VecDeque::new()),
                ran: RefCell::new(Vec::new()),
            }
        }

        fn with_release(mut self, text: &str) -> Self {
            self.files.insert(OS_RELEASE.to_owned(), text.to_owned());
            self
        }

        fn with_probe(mut self, stdout: &str) -> Self {
            self.probe = Ok(stdout.to_owned());
            self
        }

        fn with_steps(self, steps: Vec<Result<(Vec<StreamChunk>, i64), String>>) -> Self {
            self.script.borrow_mut().extend(steps);
            self
        }
    }

    impl FileEngine for Fake {
        fn state(&self, _container: &str) -> Result<String, String> {
            Ok(self.state.clone())
        }

        fn stat(&self, _container: &str, path: &str) -> Result<Option<PathStat>, String> {
            Ok(self.files.get(path).map(|text| PathStat {
                name: files::basename(path).to_owned(),
                size: text.len() as u64,
                mode: 0o644,
                is_dir: false,
                is_symlink: false,
                link_target: String::new(),
            }))
        }

        fn get_archive(&self, _container: &str, path: &str) -> Result<Vec<u8>, String> {
            let text = self.files.get(path).ok_or("no such file")?;
            let mut tar = TarBuilder::new();
            tar.add_file(files::basename(path), 0o644, text.as_bytes())?;
            Ok(tar.finish())
        }

        fn put_archive(&self, _container: &str, _dir: &str, _tar: &[u8]) -> Result<(), String> {
            Err("not used".to_owned())
        }

        fn exec(&self, _container: &str, _cmd: &[String]) -> Result<ExecOutput, String> {
            self.probe.clone().map(|stdout| ExecOutput { exit_code: 0, stdout: stdout.into_bytes(), stderr: vec![] })
        }
    }

    impl PkgEngine for Fake {
        fn run_step(
            &self,
            _container: &str,
            step: &InstallStep,
            on_chunk: &mut dyn FnMut(StreamChunk),
            _cancel: &dyn Fn() -> bool,
        ) -> Result<i64, String> {
            self.ran.borrow_mut().push(step.clone());
            match self.script.borrow_mut().pop_front().expect("a scripted step") {
                Ok((chunks, code)) => {
                    for chunk in chunks {
                        on_chunk(chunk);
                    }
                    Ok(code)
                }
                Err(message) => Err(message),
            }
        }
    }

    fn chunk(stream: Stream, text: &str) -> StreamChunk {
        StreamChunk { stream, bytes: text.as_bytes().to_vec() }
    }

    #[test]
    fn detection_reads_the_release_file_and_checks_the_manager_is_there() {
        let fake = Fake::new("running").with_release(UBUNTU).with_probe("apt-get\n");
        assert_eq!(detect(&fake, "web"), Ok(Manager::AptGet));
        // The release says Alpine, but only apt is present: the probe wins.
        let fake = Fake::new("running").with_release(ALPINE).with_probe("apt-get\n");
        assert_eq!(detect(&fake, "web"), Ok(Manager::AptGet));
    }

    #[test]
    fn a_fedora_family_container_with_only_yum_uses_yum() {
        let fake = Fake::new("running").with_release(FEDORA).with_probe("yum\n");
        assert_eq!(detect(&fake, "web"), Ok(Manager::Yum));
        let fake = Fake::new("running").with_release(FEDORA).with_probe("dnf\nyum\n");
        assert_eq!(detect(&fake, "web"), Ok(Manager::Dnf), "dnf is preferred when both are there");
    }

    #[test]
    fn without_a_release_file_the_probe_decides_in_order() {
        let fake = Fake::new("running").with_probe("zypper\napk\n");
        assert_eq!(detect(&fake, "web"), Ok(Manager::Apk), "apk comes before zypper in the probe order");
        let fake = Fake::new("running").with_probe("");
        assert_eq!(detect(&fake, "web"), Err(PkgError::NoManager));
    }

    #[test]
    fn detection_needs_a_running_container_and_reports_engine_failures() {
        assert_eq!(detect(&Fake::new("exited").with_probe("apk\n"), "web"), Err(PkgError::NotRunning));
        let mut fake = Fake::new("running");
        fake.probe = Err("no shell".to_owned());
        assert_eq!(detect(&fake, "web"), Err(PkgError::Engine("no shell".to_owned())));
    }

    #[test]
    fn the_probe_command_names_every_manager_and_is_a_fixed_argument_list() {
        struct Spy(RefCell<Vec<String>>);
        impl FileEngine for Spy {
            fn state(&self, _: &str) -> Result<String, String> {
                Ok("running".to_owned())
            }
            fn stat(&self, _: &str, _: &str) -> Result<Option<PathStat>, String> {
                Ok(None)
            }
            fn get_archive(&self, _: &str, _: &str) -> Result<Vec<u8>, String> {
                Err("none".to_owned())
            }
            fn put_archive(&self, _: &str, _: &str, _: &[u8]) -> Result<(), String> {
                Ok(())
            }
            fn exec(&self, _: &str, cmd: &[String]) -> Result<ExecOutput, String> {
                *self.0.borrow_mut() = cmd.to_vec();
                Ok(ExecOutput { exit_code: 0, stdout: b"apk\n".to_vec(), stderr: vec![] })
            }
        }
        let spy = Spy(RefCell::new(Vec::new()));
        assert_eq!(detect(&spy, "web"), Ok(Manager::Apk));
        let argv = spy.0.borrow().clone();
        assert_eq!(&argv[..2], ["sh", "-c"]);
        for name in PROBE_ORDER {
            assert!(argv[2].contains(&format!("command -v {name}")), "{}", argv[2]);
        }
    }

    fn step_chunks(text: &str) -> Vec<StreamChunk> {
        vec![chunk(Stream::Stdout, text)]
    }

    #[test]
    fn an_install_runs_every_step_and_streams_its_lines() {
        let fake = Fake::new("running").with_steps(vec![
            Ok((vec![chunk(Stream::Stdout, "Hit:1 index\r\nFetched 2 MB\n")], 0)),
            Ok((vec![chunk(Stream::Stderr, "warn"), chunk(Stream::Stderr, "ing\n"), chunk(Stream::Stdout, "Installed jq\n")], 0)),
        ]);
        let mut lines = Vec::new();
        let outcome = run_install(
            &fake,
            "web",
            Manager::AptGet,
            &names(&["jq"]),
            &mut |line| lines.push(line),
            &|| false,
        )
        .unwrap();
        assert_eq!(outcome, InstallOutcome { steps_run: 2, exit_code: 0 });
        let texts: Vec<(Stream, &str)> = lines.iter().map(|l| (l.stream, l.text.as_str())).collect();
        assert_eq!(
            texts,
            vec![
                (Stream::Stdout, "Hit:1 index"),
                (Stream::Stdout, "Fetched 2 MB"),
                (Stream::Stderr, "warning"),
                (Stream::Stdout, "Installed jq"),
            ]
        );
        let ran = fake.ran.borrow();
        assert_eq!(ran[0].argv, names(&["apt-get", "update"]));
        assert_eq!(ran[1].argv.last().map(String::as_str), Some("jq"));
    }

    #[test]
    fn the_first_failing_step_stops_the_install() {
        let fake = Fake::new("running").with_steps(vec![
            Ok((step_chunks("ok\n"), 0)),
            Ok((step_chunks("E: Unable to locate package nope\n"), 100)),
        ]);
        let err = run_install(&fake, "web", Manager::AptGet, &names(&["nope"]), &mut |_| {}, &|| false).unwrap_err();
        assert_eq!(err, PkgError::StepFailed { step_index: 1, exit_code: 100 });
        assert_eq!(fake.ran.borrow().len(), 2);
    }

    #[test]
    fn a_failing_first_step_reports_step_zero() {
        let fake = Fake::new("running").with_steps(vec![Ok((vec![], 1))]);
        let err = run_install(&fake, "web", Manager::Apk, &names(&["jq"]), &mut |_| {}, &|| false).unwrap_err();
        assert_eq!(err, PkgError::StepFailed { step_index: 0, exit_code: 1 });
    }

    #[test]
    fn cancel_before_a_step_runs_nothing_more() {
        let fake = Fake::new("running");
        let err = run_install(&fake, "web", Manager::Apk, &names(&["jq"]), &mut |_| {}, &|| true).unwrap_err();
        assert_eq!(err, PkgError::Cancelled);
        assert!(fake.ran.borrow().is_empty());
    }

    #[test]
    fn the_engines_cancel_marker_is_reported_as_cancelled() {
        let fake = Fake::new("running").with_steps(vec![Err(api::CANCELLED.to_owned())]);
        let err = run_install(&fake, "web", Manager::Apk, &names(&["jq"]), &mut |_| {}, &|| false).unwrap_err();
        assert_eq!(err, PkgError::Cancelled);
    }

    #[test]
    fn an_engine_error_is_reported_with_its_text() {
        let fake = Fake::new("running").with_steps(vec![Err("connection reset".to_owned())]);
        let err = run_install(&fake, "web", Manager::Apk, &names(&["jq"]), &mut |_| {}, &|| false).unwrap_err();
        assert_eq!(err, PkgError::Engine("connection reset".to_owned()));
    }

    #[test]
    fn bad_names_and_an_empty_list_are_refused_before_any_step() {
        let fake = Fake::new("running");
        assert_eq!(
            run_install(&fake, "web", Manager::Apk, &names(&["ok", "-rf"]), &mut |_| {}, &|| false).unwrap_err(),
            PkgError::BadName("-rf".to_owned())
        );
        assert_eq!(
            run_install(&fake, "web", Manager::Apk, &[], &mut |_| {}, &|| false).unwrap_err(),
            PkgError::NoPackages
        );
        assert!(fake.ran.borrow().is_empty());
    }

    #[test]
    fn the_live_step_runs_as_root_with_its_environment_and_its_output_is_demultiplexed() {
        let frame = |stream: u8, payload: &[u8]| {
            let mut out = vec![stream, 0, 0, 0];
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            out.extend_from_slice(payload);
            out
        };
        let mut reply = b"HTTP/1.1 101 UPGRADED\r\nContent-Type: application/vnd.docker.raw-stream\r\n\r\n".to_vec();
        reply.extend(frame(1, b"done\n"));
        let (port, seen) = scripted_engine(vec![
            ("/containers/web/exec", vec![http("201 Created", r#"{"Id":"e1"}"#)]),
            ("/exec/e1/start", vec![reply]),
            ("/exec/e1/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":0}"#)]),
        ]);
        let live = Live { port };
        let step = InstallStep { argv: names(&["apt-get", "update"]), env: names(&[APT_ENV]) };
        let mut out = Vec::new();
        let code = live.run_step("web", &step, &mut |c| out.push(c), &|| false).unwrap();
        assert_eq!(code, 0);
        assert_eq!(out, vec![StreamChunk { stream: Stream::Stdout, bytes: b"done\n".to_vec() }]);
        let body: serde_json::Value = serde_json::from_slice(&seen.lock().unwrap()[0].1).unwrap();
        assert_eq!(body["User"], "root");
        assert_eq!(body["Env"], serde_json::json!([APT_ENV]));
        assert_eq!(body["Cmd"], serde_json::json!(["apt-get", "update"]));
    }

    fn ready_session(manager: Manager) -> InstallSession {
        let mut session = InstallSession::new();
        assert!(session.start_detect());
        session.detected(Ok(manager));
        session
    }

    #[test]
    fn the_session_walks_detect_install_and_done() {
        let mut session = InstallSession::new();
        assert_eq!(session.phase(), &Phase::Idle);
        assert!(!session.can_install() && !session.can_commit());
        assert!(session.start_detect());
        assert_eq!(session.phase(), &Phase::Detecting);
        assert!(!session.start_detect(), "already detecting");
        session.detected(Ok(Manager::Apk));
        assert_eq!(session.phase(), &Phase::Ready { manager: Manager::Apk });
        assert!(session.can_install());
        assert_eq!(session.manager(), Some(Manager::Apk));

        let (manager, steps) = session.start_install(&names(&["jq"])).unwrap();
        assert_eq!(manager, Manager::Apk);
        assert_eq!(steps.len(), 1);
        assert_eq!(session.phase(), &Phase::Running);
        session.line(OutputLine { stream: Stream::Stdout, text: "installed".into() });
        session.finished(Ok(InstallOutcome { steps_run: 1, exit_code: 0 }));
        assert_eq!(session.phase(), &Phase::Done(InstallOutcome { steps_run: 1, exit_code: 0 }));
        assert!(session.can_commit());
        assert!(!session.can_install());
        assert_eq!(session.log().len(), 1);
    }

    #[test]
    fn a_failed_detection_can_be_retried_and_a_failed_install_cannot_be_committed() {
        let mut session = InstallSession::new();
        session.start_detect();
        session.detected(Err(PkgError::NoManager));
        assert_eq!(session.phase(), &Phase::Failed(PkgError::NoManager));
        assert!(session.start_detect(), "a retry is allowed after a failure");
        session.detected(Ok(Manager::Dnf));

        session.start_install(&names(&["jq"])).unwrap();
        session.finished(Err(PkgError::StepFailed { step_index: 0, exit_code: 1 }));
        assert!(!session.can_commit());
        assert_eq!(session.phase(), &Phase::Failed(PkgError::StepFailed { step_index: 0, exit_code: 1 }));
    }

    #[test]
    fn the_session_refuses_install_outside_ready_and_keeps_ready_on_a_bad_name() {
        let mut session = InstallSession::new();
        assert_eq!(session.start_install(&names(&["jq"])), Err(PkgError::NotReady));
        let mut session = ready_session(Manager::Apk);
        assert_eq!(session.start_install(&names(&["-x"])), Err(PkgError::BadName("-x".to_owned())));
        assert_eq!(session.phase(), &Phase::Ready { manager: Manager::Apk }, "the box stays ready");
        session.finished(Ok(InstallOutcome { steps_run: 0, exit_code: 0 }));
        assert!(matches!(session.phase(), Phase::Ready { .. }), "finished is ignored outside Running");
        session.detected(Err(PkgError::NoManager));
        assert!(matches!(session.phase(), Phase::Ready { .. }), "detected is ignored outside Detecting");
    }

    #[test]
    fn a_new_install_clears_the_old_log() {
        let mut session = ready_session(Manager::Apk);
        session.line(OutputLine { stream: Stream::Stdout, text: "old".into() });
        session.start_install(&names(&["jq"])).unwrap();
        assert!(session.log().is_empty());
    }

    #[test]
    fn the_package_box_is_checked_as_the_user_types() {
        assert_eq!(draft_problem(""), Some(PkgError::NoPackages));
        assert_eq!(draft_problem(" , \n"), Some(PkgError::NoPackages));
        assert_eq!(draft_problem("jq curl"), None);
        assert_eq!(draft_problem("jq, -rf"), Some(PkgError::BadName("-rf".to_owned())));
        assert_eq!(draft_problem("jq;rm"), Some(PkgError::BadName("jq;rm".to_owned())));
    }

    #[test]
    fn an_install_starts_only_when_ready_with_valid_names_and_cancels_only_while_running() {
        let idle = InstallSession::new();
        assert!(!idle.can_start("jq") && !idle.can_cancel());

        let mut session = ready_session(Manager::Apk);
        assert!(session.can_start("jq curl"));
        assert!(!session.can_start("") && !session.can_start("-x"), "a bad or empty box cannot start");
        assert!(!session.can_cancel());

        session.start_install(&names(&["jq"])).unwrap();
        assert!(!session.can_start("jq") && session.can_cancel());
        session.finished(Ok(InstallOutcome { steps_run: 1, exit_code: 0 }));
        assert!(!session.can_start("jq") && !session.can_cancel());
    }

    #[test]
    fn after_an_install_the_box_can_install_again_with_the_same_manager() {
        let mut session = ready_session(Manager::Apk);
        assert!(!session.ready_again(Manager::Apk), "not while the box is ready");
        session.start_install(&names(&["jq"])).unwrap();
        assert!(!session.ready_again(Manager::Apk), "not while the install runs");
        session.finished(Err(PkgError::Cancelled));
        assert!(session.ready_again(Manager::Apk));
        assert_eq!(session.phase(), &Phase::Ready { manager: Manager::Apk });
        assert!(session.can_start("curl"));
    }

    #[test]
    fn a_session_keeps_the_streamed_lines_of_a_fake_install() {
        let fake = Fake::new("running").with_steps(vec![
            Ok((step_chunks("refreshing\n"), 0)),
            Ok((step_chunks("installing jq\n"), 0)),
        ]);
        let mut session = ready_session(Manager::AptGet);
        let (manager, steps) = session.start_install(&names(&["jq"])).unwrap();
        assert_eq!(manager, Manager::AptGet);
        let mut lines = Vec::new();
        let outcome = run_steps(&fake, "web", &steps, &mut |line| lines.push(line), &|| false);
        for line in lines {
            session.line(line);
        }
        session.finished(outcome);
        assert_eq!(session.log().len(), 2);
        assert!(session.can_commit());
        assert_eq!(session.phase(), &Phase::Done(InstallOutcome { steps_run: 2, exit_code: 0 }));
    }
}
