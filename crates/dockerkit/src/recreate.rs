//! Recreate: change a container by making a new one from a new body and swapping it in (doc section 3.9).
//!
//! Docker cannot edit a container in place, so the swap runs in this order: stop the old container (only
//! when it runs, so its ports are free), rename it aside, create the new one under the old name, start it
//! (only when the old one ran), wait until it runs, then remove the old one. A failure at any step rolls
//! back: the new container is removed, the old one gets its name back, and it is started again when it ran.
//! Named volumes survive a recreate; the container's own filesystem does not.
//!
//! The steps go through the [`Engine`] trait, so the state machine is tested with a fake engine that
//! fails on chosen calls. [`Live`] is the real engine on its loopback port.

use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::api;

/// The engine calls a recreate needs. Each returns an error message on failure.
pub trait Engine {
    /// The container's inspect JSON.
    fn inspect(&self, id: &str) -> Result<Value, String>;
    fn stop(&self, id: &str) -> Result<(), String>;
    fn start(&self, id: &str) -> Result<(), String>;
    fn rename(&self, id: &str, new_name: &str) -> Result<(), String>;
    /// Create a container named `name` from `body`, and return its id.
    fn create(&self, name: &str, body: &Value) -> Result<String, String>;
    /// Remove a container. Its named volumes stay.
    fn remove(&self, id: &str, force: bool) -> Result<(), String>;
    /// The container's state, such as `running` or `exited`.
    fn state(&self, id: &str) -> Result<String, String>;
}

/// The real engine, reached on `127.0.0.1:port`.
pub struct Live {
    pub port: u16,
}

impl Engine for Live {
    fn inspect(&self, id: &str) -> Result<Value, String> {
        api::inspect_container_raw(self.port, id)
    }

    fn stop(&self, id: &str) -> Result<(), String> {
        api::stop_container(self.port, id)
    }

    fn start(&self, id: &str) -> Result<(), String> {
        api::container_action(self.port, id, api::ContainerAction::Start)
    }

    fn rename(&self, id: &str, new_name: &str) -> Result<(), String> {
        api::rename_container(self.port, id, new_name)
    }

    fn create(&self, name: &str, body: &Value) -> Result<String, String> {
        api::create_container_from_body(self.port, name, body)
    }

    fn remove(&self, id: &str, force: bool) -> Result<(), String> {
        api::remove_container(self.port, id, force)
    }

    fn state(&self, id: &str) -> Result<String, String> {
        api::inspect_container(self.port, id).map(|info| info.state)
    }
}

/// How often and for how long to poll for a new container to run. Tests use zero values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub poll: Duration,
    pub timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self { poll: Duration::from_millis(500), timeout: Duration::from_secs(30) }
    }
}

/// The steps of a recreate, in order. Progress reports each one as it starts. `Committing` comes first only when
/// the container is committed to an image before it is recreated (see `commit_flow::commit_then_recreate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecreateStep {
    Committing,
    Stopping,
    Renaming,
    Creating,
    Starting,
    WaitingRunning,
    RemovingOld,
    RollingBack,
    Done,
}

/// A recreate that finished. The new container is running (or stopped, when the old one was).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecreateOutcome {
    pub new_id: String,
    /// False when the old container could not be removed. It is then left under `old_kept_as`.
    pub old_removed: bool,
    /// The name the old container is left under, when it was not removed.
    pub old_kept_as: Option<String>,
    /// Why the old container was not removed.
    pub old_remove_error: Option<String>,
}

/// A recreate that failed. When `rolled_back` is true the old container is back under its name and is
/// running again if it was running before. When it is false, `old_kept_as` names the container the user has
/// to put right by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecreateError {
    /// The step that failed.
    pub step: RecreateStep,
    pub message: String,
    pub rolled_back: bool,
    /// The name the old container still has, when the rollback did not finish.
    pub old_kept_as: Option<String>,
}

impl std::fmt::Display for RecreateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} failed: {}", self.step, self.message)
    }
}

impl std::error::Error for RecreateError {}

/// Recreate the container `old_id` as `new_name`, from `new_body` (a create body), with the default timing.
/// `progress` gets each step as it starts. See [`recreate_with_timing`].
pub fn recreate(
    engine: &dyn Engine,
    old_id: &str,
    new_body: &Value,
    new_name: &str,
    progress: &mut dyn FnMut(RecreateStep),
) -> Result<RecreateOutcome, RecreateError> {
    recreate_with_timing(engine, old_id, new_body, new_name, Timing::default(), progress)
}

/// [`recreate`] with the polling `timing`.
pub fn recreate_with_timing(
    engine: &dyn Engine,
    old_id: &str,
    new_body: &Value,
    new_name: &str,
    timing: Timing,
    progress: &mut dyn FnMut(RecreateStep),
) -> Result<RecreateOutcome, RecreateError> {
    // Nothing has changed yet, so a failure here needs no rollback.
    let before = |message: String| RecreateError {
        step: RecreateStep::Stopping,
        message,
        rolled_back: true,
        old_kept_as: None,
    };
    let inspected = engine.inspect(old_id).map_err(before)?;
    let original = inspected
        .get("Name")
        .and_then(Value::as_str)
        .map(|name| name.trim_start_matches('/').to_owned())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| before("the container has no name".to_owned()))?;
    // From here on the container is addressed by id: its name changes with the rename, and the new container takes the old name.
    let old_id: &str = inspected.get("Id").and_then(Value::as_str).filter(|id| !id.is_empty()).unwrap_or(old_id);
    let was_running = engine.state(old_id).map_err(before)? == "running";

    let mut staged = Staged {
        temp: temp_name(&original),
        current_name: original.clone(),
        original,
        was_running,
        renamed: false,
    };

    if was_running {
        progress(RecreateStep::Stopping);
        if let Err(message) = engine.stop(old_id) {
            return Err(undo(engine, old_id, &mut staged, None, progress, RecreateStep::Stopping, message));
        }
    }

    progress(RecreateStep::Renaming);
    if let Err(message) = engine.rename(old_id, &staged.temp) {
        return Err(undo(engine, old_id, &mut staged, None, progress, RecreateStep::Renaming, message));
    }
    staged.renamed = true;
    staged.current_name = staged.temp.clone();

    progress(RecreateStep::Creating);
    let new_id = match engine.create(new_name, new_body) {
        Ok(id) => id,
        Err(message) => {
            return Err(undo(engine, old_id, &mut staged, None, progress, RecreateStep::Creating, message));
        }
    };

    if was_running {
        progress(RecreateStep::Starting);
        if let Err(message) = engine.start(&new_id) {
            return Err(undo(engine, old_id, &mut staged, Some(&new_id), progress, RecreateStep::Starting, message));
        }
        progress(RecreateStep::WaitingRunning);
        if let Err(message) = wait_running(engine, &new_id, timing) {
            return Err(undo(
                engine,
                old_id,
                &mut staged,
                Some(&new_id),
                progress,
                RecreateStep::WaitingRunning,
                message,
            ));
        }
    }

    progress(RecreateStep::RemovingOld);
    let (old_removed, old_kept_as, old_remove_error) = match engine.remove(old_id, true) {
        Ok(()) => (true, None, None),
        Err(message) => (false, Some(staged.current_name.clone()), Some(message)),
    };
    progress(RecreateStep::Done);
    Ok(RecreateOutcome { new_id, old_removed, old_kept_as, old_remove_error })
}

/// What the recreate has changed so far, which is what a rollback must undo.
struct Staged {
    /// The old container's name before the edit.
    original: String,
    /// The name the old container is parked under while the new one is made.
    temp: String,
    /// The name the old container has now.
    current_name: String,
    was_running: bool,
    renamed: bool,
}

/// `<name>-old-<unix seconds>`, shortened when needed so it stays within the engine's 128 characters.
fn temp_name(original: &str) -> String {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let suffix = format!("-old-{seconds}");
    let keep = 128 - suffix.len();
    let base: String = original.chars().take(keep).collect();
    format!("{base}{suffix}")
}

/// Undo what [`recreate_with_timing`] has done, then say what failed. The new container (if any) is removed,
/// the old one is renamed back and started again when it ran. The rollback can fail on any of those calls; the
/// error then reports that, and names the old container's current name.
fn undo(
    engine: &dyn Engine,
    old_id: &str,
    staged: &mut Staged,
    new_id: Option<&str>,
    progress: &mut dyn FnMut(RecreateStep),
    step: RecreateStep,
    message: String,
) -> RecreateError {
    progress(RecreateStep::RollingBack);
    let mut problems = Vec::new();
    if let Some(Err(e)) = new_id.map(|id| engine.remove(id, true)) {
        problems.push(format!("remove the new container: {e}"));
    }
    if staged.renamed {
        match engine.rename(old_id, &staged.original) {
            Ok(()) => staged.current_name = staged.original.clone(),
            Err(e) => problems.push(format!("rename the old container back: {e}")),
        }
    }
    if let Some(Err(e)) = staged.was_running.then(|| engine.start(old_id)) {
        problems.push(format!("start the old container: {e}"));
    }
    if problems.is_empty() {
        RecreateError { step, message, rolled_back: true, old_kept_as: None }
    } else {
        RecreateError {
            step,
            message: format!("{message}; rollback failed: {}", problems.join("; ")),
            rolled_back: false,
            old_kept_as: Some(staged.current_name.clone()),
        }
    }
}

/// Poll the container's state until it is `running`, every `timing.poll`, for up to `timing.timeout`. The
/// check runs at least once, so a zero timeout still looks once.
fn wait_running(engine: &dyn Engine, id: &str, timing: Timing) -> Result<(), String> {
    let deadline = Instant::now() + timing.timeout;
    loop {
        let last = match engine.state(id) {
            Ok(state) if state == "running" => return Ok(()),
            Ok(state) => format!("its state is '{state}'"),
            Err(e) => e,
        };
        if Instant::now() >= deadline {
            return Err(format!("the new container did not reach running within {:?} ({last})", timing.timeout));
        }
        sleep(timing.poll);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{HashMap, VecDeque};

    use crate::api::tests::{http, scripted_engine};

    /// A fake engine. It records every call, keeps container names so a clash fails as the real engine's
    /// does, and fails the nth call of an operation when a test asks for it.
    struct Mock {
        log: RefCell<Vec<String>>,
        /// id -> name. The old container is `old1`, a created one is `new1`.
        names: RefCell<HashMap<String, String>>,
        counts: RefCell<HashMap<&'static str, usize>>,
        /// Operation -> (which call fails, 1-based, and its message).
        failures: HashMap<&'static str, (usize, String)>,
        /// The states `state` answers in turn; the last one repeats.
        states: RefCell<VecDeque<String>>,
        bodies: RefCell<Vec<Value>>,
    }

    impl Mock {
        fn new(old_name: &str) -> Self {
            Self {
                log: RefCell::new(Vec::new()),
                names: RefCell::new(HashMap::from([("old1".to_owned(), old_name.to_owned())])),
                counts: RefCell::new(HashMap::new()),
                failures: HashMap::new(),
                states: RefCell::new(VecDeque::from(["running".to_owned()])),
                bodies: RefCell::new(Vec::new()),
            }
        }

        fn states(self, states: &[&str]) -> Self {
            *self.states.borrow_mut() = states.iter().map(|s| (*s).to_owned()).collect();
            self
        }

        /// Make the `nth` call of `op` fail with `message`.
        fn fail(mut self, op: &'static str, nth: usize, message: &str) -> Self {
            self.failures.insert(op, (nth, message.to_owned()));
            self
        }

        fn log(&self, entry: String) {
            self.log.borrow_mut().push(entry);
        }

        /// Count this call of `op`, and fail it when a test asked for that call to fail.
        fn check(&self, op: &'static str) -> Result<(), String> {
            let mut counts = self.counts.borrow_mut();
            let count = counts.entry(op).or_insert(0);
            *count += 1;
            match self.failures.get(op) {
                Some((nth, message)) if *nth == *count => Err(message.clone()),
                _ => Ok(()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.log.borrow().clone()
        }

        fn name_of(&self, id: &str) -> Option<String> {
            self.names.borrow().get(id).cloned()
        }
    }

    impl Engine for Mock {
        fn inspect(&self, id: &str) -> Result<Value, String> {
            self.log(format!("inspect {id}"));
            self.check("inspect")?;
            // Like the engine, take an id or a name, and answer with the id.
            let by_name = self.names.borrow().iter().find(|(_, n)| n.as_str() == id).map(|(i, _)| i.clone());
            let id = by_name.unwrap_or_else(|| id.to_owned());
            let name = self.name_of(&id).unwrap_or_default();
            Ok(serde_json::json!({"Id": id, "Name": format!("/{name}")}))
        }

        fn stop(&self, id: &str) -> Result<(), String> {
            self.log(format!("stop {id}"));
            self.check("stop")
        }

        fn start(&self, id: &str) -> Result<(), String> {
            self.log(format!("start {id}"));
            self.check("start")
        }

        fn rename(&self, id: &str, new_name: &str) -> Result<(), String> {
            self.log(format!("rename {id} {new_name}"));
            self.check("rename")?;
            let taken = self.names.borrow().iter().any(|(other, name)| other != id && name == new_name);
            if taken {
                return Err(format!("Conflict: the name {new_name} is already in use"));
            }
            self.names.borrow_mut().insert(id.to_owned(), new_name.to_owned());
            Ok(())
        }

        fn create(&self, name: &str, body: &Value) -> Result<String, String> {
            self.log(format!("create {name}"));
            self.check("create")?;
            if self.names.borrow().values().any(|n| n == name) {
                return Err(format!("a container named '{name}' already exists"));
            }
            self.names.borrow_mut().insert("new1".to_owned(), name.to_owned());
            self.bodies.borrow_mut().push(body.clone());
            Ok("new1".to_owned())
        }

        fn remove(&self, id: &str, force: bool) -> Result<(), String> {
            self.log(format!("remove {id} force={force}"));
            self.check("remove")?;
            self.names.borrow_mut().remove(id);
            Ok(())
        }

        fn state(&self, id: &str) -> Result<String, String> {
            self.log(format!("state {id}"));
            self.check("state")?;
            let mut states = self.states.borrow_mut();
            if states.len() > 1 {
                Ok(states.pop_front().unwrap_or_default())
            } else {
                Ok(states.front().cloned().unwrap_or_else(|| "running".to_owned()))
            }
        }
    }

    /// Timing for tests: no waiting, and a single look when the container does not run.
    fn instant() -> Timing {
        Timing { poll: Duration::ZERO, timeout: Duration::ZERO }
    }

    /// Run a recreate of `old1` as `app` with the mock, and return the result and the steps reported.
    fn run(mock: &Mock, timing: Timing) -> (Result<RecreateOutcome, RecreateError>, Vec<RecreateStep>) {
        let body = serde_json::json!({"Image": "nginx:alpine"});
        let mut steps = Vec::new();
        let result = recreate_with_timing(mock, "old1", &body, "app", timing, &mut |s| steps.push(s));
        (result, steps)
    }

    /// The call log with the temporary name shown as `<temp>`, so tests can compare whole sequences.
    fn shape(calls: &[String]) -> Vec<String> {
        calls
            .iter()
            .map(|call| {
                let mut parts = call.splitn(3, ' ');
                match (parts.next(), parts.next(), parts.next()) {
                    (Some("rename"), Some(id), Some(new)) if new.contains("-old-") => format!("rename {id} <temp>"),
                    _ => call.clone(),
                }
            })
            .collect()
    }

    #[test]
    fn a_running_container_is_swapped_and_the_old_one_removed_on_success() {
        let mock = Mock::new("app").states(&["running", "running"]);
        let (result, steps) = run(&mock, instant());
        let outcome = result.unwrap();
        assert_eq!(outcome.new_id, "new1");
        assert!(outcome.old_removed);
        assert_eq!(outcome.old_kept_as, None);
        assert_eq!(outcome.old_remove_error, None);
        assert_eq!(
            shape(&mock.calls()),
            [
                "inspect old1",
                "state old1",
                "stop old1",
                "rename old1 <temp>",
                "create app",
                "start new1",
                "state new1",
                "remove old1 force=true",
            ]
        );
        assert_eq!(
            steps,
            [
                RecreateStep::Stopping,
                RecreateStep::Renaming,
                RecreateStep::Creating,
                RecreateStep::Starting,
                RecreateStep::WaitingRunning,
                RecreateStep::RemovingOld,
                RecreateStep::Done,
            ]
        );
        assert_eq!(mock.bodies.borrow().as_slice(), [serde_json::json!({"Image": "nginx:alpine"})]);
    }

    #[test]
    fn the_parked_name_is_the_old_name_with_a_timestamp() {
        let mock = Mock::new("app").states(&["running", "running"]);
        run(&mock, instant()).0.unwrap();
        let rename = mock.calls().into_iter().find(|c| c.starts_with("rename old1 ")).unwrap();
        let parked = rename.trim_start_matches("rename old1 ");
        let stamp = parked.strip_prefix("app-old-").expect("parked under the old name");
        assert!(stamp.parse::<u64>().is_ok_and(|n| n > 1_600_000_000), "{stamp} is a unix time");
    }

    #[test]
    fn a_stopped_container_is_replaced_but_the_new_one_is_not_started() {
        let mock = Mock::new("app").states(&["exited"]);
        let (result, steps) = run(&mock, instant());
        let outcome = result.unwrap();
        assert!(outcome.old_removed);
        assert_eq!(
            shape(&mock.calls()),
            ["inspect old1", "state old1", "rename old1 <temp>", "create app", "remove old1 force=true"]
        );
        assert_eq!(steps, [RecreateStep::Renaming, RecreateStep::Creating, RecreateStep::RemovingOld, RecreateStep::Done]);
    }

    #[test]
    fn a_failed_stop_leaves_the_old_container_as_it_was() {
        let mock = Mock::new("app").states(&["running"]).fail("stop", 1, "stop refused");
        let (result, steps) = run(&mock, instant());
        let err = result.unwrap_err();
        assert_eq!(err.step, RecreateStep::Stopping);
        assert_eq!(err.message, "stop refused");
        assert!(err.rolled_back);
        assert_eq!(err.old_kept_as, None);
        assert_eq!(shape(&mock.calls()), ["inspect old1", "state old1", "stop old1", "start old1"]);
        assert_eq!(steps, [RecreateStep::Stopping, RecreateStep::RollingBack]);
        assert_eq!(mock.name_of("old1").as_deref(), Some("app"));
    }

    #[test]
    fn a_failed_rename_is_rolled_back_by_starting_the_old_container_again() {
        let mock = Mock::new("app").states(&["running"]).fail("rename", 1, "rename refused");
        let err = run(&mock, instant()).0.unwrap_err();
        assert_eq!(err.step, RecreateStep::Renaming);
        assert!(err.rolled_back);
        assert_eq!(
            shape(&mock.calls()),
            ["inspect old1", "state old1", "stop old1", "rename old1 <temp>", "start old1"],
            "nothing was renamed, so there is no rename back"
        );
        assert_eq!(mock.name_of("old1").as_deref(), Some("app"));
    }

    #[test]
    fn a_failed_create_renames_the_old_container_back_and_starts_it() {
        let mock = Mock::new("app").states(&["running"]).fail("create", 1, "no space left");
        let err = run(&mock, instant()).0.unwrap_err();
        assert_eq!(err.step, RecreateStep::Creating);
        assert_eq!(err.message, "no space left");
        assert!(err.rolled_back);
        assert_eq!(err.old_kept_as, None);
        assert_eq!(
            shape(&mock.calls()),
            [
                "inspect old1",
                "state old1",
                "stop old1",
                "rename old1 <temp>",
                "create app",
                "rename old1 app",
                "start old1",
            ]
        );
        assert_eq!(mock.name_of("old1").as_deref(), Some("app"));
    }

    #[test]
    fn a_failed_start_removes_the_new_container_and_restores_the_old_one() {
        let mock = Mock::new("app").states(&["running"]).fail("start", 1, "port is already allocated");
        let err = run(&mock, instant()).0.unwrap_err();
        assert_eq!(err.step, RecreateStep::Starting);
        assert!(err.rolled_back);
        assert_eq!(
            shape(&mock.calls()),
            [
                "inspect old1",
                "state old1",
                "stop old1",
                "rename old1 <temp>",
                "create app",
                "start new1",
                "remove new1 force=true",
                "rename old1 app",
                "start old1",
            ]
        );
        assert_eq!(mock.name_of("old1").as_deref(), Some("app"));
        assert_eq!(mock.name_of("new1"), None);
    }

    #[test]
    fn a_new_container_that_never_runs_is_rolled_back_the_same_way() {
        let mock = Mock::new("app").states(&["running", "created"]);
        let timing = Timing { poll: Duration::ZERO, timeout: Duration::ZERO };
        let (result, steps) = run(&mock, timing);
        let err = result.unwrap_err();
        assert_eq!(err.step, RecreateStep::WaitingRunning);
        assert!(err.message.contains("did not reach running"), "{}", err.message);
        assert!(err.message.contains("'created'"), "{}", err.message);
        assert!(err.rolled_back);
        let calls = shape(&mock.calls());
        assert_eq!(&calls[calls.len() - 3..], ["remove new1 force=true", "rename old1 app", "start old1"]);
        assert_eq!(steps.last(), Some(&RecreateStep::RollingBack));
        assert_eq!(mock.name_of("old1").as_deref(), Some("app"));
    }

    #[test]
    fn a_wait_that_ends_in_running_passes_after_a_few_looks() {
        let mock = Mock::new("app").states(&["running", "starting", "starting", "running"]);
        let timing = Timing { poll: Duration::ZERO, timeout: Duration::from_secs(60) };
        let outcome = run(&mock, timing).0.unwrap();
        assert!(outcome.old_removed);
        assert_eq!(mock.calls().iter().filter(|c| c.starts_with("state new1")).count(), 3);
    }

    #[test]
    fn a_container_given_by_name_is_removed_by_id_not_the_new_container_that_takes_the_name() {
        let mock = Mock::new("app").states(&["running", "running"]);
        let body = serde_json::json!({"Image": "nginx:alpine"});
        let outcome = recreate_with_timing(&mock, "app", &body, "app", instant(), &mut |_| {}).unwrap();
        assert!(outcome.old_removed);
        let calls = mock.calls();
        assert!(calls.iter().any(|c| c == "remove old1 force=true"), "{calls:?}");
        assert!(!calls.iter().any(|c| c.starts_with("remove app")), "{calls:?}");
        assert_eq!(mock.name_of("new1").as_deref(), Some("app"), "the new container still exists");
        assert!(mock.name_of("old1").is_none());
    }

    #[test]
    fn a_failed_removal_of_the_old_container_is_still_a_success() {
        let mock = Mock::new("app").states(&["running", "running"]).fail("remove", 1, "device busy");
        let (result, steps) = run(&mock, instant());
        let outcome = result.unwrap();
        assert_eq!(outcome.new_id, "new1");
        assert!(!outcome.old_removed);
        assert_eq!(outcome.old_remove_error.as_deref(), Some("device busy"));
        let kept = outcome.old_kept_as.expect("the old container is left under its parked name");
        assert!(kept.starts_with("app-old-"), "{kept}");
        assert_eq!(mock.name_of("old1").as_deref(), Some(kept.as_str()));
        assert_eq!(steps.last(), Some(&RecreateStep::Done));
    }

    #[test]
    fn when_the_rollback_cannot_rename_the_old_container_back_it_is_reported_with_its_parked_name() {
        let mock = Mock::new("app").states(&["running"]).fail("create", 1, "no space").fail("rename", 2, "rename refused");
        let err = run(&mock, instant()).0.unwrap_err();
        assert_eq!(err.step, RecreateStep::Creating);
        assert!(!err.rolled_back);
        assert!(err.message.contains("no space"), "{}", err.message);
        assert!(err.message.contains("rollback failed: rename the old container back: rename refused"), "{}", err.message);
        let kept = err.old_kept_as.expect("the user must rename it by hand");
        assert!(kept.starts_with("app-old-"), "{kept}");
        // The start is still tried, so the old container runs under its parked name.
        assert_eq!(mock.calls().last().map(String::as_str), Some("start old1"));
    }

    #[test]
    fn when_the_new_container_cannot_be_removed_the_old_name_is_still_taken() {
        // The start fails, the new container cannot be removed, so the old one cannot take its name back.
        let mock = Mock::new("app")
            .states(&["running"])
            .fail("start", 1, "port is already allocated")
            .fail("remove", 1, "stuck");
        let err = run(&mock, instant()).0.unwrap_err();
        assert_eq!(err.step, RecreateStep::Starting);
        assert!(!err.rolled_back);
        assert!(err.message.contains("remove the new container: stuck"), "{}", err.message);
        assert!(err.message.contains("rename the old container back"), "{}", err.message);
        let kept = err.old_kept_as.expect("kept under its parked name");
        assert!(kept.starts_with("app-old-"), "{kept}");
        assert_eq!(mock.name_of("old1").as_deref(), Some(kept.as_str()));
    }

    #[test]
    fn when_the_old_container_cannot_be_started_again_it_keeps_its_own_name() {
        let mock = Mock::new("app").states(&["running"]).fail("create", 1, "no space").fail("start", 1, "daemon busy");
        let err = run(&mock, instant()).0.unwrap_err();
        assert!(!err.rolled_back);
        assert!(err.message.contains("start the old container: daemon busy"), "{}", err.message);
        assert_eq!(err.old_kept_as.as_deref(), Some("app"), "renamed back, so it keeps the name the user knows");
    }

    #[test]
    fn a_failed_inspect_changes_nothing() {
        let mock = Mock::new("app").fail("inspect", 1, "No such container");
        let (result, steps) = run(&mock, instant());
        let err = result.unwrap_err();
        assert_eq!(err.step, RecreateStep::Stopping);
        assert_eq!(err.message, "No such container");
        assert!(err.rolled_back);
        assert_eq!(err.old_kept_as, None);
        assert_eq!(mock.calls(), ["inspect old1"]);
        assert!(steps.is_empty());
    }

    #[test]
    fn a_failed_state_read_before_the_swap_changes_nothing() {
        let mock = Mock::new("app").fail("state", 1, "engine went away");
        let err = run(&mock, instant()).0.unwrap_err();
        assert_eq!(err.step, RecreateStep::Stopping);
        assert!(err.rolled_back);
        assert_eq!(mock.calls(), ["inspect old1", "state old1"]);
    }

    #[test]
    fn a_long_name_is_shortened_so_the_parked_name_stays_valid() {
        let long = "a".repeat(128);
        let mock = Mock::new(&long).states(&["exited"]);
        let body = serde_json::json!({"Image": "nginx:alpine"});
        let result = recreate_with_timing(&mock, "old1", &body, "app", instant(), &mut |_| {});
        assert!(result.is_ok());
        let rename = mock.calls().into_iter().find(|c| c.starts_with("rename old1 ")).unwrap();
        let parked = rename.trim_start_matches("rename old1 ");
        assert!(parked.len() <= 128, "{} characters", parked.len());
        assert!(parked.contains("-old-"));
    }

    #[test]
    fn the_default_timing_polls_twice_a_second_for_thirty_seconds() {
        let timing = Timing::default();
        assert_eq!(timing.poll, Duration::from_millis(500));
        assert_eq!(timing.timeout, Duration::from_secs(30));
    }

    /// The same flow over HTTP: the real [`Live`] engine against a scripted fake engine. Routes match on the
    /// path alone where the query (a temporary name) cannot be known in advance.
    #[test]
    fn live_engine_sends_the_documented_requests_in_order() {
        let old = r#"{"Id":"old1","Name":"/app","State":{"Status":"running"},"Config":{"Image":"nginx:alpine"}}"#;
        let new = r#"{"Id":"new1","Name":"/app","State":{"Status":"running"},"Config":{"Image":"nginx:alpine"}}"#;
        let (port, seen) = scripted_engine(vec![
            ("/containers/old1/json", vec![http("200 OK", old)]),
            ("/containers/old1/stop", vec![http("204 No Content", "")]),
            ("/containers/old1/rename", vec![http("204 No Content", "")]),
            ("/containers/create", vec![http("201 Created", r#"{"Id":"new1","Warnings":[]}"#)]),
            ("/containers/new1/start", vec![http("204 No Content", "")]),
            ("/containers/new1/json", vec![http("200 OK", new)]),
            ("/containers/old1", vec![http("204 No Content", "")]),
        ]);
        let engine = Live { port };
        let body = serde_json::json!({"Image": "nginx:alpine"});
        let mut steps = Vec::new();
        let outcome = recreate_with_timing(&engine, "old1", &body, "app", instant(), &mut |s| steps.push(s)).unwrap();
        assert_eq!(outcome.new_id, "new1");
        assert!(outcome.old_removed);

        let heads: Vec<String> =
            seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap_or_default().to_owned()).collect();
        assert_eq!(heads[0], "GET /containers/old1/json HTTP/1.1");
        assert_eq!(heads[1], "GET /containers/old1/json HTTP/1.1", "the state read is the inspect");
        assert_eq!(heads[2], "POST /containers/old1/stop?t=10 HTTP/1.1");
        assert!(heads[3].starts_with("POST /containers/old1/rename?name=app-old-"), "{}", heads[3]);
        assert_eq!(heads[4], "POST /containers/create?name=app HTTP/1.1");
        assert_eq!(heads[5], "POST /containers/new1/start HTTP/1.1");
        assert_eq!(heads[6], "GET /containers/new1/json HTTP/1.1");
        assert_eq!(heads[7], "DELETE /containers/old1?force=1&v=0 HTTP/1.1");
        assert_eq!(heads.len(), 8);
        assert_eq!(steps.last(), Some(&RecreateStep::Done));
    }
}
