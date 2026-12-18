//! The graphical desktop of the engine VM: a labwc (Wayland) session in one privileged container,
//! `myvm-desktop`, that every GUI container draws into (doc sections 3.1 and 3.2).
//!
//! Everything goes through the Docker Engine API on the engine's TCP port. The desktop image is built
//! from the three assets in `apps/myvm/assets/desktop`, embedded with `include_str!`, and its tag
//! carries a hash of them, so changed assets get a new image on the next start. The builders
//! ([`desktop_context_tar`], [`desktop_spec`], the environment and argv lists) are pure and tested
//! without a VM. The functions that talk to the engine are thin wrappers around them.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Read;
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::api::{self, ContainerAction, ContainerSpec, ContainerSummary};
use super::tar::TarBuilder;
use super::{DockerProgress, GUEST_API_PORT};

/// Name of the desktop container.
pub const DESKTOP_CONTAINER: &str = "myvm-desktop";
/// Repository of the desktop image. The tag is a short hash of the assets.
const DESKTOP_REPO: &str = "myvm/desktop";
/// Label on the desktop container, and on every app container that draws on the desktop.
const LABEL_DESKTOP: &str = "io.myvm.desktop";
/// Label on the desktop container recording whether its X11 socket directory is shared (`1` or `0`).
const LABEL_X11: &str = "io.myvm.desktop.x11";
/// Named volume with the desktop's runtime directory: the compositor's Wayland socket lives in it.
pub const RUN_VOLUME: &str = "myvm-desktop-run";
/// Named volume with the X11 socket directory, shared with other containers when X11 is on.
pub const X11_VOLUME: &str = "myvm-desktop-x11";

/// Where the desktop container sees its runtime directory and the Wayland socket.
const DESKTOP_RUN_DIR: &str = "/run/myvm";
const WAYLAND_SOCKET: &str = "/run/myvm/wl/wayland-0";
const ENTRY_LOG: &str = "/run/myvm/entry.log";
/// The X11 socket directory, in the desktop and in the apps that share it.
const X11_DIR: &str = "/tmp/.X11-unix";
/// Where the runtime volume appears inside an app container, and the Wayland directory in it.
const APP_RUN_DIR: &str = "/tmp/myvm-desktop";
const APP_XDG_RUNTIME_DIR: &str = "/tmp/myvm-desktop/wl";
/// Shared memory for an app container. Firefox and Chromium crash with the 64 MiB default.
const APP_SHM_BYTES: u64 = 1 << 30;

/// How long [`ensure_desktop`] waits for the compositor's Wayland socket after a start.
const READY_TIMEOUT: Duration = Duration::from_secs(40);
const READY_POLL: Duration = Duration::from_secs(1);
/// How long a probe command may run inside the desktop container.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How many lines of the entrypoint log a failed start reports.
const LOG_TAIL_LINES: usize = 20;

/// The three files of the desktop image, embedded at build time.
const DOCKERFILE: &str = include_str!("../../assets/desktop/Dockerfile");
const ENTRY_SH: &str = include_str!("../../assets/desktop/entry.sh");
const POLLER_SH: &str = include_str!("../../assets/desktop/poller.sh");

/// The desktop image tag: `myvm/desktop:` and the hash of its assets.
pub fn desktop_image_tag() -> String {
    format!("{DESKTOP_REPO}:{}", asset_hash(&[DOCKERFILE, ENTRY_SH, POLLER_SH]))
}

/// The first 12 hex digits of a SHA-256 over `parts`. Each part is preceded by its length, so moving
/// bytes from one part into the next changes the hash.
fn asset_hash(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    hasher.finalize().iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// The build context of the desktop image as a tar archive: the Dockerfile and the two scripts it
/// copies into the image.
pub fn desktop_context_tar() -> Result<Vec<u8>, String> {
    let mut tar = TarBuilder::new();
    tar.add_file("Dockerfile", 0o644, DOCKERFILE.as_bytes())?;
    tar.add_file("entry.sh", 0o755, ENTRY_SH.as_bytes())?;
    tar.add_file("poller.sh", 0o755, POLLER_SH.as_bytes())?;
    Ok(tar.finish())
}

/// The desktop container's environment. The desktop shares the VM's network, so the engine is on
/// the loopback at its guest port. `docker` in the image reaches it through `DOCKER_HOST`, because the
/// image has the CLI but no socket. The host-side port (`--api-port`) does not matter here.
pub fn desktop_env() -> Vec<String> {
    vec![format!("DOCKER_HOST=tcp://127.0.0.1:{GUEST_API_PORT}"), "XKB_DEFAULT_LAYOUT=us".to_owned()]
}

/// The spec of the desktop container: privileged, on the host network, with the VM's kernel modules
/// read-only and the runtime volume. `x11` decides whether the X11 socket directory is a shared
/// volume, so other containers can reach Xwayland. The desktop's own Xwayland runs either way.
pub fn desktop_spec(x11: bool) -> ContainerSpec {
    let mut volumes = vec![(RUN_VOLUME.to_owned(), DESKTOP_RUN_DIR.to_owned())];
    if x11 {
        volumes.push((X11_VOLUME.to_owned(), X11_DIR.to_owned()));
    }
    ContainerSpec {
        name: DESKTOP_CONTAINER.to_owned(),
        image: desktop_image_tag(),
        env: desktop_env(),
        volumes,
        binds_ro: vec![("/lib/modules".to_owned(), "/lib/modules".to_owned())],
        privileged: true,
        network_mode: Some("host".to_owned()),
        restart_unless_stopped: true,
        labels: BTreeMap::from([
            (LABEL_DESKTOP.to_owned(), "1".to_owned()),
            (LABEL_X11.to_owned(), u8::from(x11).to_string()),
        ]),
        ..Default::default()
    }
}

/// What a GUI container needs to draw on the desktop (doc section 3.4).
#[allow(dead_code)] // Used by the app runner in phase 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopAccess {
    /// Named volumes: `(volume, container path)`.
    pub volumes: Vec<(String, String)>,
    /// Environment entries.
    pub env: Vec<String>,
    /// Size of `/dev/shm` in bytes.
    pub shm_size: u64,
}

/// The access recipe for a GUI container. The Wayland directory is always shared. X11 is shared only
/// when `x11` is on, and then `DISPLAY` is set too.
#[allow(dead_code)] // Used by the app runner in phase 2.
pub fn desktop_access(x11: bool) -> DesktopAccess {
    let mut volumes = vec![(RUN_VOLUME.to_owned(), APP_RUN_DIR.to_owned())];
    let mut env = vec![
        format!("XDG_RUNTIME_DIR={APP_XDG_RUNTIME_DIR}"),
        "WAYLAND_DISPLAY=wayland-0".to_owned(),
        "MOZ_ENABLE_WAYLAND=1".to_owned(),
    ];
    if x11 {
        volumes.push((X11_VOLUME.to_owned(), X11_DIR.to_owned()));
        env.push("DISPLAY=:0".to_owned());
    }
    DesktopAccess { volumes, env, shm_size: APP_SHM_BYTES }
}

/// Give `spec` the access of [`desktop_access`]: its mounts, environment, shared memory and the
/// `io.myvm.desktop=1` label. Anything the spec already sets keeps its value. A mount or variable
/// already there is not added twice, and shared memory keeps the larger size.
#[allow(dead_code)] // Used by the app runner in phase 2.
pub fn apply_desktop_access(spec: &mut ContainerSpec, x11: bool) {
    let access = desktop_access(x11);
    for (volume, target) in access.volumes {
        if !spec.volumes.iter().any(|(_, existing)| *existing == target) {
            spec.volumes.push((volume, target));
        }
    }
    for entry in access.env {
        if !spec.env.iter().any(|existing| env_key(existing) == env_key(&entry)) {
            spec.env.push(entry);
        }
    }
    spec.shm_size = Some(spec.shm_size.map_or(access.shm_size, |size| size.max(access.shm_size)));
    spec.labels.insert(LABEL_DESKTOP.to_owned(), "1".to_owned());
}

/// The name part of a `NAME=value` environment entry.
fn env_key(entry: &str) -> &str {
    entry.split_once('=').map_or(entry, |(key, _)| key)
}

/// The argv that a terminal window runs on the desktop: `foot` with a shell that is `docker exec -it`
/// into `container`. The container name is a single argument, never part of a shell string.
pub fn terminal_argv(container: &str) -> Vec<String> {
    ["foot", "-e", "docker", "exec", "-it", container, "sh"].into_iter().map(str::to_owned).collect()
}

/// The environment a terminal needs to reach the desktop's compositor.
pub fn terminal_env() -> Vec<String> {
    vec![format!("XDG_RUNTIME_DIR={DESKTOP_RUN_DIR}/wl"), "WAYLAND_DISPLAY=wayland-0".to_owned()]
}

/// Open a terminal window on the desktop, attached to `container`. The exec is detached, so the
/// window belongs to the desktop and this call returns once the engine has started it.
pub fn open_terminal(port: u16, container: &str) -> Result<(), String> {
    if !api::valid_container_ref(container) {
        return Err(format!("'{container}' is not a container name or id"));
    }
    api::exec_start_detached(port, DESKTOP_CONTAINER, &terminal_argv(container), &terminal_env())
        .map(|_| ())
        .map_err(|e| format!("open a terminal on the desktop: {e}"))
}

/// What the desktop is doing, as `myvm docker desktop status` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopStatus {
    /// The desktop image is not on the engine yet.
    NotBuilt,
    /// The image is there, but the desktop container is not running.
    Stopped,
    /// The container runs, but its Wayland socket is not there yet.
    Starting,
    /// The compositor's socket exists, so apps can connect.
    Ready,
    /// The engine could not say. The text says why.
    Failed(String),
}

impl fmt::Display for DesktopStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotBuilt => f.write_str("not built yet (the first start builds it)"),
            Self::Stopped => f.write_str("stopped"),
            Self::Starting => f.write_str("starting"),
            Self::Ready => f.write_str("ready"),
            Self::Failed(reason) => write!(f, "failed: {reason}"),
        }
    }
}

/// The status from what the engine reports: whether the image is built, the desktop container's state
/// (`None` when there is no container), and `socket`, which asks whether the compositor's socket
/// exists. `socket` runs only while the container is running.
fn classify(image_built: bool, state: Option<&str>, socket: impl FnOnce() -> Result<bool, String>) -> DesktopStatus {
    if !image_built {
        return DesktopStatus::NotBuilt;
    }
    match state {
        None => DesktopStatus::Stopped,
        Some("running") => match socket() {
            Ok(true) => DesktopStatus::Ready,
            Ok(false) => DesktopStatus::Starting,
            Err(e) => DesktopStatus::Failed(e),
        },
        Some("restarting") => DesktopStatus::Starting,
        Some(_) => DesktopStatus::Stopped,
    }
}

/// The status of the desktop on the engine at `port`.
pub fn desktop_status(port: u16) -> DesktopStatus {
    if !api::ping(port) {
        return DesktopStatus::Failed("the engine is not answering".to_owned());
    }
    let image_built = api::image_exists(port, &desktop_image_tag());
    match find_desktop(port) {
        Ok(found) => classify(image_built, found.as_ref().map(|c| c.state.as_str()), || socket_ready(port)),
        Err(e) => DesktopStatus::Failed(e),
    }
}

/// Make sure the desktop runs on the engine at `port`, and wait until its compositor answers. Builds
/// the image if it is missing. Creates the container if it is missing, and recreates it if it uses an
/// older image or the other X11 setting. Starts it if it is stopped. Then waits up to 40 s for the
/// Wayland socket. Build output goes to `progress` as log lines. This blocks for the whole wait, so
/// callers run it off the UI thread.
pub fn ensure_desktop(port: u16, x11: bool, progress: &mut dyn FnMut(DockerProgress)) -> Result<(), String> {
    let tag = desktop_image_tag();
    if !api::image_exists(port, &tag) {
        progress(DockerProgress::Info(
            "building the desktop image (the first time takes a few minutes)…".to_owned(),
        ));
        let context = desktop_context_tar()?;
        api::build_image(port, &tag, &context, &mut |line| progress(DockerProgress::Log(line)))
            .map_err(|e| format!("build the desktop image: {e}"))?;
    }

    let existing = find_desktop(port)?;
    let x11_label = u8::from(x11).to_string();
    let stale = existing
        .as_ref()
        .is_some_and(|c| c.image != tag || c.labels.get(LABEL_X11) != Some(&x11_label));
    match existing {
        Some(container) if !stale => {
            if !matches!(container.state.as_str(), "running" | "restarting") {
                progress(DockerProgress::Info("starting the desktop container…".to_owned()));
                api::container_action(port, DESKTOP_CONTAINER, ContainerAction::Start)?;
            }
        }
        _ => {
            if stale {
                progress(DockerProgress::Log(
                    "the desktop container has an older image or X11 setting; recreating it".to_owned(),
                ));
                api::container_action(port, DESKTOP_CONTAINER, ContainerAction::Remove)?;
            }
            progress(DockerProgress::Info("creating and starting the desktop container…".to_owned()));
            api::create_container(port, &desktop_spec(x11))?;
            api::container_action(port, DESKTOP_CONTAINER, ContainerAction::Start)?;
        }
    }

    let started = Instant::now();
    let mut last_error = String::new();
    loop {
        match socket_ready(port) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => last_error = e,
        }
        if started.elapsed() >= READY_TIMEOUT {
            let mut message = format!(
                "the desktop did not start within {} s; see {ENTRY_LOG} in the container",
                READY_TIMEOUT.as_secs()
            );
            if !last_error.is_empty() {
                message.push_str(&format!(" ({last_error})"));
            }
            let tail = entry_log_tail(port);
            if !tail.is_empty() {
                message.push_str(&format!("\nLast lines of {ENTRY_LOG}:\n{tail}"));
            }
            return Err(message);
        }
        thread::sleep(READY_POLL);
    }
    progress(DockerProgress::Info("the desktop is ready".to_owned()));
    Ok(())
}

/// Stop the desktop container if it runs. Its image and volumes stay.
///
/// Kept for a plain "stop the desktop" action; the manager card removes the container instead.
#[allow(dead_code)]
pub fn stop_desktop(port: u16) -> Result<(), String> {
    match find_desktop(port)? {
        Some(container) if matches!(container.state.as_str(), "running" | "restarting") => {
            api::container_action(port, DESKTOP_CONTAINER, ContainerAction::Stop)
        }
        _ => Ok(()),
    }
}

/// Remove the desktop container, stopping it first if needed. Its image and volumes stay, so the next
/// start is quick.
pub fn remove_desktop(port: u16) -> Result<(), String> {
    match find_desktop(port)? {
        Some(_) => api::container_action(port, DESKTOP_CONTAINER, ContainerAction::Remove),
        None => Ok(()),
    }
}

/// The desktop container, if the engine has one (running or not).
fn find_desktop(port: u16) -> Result<Option<ContainerSummary>, String> {
    Ok(api::all_containers(port)?
        .into_iter()
        .find(|c| c.names.iter().any(|name| name.trim_start_matches('/') == DESKTOP_CONTAINER)))
}

/// Whether the compositor's Wayland socket exists in the running desktop.
fn socket_ready(port: u16) -> Result<bool, String> {
    Ok(desktop_exec_code(port, &["test", "-S", WAYLAND_SOCKET])? == 0)
}

/// Run `argv` in the desktop container and return its exit code. Gives up after [`PROBE_TIMEOUT`].
fn desktop_exec_code(port: u16, argv: &[&str]) -> Result<i64, String> {
    let cmd: Vec<String> = argv.iter().map(|arg| (*arg).to_owned()).collect();
    let exec_id = api::exec_start_detached(port, DESKTOP_CONTAINER, &cmd, &[])?;
    let started = Instant::now();
    loop {
        if let Some(code) = api::exec_exit_code(port, &exec_id)? {
            return Ok(code);
        }
        if started.elapsed() >= PROBE_TIMEOUT {
            return Err(format!("{} did not finish within {} s", argv[0], PROBE_TIMEOUT.as_secs()));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// The last [`LOG_TAIL_LINES`] lines of the desktop's entrypoint log, for a failure message. Empty when
/// they cannot be read.
fn entry_log_tail(port: u16) -> String {
    let argv = ["tail".to_owned(), "-n".to_owned(), LOG_TAIL_LINES.to_string(), ENTRY_LOG.to_owned()];
    let Ok(exec_id) = api::exec_create(port, DESKTOP_CONTAINER, &argv, false) else {
        return String::new();
    };
    let Ok(mut stream) = api::exec_start_hijacked(port, &exec_id, false) else {
        return String::new();
    };
    let mut bytes = Vec::new();
    if stream.read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&api::demux_frames(&bytes)).trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::api::tests::{chunked_reply, http, scripted_engine};
    use crate::docker::tar::read_back;

    /// A route for the scripted engine, which wants `&'static str` keys. Tests only.
    fn leak(text: String) -> &'static str {
        Box::leak(text.into_boxed_str())
    }

    #[test]
    fn image_tag_is_the_repo_and_a_short_hash_of_the_assets() {
        let tag = desktop_image_tag();
        let (repo, hash) = tag.split_once(':').unwrap();
        assert_eq!(repo, "myvm/desktop");
        assert_eq!(hash.len(), 12);
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(tag, desktop_image_tag(), "the tag is stable across calls");
    }

    #[test]
    fn asset_hash_changes_with_any_byte_and_with_part_boundaries() {
        let base = asset_hash(&["FROM alpine\n", "exit 0\n", "sleep 1\n"]);
        assert_ne!(base, asset_hash(&["FROM alpine \n", "exit 0\n", "sleep 1\n"]), "one byte changes the tag");
        assert_ne!(base, asset_hash(&["FROM alpine\n", "exit 0\n"]), "a dropped part changes the tag");
        assert_ne!(asset_hash(&["abc", "d"]), asset_hash(&["ab", "cd"]), "moving bytes across parts changes it");
        assert_eq!(base, asset_hash(&["FROM alpine\n", "exit 0\n", "sleep 1\n"]));
    }

    #[test]
    fn the_embedded_assets_are_the_spike_files_with_lf_endings() {
        for asset in [DOCKERFILE, ENTRY_SH, POLLER_SH] {
            assert!(!asset.contains('\r'), "assets keep LF endings");
            assert!(asset.ends_with('\n'));
        }
        assert!(DOCKERFILE.starts_with("FROM alpine:"));
        assert!(DOCKERFILE.contains("COPY entry.sh poller.sh /"));
        assert!(ENTRY_SH.contains("/run/myvm/wl") && ENTRY_SH.contains("wayland-0"));
    }

    #[test]
    fn context_tar_holds_the_three_assets_with_their_modes() {
        let entries = read_back(&desktop_context_tar().unwrap());
        let names: Vec<&str> = entries.iter().map(|(name, _, _)| name.as_str()).collect();
        assert_eq!(names, ["Dockerfile", "entry.sh", "poller.sh"]);
        assert_eq!(entries[0].1, 0o644);
        assert_eq!(entries[1].1, 0o755);
        assert_eq!(entries[0].2, DOCKERFILE.as_bytes());
        assert_eq!(entries[1].2, ENTRY_SH.as_bytes());
        assert_eq!(entries[2].2, POLLER_SH.as_bytes());
    }

    #[test]
    fn desktop_env_points_docker_at_the_guest_engine_not_the_host_port() {
        let env = desktop_env();
        assert!(env.contains(&"DOCKER_HOST=tcp://127.0.0.1:2375".to_owned()), "{env:?}");
        assert!(env.contains(&"XKB_DEFAULT_LAYOUT=us".to_owned()));
    }

    #[test]
    fn desktop_spec_is_privileged_on_the_host_network_with_the_socket_volume() {
        let spec = desktop_spec(true);
        assert_eq!(spec.name, "myvm-desktop");
        assert_eq!(spec.image, desktop_image_tag());
        assert!(spec.privileged);
        assert_eq!(spec.network_mode.as_deref(), Some("host"));
        assert_eq!(spec.binds_ro, vec![("/lib/modules".to_owned(), "/lib/modules".to_owned())]);
        assert_eq!(
            spec.volumes,
            vec![
                ("myvm-desktop-run".to_owned(), "/run/myvm".to_owned()),
                ("myvm-desktop-x11".to_owned(), "/tmp/.X11-unix".to_owned()),
            ]
        );
        assert!(spec.restart_unless_stopped);
        assert_eq!(spec.labels.get("io.myvm.desktop").map(String::as_str), Some("1"));
        assert_eq!(spec.labels.get(LABEL_X11).map(String::as_str), Some("1"));
        assert_eq!(spec.shm_size, None, "the desktop keeps the default shared memory");
    }

    #[test]
    fn desktop_spec_without_x11_shares_no_x11_directory() {
        let spec = desktop_spec(false);
        assert_eq!(spec.volumes, vec![("myvm-desktop-run".to_owned(), "/run/myvm".to_owned())]);
        assert_eq!(spec.labels.get(LABEL_X11).map(String::as_str), Some("0"));
    }

    #[test]
    fn desktop_create_body_matches_the_golden_json() {
        let body = api::create_body(&desktop_spec(true));
        assert_eq!(body["Image"], serde_json::json!(desktop_image_tag()));
        assert_eq!(body["Env"], serde_json::json!(["DOCKER_HOST=tcp://127.0.0.1:2375", "XKB_DEFAULT_LAYOUT=us"]));
        assert_eq!(body["Labels"]["io.myvm.desktop"], "1");
        assert_eq!(
            body["HostConfig"],
            serde_json::json!({
                "PortBindings": {},
                "Mounts": [
                    {"Type": "volume", "Source": "myvm-desktop-run", "Target": "/run/myvm"},
                    {"Type": "volume", "Source": "myvm-desktop-x11", "Target": "/tmp/.X11-unix"},
                ],
                "Binds": ["/lib/modules:/lib/modules:ro"],
                "Privileged": true,
                "NetworkMode": "host",
                "RestartPolicy": {"Name": "unless-stopped"},
            })
        );
    }

    #[test]
    fn access_for_apps_shares_the_wayland_directory_and_x11_only_when_on() {
        let wayland = desktop_access(false);
        assert_eq!(wayland.volumes, vec![("myvm-desktop-run".to_owned(), "/tmp/myvm-desktop".to_owned())]);
        assert_eq!(
            wayland.env,
            ["XDG_RUNTIME_DIR=/tmp/myvm-desktop/wl", "WAYLAND_DISPLAY=wayland-0", "MOZ_ENABLE_WAYLAND=1"]
        );
        assert_eq!(wayland.shm_size, 1 << 30);

        let x11 = desktop_access(true);
        assert_eq!(x11.volumes.len(), 2);
        assert_eq!(x11.volumes[1], ("myvm-desktop-x11".to_owned(), "/tmp/.X11-unix".to_owned()));
        assert!(x11.env.contains(&"DISPLAY=:0".to_owned()));
        assert!(!wayland.env.iter().any(|e| e.starts_with("DISPLAY=")));
    }

    #[test]
    fn applying_access_adds_mounts_env_shm_and_label_without_overriding() {
        let mut spec = ContainerSpec {
            name: "app".into(),
            image: "alpine".into(),
            env: vec!["WAYLAND_DISPLAY=custom-0".into()],
            shm_size: Some(2 << 30),
            ..Default::default()
        };
        apply_desktop_access(&mut spec, true);
        assert_eq!(spec.env.iter().filter(|e| e.starts_with("WAYLAND_DISPLAY=")).count(), 1);
        assert!(spec.env.contains(&"WAYLAND_DISPLAY=custom-0".to_owned()), "the spec's own value wins");
        assert!(spec.env.contains(&"DISPLAY=:0".to_owned()));
        assert_eq!(spec.shm_size, Some(2 << 30), "the larger shared memory is kept");
        assert_eq!(spec.labels.get("io.myvm.desktop").map(String::as_str), Some("1"));

        // Applying twice changes nothing more.
        let once = spec.clone();
        apply_desktop_access(&mut spec, true);
        assert_eq!(spec, once);

        let mut plain = ContainerSpec { name: "app".into(), image: "alpine".into(), ..Default::default() };
        apply_desktop_access(&mut plain, false);
        assert_eq!(plain.shm_size, Some(1 << 30));
        assert_eq!(plain.volumes.len(), 1);
    }

    #[test]
    fn terminal_argv_passes_the_container_as_one_argument() {
        let argv = terminal_argv("web;rm -rf /");
        assert_eq!(argv, ["foot", "-e", "docker", "exec", "-it", "web;rm -rf /", "sh"]);
        assert!(!argv.iter().any(|a| a == "-c"), "no shell string is built");
    }

    #[test]
    fn terminal_env_reaches_the_compositor_socket() {
        assert_eq!(terminal_env(), ["XDG_RUNTIME_DIR=/run/myvm/wl", "WAYLAND_DISPLAY=wayland-0"]);
    }

    #[test]
    fn open_terminal_refuses_a_bad_container_before_contacting_the_engine() {
        // Port 1 is never open, so an attempt to connect would fail with a different message.
        let err = open_terminal(1, "bad name").unwrap_err();
        assert!(err.contains("not a container name or id"), "{err}");
    }

    #[test]
    fn status_follows_the_image_then_the_container_then_the_socket() {
        let no_socket = || Ok(false);
        let socket = || Ok(true);
        assert_eq!(classify(false, None, socket), DesktopStatus::NotBuilt);
        assert_eq!(classify(false, Some("running"), socket), DesktopStatus::NotBuilt);
        assert_eq!(classify(true, None, socket), DesktopStatus::Stopped);
        assert_eq!(classify(true, Some("exited"), socket), DesktopStatus::Stopped);
        assert_eq!(classify(true, Some("created"), socket), DesktopStatus::Stopped);
        assert_eq!(classify(true, Some("restarting"), socket), DesktopStatus::Starting);
        assert_eq!(classify(true, Some("running"), no_socket), DesktopStatus::Starting);
        assert_eq!(classify(true, Some("running"), socket), DesktopStatus::Ready);
        assert_eq!(
            classify(true, Some("running"), || Err("exec refused".to_owned())),
            DesktopStatus::Failed("exec refused".to_owned())
        );
    }

    #[test]
    fn status_text_reads_well_in_the_cli() {
        assert_eq!(DesktopStatus::NotBuilt.to_string(), "not built yet (the first start builds it)");
        assert_eq!(DesktopStatus::Ready.to_string(), "ready");
        assert_eq!(DesktopStatus::Failed("boom".into()).to_string(), "failed: boom");
    }

    #[test]
    fn ensure_on_a_ready_desktop_only_probes_the_socket() {
        let tag = desktop_image_tag();
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("200 OK", r#"{"Id":"sha256:a"}"#)]),
            (
                "/containers/json?all=1",
                vec![http(
                    "200 OK",
                    &format!(
                        r#"[{{"Id":"c1","Names":["/myvm-desktop"],"Image":"{tag}","State":"running","Labels":{{"io.myvm.desktop.x11":"1"}}}}]"#
                    ),
                )],
            ),
            ("/containers/myvm-desktop/exec", vec![http("201 Created", r#"{"Id":"ex1"}"#)]),
            ("/exec/ex1/start", vec![http("200 OK", "")]),
            ("/exec/ex1/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":0}"#)]),
        ]);
        let mut logs = Vec::new();
        ensure_desktop(port, true, &mut |p| logs.push(p)).unwrap();
        assert_eq!(logs, vec![DockerProgress::Info("the desktop is ready".to_owned())]);

        let recorded = seen.lock().unwrap().clone();
        assert!(!recorded.iter().any(|(head, _)| head.starts_with("POST /build")), "nothing to build");
        let exec = recorded.iter().find(|(h, _)| h.starts_with("POST /containers/myvm-desktop/exec")).unwrap();
        let probe: serde_json::Value = serde_json::from_slice(&exec.1).unwrap();
        assert_eq!(probe["Cmd"], serde_json::json!(["test", "-S", "/run/myvm/wl/wayland-0"]));
    }

    #[test]
    fn ensure_starts_a_stopped_desktop_and_builds_nothing() {
        let tag = desktop_image_tag();
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("200 OK", r#"{"Id":"sha256:a"}"#)]),
            (
                "/containers/json?all=1",
                vec![http(
                    "200 OK",
                    &format!(r#"[{{"Id":"c1","Names":["/myvm-desktop"],"Image":"{tag}","State":"exited","Labels":{{"io.myvm.desktop.x11":"0"}}}}]"#),
                )],
            ),
            ("/containers/myvm-desktop/start", vec![http("204 No Content", "")]),
            ("/containers/myvm-desktop/exec", vec![http("201 Created", r#"{"Id":"ex1"}"#)]),
            ("/exec/ex1/start", vec![http("200 OK", "")]),
            ("/exec/ex1/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":0}"#)]),
        ]);
        ensure_desktop(port, false, &mut |_| {}).unwrap();
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert!(heads.contains(&"POST /containers/myvm-desktop/start HTTP/1.1".to_owned()), "{heads:?}");
        assert!(!heads.iter().any(|h| h.contains("/build") || h.contains("/containers/create")), "{heads:?}");
    }

    #[test]
    fn ensure_replaces_a_desktop_on_an_older_image_and_builds_a_missing_one() {
        let tag = desktop_image_tag();
        let hash = tag.split_once(':').unwrap().1.to_owned();
        let build_path = leak(format!("/build?t=myvm%2Fdesktop%3A{hash}&rm=1&forcerm=1"));
        let build_reply = "{\"stream\":\"Step 1/3 : FROM alpine:3.25\\n\"}\n{\"stream\":\"Successfully tagged myvm/desktop\\n\"}\n";
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("404 Not Found", r#"{"message":"no such image"}"#)]),
            (build_path, chunked_reply("200 OK", &[build_reply.as_bytes()])),
            (
                "/containers/json?all=1",
                vec![http(
                    "200 OK",
                    r#"[{"Id":"old","Names":["/myvm-desktop"],"Image":"myvm/desktop:000000000000","State":"running","Labels":{}}]"#,
                )],
            ),
            ("/containers/myvm-desktop?force=1", vec![http("204 No Content", "")]),
            ("/containers/create?name=myvm-desktop", vec![http("201 Created", r#"{"Id":"new"}"#)]),
            ("/containers/myvm-desktop/start", vec![http("204 No Content", "")]),
            ("/containers/myvm-desktop/exec", vec![http("201 Created", r#"{"Id":"ex1"}"#)]),
            ("/exec/ex1/start", vec![http("200 OK", "")]),
            ("/exec/ex1/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":0}"#)]),
        ]);
        let mut logs = Vec::new();
        ensure_desktop(port, true, &mut |p| logs.push(p)).unwrap();
        assert!(logs.contains(&DockerProgress::Log("Step 1/3 : FROM alpine:3.25".to_owned())), "{logs:?}");
        assert!(logs.iter().any(|p| matches!(p, DockerProgress::Log(l) if l.contains("recreating"))), "{logs:?}");

        let recorded = seen.lock().unwrap().clone();
        let heads: Vec<String> = recorded.iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert!(heads.contains(&format!("POST {build_path} HTTP/1.1")), "{heads:?}");
        assert!(heads.contains(&"DELETE /containers/myvm-desktop?force=1 HTTP/1.1".to_owned()), "{heads:?}");
        let create = recorded.iter().find(|(h, _)| h.starts_with("POST /containers/create")).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&create.1).unwrap();
        assert_eq!(body["Image"], serde_json::json!(tag));
        assert_eq!(body["HostConfig"]["Privileged"], serde_json::json!(true));
    }
}
