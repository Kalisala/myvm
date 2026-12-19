//! Live check of Docker Compose in the dock against a real engine: create a project, bring it up, read its status, add an
//! override that changes the published port, bring it up again, take it down with its volumes, and delete it. Ignored by
//! default: it creates and removes the project `rtest-compose` under `/srv/myvm/compose` and its containers. The dock
//! (`myvm-dock`, with `/srv/myvm` mounted) must be running. Run with `MYVM_TEST_PORT=2375 cargo test -p dockerkit --test
//! live_compose -- --ignored --nocapture`.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use dockerkit::compose::{
    self, ComposeAction, ComposeTemplate, LineKind, ProjectFile, PullPolicy, Recreate, RunOutcome,
};
use dockerkit::dockerfile::RootLive;
use dockerkit::files::Live as FilesLive;

const PROJECT: &str = "rtest-compose";
const OVERRIDE: &str = "port.yaml";

fn port() -> u16 {
    std::env::var("MYVM_TEST_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(2375)
}

/// One service publishing host port 18095.
fn main_text() -> String {
    "services:\n  app:\n    image: nginx:alpine\n    ports:\n      - \"18095:80\"\n".to_owned()
}

/// Replaces the published ports with host port 18096.
fn override_text() -> String {
    "services:\n  app:\n    ports: !override\n      - \"18096:80\"\n".to_owned()
}

fn up() -> ComposeAction {
    ComposeAction::Up { build: false, pull: PullPolicy::Missing, recreate: Recreate::Auto, remove_orphans: false }
}

fn down() -> ComposeAction {
    ComposeAction::Down { volumes: true, remove_orphans: true }
}

/// Take the project down (with and without the override file, since either may be the active set) and delete it. Every
/// result is ignored: this is the cleanup, and it must not stop on a project that was never made.
fn cleanup(port: u16) {
    let engine = compose::Live { port };
    let root = RootLive { port };
    let _ = compose::run_action(&engine, PROJECT, &[OVERRIDE.to_owned()], &down(), &mut |_| {}, &|| false);
    let _ = compose::run_action(&engine, PROJECT, &[], &down(), &mut |_| {}, &|| false);
    let _ = compose::delete_project(&root, PROJECT);
}

#[test]
#[ignore = "needs a running engine and the dock"]
fn compose_project_up_override_status_down_and_delete() {
    let port = port();
    cleanup(port);
    let result = catch_unwind(AssertUnwindSafe(|| run_checks(port)));
    cleanup(port);
    if let Err(payload) = result {
        resume_unwind(payload);
    }
}

fn run_checks(port: u16) {
    let engine = compose::Live { port };
    let files = FilesLive { port };
    let root = RootLive { port };
    let template = ComposeTemplate {
        id: "live",
        title_key: "live",
        files: vec![ProjectFile { name: "compose.yaml".to_owned(), text: main_text() }],
    };

    // Create the project and check that it is listed, loads, and merges.
    compose::create_project(&files, PROJECT, &template).expect("create the project");
    let listed = compose::list_projects(&files).expect("list the projects");
    assert!(listed.iter().any(|p| p.name == PROJECT && !p.broken), "{listed:?}");
    let project = compose::load_project(&files, PROJECT).expect("load the project");
    assert!(project.active_overrides.is_empty(), "{:?}", project.active_overrides);
    let preview = compose::merged_preview(&engine, PROJECT, &[]).expect("config");
    assert!(preview.yaml.contains("nginx:alpine"), "{}", preview.yaml);

    // Up: the output streams, and the one service runs.
    let mut lines = Vec::new();
    let outcome = compose::run_action(&engine, PROJECT, &[], &up(), &mut |line| lines.push(line), &|| false);
    assert_eq!(outcome, Ok(RunOutcome { exit_code: 0 }), "{lines:?}");
    assert!(lines.iter().any(|l| l.kind == LineKind::Progress), "no progress lines: {lines:?}");
    let services = compose::fetch_status(&engine, PROJECT, &[]).expect("ps");
    assert_eq!(services.len(), 1, "{services:?}");
    assert_eq!(services[0].state, "running", "{services:?}");
    assert!(services[0].ports.iter().any(|p| p.ends_with("18095->80/tcp")), "{:?}", services[0].ports);

    // Add an override that changes the port, activate it, and bring the project up again (it is recreated).
    compose::add_override(&files, PROJECT, OVERRIDE, &override_text()).expect("add the override");
    compose::save_settings(&files, PROJECT, &[OVERRIDE.to_owned()]).expect("activate the override");
    let merged = compose::merged_preview(&engine, PROJECT, &[OVERRIDE.to_owned()]).expect("config with the override");
    assert!(merged.yaml.contains("18096"), "{}", merged.yaml);
    lines.clear();
    let outcome = compose::run_action(&engine, PROJECT, &[OVERRIDE.to_owned()], &up(), &mut |l| lines.push(l), &|| false);
    assert_eq!(outcome, Ok(RunOutcome { exit_code: 0 }), "{lines:?}");
    let services = compose::fetch_status(&engine, PROJECT, &[OVERRIDE.to_owned()]).expect("ps after the override");
    assert_eq!(services.len(), 1, "{services:?}");
    assert!(services[0].ports.iter().any(|p| p.ends_with("18096->80/tcp")), "{:?}", services[0].ports);

    // Down with volumes, then delete the project.
    let outcome = compose::run_action(&engine, PROJECT, &[OVERRIDE.to_owned()], &down(), &mut |_| {}, &|| false);
    assert_eq!(outcome, Ok(RunOutcome { exit_code: 0 }));
    let services = compose::fetch_status(&engine, PROJECT, &[OVERRIDE.to_owned()]).expect("ps after down");
    assert!(services.is_empty(), "{services:?}");
    compose::delete_project(&root, PROJECT).expect("delete the project");
    let listed = compose::list_projects(&files).expect("list after delete");
    assert!(!listed.iter().any(|p| p.name == PROJECT), "{listed:?}");
}
