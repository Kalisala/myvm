//! The Docker manager on the desktop: `myvm-dock`, a Wayland client in its own container (doc section 3.9,
//! phase 1b). The container is `myvm-dock`, from the image `myvm/dock`. It runs beside the desktop and draws
//! on the desktop's compositor socket through the shared runtime volume. It talks to the engine on the
//! loopback (host networking), so it needs no socket mount and no privileges.
//!
//! The image is built on the desktop image (`FROM ${BASE}` in `apps/myvm/assets/dock/Dockerfile`), so the two
//! share their layers. Its tag hashes the Dockerfile, the desktop image it builds on and the binary, so a new
//! desktop or a new dock build gets a new image on the next start. The binary is built inside the engine by
//! `scripts/build-dock.ps1`. It sits next to `myvm.exe` in an installation, and under `apps/myvm/assets/dock`
//! in a development checkout. Without it the dock is not started.
//!
//! The builders and the locator are pure and tested without a VM. The functions that talk to the engine are
//! thin wrappers around them, as in `desktop.rs`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use dockerkit::files::SRV_MYVM;
use serde_json::Value;

use super::api::{self, ContainerAction, ContainerSpec, ContainerSummary};
use super::desktop::{asset_hash, desktop_access, desktop_image_tag};
use super::tar::TarBuilder;
use super::prune::prune_old_builds;
use super::{DockerProgress, GUEST_API_PORT};

/// The dock's container name (shared with the file tools in dockerkit).
pub use dockerkit::common::DOCK_CONTAINER;
/// Repository of the dock image. The tag is a short hash, see [`dock_image_tag`].
const DOCK_REPO: &str = "myvm/dock";
/// Label on the dock container: `1`.
pub const LABEL_DOCK: &str = "io.myvm.dock";
/// Label on the dock container: the image tag it was created from. Another tag means it is recreated.
pub const LABEL_DOCK_IMAGE: &str = "io.myvm.dock.image";
/// The binary's file name: in the installation folder, and inside the image.
const BINARY_NAME: &str = "myvm-dock";
/// The folder of the binary in a development checkout, relative to the repository root.
const DEV_DIR: [&str; 4] = ["apps", "myvm", "assets", "dock"];
/// Shared memory for the dock. Mesa and egui's texture uploads need more than the 64 MiB default.
const SHM_BYTES: u64 = 256 << 20;
/// The dock's restart policy: `on-failure` with this many retries. A window closed by the user exits with
/// status 0, so the dock stays closed, and the desktop's Docker manager entry (or Super+D) starts it again. A
/// crash is retried a few times.
pub const RESTART_RETRIES: u32 = 5;
/// The restart policy name the dock must have (`HostConfig.RestartPolicy.Name` in the inspect result).
const RESTART_POLICY_NAME: &str = "on-failure";
/// The environment entry that gives the dock the desktop agent's port (phase 4c). Only set when the agent is on.
pub const AGENT_PORT_ENV: &str = "MYVM_AGENT_PORT";
/// The dock's own data volume. Its settings file (`dockerkit::dock_settings::SETTINGS_PATH`) lives in it, so the UI scale,
/// theme and language survive a recreate of the dock. A named volume is kept by a recreate.
pub const DATA_VOLUME: &str = "myvm-dock-data";
/// Where the data volume is mounted inside the dock. It is the folder of `SETTINGS_PATH`.
pub const DATA_DIR: &str = "/data";

/// The dock image's Dockerfile, embedded at build time.
const DOCKERFILE: &str = include_str!("../../assets/dock/Dockerfile");

/// What the dock is doing, as `myvm docker desktop status` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockStatus {
    /// No `myvm-dock` binary next to `myvm.exe` and none in the development checkout: not installed.
    BinaryMissing,
    /// The dock image is not built yet. The next start builds it.
    NotBuilt,
    /// The image is built, and there is no dock container. The next start creates it.
    Missing,
    /// The container exists and is not running.
    Stopped,
    /// The container was made from an older build of the dock. The next start recreates it.
    Outdated,
    /// The container is restarting.
    Starting,
    /// The container is running.
    Running,
    /// The engine did not answer, or a check failed. The text says why.
    Failed(String),
}

impl fmt::Display for DockStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BinaryMissing => write!(f, "not installed (no myvm-dock binary was found)"),
            Self::NotBuilt => write!(f, "image not built yet (the next start builds it)"),
            Self::Missing => write!(f, "not created yet (the next start creates it)"),
            Self::Stopped => write!(f, "stopped"),
            Self::Outdated => write!(f, "made from an older build (the next start recreates it)"),
            Self::Starting => write!(f, "starting"),
            Self::Running => write!(f, "running"),
            Self::Failed(reason) => write!(f, "failed: {reason}"),
        }
    }
}

/// The dock image tag for `binary`: `myvm/dock:` and a short hash of the Dockerfile, of the desktop image
/// tag it builds on, and of the binary. Changing any one of the three gives a new tag.
pub fn dock_image_tag(dockerfile: &str, base_tag: &str, binary: &[u8]) -> String {
    format!("{DOCK_REPO}:{}", asset_hash(&[dockerfile.as_bytes(), base_tag.as_bytes(), binary]))
}

/// The tag this build wants for `binary`: [`dock_image_tag`] with the embedded Dockerfile and the desktop image
/// it builds on, which depends on the Chinese input choice `ime`.
pub fn wanted_image_tag(binary: &[u8], ime: bool) -> String {
    dock_image_tag(DOCKERFILE, &desktop_image_tag(ime), binary)
}

/// The build context of the dock image as a tar archive: the Dockerfile, and the binary it copies in.
pub fn dock_context_tar(binary: &[u8]) -> Result<Vec<u8>, String> {
    let mut tar = TarBuilder::new();
    tar.add_file("Dockerfile", 0o644, DOCKERFILE.as_bytes())?;
    tar.add_file(BINARY_NAME, 0o755, binary)?;
    Ok(tar.finish())
}

/// The dock container's spec for `image`. It has the desktop's runtime volume and Wayland environment, as an
/// app gets them from [`desktop_access`] (without X11, which the dock does not use). It also has the engine's
/// port for its client, host networking, no privileges, and a restart on failure only (see [`RESTART_RETRIES`]).
/// It does not take `apply_desktop_access`: that would raise the shared memory to 1 GiB and label the dock as a
/// desktop app. The engine's `/srv/myvm` folder is bind-mounted read-write at the same path, so config files
/// exported there are on the engine's filesystem and survive a dock restart. The dock's own data volume
/// (`myvm-dock-data`) is mounted at `/data`, where the dock keeps its settings. With `agent_port` not 0, the dock gets
/// the desktop agent's port in [`AGENT_PORT_ENV`], for its Desktop popover; with 0 it gets none.
pub fn dock_spec(image: &str, agent_port: u16) -> ContainerSpec {
    let access = desktop_access(false);
    let mut env = access.env;
    env.push(format!("MYVM_DOCKER_PORT={GUEST_API_PORT}"));
    if let Some(entry) = agent_env_entry(agent_port) {
        env.push(entry);
    }
    let mut volumes = access.volumes;
    volumes.push((DATA_VOLUME.to_owned(), DATA_DIR.to_owned()));
    ContainerSpec {
        name: DOCK_CONTAINER.to_owned(),
        image: image.to_owned(),
        env,
        volumes,
        binds: vec![(SRV_MYVM.to_owned(), SRV_MYVM.to_owned())],
        network_mode: Some("host".to_owned()),
        shm_size: Some(SHM_BYTES),
        restart_unless_stopped: false,
        restart_on_failure: Some(RESTART_RETRIES),
        labels: BTreeMap::from([
            (LABEL_DOCK.to_owned(), "1".to_owned()),
            (LABEL_DOCK_IMAGE.to_owned(), image.to_owned()),
        ]),
        ..Default::default()
    }
}

/// The [`AGENT_PORT_ENV`] entry for `agent_port`, or `None` when the agent is off.
pub fn agent_env_entry(agent_port: u16) -> Option<String> {
    (agent_port != 0).then(|| format!("{AGENT_PORT_ENV}={agent_port}"))
}

/// Where the dock binary is: `myvm-dock` next to the running executable (an installation), or the same file
/// under `apps/myvm/assets/dock` in the nearest ancestor of that folder (a development checkout).
pub fn locate_dock_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    find_dock_binary(exe.parent()?, |path| path.is_file())
}

/// [`locate_dock_binary`] for an executable in `exe_dir`, with the file check passed in so the search can be
/// tested. The installed file wins over the checkout.
pub fn find_dock_binary(exe_dir: &Path, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let installed = exe_dir.join(BINARY_NAME);
    if exists(&installed) {
        return Some(installed);
    }
    exe_dir
        .ancestors()
        .map(|dir| DEV_DIR.iter().fold(dir.to_path_buf(), |path, part| path.join(part)).join(BINARY_NAME))
        .find(|candidate| exists(candidate))
}

/// Why a dock container with this inspect JSON does not match [`dock_spec`] for `agent_port`, or `None` when it does. A
/// dock without the `/srv/myvm` bind mount or the `myvm-dock-data` volume at `/data`, with another restart policy, or
/// with another agent port in its environment (or one where the agent is now off), was made by an older build. A change
/// to the spec alone does not recreate a running container, so [`ensure_dock`] recreates it.
pub fn dock_spec_mismatch(inspect: &Value, agent_port: u16) -> Option<&'static str> {
    let mounts = inspect.get("Mounts").and_then(Value::as_array);
    let has_mount = |kind: &str, name_key: &str, name: &str, destination: &str| {
        mounts.is_some_and(|mounts| {
            mounts.iter().any(|mount| {
                mount.get("Type").and_then(Value::as_str) == Some(kind)
                    && mount.get(name_key).and_then(Value::as_str) == Some(name)
                    && mount.get("Destination").and_then(Value::as_str) == Some(destination)
            })
        })
    };
    if !has_mount("bind", "Source", SRV_MYVM, SRV_MYVM) {
        return Some("does not mount /srv/myvm");
    }
    if !has_mount("volume", "Name", DATA_VOLUME, DATA_DIR) {
        return Some("does not mount the dock's data volume");
    }
    let policy = inspect.pointer("/HostConfig/RestartPolicy/Name").and_then(Value::as_str);
    if policy != Some(RESTART_POLICY_NAME) {
        return Some("has another restart policy");
    }
    let env: Vec<&str> = inspect
        .pointer("/Config/Env")
        .and_then(Value::as_array)
        .map(|entries| entries.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let agent_entries: Vec<&str> = env.into_iter().filter(|e| e.starts_with(&format!("{AGENT_PORT_ENV}="))).collect();
    match agent_env_entry(agent_port) {
        Some(wanted) if agent_entries != [wanted.as_str()] => Some("has another desktop agent port"),
        None if !agent_entries.is_empty() => Some("has a desktop agent port but the agent is off"),
        _ => None,
    }
}

/// Whether the dock container must be recreated to match [`dock_spec`] for `agent_port`. See [`dock_spec_mismatch`].
pub fn dock_needs_recreate(inspect: &Value, agent_port: u16) -> bool {
    dock_spec_mismatch(inspect, agent_port).is_some()
}

/// Make sure the dock runs on the engine at `port`. Builds the image if it is missing, on top of the desktop
/// image for the Chinese input choice `ime` (which must be built). Creates the container if it is missing.
/// Recreates it if it was made from another image, is not running, or does not match [`dock_spec`]. Then starts
/// it. It returns without waiting for the window: the dock is a client, and the desktop must already be up
/// (`desktop::ensure_desktop`). With no binary it logs a line and returns [`DockStatus::BinaryMissing`]. Build
/// output goes to `progress`.
pub fn ensure_dock(
    port: u16,
    ime: bool,
    agent_port: u16,
    progress: &mut dyn FnMut(DockerProgress),
) -> Result<DockStatus, String> {
    let binary = match locate_dock_binary() {
        Some(path) => Some(fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?),
        None => None,
    };
    ensure_dock_with(port, binary.as_deref(), ime, agent_port, progress)
}

/// [`ensure_dock`] with the binary's bytes already read. `None` means there is no binary.
fn ensure_dock_with(
    port: u16,
    binary: Option<&[u8]>,
    ime: bool,
    agent_port: u16,
    progress: &mut dyn FnMut(DockerProgress),
) -> Result<DockStatus, String> {
    let Some(binary) = binary else {
        progress(DockerProgress::Log("the myvm-dock binary is not installed, so the dock is not started".to_owned()));
        return Ok(DockStatus::BinaryMissing);
    };

    let tag = wanted_image_tag(binary, ime);
    if !api::image_exists(port, &tag) {
        let base = desktop_image_tag(ime);
        if !api::image_exists(port, &base) {
            return Err(format!("the desktop image {base} is not built; the dock is built on top of it"));
        }
        progress(DockerProgress::Info("building the dock image…".to_owned()));
        let context = dock_context_tar(binary)?;
        api::build_image_with_args(port, &tag, &[("BASE", base.as_str())], &context, &mut |line| {
            progress(DockerProgress::Log(line))
        })
        .map_err(|e| format!("build the dock image: {e}"))?;
    }

    let existing = find_dock(port)?;
    let current = existing.as_ref().is_some_and(|c| c.labels.get(LABEL_DOCK_IMAGE) == Some(&tag));
    let running = existing.as_ref().is_some_and(|c| matches!(c.state.as_str(), "running" | "restarting"));
    // Only a running, current dock can be left alone, and only if it matches the spec.
    let inspect = if current && running { Some(api::inspect_container_raw(port, DOCK_CONTAINER)?) } else { None };
    if inspect.as_ref().is_some_and(|inspect| !dock_needs_recreate(inspect, agent_port)) {
        return Ok(DockStatus::Running);
    }
    if existing.is_some() {
        let reason = if !current {
            "was made from an older image"
        } else if !running {
            "is not running"
        } else {
            inspect.as_ref().and_then(|inspect| dock_spec_mismatch(inspect, agent_port)).unwrap_or("does not match its settings")
        };
        progress(DockerProgress::Log(format!("the dock container {reason}; recreating it")));
        api::container_action(port, DOCK_CONTAINER, ContainerAction::Remove)?;
    }
    progress(DockerProgress::Info("starting the dock…".to_owned()));
    api::create_container(port, &dock_spec(&tag, agent_port))?;
    api::container_action(port, DOCK_CONTAINER, ContainerAction::Start)?;
    fix_data_owner(port, progress);
    // The container runs from the image it was just given, so the older dock and desktop builds can go (best effort).
    prune_old_builds(port, progress);
    Ok(DockStatus::Running)
}

/// A data volume made before the image had `/data` is owned by root, and the dock runs as `app`, so it could not
/// save its settings. Make `app` the owner, as root, once the container runs. It is cheap and harmless when the
/// owner is right already. A failure is logged and ignored: the dock then shows its own "could not save" line.
fn fix_data_owner(port: u16, progress: &mut dyn FnMut(DockerProgress)) {
    let cmd = ["chown".to_owned(), "app:app".to_owned(), DATA_DIR.to_owned()];
    match api::exec_capture_as(port, DOCK_CONTAINER, &cmd, Some("root"), std::time::Duration::from_secs(10)) {
        Ok(out) if out.exit_code == 0 => {}
        Ok(out) => progress(DockerProgress::Log(format!(
            "could not give the dock its data folder: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
        Err(e) => progress(DockerProgress::Log(format!("could not give the dock its data folder: {e}"))),
    }
}

/// Remove the dock container, stopping it first if needed. Its image stays, so the next start is quick.
pub fn remove_dock(port: u16) -> Result<(), String> {
    match find_dock(port)? {
        Some(_) => api::container_action(port, DOCK_CONTAINER, ContainerAction::Remove),
        None => Ok(()),
    }
}

/// What the dock is doing on the engine at `port`, for the Chinese input choice `ime`. It reads the binary,
/// because the image tag depends on it.
pub fn dock_status(port: u16, ime: bool) -> DockStatus {
    if !api::ping(port) {
        return DockStatus::Failed("the engine is not answering".to_owned());
    }
    match locate_dock_binary() {
        None => DockStatus::BinaryMissing,
        Some(path) => match fs::read(&path) {
            Ok(binary) => dock_status_with(port, &binary, ime),
            Err(e) => DockStatus::Failed(format!("read {}: {e}", path.display())),
        },
    }
}

/// [`dock_status`] with the binary's bytes already read.
fn dock_status_with(port: u16, binary: &[u8], ime: bool) -> DockStatus {
    let tag = wanted_image_tag(binary, ime);
    let image_built = api::image_exists(port, &tag);
    match find_dock(port) {
        Ok(found) => {
            let container = found
                .as_ref()
                .map(|c| (c.state.as_str(), c.labels.get(LABEL_DOCK_IMAGE).map(String::as_str)));
            classify_dock(image_built, container, &tag)
        }
        Err(e) => DockStatus::Failed(e),
    }
}

/// The status from what the engine reports: whether the image is built, the container's state with its
/// image label (`None` when there is no container), and the tag this build wants.
fn classify_dock(image_built: bool, container: Option<(&str, Option<&str>)>, wanted: &str) -> DockStatus {
    if !image_built {
        return DockStatus::NotBuilt;
    }
    match container {
        None => DockStatus::Missing,
        Some((_, label)) if label != Some(wanted) => DockStatus::Outdated,
        Some(("running", _)) => DockStatus::Running,
        Some(("restarting", _)) => DockStatus::Starting,
        Some(_) => DockStatus::Stopped,
    }
}

/// The dock container, if the engine has one (running or not).
fn find_dock(port: u16) -> Result<Option<ContainerSummary>, String> {
    Ok(api::all_containers(port)?
        .into_iter()
        .find(|c| c.names.iter().any(|name| name.trim_start_matches('/') == DOCK_CONTAINER)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dockerkit::agent::DEFAULT_AGENT_PORT;
    use crate::docker::api::tests::{chunked_reply, http, scripted_engine};
    use crate::docker::tar::read_back;

    /// A route for the scripted engine, which wants `&'static str` keys. Tests only.
    fn leak(text: String) -> &'static str {
        Box::leak(text.into_boxed_str())
    }

    /// Stand-in bytes for the dock binary. The tests never run it.
    const BINARY: &[u8] = b"\x7fELF fake dock binary";

    /// A `GET /containers/json?all=1` answer holding one dock container.
    fn dock_list(state: &str, label: &str) -> Vec<u8> {
        http(
            "200 OK",
            &format!(
                r#"[{{"Id":"d1","Names":["/myvm-dock"],"Image":"{label}","State":"{state}","Labels":{{"io.myvm.dock":"1","io.myvm.dock.image":"{label}"}}}}]"#
            ),
        )
    }

    #[test]
    fn image_tag_is_the_repo_and_a_short_hash_that_changes_with_each_input() {
        let tag = dock_image_tag("FROM x\n", "myvm/desktop:aaa", BINARY);
        let (repo, hash) = tag.split_once(':').unwrap();
        assert_eq!(repo, "myvm/dock");
        assert_eq!(hash.len(), 12);
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(tag, dock_image_tag("FROM x\n", "myvm/desktop:aaa", BINARY), "stable across calls");
        assert_ne!(tag, dock_image_tag("FROM x \n", "myvm/desktop:aaa", BINARY), "the Dockerfile");
        assert_ne!(tag, dock_image_tag("FROM x\n", "myvm/desktop:bbb", BINARY), "the desktop image it builds on");
        assert_ne!(tag, dock_image_tag("FROM x\n", "myvm/desktop:aaa", b"\x7fELF other"), "the binary");
        assert_ne!(
            dock_image_tag("ab", "c", b""),
            dock_image_tag("a", "bc", b""),
            "bytes moved from one part into the next change the tag"
        );
        assert!(wanted_image_tag(BINARY, false).starts_with("myvm/dock:"));
    }

    #[test]
    fn context_tar_holds_the_dockerfile_and_the_binary_with_their_modes() {
        let entries = read_back(&dock_context_tar(BINARY).unwrap());
        let names: Vec<&str> = entries.iter().map(|(name, _, _)| name.as_str()).collect();
        assert_eq!(names, ["Dockerfile", "myvm-dock"]);
        assert_eq!(entries[0].1, 0o644);
        assert_eq!(entries[1].1, 0o755, "the binary is executable in the image");
        assert_eq!(entries[0].2, DOCKERFILE.as_bytes());
        assert_eq!(entries[1].2, BINARY);
    }

    #[test]
    fn the_embedded_dockerfile_builds_on_the_desktop_image_and_keeps_its_entrypoint_replaced() {
        assert!(!DOCKERFILE.contains('\r'), "the Dockerfile keeps LF endings");
        assert!(DOCKERFILE.lines().any(|l| l == "ARG BASE"));
        assert!(DOCKERFILE.lines().any(|l| l == "FROM ${BASE}"));
        assert!(DOCKERFILE.contains("COPY myvm-dock /usr/local/bin/myvm-dock"));
        assert!(DOCKERFILE.contains("ENTRYPOINT [\"/usr/local/bin/myvm-dock\"]"));
        assert!(DOCKERFILE.contains("USER app"));
    }

    #[test]
    fn dock_spec_is_unprivileged_on_the_host_network_with_the_runtime_volume() {
        let spec = dock_spec("myvm/dock:abc123", DEFAULT_AGENT_PORT);
        assert_eq!(spec.name, "myvm-dock");
        assert_eq!(spec.image, "myvm/dock:abc123");
        assert!(!spec.privileged);
        assert_eq!(spec.network_mode.as_deref(), Some("host"));
        assert_eq!(
            spec.volumes,
            vec![
                ("myvm-desktop-run".to_owned(), "/tmp/myvm-desktop".to_owned()),
                ("myvm-dock-data".to_owned(), "/data".to_owned()),
            ],
            "the desktop runtime volume, then the dock's own data volume for its settings"
        );
        assert_eq!(spec.binds, vec![("/srv/myvm".to_owned(), "/srv/myvm".to_owned())], "the engine's config folder, read-write");
        assert!(spec.binds_ro.is_empty());
        assert_eq!(spec.shm_size, Some(256 << 20));
        assert!(!spec.restart_unless_stopped, "a closed window is not started again by the engine");
        assert_eq!(spec.restart_on_failure, Some(5), "a crash is retried five times");
        assert_eq!(spec.labels.get("io.myvm.dock").map(String::as_str), Some("1"));
        assert_eq!(spec.labels.get("io.myvm.dock.image").map(String::as_str), Some("myvm/dock:abc123"));
        assert!(!spec.labels.contains_key("io.myvm.desktop"), "the dock is not an app on the desktop");
    }

    #[test]
    fn dock_spec_environment_points_the_client_at_the_desktop_and_the_engine() {
        let env = dock_spec("myvm/dock:abc123", DEFAULT_AGENT_PORT).env;
        for wanted in [
            "XDG_RUNTIME_DIR=/tmp/myvm-desktop/wl",
            "WAYLAND_DISPLAY=wayland-0",
            "MOZ_ENABLE_WAYLAND=1",
            "MYVM_DOCKER_PORT=2375",
        ] {
            assert!(env.contains(&wanted.to_owned()), "{wanted} missing from {env:?}");
        }
        assert!(!env.iter().any(|e| e.starts_with("DISPLAY=")), "no X11 for the dock");
    }

    #[test]
    fn dock_create_body_mounts_the_volume_and_sets_host_network_and_shared_memory() {
        let body = api::create_body(&dock_spec("myvm/dock:abc123", DEFAULT_AGENT_PORT));
        assert_eq!(body["HostConfig"]["NetworkMode"], "host");
        assert_eq!(body["HostConfig"]["ShmSize"], 256u64 << 20);
        assert_eq!(
            body["HostConfig"]["RestartPolicy"],
            serde_json::json!({"Name": "on-failure", "MaximumRetryCount": 5})
        );
        assert!(body["HostConfig"].get("Privileged").is_none(), "not privileged");
        assert_eq!(
            body["HostConfig"]["Mounts"],
            serde_json::json!([
                {"Type": "volume", "Source": "myvm-desktop-run", "Target": "/tmp/myvm-desktop"},
                {"Type": "volume", "Source": "myvm-dock-data", "Target": "/data"},
                {"Type": "bind", "Source": "/srv/myvm", "Target": "/srv/myvm", "BindOptions": {"CreateMountpoint": true}},
            ])
        );
        assert_eq!(body["Labels"]["io.myvm.dock.image"], "myvm/dock:abc123");
    }

    #[test]
    fn the_binary_is_found_next_to_the_exe_before_the_checkout() {
        let repo = Path::new("repo");
        let exe_dir = repo.join("target").join("release");
        let installed = exe_dir.join("myvm-dock");
        let checkout = repo.join("apps").join("myvm").join("assets").join("dock").join("myvm-dock");
        let present = |files: Vec<PathBuf>| move |p: &Path| files.iter().any(|f| f == p);

        assert_eq!(find_dock_binary(&exe_dir, present(vec![installed.clone(), checkout.clone()])), Some(installed.clone()));
        assert_eq!(find_dock_binary(&exe_dir, present(vec![installed.clone()])), Some(installed));
        assert_eq!(find_dock_binary(&exe_dir, present(vec![checkout.clone()])), Some(checkout), "the dev layout");
        assert_eq!(find_dock_binary(&exe_dir, present(vec![])), None);
    }

    #[test]
    fn the_checkout_is_searched_from_the_nearest_ancestor_upwards() {
        let deep = Path::new("repo").join("target").join("debug").join("deps");
        let checkout = Path::new("repo").join("apps").join("myvm").join("assets").join("dock").join("myvm-dock");
        let found = find_dock_binary(&deep, |p| p == checkout.as_path());
        assert_eq!(found, Some(checkout));
    }

    #[test]
    fn status_follows_the_image_then_the_container_and_its_label() {
        let tag = "myvm/dock:new";
        assert_eq!(classify_dock(false, Some(("running", Some(tag))), tag), DockStatus::NotBuilt);
        assert_eq!(classify_dock(true, None, tag), DockStatus::Missing);
        assert_eq!(classify_dock(true, Some(("running", Some("myvm/dock:old"))), tag), DockStatus::Outdated);
        assert_eq!(classify_dock(true, Some(("running", None)), tag), DockStatus::Outdated, "no label: old");
        assert_eq!(classify_dock(true, Some(("running", Some(tag))), tag), DockStatus::Running);
        assert_eq!(classify_dock(true, Some(("restarting", Some(tag))), tag), DockStatus::Starting);
        assert_eq!(classify_dock(true, Some(("exited", Some(tag))), tag), DockStatus::Stopped);
    }

    #[test]
    fn without_a_binary_nothing_is_started_and_the_engine_is_not_called() {
        let (port, seen) = scripted_engine(vec![]);
        let mut logs = Vec::new();
        let status = ensure_dock_with(port, None, false, DEFAULT_AGENT_PORT, &mut |p| logs.push(p)).unwrap();
        assert_eq!(status, DockStatus::BinaryMissing);
        assert!(seen.lock().unwrap().is_empty(), "no engine calls");
        assert!(matches!(&logs[..], [DockerProgress::Log(line)] if line.contains("not installed")), "{logs:?}");
    }

    #[test]
    fn a_missing_dock_image_is_built_on_the_desktop_image_then_created_and_started() {
        let tag = wanted_image_tag(BINARY, false);
        let hash = tag.split_once(':').unwrap().1.to_owned();
        let base = desktop_image_tag(false);
        let base_hash = base.split_once(':').unwrap().1.to_owned();
        let build_path = leak(format!(
            "/build?t=myvm%2Fdock%3A{hash}&rm=1&forcerm=1&buildargs=%7B%22BASE%22%3A%22myvm%2Fdesktop%3A{base_hash}%22%7D"
        ));
        let build_reply = "{\"stream\":\"Step 1/5 : ARG BASE\\n\"}\n{\"stream\":\"Successfully tagged myvm/dock\\n\"}\n";
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("404 Not Found", r#"{"message":"no such image"}"#)]),
            (leak(format!("/images/{base}/json")), vec![http("200 OK", r#"{"Id":"sha256:b"}"#)]),
            (build_path, chunked_reply("200 OK", &[build_reply.as_bytes()])),
            ("/containers/json?all=1", vec![http("200 OK", "[]")]),
            ("/containers/create?name=myvm-dock", vec![http("201 Created", r#"{"Id":"new"}"#)]),
            ("/containers/myvm-dock/start", vec![http("204 No Content", "")]),
        ]);
        let mut logs = Vec::new();
        let status = ensure_dock_with(port, Some(BINARY), false, DEFAULT_AGENT_PORT, &mut |p| logs.push(p)).unwrap();
        assert_eq!(status, DockStatus::Running);
        assert!(logs.contains(&DockerProgress::Log("Step 1/5 : ARG BASE".to_owned())), "{logs:?}");

        let recorded = seen.lock().unwrap().clone();
        let heads: Vec<String> = recorded.iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        let position = |needle: &str| heads.iter().position(|h| h.contains(needle)).unwrap_or_else(|| panic!("{needle} in {heads:?}"));
        assert!(position("/build?") < position("/containers/create"), "{heads:?}");
        assert!(position("/containers/create") < position("/containers/myvm-dock/start"), "{heads:?}");
        assert!(!heads.iter().any(|h| h.starts_with("DELETE")), "nothing to remove: {heads:?}");
        let create = recorded.iter().find(|(h, _)| h.starts_with("POST /containers/create")).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&create.1).unwrap();
        assert_eq!(body["Image"], serde_json::json!(tag));
        assert_eq!(body["Labels"]["io.myvm.dock.image"], serde_json::json!(tag));
    }

    /// An inspect answer for the dock, with or without its `/srv/myvm` bind, and with the given restart policy. The
    /// data volume is always there; [`dock_inspect_without_data`] leaves it out.
    fn dock_inspect_with(with_srv: bool, policy: &str) -> String {
        let mut mounts = Vec::new();
        if with_srv {
            mounts.push(r#"{"Type":"bind","Source":"/srv/myvm","Destination":"/srv/myvm","RW":true}"#);
        }
        mounts.push(r#"{"Type":"volume","Name":"myvm-dock-data","Destination":"/data","RW":true}"#);
        let mounts = mounts.join(",");
        format!(r#"{{"Id":"d1","Mounts":[{mounts}],"Config":{{"Env":["MYVM_AGENT_PORT=7410"]}},"HostConfig":{{"RestartPolicy":{{"Name":"{policy}","MaximumRetryCount":5}}}}}}"#)
    }

    /// An inspect answer for a dock that has the `/srv/myvm` bind and the current restart policy, but no data volume.
    fn dock_inspect_without_data() -> String {
        r#"{"Id":"d1","Mounts":[{"Type":"bind","Source":"/srv/myvm","Destination":"/srv/myvm","RW":true}],"HostConfig":{"RestartPolicy":{"Name":"on-failure","MaximumRetryCount":5}}}"#.to_owned()
    }

    #[test]
    fn a_dock_without_the_data_volume_needs_recreating() {
        let current = serde_json::from_str::<Value>(&dock_inspect(true)).unwrap();
        assert_eq!(dock_spec_mismatch(&current, DEFAULT_AGENT_PORT), None, "the current shape has both mounts");
        let no_data = serde_json::from_str::<Value>(&dock_inspect_without_data()).unwrap();
        assert!(dock_needs_recreate(&no_data, DEFAULT_AGENT_PORT));
        assert_eq!(dock_spec_mismatch(&no_data, DEFAULT_AGENT_PORT), Some("does not mount the dock's data volume"));
        // A bind at /data is not the data volume, and a volume at another path is not it either.
        let bind_at_data = serde_json::json!({"Mounts": [
            {"Type": "bind", "Source": "/srv/myvm", "Destination": "/srv/myvm"},
            {"Type": "bind", "Source": "/tmp", "Destination": "/data"},
        ]});
        assert!(dock_needs_recreate(&bind_at_data, DEFAULT_AGENT_PORT));
        let other_volume = serde_json::json!({"Mounts": [
            {"Type": "bind", "Source": "/srv/myvm", "Destination": "/srv/myvm"},
            {"Type": "volume", "Name": "other", "Destination": "/data"},
        ]});
        assert!(dock_needs_recreate(&other_volume, DEFAULT_AGENT_PORT), "only myvm-dock-data counts");
    }

    /// An inspect answer for a dock with the `/srv/myvm` bind and the current restart policy.
    fn dock_inspect(with_srv: bool) -> String {
        dock_inspect_with(with_srv, "on-failure")
    }

    #[test]
    fn the_dock_gets_the_agent_port_only_when_the_agent_is_on_and_a_dock_with_another_is_recreated() {
        let env = |port| dock_spec("myvm/dock:x", port).env;
        assert!(env(7410).contains(&"MYVM_AGENT_PORT=7410".to_owned()));
        assert!(!env(0).iter().any(|e| e.starts_with("MYVM_AGENT_PORT=")), "agent off: no variable");
        assert_eq!(agent_env_entry(0), None);
        let current = serde_json::from_str::<Value>(&dock_inspect(true)).unwrap();
        assert_eq!(dock_spec_mismatch(&current, 7410), None);
        assert_eq!(dock_spec_mismatch(&current, 9000), Some("has another desktop agent port"));
        assert_eq!(dock_spec_mismatch(&current, 0), Some("has a desktop agent port but the agent is off"));
        // A dock made before the variable existed has none: it is recreated when the agent is on.
        let before = serde_json::json!({
            "Mounts": [
                {"Type": "bind", "Source": "/srv/myvm", "Destination": "/srv/myvm"},
                {"Type": "volume", "Name": "myvm-dock-data", "Destination": "/data"},
            ],
            "HostConfig": {"RestartPolicy": {"Name": "on-failure", "MaximumRetryCount": 5}},
        });
        assert_eq!(dock_spec_mismatch(&before, 7410), Some("has another desktop agent port"));
        assert_eq!(dock_spec_mismatch(&before, 0), None, "and needs nothing when the agent is off");
    }

    #[test]
    fn a_dock_without_the_srv_myvm_bind_needs_recreating() {
        assert!(!dock_needs_recreate(&serde_json::from_str::<Value>(&dock_inspect(true)).unwrap(), DEFAULT_AGENT_PORT));
        assert!(dock_needs_recreate(&serde_json::from_str::<Value>(&dock_inspect(false)).unwrap(), DEFAULT_AGENT_PORT));
        assert!(dock_needs_recreate(&serde_json::json!({}), DEFAULT_AGENT_PORT), "no mounts at all");
        // A volume at the same path is not the bind, and neither is a bind of another folder.
        let volume = serde_json::json!({"Mounts": [{"Type": "volume", "Name": "srv", "Destination": "/srv/myvm"}]});
        assert!(dock_needs_recreate(&volume, DEFAULT_AGENT_PORT));
        let other_source = serde_json::json!({"Mounts": [{"Type": "bind", "Source": "/tmp", "Destination": "/srv/myvm"}]});
        assert!(dock_needs_recreate(&other_source, DEFAULT_AGENT_PORT));
        let other_dest = serde_json::json!({"Mounts": [{"Type": "bind", "Source": "/srv/myvm", "Destination": "/other"}]});
        assert!(dock_needs_recreate(&other_dest, DEFAULT_AGENT_PORT));
    }

    #[test]
    fn a_running_current_dock_without_the_srv_mount_is_recreated() {
        let tag = wanted_image_tag(BINARY, false);
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("200 OK", r#"{"Id":"sha256:a"}"#)]),
            ("/containers/json?all=1", vec![dock_list("running", &tag)]),
            ("/containers/myvm-dock/json", vec![http("200 OK", &dock_inspect(false))]),
            ("/containers/myvm-dock?force=1", vec![http("204 No Content", "")]),
            ("/containers/create?name=myvm-dock", vec![http("201 Created", r#"{"Id":"new"}"#)]),
            ("/containers/myvm-dock/start", vec![http("204 No Content", "")]),
        ]);
        let mut logs = Vec::new();
        assert_eq!(ensure_dock_with(port, Some(BINARY), false, DEFAULT_AGENT_PORT, &mut |p| logs.push(p)).unwrap(), DockStatus::Running);
        assert!(logs.iter().any(|p| matches!(p, DockerProgress::Log(l) if l.contains("/srv/myvm"))), "{logs:?}");
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert!(heads.contains(&"DELETE /containers/myvm-dock?force=1 HTTP/1.1".to_owned()), "{heads:?}");
        assert!(heads.iter().any(|h| h.starts_with("POST /containers/create")), "{heads:?}");
    }

    #[test]
    fn a_dock_with_another_restart_policy_needs_recreating() {
        let current = serde_json::from_str::<Value>(&dock_inspect(true)).unwrap();
        assert!(!dock_needs_recreate(&current, DEFAULT_AGENT_PORT));
        assert_eq!(dock_spec_mismatch(&current, DEFAULT_AGENT_PORT), None);

        let unless_stopped = serde_json::from_str::<Value>(&dock_inspect_with(true, "unless-stopped")).unwrap();
        assert!(dock_needs_recreate(&unless_stopped, DEFAULT_AGENT_PORT), "a dock that restarts after a clean exit");
        assert_eq!(dock_spec_mismatch(&unless_stopped, DEFAULT_AGENT_PORT), Some("has another restart policy"));

        let no_policy = serde_json::json!({"Mounts": [{"Type": "bind", "Source": "/srv/myvm", "Destination": "/srv/myvm"}]});
        assert!(dock_needs_recreate(&no_policy, DEFAULT_AGENT_PORT), "no policy at all is not on-failure");

        // A missing mount is reported first, whatever the policy.
        let no_mount = serde_json::from_str::<Value>(&dock_inspect_with(false, "unless-stopped")).unwrap();
        assert_eq!(dock_spec_mismatch(&no_mount, DEFAULT_AGENT_PORT), Some("does not mount /srv/myvm"));
    }

    #[test]
    fn a_running_dock_with_the_old_restart_policy_is_recreated() {
        let tag = wanted_image_tag(BINARY, false);
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("200 OK", r#"{"Id":"sha256:a"}"#)]),
            ("/containers/json?all=1", vec![dock_list("running", &tag)]),
            ("/containers/myvm-dock/json", vec![http("200 OK", &dock_inspect_with(true, "unless-stopped"))]),
            ("/containers/myvm-dock?force=1", vec![http("204 No Content", "")]),
            ("/containers/create?name=myvm-dock", vec![http("201 Created", r#"{"Id":"new"}"#)]),
            ("/containers/myvm-dock/start", vec![http("204 No Content", "")]),
        ]);
        let mut logs = Vec::new();
        assert_eq!(ensure_dock_with(port, Some(BINARY), false, DEFAULT_AGENT_PORT, &mut |p| logs.push(p)).unwrap(), DockStatus::Running);
        assert!(logs.iter().any(|p| matches!(p, DockerProgress::Log(l) if l.contains("restart policy"))), "{logs:?}");
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert!(heads.contains(&"DELETE /containers/myvm-dock?force=1 HTTP/1.1".to_owned()), "{heads:?}");
    }

    #[test]
    fn a_running_dock_on_the_current_image_is_left_alone() {
        let tag = wanted_image_tag(BINARY, false);
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("200 OK", r#"{"Id":"sha256:a"}"#)]),
            ("/containers/json?all=1", vec![dock_list("running", &tag)]),
            ("/containers/myvm-dock/json", vec![http("200 OK", &dock_inspect(true))]),
        ]);
        let mut logs = Vec::new();
        let status = ensure_dock_with(port, Some(BINARY), false, DEFAULT_AGENT_PORT, &mut |p| logs.push(p)).unwrap();
        assert_eq!(status, DockStatus::Running);
        assert!(logs.is_empty(), "{logs:?}");
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert!(!heads.iter().any(|h| h.starts_with("POST") || h.starts_with("DELETE")), "{heads:?}");
    }

    #[test]
    fn a_dock_on_an_older_image_label_is_removed_and_recreated() {
        let tag = wanted_image_tag(BINARY, false);
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("200 OK", r#"{"Id":"sha256:a"}"#)]),
            ("/containers/json?all=1", vec![dock_list("running", "myvm/dock:000000000000")]),
            ("/containers/myvm-dock?force=1", vec![http("204 No Content", "")]),
            ("/containers/create?name=myvm-dock", vec![http("201 Created", r#"{"Id":"new"}"#)]),
            ("/containers/myvm-dock/start", vec![http("204 No Content", "")]),
        ]);
        let mut logs = Vec::new();
        assert_eq!(ensure_dock_with(port, Some(BINARY), false, DEFAULT_AGENT_PORT, &mut |p| logs.push(p)).unwrap(), DockStatus::Running);
        assert!(logs.iter().any(|p| matches!(p, DockerProgress::Log(l) if l.contains("older image"))), "{logs:?}");
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert!(heads.contains(&"DELETE /containers/myvm-dock?force=1 HTTP/1.1".to_owned()), "{heads:?}");
        assert!(heads.iter().any(|h| h.starts_with("POST /containers/create")), "{heads:?}");
    }

    #[test]
    fn a_stopped_dock_on_the_current_image_is_recreated_too() {
        let tag = wanted_image_tag(BINARY, false);
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("200 OK", r#"{"Id":"sha256:a"}"#)]),
            ("/containers/json?all=1", vec![dock_list("exited", &tag)]),
            ("/containers/myvm-dock?force=1", vec![http("204 No Content", "")]),
            ("/containers/create?name=myvm-dock", vec![http("201 Created", r#"{"Id":"new"}"#)]),
            ("/containers/myvm-dock/start", vec![http("204 No Content", "")]),
        ]);
        let mut logs = Vec::new();
        assert_eq!(ensure_dock_with(port, Some(BINARY), false, DEFAULT_AGENT_PORT, &mut |p| logs.push(p)).unwrap(), DockStatus::Running);
        assert!(logs.iter().any(|p| matches!(p, DockerProgress::Log(l) if l.contains("not running"))), "{logs:?}");
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert!(heads.contains(&"DELETE /containers/myvm-dock?force=1 HTTP/1.1".to_owned()), "{heads:?}");
    }

    #[test]
    fn the_dock_is_built_on_the_desktop_image_of_the_input_choice() {
        let tag = wanted_image_tag(BINARY, true);
        let base = desktop_image_tag(true);
        assert_ne!(tag, wanted_image_tag(BINARY, false), "a different base gives a different dock image");
        assert!(base.starts_with("myvm/desktop:"));
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("404 Not Found", r#"{"message":"no such image"}"#)]),
            (leak(format!("/images/{base}/json")), vec![http("404 Not Found", r#"{"message":"no such image"}"#)]),
        ]);
        let err = ensure_dock_with(port, Some(BINARY), true, DEFAULT_AGENT_PORT, &mut |_| {}).unwrap_err();
        assert!(err.contains(&base), "the error names the input-choice desktop image: {err}");
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert!(heads.iter().all(|h| !h.starts_with("POST")), "{heads:?}");
    }

    #[test]
    fn the_dock_is_not_built_without_the_desktop_image_it_builds_on() {
        let tag = wanted_image_tag(BINARY, false);
        let base = desktop_image_tag(false);
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("404 Not Found", r#"{"message":"no such image"}"#)]),
            (leak(format!("/images/{base}/json")), vec![http("404 Not Found", r#"{"message":"no such image"}"#)]),
        ]);
        let err = ensure_dock_with(port, Some(BINARY), false, DEFAULT_AGENT_PORT, &mut |_| {}).unwrap_err();
        assert!(err.contains("is not built"), "{err}");
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert!(!heads.iter().any(|h| h.starts_with("POST")), "{heads:?}");
    }

    #[test]
    fn status_reads_the_engine_for_a_running_current_dock() {
        let tag = wanted_image_tag(BINARY, false);
        let (port, _) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("200 OK", r#"{"Id":"sha256:a"}"#)]),
            ("/containers/json?all=1", vec![dock_list("running", &tag)]),
        ]);
        assert_eq!(dock_status_with(port, BINARY, false), DockStatus::Running);
    }

    #[test]
    fn remove_dock_removes_a_container_and_does_nothing_when_there_is_none() {
        let tag = wanted_image_tag(BINARY, false);
        let (port, seen) = scripted_engine(vec![
            ("/containers/json?all=1", vec![dock_list("running", &tag)]),
            ("/containers/myvm-dock?force=1", vec![http("204 No Content", "")]),
        ]);
        remove_dock(port).unwrap();
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert!(heads.contains(&"DELETE /containers/myvm-dock?force=1 HTTP/1.1".to_owned()), "{heads:?}");

        let (empty, seen) = scripted_engine(vec![("/containers/json?all=1", vec![http("200 OK", "[]")])]);
        remove_dock(empty).unwrap();
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert!(!heads.iter().any(|h| h.starts_with("DELETE")), "{heads:?}");
    }
}
