//! Live check of the recreate flow against a real engine. Ignored by default: it creates, renames and
//! removes containers named `rtest-*`. Run with `MYVM_TEST_PORT=2375 cargo test -p dockerkit --test
//! live_recreate -- --ignored --nocapture`.

use std::collections::{BTreeMap, HashSet};

use dockerkit::api::{self, ContainerAction, ContainerSpec, PortMap, Proto};
use dockerkit::edit::{ContainerForm, create_body_from_form, form_from_inspect, validate_form};
use dockerkit::recreate::{Live, recreate};

fn port() -> u16 {
    std::env::var("MYVM_TEST_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(2375)
}

fn cleanup(port: u16) {
    for name in ["rtest-app", "rtest-app-bad"] {
        let _ = api::remove_container(port, name, true);
    }
    if let Ok(list) = api::all_containers(port) {
        for c in list {
            if c.names.iter().any(|n| n.trim_start_matches('/').starts_with("rtest-app-old-")) {
                let _ = api::remove_container(port, &c.id, true);
            }
        }
    }
    let _ = api::remove_volume(port, "rtest-vol");
}

#[test]
#[ignore = "needs a running engine"]
fn recreate_changes_env_and_ports_keeps_the_volume_and_rolls_back_on_failure() {
    let port = port();
    cleanup(port);

    let spec = ContainerSpec {
        name: "rtest-app".to_owned(),
        image: "nginx:alpine".to_owned(),
        env: vec!["FOO=1".to_owned()],
        ports: vec![PortMap { host: 18088, container: 80, proto: Proto::Tcp }],
        volumes: vec![("rtest-vol".to_owned(), "/data".to_owned())],
        restart_unless_stopped: true,
        labels: BTreeMap::from([("io.myvm.test".to_owned(), "1".to_owned())]),
        ..Default::default()
    };
    assert!(api::image_exists(port, "nginx:alpine"), "pull nginx:alpine on the engine first");
    let id = api::create_container(port, &spec).expect("create");
    api::container_action(port, &id, ContainerAction::Start).expect("start");

    // Edit: change FOO, add BAR, move the port.
    let old = api::inspect_container_raw(port, &id).unwrap();
    let image = api::inspect_image_raw(port, "nginx:alpine").unwrap();
    let before = form_from_inspect(&old, &image).unwrap();
    assert_eq!(before.env, vec![("FOO".to_owned(), "1".to_owned())], "only the user's variables: {before:?}");
    let mut after: ContainerForm = before.clone();
    after.env = vec![("FOO".to_owned(), "2".to_owned()), ("BAR".to_owned(), "x".to_owned())];
    after.ports[0].host = Some(18089);
    assert!(validate_form(&after, &HashSet::new()).is_empty());
    let body = create_body_from_form(&old, &after).unwrap();
    let mut steps = Vec::new();
    let outcome = recreate(&Live { port }, &id, &body, "rtest-app", &mut |s| steps.push(s)).expect("recreate");
    println!("steps: {steps:?} outcome: {outcome:?}");
    assert!(outcome.old_removed);

    let new = api::inspect_container_raw(port, &outcome.new_id).unwrap();
    assert_eq!(new["State"]["Status"], "running");
    assert_eq!(new["Name"], "/rtest-app");
    let env: Vec<String> = new["Config"]["Env"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect();
    assert!(env.contains(&"FOO=2".to_owned()) && env.contains(&"BAR=x".to_owned()), "{env:?}");
    assert_eq!(new["HostConfig"]["PortBindings"]["80/tcp"][0]["HostPort"], "18089");
    assert_eq!(new["Config"]["Labels"]["io.myvm.test"], "1", "labels survive");
    assert_eq!(new["HostConfig"]["RestartPolicy"]["Name"], "unless-stopped");
    let mounts = new["Mounts"].as_array().unwrap();
    assert!(mounts.iter().any(|m| m["Name"] == "rtest-vol" && m["Destination"] == "/data"), "{mounts:?}");
    assert!(!api::container_exists(port, "rtest-app-old").unwrap_or(false));

    // Failure: an image that does not exist. The old container must come back under its own name, running.
    let mut bad = after.clone();
    bad.image = "myvm-does-not-exist:zz".to_owned();
    let bad_body = create_body_from_form(&new, &bad).unwrap();
    let err = recreate(&Live { port }, &outcome.new_id, &bad_body, "rtest-app", &mut |_| {}).expect_err("must fail");
    println!("expected failure: {err}");
    assert!(err.rolled_back, "{err:?}");
    let back = api::inspect_container_raw(port, "rtest-app").unwrap();
    assert_eq!(back["State"]["Status"], "running", "rolled back and running again");
    assert_eq!(back["Id"], new["Id"], "the same container, not a copy");

    cleanup(port);
}
