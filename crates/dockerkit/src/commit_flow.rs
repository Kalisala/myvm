//! Keep a container's changes (doc section 3.9, phase 2b slice C1): the commit dialog's form and its checks, the list
//! of changes shown before a commit, the Dockerfile instructions for the dialog's advanced box, and the two things that
//! follow a commit: "replace this container" (recreate it from the image) and "keep my changes" in the container
//! editor (commit, then recreate with the edited settings).
//!
//! Everything reaches the engine through [`CommitEngine`] and [`recreate::Engine`], so the rules are tested with fakes.
//! [`Live`] is the real commit. The recreate steps reuse [`crate::recreate`], so a failed recreate rolls back as it does
//! everywhere else.
//!
//! [`RecreateStep::Committing`] is reported before the commit, and a failed commit is reported with that step
//! ([`commit_failure`]). Failures while preparing the new container's body, before the first change to the old
//! container, are still reported with step [`RecreateStep::Stopping`] and `rolled_back: true` (see [`prepare_failure`]).
//! The [`CommitRecreateError`] variants say which case it was.

use serde_json::Value;

use crate::api::{self, Change, ChangeSummary, CommitSpec, Proto};
use crate::edit::{self, ContainerForm};
use crate::recreate::{self, RecreateError, RecreateOutcome, RecreateStep};

/// The tag a commit gets when none is given.
pub const DEFAULT_TAG: &str = "latest";
/// The repository prefix of a proposed commit: `myvm/<container>`.
pub const REPO_PREFIX: &str = "myvm/";
/// Longest repository part (after the prefix) that is proposed.
const PROPOSED_NAME_MAX: usize = 100;

// ---------------------------------------------------------------------------------------------
// The commit form
// ---------------------------------------------------------------------------------------------

/// What the commit dialog asks for. Pause is on by default, so the files are not changed while the image is captured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitForm {
    pub repo: String,
    pub tag: String,
    pub comment: String,
    pub author: String,
    pub pause: bool,
}

impl Default for CommitForm {
    fn default() -> Self {
        Self { repo: String::new(), tag: DEFAULT_TAG.to_owned(), comment: String::new(), author: String::new(), pause: true }
    }
}

impl CommitForm {
    /// The proposed form for container `container_name` at `now_unix` (seconds since the epoch, UTC): the repository
    /// `myvm/<name>` with the name made of lowercase letters, digits and `-`, and the tag as a compact UTC timestamp
    /// such as `20261219-153000`, so each commit gets its own tag.
    pub fn default_for(container_name: &str, now_unix: u64) -> Self {
        Self {
            repo: format!("{REPO_PREFIX}{}", proposed_name(container_name)),
            tag: compact_timestamp(now_unix),
            ..Self::default()
        }
    }

    /// `repo:tag`: the image the commit makes.
    pub fn image_name(&self) -> String {
        format!("{}:{}", self.repo, self.tag)
    }

    /// The engine request for this form, with the Dockerfile instructions in `changes`.
    pub fn spec(&self, changes: Vec<String>) -> CommitSpec {
        CommitSpec {
            repo: self.repo.clone(),
            tag: self.tag.clone(),
            comment: self.comment.clone(),
            author: self.author.clone(),
            pause: self.pause,
            changes,
        }
    }
}

/// A container name made into a repository part: lowercase, with every run of characters that are not letters or digits
/// as one `-`, and no leading or trailing `-`. An empty result becomes `container`.
fn proposed_name(container_name: &str) -> String {
    let mut out = String::new();
    for c in container_name.trim_start_matches('/').chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    let cut: String = trimmed.chars().take(PROPOSED_NAME_MAX).collect();
    let cut = cut.trim_end_matches('-');
    if cut.is_empty() {
        "container".to_owned()
    } else {
        cut.to_owned()
    }
}

/// `YYYYMMDD-HHMMSS` in UTC for `secs` seconds since the epoch.
pub fn compact_timestamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rest = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}{month:02}{day:02}-{:02}{:02}{:02}", rest / 3600, rest % 3600 / 60, rest % 60)
}

/// The civil date of day `z` (days since 1970-01-01), as `(year, month, day)`. Howard Hinnant's algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// A field of the commit form that has a problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitField {
    Repo,
    Tag,
    Comment,
    Author,
}

/// What is wrong with a field. [`CommitProblem::TagExists`] is a warning: the commit is allowed, and the old image
/// loses the tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitProblem {
    RepoRequired,
    RepoInvalid,
    TagRequired,
    TagInvalid,
    TagExists,
}

impl CommitProblem {
    /// True for a warning, which does not stop the commit.
    pub fn is_warning(self) -> bool {
        matches!(self, Self::TagExists)
    }
}

/// The problems with `form`, and the warnings. `existing_images` holds the `repo:tag` names of the images on the engine.
/// An empty repository or tag is required (the tag defaults to `latest` in the form).
pub fn validate_commit_form(form: &CommitForm, existing_images: &[String]) -> Vec<(CommitField, CommitProblem)> {
    let mut problems = Vec::new();
    if form.repo.is_empty() {
        problems.push((CommitField::Repo, CommitProblem::RepoRequired));
    } else if !api::valid_image_repo(&form.repo) {
        problems.push((CommitField::Repo, CommitProblem::RepoInvalid));
    }
    if form.tag.is_empty() {
        problems.push((CommitField::Tag, CommitProblem::TagRequired));
    } else if !api::valid_image_tag(&form.tag) {
        problems.push((CommitField::Tag, CommitProblem::TagInvalid));
    } else if existing_images.contains(&form.image_name()) {
        problems.push((CommitField::Tag, CommitProblem::TagExists));
    }
    problems
}

// ---------------------------------------------------------------------------------------------
// The list of changes
// ---------------------------------------------------------------------------------------------

/// Directories that change all the time and are not worth listing: the kernel's, the devices, the run-time and temp
/// folders. Their entries are hidden unless the user asks to see them.
pub const NOISE_DIRS: [&str; 5] = ["/proc", "/sys", "/dev", "/run", "/tmp"];

/// Whether `path` is one of [`NOISE_DIRS`] or inside one.
pub fn is_noise(path: &str) -> bool {
    NOISE_DIRS.iter().any(|dir| path.strip_prefix(dir).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
}

/// The changes between a container and its image, sorted by path, with the noisy paths hidden until asked for.
/// Counts are over all changes, so the summary does not change when the filter does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangesView {
    changes: Vec<Change>,
    counts: ChangeSummary,
    show_noise: bool,
}

impl From<&[Change]> for ChangesView {
    fn from(changes: &[Change]) -> Self {
        let mut sorted = changes.to_vec();
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
        Self { counts: api::container_changes_summary(changes), changes: sorted, show_noise: false }
    }
}

impl ChangesView {
    /// How many changes of each kind there are, in all.
    pub fn counts(&self) -> ChangeSummary {
        self.counts
    }

    /// How many changes are in a noisy path (hidden while `show_noise` is off).
    pub fn noise_count(&self) -> usize {
        self.changes.iter().filter(|c| is_noise(&c.path)).count()
    }

    pub fn show_noise(&self) -> bool {
        self.show_noise
    }

    pub fn set_show_noise(&mut self, show: bool) {
        self.show_noise = show;
    }

    /// The changes to list, in path order, without the noisy paths unless `show_noise` is on.
    pub fn visible(&self) -> Vec<&Change> {
        self.changes.iter().filter(|c| self.show_noise || !is_noise(&c.path)).collect()
    }

    /// The first `n` visible changes.
    pub fn first_n(&self, n: usize) -> Vec<&Change> {
        self.visible().into_iter().take(n).collect()
    }

    /// How many visible changes [`ChangesView::first_n`] does not show.
    pub fn hidden_count(&self, n: usize) -> usize {
        self.visible().len().saturating_sub(n)
    }
}

// ---------------------------------------------------------------------------------------------
// Dockerfile instructions for the advanced box
// ---------------------------------------------------------------------------------------------

/// Why an instruction cannot be built from what the user typed. The UI words it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstructionError {
    /// A key or name with characters that are not allowed in it.
    BadName,
    /// A path that does not start with `/` (or contains a space).
    NotAbsolute,
    /// A value with a control character (a newline cannot go in one instruction).
    ControlCharacter,
}

/// `CMD ["a","b"]`: the command in the JSON form, so no shell is involved.
pub fn changes_instruction_cmd(cmd: &[String]) -> String {
    format!("CMD {}", json_array(cmd))
}

/// `ENTRYPOINT ["a","b"]`, in the JSON form.
pub fn entrypoint_instruction(cmd: &[String]) -> String {
    format!("ENTRYPOINT {}", json_array(cmd))
}

fn json_array(items: &[String]) -> String {
    serde_json::to_string(items).unwrap_or_else(|_| "[]".to_owned())
}

/// `ENV key="value"`. The key is a shell-style name. The value is double-quoted, with `\`, `"` and `$` escaped.
pub fn env_instruction(key: &str, value: &str) -> Result<String, InstructionError> {
    let mut chars = key.chars();
    let name_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !name_ok {
        return Err(InstructionError::BadName);
    }
    Ok(format!("ENV {key}={}", quote_value(value)?))
}

/// `LABEL key="value"`. The key is a reverse-DNS style name (letters, digits and `._/-`).
pub fn label_instruction(key: &str, value: &str) -> Result<String, InstructionError> {
    let name_ok = !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b));
    if !name_ok {
        return Err(InstructionError::BadName);
    }
    Ok(format!("LABEL {key}={}", quote_value(value)?))
}

/// `EXPOSE 80/tcp`, with the protocol named.
pub fn expose_instruction(port: u16, proto: Proto) -> String {
    format!("EXPOSE {port}/{}", proto.as_str())
}

/// `WORKDIR /path`. The path must start with `/` and have no spaces.
pub fn workdir_instruction(path: &str) -> Result<String, InstructionError> {
    if !path.starts_with('/') {
        return Err(InstructionError::NotAbsolute);
    }
    if path.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control()) {
        return Err(InstructionError::ControlCharacter);
    }
    Ok(format!("WORKDIR {path}"))
}

/// `USER name`, `USER 1000` or `USER 1000:1000`: letters, digits and `._:-`.
pub fn user_instruction(user: &str) -> Result<String, InstructionError> {
    let ok = !user.is_empty() && user.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b));
    if !ok {
        return Err(InstructionError::BadName);
    }
    Ok(format!("USER {user}"))
}

/// A double-quoted Dockerfile value: `\`, `"` and `$` are escaped, and a control character is refused.
fn quote_value(value: &str) -> Result<String, InstructionError> {
    if value.chars().any(char::is_control) {
        return Err(InstructionError::ControlCharacter);
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        if matches!(c, '\\' | '"' | '$') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// The engine calls
// ---------------------------------------------------------------------------------------------

/// The engine call a commit needs. Returns the new image's id.
pub trait CommitEngine {
    fn commit(&self, container: &str, spec: &CommitSpec) -> Result<String, String>;
}

/// The real engine, reached on `127.0.0.1:port`.
pub struct Live {
    pub port: u16,
}

impl CommitEngine for Live {
    fn commit(&self, container: &str, spec: &CommitSpec) -> Result<String, String> {
        api::commit_container(self.port, container, spec)
    }
}

/// What happens to the container after a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterCommit {
    /// Keep the image and do nothing else.
    Nothing,
    /// Run a new container called `name` from the image.
    RunNew { name: String },
    /// Replace the container with one made from the image (see [`replace_container_image`]).
    ReplaceContainer,
}

/// Why a commit-then-recreate did not finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitRecreateError {
    /// The form has an error (see [`validate_commit_form`]). Nothing was done.
    Invalid(Vec<(CommitField, CommitProblem)>),
    /// The commit failed. Nothing changed: the old container is still running as it was.
    Commit(String),
    /// The commit worked and the recreate failed. The image `image` stays. When `error.rolled_back` is true the
    /// old container is back under its name (and running if it was).
    Recreate { image: String, error: RecreateError },
}

/// A failure before the first change to the old container. [`RecreateStep`] has no step for preparing, so
/// `Stopping` is reported, with `rolled_back` true, since nothing was changed.
pub fn prepare_failure(message: String) -> RecreateError {
    RecreateError { step: RecreateStep::Stopping, message, rolled_back: true, old_kept_as: None }
}

/// A commit (or a check before it) that failed. Nothing was changed: the container is still as it was.
pub fn commit_failure(message: String) -> RecreateError {
    RecreateError { step: RecreateStep::Committing, message, rolled_back: true, old_kept_as: None }
}

/// Replace container `container` with one made from `new_image`, keeping its settings (environment, ports, volumes,
/// command, restart policy) and taking the image from the new one. `inspect_image` reads an image's inspect JSON by
/// name, so the environment the image brings can be told apart from the container's own. It is the same as the
/// container editor's form, with the image changed.
pub fn replace_container_image(
    engine: &dyn recreate::Engine,
    inspect_image: &dyn Fn(&str) -> Result<Value, String>,
    container: &str,
    new_image: &str,
    progress: &mut dyn FnMut(RecreateStep),
) -> Result<RecreateOutcome, RecreateError> {
    let old = engine.inspect(container).map_err(prepare_failure)?;
    let current = old.pointer("/Config/Image").and_then(Value::as_str).unwrap_or_default().to_owned();
    let image = inspect_image(&current).unwrap_or(Value::Null);
    let mut form = edit::form_from_inspect(&old, &image).map_err(prepare_failure)?;
    form.image = new_image.to_owned();
    let body = edit::create_body_from_form(&old, &form).map_err(prepare_failure)?;
    recreate::recreate(engine, container, &body, &form.name, progress)
}

/// "Keep my changes" in the container editor: check the commit form, commit the container as `commit_form.image_name()`,
/// and recreate it from that image with `form`'s settings (its environment and other overrides stay as they are). The
/// commit happens first, so a failed commit changes nothing. `progress` gets [`RecreateStep::Committing`] before the
/// commit, then the recreate's steps. Returns the image name and the outcome.
pub fn commit_then_recreate(
    commit: &dyn CommitEngine,
    engine: &dyn recreate::Engine,
    container: &str,
    form: &ContainerForm,
    commit_form: &CommitForm,
    progress: &mut dyn FnMut(RecreateStep),
) -> Result<(String, RecreateOutcome), CommitRecreateError> {
    let errors: Vec<(CommitField, CommitProblem)> =
        validate_commit_form(commit_form, &[]).into_iter().filter(|(_, p)| !p.is_warning()).collect();
    if !errors.is_empty() {
        return Err(CommitRecreateError::Invalid(errors));
    }
    let image = commit_form.image_name();
    progress(RecreateStep::Committing);
    commit.commit(container, &commit_form.spec(Vec::new())).map_err(CommitRecreateError::Commit)?;

    let recreated = (|| -> Result<RecreateOutcome, RecreateError> {
        let old = engine.inspect(container).map_err(prepare_failure)?;
        let mut next = form.clone();
        next.image = image.clone();
        let body = edit::create_body_from_form(&old, &next).map_err(prepare_failure)?;
        recreate::recreate(engine, container, &body, &next.name, progress)
    })();
    recreated.map(|outcome| (image.clone(), outcome)).map_err(|error| CommitRecreateError::Recreate { image, error })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ChangeKind;
    use crate::edit::{ContainerForm, PortRow, RestartChoice, VolumeKind, VolumeRow};
    use serde_json::json;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn the_default_form_pauses_and_uses_latest() {
        let form = CommitForm::default();
        assert!(form.pause);
        assert_eq!(form.tag, "latest");
        assert!(form.repo.is_empty(), "the repository has to be chosen");
    }

    #[test]
    fn a_proposal_names_the_repository_after_the_container_and_stamps_the_tag() {
        let form = CommitForm::default_for("/My_App.v2", 1_700_000_000);
        assert_eq!(form.repo, "myvm/my-app-v2");
        assert_eq!(form.tag, "20231114-221320");
        assert_eq!(form.image_name(), "myvm/my-app-v2:20231114-221320");
        assert_eq!(CommitForm::default_for("---", 0).repo, "myvm/container");
        let long = CommitForm::default_for(&"x".repeat(300), 0);
        assert_eq!(long.repo.len(), REPO_PREFIX.len() + PROPOSED_NAME_MAX);
        assert!(api::valid_image_repo(&long.repo));
    }

    #[test]
    fn compact_timestamps_match_known_dates() {
        assert_eq!(compact_timestamp(0), "19700101-000000");
        assert_eq!(compact_timestamp(951_782_400), "20000229-000000", "a leap day");
        assert_eq!(compact_timestamp(1_767_225_599), "20251231-235959");
        assert_eq!(compact_timestamp(1_767_225_600), "20260101-000000");
    }

    #[test]
    fn the_form_checks_repository_tag_and_warns_about_an_existing_tag() {
        let mut form = CommitForm::default();
        assert_eq!(validate_commit_form(&form, &[]), vec![(CommitField::Repo, CommitProblem::RepoRequired)]);
        form.repo = "Bad Name".to_owned();
        assert_eq!(validate_commit_form(&form, &[]), vec![(CommitField::Repo, CommitProblem::RepoInvalid)]);
        form.repo = "myvm/app".to_owned();
        form.tag = String::new();
        assert_eq!(validate_commit_form(&form, &[]), vec![(CommitField::Tag, CommitProblem::TagRequired)]);
        form.tag = "-bad".to_owned();
        assert_eq!(validate_commit_form(&form, &[]), vec![(CommitField::Tag, CommitProblem::TagInvalid)]);
        form.tag = "t1".to_owned();
        assert!(validate_commit_form(&form, &[]).is_empty());
        let existing = names(&["myvm/app:t1", "other:x"]);
        let warned = validate_commit_form(&form, &existing);
        assert_eq!(warned, vec![(CommitField::Tag, CommitProblem::TagExists)]);
        assert!(warned[0].1.is_warning() && !CommitProblem::RepoRequired.is_warning());
    }

    fn change(path: &str, kind: ChangeKind) -> Change {
        Change { path: path.to_owned(), kind }
    }

    #[test]
    fn the_changes_view_sorts_counts_and_hides_the_noisy_paths_until_asked() {
        let list = vec![
            change("/tmp/x", ChangeKind::Added),
            change("/etc/nginx/nginx.conf", ChangeKind::Modified),
            change("/proc/1/status", ChangeKind::Modified),
            change("/app", ChangeKind::Deleted),
            change("/dev", ChangeKind::Deleted),
            change("/run/lock", ChangeKind::Added),
            change("/tmpfiles/keep", ChangeKind::Added),
            change("/var/log/app.log", ChangeKind::Added),
        ];
        let mut view = ChangesView::from(list.as_slice());
        assert_eq!(view.counts(), ChangeSummary { added: 4, modified: 2, deleted: 2 });
        assert_eq!(view.noise_count(), 4, "/tmp/x, /proc/1/status, /dev and /run/lock");
        let shown: Vec<&str> = view.visible().iter().map(|c| c.path.as_str()).collect();
        assert_eq!(shown, ["/app", "/etc/nginx/nginx.conf", "/tmpfiles/keep", "/var/log/app.log"]);
        assert_eq!(view.hidden_count(2), 2);
        assert_eq!(view.first_n(2).len(), 2);
        view.set_show_noise(true);
        assert_eq!(view.visible().len(), 8, "every change is listed when noise is shown");
        assert_eq!(view.hidden_count(100), 0);
        assert_eq!(view.counts(), ChangeSummary { added: 4, modified: 2, deleted: 2 }, "the counts do not change");
    }

    #[test]
    fn noise_is_the_directory_itself_or_something_inside_it() {
        assert!(is_noise("/proc") && is_noise("/proc/self") && is_noise("/tmp/a/b"));
        assert!(!is_noise("/procedure") && !is_noise("/process/x") && !is_noise("/home/tmp"));
    }

    #[test]
    fn instructions_use_the_json_form_for_commands() {
        assert_eq!(changes_instruction_cmd(&names(&["a", "b c"])), r#"CMD ["a","b c"]"#);
        assert_eq!(entrypoint_instruction(&names(&["/init", "--x=\"1\""])), r#"ENTRYPOINT ["/init","--x=\"1\""]"#);
    }

    #[test]
    fn env_and_label_values_are_quoted_and_escaped() {
        assert_eq!(env_instruction("MODE", "dev").unwrap(), r#"ENV MODE="dev""#);
        assert_eq!(
            env_instruction("_A1", r#"say "hi" \ $HOME"#).unwrap(),
            r#"ENV _A1="say \"hi\" \\ \$HOME""#
        );
        assert_eq!(env_instruction("1BAD", "x"), Err(InstructionError::BadName));
        assert_eq!(env_instruction("A=B", "x"), Err(InstructionError::BadName));
        assert_eq!(env_instruction("A", "x\ny"), Err(InstructionError::ControlCharacter));
        assert_eq!(label_instruction("io.myvm.app", "nginx").unwrap(), r#"LABEL io.myvm.app="nginx""#);
        assert_eq!(label_instruction("bad key", "x"), Err(InstructionError::BadName));
        assert_eq!(label_instruction("k", "a\tb"), Err(InstructionError::ControlCharacter));
    }

    #[test]
    fn expose_workdir_and_user_check_what_they_are_given() {
        assert_eq!(expose_instruction(8080, Proto::Udp), "EXPOSE 8080/udp");
        assert_eq!(workdir_instruction("/srv/app").unwrap(), "WORKDIR /srv/app");
        assert_eq!(workdir_instruction("srv"), Err(InstructionError::NotAbsolute));
        assert_eq!(workdir_instruction("/a b"), Err(InstructionError::ControlCharacter));
        assert_eq!(user_instruction("1000:1000").unwrap(), "USER 1000:1000");
        assert_eq!(user_instruction("app user"), Err(InstructionError::BadName));
        assert_eq!(user_instruction(""), Err(InstructionError::BadName));
    }

    /// A commit that records its calls and can fail.
    struct FakeCommit {
        fail: Option<String>,
        calls: RefCell<Vec<(String, CommitSpec)>>,
    }

    impl CommitEngine for FakeCommit {
        fn commit(&self, container: &str, spec: &CommitSpec) -> Result<String, String> {
            self.calls.borrow_mut().push((container.to_owned(), spec.clone()));
            match &self.fail {
                Some(message) => Err(message.clone()),
                None => Ok("sha256:new".to_owned()),
            }
        }
    }

    /// A recreate engine with a fixed inspect, a record of the calls, and one call that fails on purpose.
    struct FakeEngine {
        inspect: Value,
        fail_inspect: bool,
        fail_create: Option<String>,
        log: RefCell<Vec<String>>,
        bodies: RefCell<Vec<Value>>,
    }

    impl FakeEngine {
        fn new(inspect: Value) -> Self {
            Self { inspect, fail_inspect: false, fail_create: None, log: RefCell::new(Vec::new()), bodies: RefCell::new(Vec::new()) }
        }
    }

    impl recreate::Engine for FakeEngine {
        fn inspect(&self, _id: &str) -> Result<Value, String> {
            self.log.borrow_mut().push("inspect".to_owned());
            if self.fail_inspect {
                Err("no such container".to_owned())
            } else {
                Ok(self.inspect.clone())
            }
        }
        fn stop(&self, _id: &str) -> Result<(), String> {
            self.log.borrow_mut().push("stop".to_owned());
            Ok(())
        }
        fn start(&self, _id: &str) -> Result<(), String> {
            self.log.borrow_mut().push("start".to_owned());
            Ok(())
        }
        fn rename(&self, _id: &str, new_name: &str) -> Result<(), String> {
            self.log.borrow_mut().push(format!("rename {new_name}"));
            Ok(())
        }
        fn create(&self, name: &str, body: &Value) -> Result<String, String> {
            self.log.borrow_mut().push(format!("create {name}"));
            self.bodies.borrow_mut().push(body.clone());
            match &self.fail_create {
                Some(message) => Err(message.clone()),
                None => Ok("newid".to_owned()),
            }
        }
        fn remove(&self, id: &str, _force: bool) -> Result<(), String> {
            self.log.borrow_mut().push(format!("remove {id}"));
            Ok(())
        }
        fn state(&self, _id: &str) -> Result<String, String> {
            Ok("running".to_owned())
        }
    }

    /// A running container `web` from `nginx:alpine`: env `MODE=dev` set by the user, the image's own `PATH`, a
    /// port 8080 -> 80 and a named volume `data` at `/data`.
    fn container() -> Value {
        json!({
            "Id": "abc123def456",
            "Name": "/web",
            "Config": {
                "Image": "nginx:alpine",
                "Env": ["PATH=/usr/bin", "MODE=dev"],
                "Cmd": ["nginx", "-g", "daemon off;"],
            },
            "HostConfig": {
                "PortBindings": {"80/tcp": [{"HostIp": "", "HostPort": "8080"}]},
                "Binds": ["data:/data"],
                "RestartPolicy": {"Name": "unless-stopped"},
                "NetworkMode": "bridge",
            },
            "Mounts": [{"Type": "volume", "Name": "data", "Destination": "/data", "RW": true}],
            "State": {"Running": true},
        })
    }

    fn image_inspect(name: &str) -> Result<Value, String> {
        if name == "nginx:alpine" {
            // The image's own command differs from the container's, so the container's command is an override to keep.
            Ok(json!({"Config": {"Env": ["PATH=/usr/bin"], "Cmd": ["sh"]}}))
        } else {
            Err(format!("no image {name}"))
        }
    }

    #[test]
    fn replacing_the_image_keeps_env_ports_volumes_and_command() {
        let engine = FakeEngine::new(container());
        let mut steps = Vec::new();
        let outcome = replace_container_image(&engine, &image_inspect, "web", "myvm/web:t1", &mut |s| steps.push(s));
        assert!(outcome.is_ok(), "{outcome:?}");
        let body = engine.bodies.borrow()[0].clone();
        assert_eq!(body["Image"], "myvm/web:t1");
        assert_eq!(body["Env"], json!(["MODE=dev"]), "the image's own PATH is not pinned");
        assert_eq!(body["HostConfig"]["Binds"], json!(["data:/data"]));
        assert_eq!(body["ExposedPorts"], json!({"80/tcp": {}}));
        assert_eq!(body["HostConfig"]["PortBindings"]["80/tcp"][0]["HostPort"], "8080");
        assert_eq!(body["Cmd"], json!(["nginx", "-g", "daemon off;"]));
        assert_eq!(body["HostConfig"]["RestartPolicy"]["Name"], "unless-stopped");
        assert_eq!(steps.last(), Some(&RecreateStep::Done));
    }

    #[test]
    fn a_failed_image_replacement_puts_the_old_container_back() {
        let mut engine = FakeEngine::new(container());
        engine.fail_create = Some("manifest unknown".to_owned());
        let err = replace_container_image(&engine, &image_inspect, "web", "myvm/missing:t", &mut |_| {}).unwrap_err();
        assert_eq!(err.step, RecreateStep::Creating);
        assert!(err.rolled_back);
        // Read the container (here and again inside the recreate), stop it, move it aside, try to create, then put it
        // back under its name and start it.
        let log = engine.log.borrow();
        assert_eq!(log[0], "inspect");
        assert_eq!(log[1], "inspect");
        assert_eq!(log[2], "stop");
        assert!(log[3].starts_with("rename ") && !log[3].ends_with(" web"), "{log:?}");
        assert_eq!(log[4], "create web");
        assert_eq!(log[5], "rename web");
        assert_eq!(log[6], "start");
        assert_eq!(log.len(), 7, "{log:?}");
    }

    #[test]
    fn a_container_that_cannot_be_read_is_not_touched() {
        let mut engine = FakeEngine::new(container());
        engine.fail_inspect = true;
        let err = replace_container_image(&engine, &image_inspect, "web", "myvm/web:t1", &mut |_| {}).unwrap_err();
        assert_eq!(err, prepare_failure("no such container".to_owned()));
        assert_eq!(engine.log.borrow().as_slice(), ["inspect"], "nothing else was called");
    }

    fn form_with_env(env: &[(&str, &str)]) -> ContainerForm {
        ContainerForm {
            name: "web".to_owned(),
            image: "nginx:alpine".to_owned(),
            env: env.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
            entrypoint: None,
            cmd: None,
            ports: vec![PortRow { host: Some(8080), container: 80, proto: Proto::Tcp, host_ip: String::new() }],
            volumes: vec![VolumeRow { kind: VolumeKind::Named, source: "data".into(), target: "/data".into(), read_only: false }],
            tty: false,
            open_stdin: false,
            restart: RestartChoice::UnlessStopped,
            privileged: false,
            network_mode: "bridge".into(),
            kept_anonymous: vec![],
            labels_add: BTreeMap::new(),
            shm_size: None,
        }
    }

    #[test]
    fn keep_my_changes_commits_first_and_recreates_from_the_new_image() {
        let commit = FakeCommit { fail: None, calls: RefCell::new(Vec::new()) };
        let engine = FakeEngine::new(container());
        let form = form_with_env(&[("MODE", "prod")]);
        let commit_form = CommitForm { repo: "myvm/web".into(), tag: "t1".into(), ..CommitForm::default() };
        let (image, outcome) =
            commit_then_recreate(&commit, &engine, "web", &form, &commit_form, &mut |_| {}).unwrap();
        assert_eq!(image, "myvm/web:t1");
        assert_eq!(outcome.new_id, "newid");
        let calls = commit.calls.borrow();
        assert_eq!(calls[0].0, "web");
        assert!(calls[0].1.pause, "the container is paused while it is captured");
        assert_eq!((calls[0].1.repo.as_str(), calls[0].1.tag.as_str()), ("myvm/web", "t1"));
        let body = engine.bodies.borrow()[0].clone();
        assert_eq!(body["Image"], "myvm/web:t1");
        assert_eq!(body["Env"], json!(["MODE=prod"]), "the user's environment stays as the override");
    }

    #[test]
    fn a_failed_commit_changes_nothing_on_the_engine() {
        let commit = FakeCommit { fail: Some("Docker said: no space".into()), calls: RefCell::new(Vec::new()) };
        let engine = FakeEngine::new(container());
        let commit_form = CommitForm { repo: "myvm/web".into(), ..CommitForm::default() };
        let err = commit_then_recreate(&commit, &engine, "web", &form_with_env(&[]), &commit_form, &mut |_| {}).unwrap_err();
        assert_eq!(err, CommitRecreateError::Commit("Docker said: no space".into()));
        assert!(engine.log.borrow().is_empty(), "no inspect, stop, rename or create: {:?}", engine.log.borrow());
    }

    #[test]
    fn an_invalid_commit_form_is_refused_before_the_commit_runs() {
        let commit = FakeCommit { fail: None, calls: RefCell::new(Vec::new()) };
        let engine = FakeEngine::new(container());
        let err = commit_then_recreate(&commit, &engine, "web", &form_with_env(&[]), &CommitForm::default(), &mut |_| {})
            .unwrap_err();
        assert_eq!(err, CommitRecreateError::Invalid(vec![(CommitField::Repo, CommitProblem::RepoRequired)]));
        assert!(commit.calls.borrow().is_empty());
    }

    #[test]
    fn a_failed_recreate_keeps_the_committed_image_and_reports_its_name() {
        let commit = FakeCommit { fail: None, calls: RefCell::new(Vec::new()) };
        let mut engine = FakeEngine::new(container());
        engine.fail_create = Some("bad port".to_owned());
        let commit_form = CommitForm { repo: "myvm/web".into(), tag: "t9".into(), ..CommitForm::default() };
        let err = commit_then_recreate(&commit, &engine, "web", &form_with_env(&[]), &commit_form, &mut |_| {})
            .unwrap_err();
        match err {
            CommitRecreateError::Recreate { image, error } => {
                assert_eq!(image, "myvm/web:t9");
                assert!(error.rolled_back);
                assert_eq!(error.step, RecreateStep::Creating);
            }
            other => panic!("expected a recreate failure, got {other:?}"),
        }
        assert_eq!(commit.calls.borrow().len(), 1, "the commit ran once");
    }

    #[test]
    fn a_failed_inspect_after_the_commit_keeps_the_image_too() {
        let commit = FakeCommit { fail: None, calls: RefCell::new(Vec::new()) };
        let mut engine = FakeEngine::new(container());
        engine.fail_inspect = true;
        let commit_form = CommitForm { repo: "myvm/web".into(), tag: "t2".into(), ..CommitForm::default() };
        let err = commit_then_recreate(&commit, &engine, "web", &form_with_env(&[]), &commit_form, &mut |_| {})
            .unwrap_err();
        assert!(matches!(err, CommitRecreateError::Recreate { ref image, .. } if image == "myvm/web:t2"), "{err:?}");
    }

    #[test]
    fn the_commit_is_reported_as_its_own_step_before_the_recreate_steps() {
        let commit = FakeCommit { fail: None, calls: RefCell::new(Vec::new()) };
        let engine = FakeEngine::new(container());
        let commit_form = CommitForm { repo: "myvm/web".into(), tag: "t3".into(), ..CommitForm::default() };
        let mut steps = Vec::new();
        commit_then_recreate(&commit, &engine, "web", &form_with_env(&[]), &commit_form, &mut |s| steps.push(s))
            .unwrap();
        assert_eq!(steps.first(), Some(&RecreateStep::Committing));
        assert_eq!(steps.last(), Some(&RecreateStep::Done));
        assert_eq!(steps.iter().filter(|s| **s == RecreateStep::Committing).count(), 1);
    }

    #[test]
    fn a_failed_commit_is_reported_as_the_committing_step_and_changes_nothing() {
        let failure = commit_failure("no space".to_owned());
        assert_eq!(failure.step, RecreateStep::Committing);
        assert!(failure.rolled_back && failure.old_kept_as.is_none());
        assert_eq!(prepare_failure("x".to_owned()).step, RecreateStep::Stopping, "preparing still says Stopping");
    }

    #[test]
    fn after_commit_choices_are_plain_values() {
        assert_ne!(AfterCommit::Nothing, AfterCommit::ReplaceContainer);
        assert_eq!(AfterCommit::RunNew { name: "x".into() }, AfterCommit::RunNew { name: "x".into() });
    }
}
