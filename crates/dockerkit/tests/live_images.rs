//! Live check of the image engine against a real engine: install a package in a running container, commit its changes,
//! build an image from the commit, and replace the container's image. Ignored by default: it creates and removes
//! containers and images named `rtest-img` and `myvm/rtest-img*`. Run with `MYVM_TEST_PORT=2375 cargo test -p dockerkit
//! --test live_images -- --ignored --nocapture`.

use dockerkit::api::{self, CommitSpec, ContainerAction, ContainerSpec};
use dockerkit::commit_flow::replace_container_image;
use dockerkit::dockerfile::{BuildForm, run_build};
use dockerkit::pkgmgr::{self, Live as PkgLive, Manager};
use dockerkit::recreate::Live as RecreateLive;

const CONTAINER: &str = "rtest-img";
const COMMITTED: &str = "myvm/rtest-img:t1";
const BUILT: &str = "myvm/rtest-img:build";

fn port() -> u16 {
    std::env::var("MYVM_TEST_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(2375)
}

fn cleanup(port: u16) {
    let _ = api::remove_container(port, CONTAINER, true);
    for image in [COMMITTED, BUILT] {
        let _ = api::remove_image(port, image, true);
    }
}

#[test]
#[ignore = "needs a running engine"]
fn install_commit_build_and_replace_the_image_of_a_running_container() {
    let port = port();
    cleanup(port);
    assert!(api::image_exists(port, "nginx:alpine"), "pull nginx:alpine on the engine first");

    let spec = ContainerSpec { name: CONTAINER.to_owned(), image: "nginx:alpine".to_owned(), ..Default::default() };
    let id = api::create_container(port, &spec).expect("create");
    api::container_action(port, &id, ContainerAction::Start).expect("start");

    let result = std::panic::catch_unwind(|| {
        // Detect the package manager of the running container.
        let engine = PkgLive { port };
        let manager = pkgmgr::detect(&engine, CONTAINER).expect("detect");
        assert_eq!(manager, Manager::Apk, "nginx:alpine is an Alpine image");

        // Install jq, streaming its output.
        let mut lines = Vec::new();
        let outcome = pkgmgr::run_install(&engine, CONTAINER, manager, &["jq".to_owned()], &mut |line| lines.push(line), &|| false)
            .expect("install");
        assert_eq!(outcome.exit_code, 0, "{lines:?}");

        // The install changed files in the container's layer.
        let changes = api::container_changes(port, CONTAINER).expect("changes");
        let summary = api::container_changes_summary(&changes);
        assert!(summary.added + summary.modified + summary.deleted > 0, "{changes:?}");

        // Commit the container as an image, then build an image on top of it that runs jq.
        let commit = CommitSpec {
            repo: "myvm/rtest-img".to_owned(),
            tag: "t1".to_owned(),
            comment: "live test".to_owned(),
            pause: true,
            ..Default::default()
        };
        api::commit_container(port, CONTAINER, &commit).expect("commit");
        assert!(api::image_exists(port, COMMITTED), "the commit made {COMMITTED}");

        let form = BuildForm {
            tag: BUILT.to_owned(),
            text: format!("FROM {COMMITTED}\nRUN jq --version\n"),
            ..Default::default()
        };
        let built = run_build(port, &form, &mut |_| {}, &|| false).expect("build");
        assert!(!built.is_empty(), "the build names its image");

        // Replace the container's image with the built one, keeping its settings.
        let recreate = RecreateLive { port };
        replace_container_image(
            &recreate,
            &|name| api::inspect_image_raw(port, name),
            CONTAINER,
            BUILT,
            &mut |_| {},
        )
        .map(|o| eprintln!("outcome: {o:?}")).expect("replace");
        for c in api::all_containers(port).unwrap() { eprintln!("container {:?} {} {}", c.names, c.state, c.image); }
        let raw = api::inspect_container_raw(port, CONTAINER).expect("inspect the new container");
        assert_eq!(raw.pointer("/Config/Image").and_then(|v| v.as_str()), Some(BUILT));
    });
    cleanup(port);
    result.unwrap();
}
