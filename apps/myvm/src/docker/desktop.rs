//! The graphical desktop of the engine VM: a labwc (Wayland) session in one privileged container,
//! `myvm-desktop`, that every GUI container draws into (doc sections 3.1 and 3.2).
//!
//! Everything goes through the Docker Engine API on the engine's TCP port. The desktop image is built
//! from the assets in `apps/myvm/assets/desktop`, embedded with `include_str!`, and its tag carries a hash
//! of them and of the Chinese input choice, so changed assets (or the choice) get a new image on the next
//! start. The builders ([`desktop_context_tar`], [`desktop_spec`], the environment and argv lists) are pure
//! and tested without a VM. The functions that talk to the engine are thin wrappers around them.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use machine::vm_config::DockerSettings;
use sha2::{Digest, Sha256};

use super::api::{self, ContainerAction, ContainerSpec, ContainerSummary};
use super::dock;
use super::keyboard;
use super::prune::prune_old_builds;
use super::tar::TarBuilder;
use super::{DockerProgress, GUEST_API_PORT};
// The terminal helpers live in dockerkit so the Linux dock can open terminals too; these re-exports
// keep the old paths.
pub use dockerkit::terminal::open_terminal;
use dockerkit::terminal::{DESKTOP_CONTAINER, DESKTOP_RUN_DIR};
// The access recipe of a GUI container lives in dockerkit, where the GUI app runner needs it. These
// re-exports keep the old paths.
pub use dockerkit::desktop_access::{RUN_VOLUME, X11_VOLUME, desktop_access};
use dockerkit::desktop_access::{LABEL_DESKTOP, LABEL_DESKTOP_AUDIO, LABEL_DESKTOP_IME, X11_DIR};

/// Repository of the desktop image. The tag is a short hash of the assets and the input choice.
const DESKTOP_REPO: &str = "myvm/desktop";
/// Label on the desktop container recording whether its X11 socket directory is shared (`1` or `0`).
const LABEL_X11: &str = "io.myvm.desktop.x11";
/// Label on the desktop container recording its keyboard: the layout, and `/` and the variant when there is one.
const LABEL_KEYBOARD: &str = "io.myvm.desktop.keyboard";
/// The sound device the desktop container gets when the engine has sound (phase 5a). Its PulseAudio server needs it.
const SOUND_DEVICE: &str = "/dev/snd";

const WAYLAND_READY: &str = "/run/myvm/wl/ready";
const ENTRY_LOG: &str = "/run/myvm/entry.log";

/// How long [`ensure_desktop`] waits for the compositor's Wayland socket after a start.
const READY_TIMEOUT: Duration = Duration::from_secs(40);
const READY_POLL: Duration = Duration::from_secs(1);
/// How long a probe command may run inside the desktop container.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How many lines of the entrypoint log a failed start reports.
const LOG_TAIL_LINES: usize = 20;

/// The engine RAM for a desktop: the desktop and a browser do not fit comfortably in less (phase 3).
pub const RECOMMENDED_RAM_MIB: u64 = 6144;
/// The engine RAM without a desktop: the default of `myvm docker create`.
const PLAIN_RAM_MIB: u64 = 4096;
/// Size of the Chinese input add-on in the desktop image, in MB, as the card's checkbox says. It is an estimate
/// (fcitx5, chewing and the CJK fonts); the image's real size was not measured.
pub const IME_ADDON_MB: u64 = 150;

/// The desktop image's files, embedded at build time. The first three go into the image's root; the labwc
/// configuration goes to `/etc/xdg/labwc`.
const DOCKERFILE: &str = include_str!("../../assets/desktop/Dockerfile");
const ENTRY_SH: &str = include_str!("../../assets/desktop/entry.sh");
const POLLER_SH: &str = include_str!("../../assets/desktop/poller.sh");
const DOCK_RULE_SH: &str = include_str!("../../assets/desktop/dock-rule.sh");
const RC_XML: &str = include_str!("../../assets/desktop/labwc/rc.xml");
const MENU_XML: &str = include_str!("../../assets/desktop/labwc/menu.xml");

/// The desktop agent's binary (`myvm-agent`, phase 4a). It is built by `scripts/build-agent.ps1` into the desktop
/// assets folder (git-ignored), and an installation ships it next to `myvm.exe`. It is optional: without it the
/// image has no agent and the desktop works as before.
const AGENT_BINARY: &str = "myvm-agent";
/// The folder of the agent binary in a development checkout, relative to the repository root.
const AGENT_DEV_DIR: [&str; 4] = ["apps", "myvm", "assets", "desktop"];
/// The folder of the build context that holds the agent. It is always in the context (possibly empty), so the
/// Dockerfile's `COPY agent/` never depends on the binary being there.
const AGENT_CONTEXT_DIR: &str = "agent";

/// The desktop's settings that decide its image and its container: what [`ensure_desktop`] compares with the
/// running container, and what [`desktop_spec`] puts in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopSetup {
    /// Whether the X11 socket directory is shared with the other containers.
    pub x11: bool,
    /// The xkb keyboard layout, already resolved (never `auto`).
    pub layout: String,
    /// The xkb variant, or empty for the layout's default.
    pub variant: String,
    /// Whether the Chinese input add-on (fcitx5) is in the image.
    pub ime: bool,
    /// Whether the desktop container gets the sound device and runs the sound server (phase 5a). It is the desktop's
    /// sound setting and the engine VM's audio device together: the device exists only when the VM has it.
    pub audio: bool,
}

impl DesktopSetup {
    /// The setup for `settings`, with the keyboard resolved against the Windows keyboard. `vm_audio` is the engine
    /// VM's `audio` setting from its `vm.toml`, which is what the next boot uses.
    pub fn from_settings(settings: &DockerSettings, vm_audio: bool) -> Self {
        Self::with_host_langid(settings, vm_audio, keyboard::host_langid)
    }

    /// [`DesktopSetup::from_settings`] with the Windows keyboard's LANGID passed in, so the resolution is tested
    /// without Windows. `host_langid` is called only when the layout setting is `auto`.
    pub fn with_host_langid(settings: &DockerSettings, vm_audio: bool, host_langid: impl FnOnce() -> u16) -> Self {
        Self {
            x11: settings.desktop_x11,
            layout: keyboard::resolve_layout(&settings.xkb_layout, host_langid),
            variant: settings.xkb_variant.trim().to_owned(),
            ime: settings.ime,
            audio: settings.audio && vm_audio,
        }
    }
}

/// Whether the engine VM must boot with its audio device so the desktop can have sound: the desktop is on, the sound
/// setting is on, and the VM's own `audio` is still off. `start_engine` then writes `audio = true` before the boot.
pub fn wants_engine_sound(desktop: bool, sound: bool, vm_audio: bool) -> bool {
    desktop && sound && !vm_audio
}

/// The engine's audio as the desktop will see it, for the CLI and the card: the VM boots with `audio` in its
/// `vm.toml`, so a change to that takes effect at the next start. `None` when nothing is waiting for a restart.
pub fn sound_restart_hint(desktop: bool, sound: bool, vm_audio: bool, config: &str) -> Option<String> {
    wants_engine_sound(desktop, sound, vm_audio).then(|| {
        format!(
            "Sound for the desktop starts with the engine's next start, which turns on its audio in {config}: \
             run myvm docker stop, then myvm docker start."
        )
    })
}

/// The keyboard label of a container: `layout`, or `layout/variant`.
fn keyboard_label(layout: &str, variant: &str) -> String {
    if variant.is_empty() { layout.to_owned() } else { format!("{layout}/{variant}") }
}

/// The desktop image's agent binary, read once per process. `None` when there is none: the image is then built
/// without the agent. Looked up next to the executable first (an installation), then in the checkout's assets.
pub fn agent_binary() -> Option<&'static [u8]> {
    static AGENT: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    AGENT
        .get_or_init(|| {
            let exe = std::env::current_exe().ok()?;
            let path = find_agent_binary(exe.parent()?, |candidate| candidate.is_file())?;
            fs::read(path).ok()
        })
        .as_deref()
}

/// Where the agent binary is, for an executable in `exe_dir`, with the file check passed in so the search is
/// tested without a file system. The installed file wins over the checkout's.
pub fn find_agent_binary(exe_dir: &Path, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let installed = exe_dir.join(AGENT_BINARY);
    if exists(&installed) {
        return Some(installed);
    }
    exe_dir
        .ancestors()
        .map(|dir| AGENT_DEV_DIR.iter().fold(dir.to_path_buf(), |path, part| path.join(part)).join(AGENT_BINARY))
        .find(|candidate| exists(candidate))
}

/// The desktop image tag: `myvm/desktop:` and a hash of its files, of the Chinese input choice and of the agent
/// binary when there is one. The choice is part of the hash because it changes the image's packages, even though
/// the files do not change. The agent is part of it so a new agent build gives a new image.
pub fn desktop_image_tag(ime: bool) -> String {
    desktop_image_tag_with(ime, agent_binary())
}

/// [`desktop_image_tag`] for an agent binary given as bytes (`None` for no agent). Tested without the file system.
pub fn desktop_image_tag_with(ime: bool, agent: Option<&[u8]>) -> String {
    let choice: &[u8] = if ime { b"ime:1" } else { b"ime:0" };
    let mut parts: Vec<&[u8]> = vec![
        DOCKERFILE.as_bytes(),
        ENTRY_SH.as_bytes(),
        POLLER_SH.as_bytes(),
        DOCK_RULE_SH.as_bytes(),
        RC_XML.as_bytes(),
        MENU_XML.as_bytes(),
        choice,
    ];
    if let Some(agent) = agent {
        parts.push(agent);
    }
    format!("{DESKTOP_REPO}:{}", asset_hash(&parts))
}

/// The first 12 hex digits of a SHA-256 over `parts`. Each part is preceded by its length, so moving
/// bytes from one part into the next changes the hash. The dock's image tag uses it too (`dock.rs`).
pub(super) fn asset_hash<T: AsRef<[u8]>>(parts: &[T]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        let bytes = part.as_ref();
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    hasher.finalize().iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// The build arguments of the desktop image. `IME` decides whether the Chinese input packages are installed.
pub fn desktop_build_args(ime: bool) -> [(&'static str, &'static str); 1] {
    [("IME", if ime { "1" } else { "0" })]
}

/// The build context of the desktop image as a tar archive: the Dockerfile, the scripts it copies into the
/// image, the labwc configuration, and the agent's folder. The folder holds `myvm-agent` when `agent` is given,
/// and is empty otherwise: the Dockerfile copies the folder either way, so an image without the agent is built
/// from the same Dockerfile.
pub fn desktop_context_tar(agent: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut tar = TarBuilder::new();
    tar.add_file("Dockerfile", 0o644, DOCKERFILE.as_bytes())?;
    tar.add_file("entry.sh", 0o755, ENTRY_SH.as_bytes())?;
    tar.add_file("poller.sh", 0o755, POLLER_SH.as_bytes())?;
    tar.add_file("dock-rule.sh", 0o755, DOCK_RULE_SH.as_bytes())?;
    tar.add_file("rc.xml", 0o644, RC_XML.as_bytes())?;
    tar.add_file("menu.xml", 0o644, MENU_XML.as_bytes())?;
    tar.add_dir(AGENT_CONTEXT_DIR, 0o755)?;
    if let Some(binary) = agent {
        tar.add_file(&format!("{AGENT_CONTEXT_DIR}/{AGENT_BINARY}"), 0o755, binary)?;
    }
    Ok(tar.finish())
}

/// The desktop container's environment. The desktop shares the VM's network, so the engine is on the loopback
/// at its guest port. `docker` in the image reaches it through `DOCKER_HOST`, because the image has the CLI but
/// no socket. The keyboard variables are read by the entrypoint and passed to labwc. `MYVM_IME` tells the
/// entrypoint to start the input method.
pub fn desktop_env(setup: &DesktopSetup) -> Vec<String> {
    let mut env = vec![
        format!("DOCKER_HOST=tcp://127.0.0.1:{GUEST_API_PORT}"),
        format!("XKB_DEFAULT_LAYOUT={}", setup.layout),
    ];
    if !setup.variant.is_empty() {
        env.push(format!("XKB_DEFAULT_VARIANT={}", setup.variant));
    }
    if setup.ime {
        env.push("MYVM_IME=1".to_owned());
    }
    env
}

/// The spec of the desktop container: privileged, on the host network, with the VM's kernel modules
/// read-only and the runtime volume. `setup.x11` decides whether the X11 socket directory is a shared volume,
/// so other containers can reach Xwayland. The desktop's own Xwayland runs either way. `setup.audio` passes the sound
/// device in, and the desktop's entrypoint starts PulseAudio only when it finds the device.
pub fn desktop_spec(setup: &DesktopSetup) -> ContainerSpec {
    let mut volumes = vec![(RUN_VOLUME.to_owned(), DESKTOP_RUN_DIR.to_owned())];
    if setup.x11 {
        volumes.push((X11_VOLUME.to_owned(), X11_DIR.to_owned()));
    }
    let devices = if setup.audio { vec![SOUND_DEVICE.to_owned()] } else { Vec::new() };
    ContainerSpec {
        name: DESKTOP_CONTAINER.to_owned(),
        image: desktop_image_tag(setup.ime),
        env: desktop_env(setup),
        volumes,
        binds_ro: vec![("/lib/modules".to_owned(), "/lib/modules".to_owned())],
        devices,
        privileged: true,
        network_mode: Some("host".to_owned()),
        restart_unless_stopped: true,
        labels: BTreeMap::from([
            (LABEL_DESKTOP.to_owned(), "1".to_owned()),
            (LABEL_X11.to_owned(), u8::from(setup.x11).to_string()),
            (LABEL_KEYBOARD.to_owned(), keyboard_label(&setup.layout, &setup.variant)),
            (LABEL_DESKTOP_IME.to_owned(), u8::from(setup.ime).to_string()),
            (LABEL_DESKTOP_AUDIO.to_owned(), u8::from(setup.audio).to_string()),
        ]),
        ..Default::default()
    }
}

/// The engine RAM the desktop recommends: 6 GiB with the desktop on, 4 GiB without.
pub fn recommended_ram_mib(desktop: bool) -> u64 {
    if desktop { RECOMMENDED_RAM_MIB } else { PLAIN_RAM_MIB }
}

/// Whether an engine with `ram_mib` is below what its desktop setting recommends, so the card and the CLI
/// suggest raising it. An engine at or above the recommendation gets no hint.
pub fn ram_below_recommendation(ram_mib: u64, desktop: bool) -> bool {
    ram_mib < recommended_ram_mib(desktop)
}

/// The CLI's hint for an engine whose RAM is below what the desktop recommends, or `None` when it is enough.
/// `config` is the engine's `vm.toml`, which the hint names as the place to change `ram_mib`.
pub fn ram_hint(ram_mib: u64, desktop: bool, config: &str) -> Option<String> {
    ram_below_recommendation(ram_mib, desktop).then(|| {
        let wanted = recommended_ram_mib(desktop);
        format!(
            "The engine has {ram_mib} MiB of RAM; with the desktop on it works best with {wanted} MiB (6 GiB). \
             Set ram_mib = {wanted} in {config}, then restart the engine (myvm docker stop, then myvm docker start)."
        )
    })
}

pub use dockerkit::desktop_status::DesktopStatus;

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

/// The status of the desktop on the engine at `port`, for the input choice `ime`.
pub fn desktop_status(port: u16, ime: bool) -> DesktopStatus {
    if !api::ping(port) {
        return DesktopStatus::Failed("the engine is not answering".to_owned());
    }
    let image_built = api::image_exists(port, &desktop_image_tag(ime));
    match find_desktop(port) {
        Ok(found) => classify(image_built, found.as_ref().map(|c| c.state.as_str()), || socket_ready(port)),
        Err(e) => DesktopStatus::Failed(e),
    }
}

/// Make sure the desktop runs on the engine at `port` with `setup`, and wait until its compositor answers.
/// Builds the image if it is missing. Creates the container if it is missing, and recreates it if it uses an
/// older image, or another X11 setting or keyboard. Starts it if it is stopped. Then waits up to 40 s for the
/// Wayland socket. Build output goes to `progress` as log lines. This blocks for the whole wait, so callers run
/// it off the UI thread.
pub fn ensure_desktop(port: u16, setup: &DesktopSetup, progress: &mut dyn FnMut(DockerProgress)) -> Result<(), String> {
    let tag = desktop_image_tag(setup.ime);
    // Set when this call builds the image or creates the container, so the older builds can go once it runs.
    let mut replaced = false;
    if !api::image_exists(port, &tag) {
        progress(DockerProgress::Info(
            "building the desktop image (the first time takes a few minutes)…".to_owned(),
        ));
        // The agent is optional: without its binary the image is built without it, and this line says so once per build.
        if agent_binary().is_none() {
            progress(DockerProgress::Log(format!(
                "warning: no {AGENT_BINARY} binary was found (scripts/build-agent.ps1 builds it), so the desktop has no agent"
            )));
        }
        let context = desktop_context_tar(agent_binary())?;
        let args = desktop_build_args(setup.ime);
        api::build_image_with_args(port, &tag, &args, &context, &mut |line| progress(DockerProgress::Log(line)))
            .map_err(|e| format!("build the desktop image: {e}"))?;
        replaced = true;
    }

    let existing = find_desktop(port)?;
    let stale = existing.as_ref().is_some_and(|c| is_stale(c, &tag, setup));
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
                    "the desktop container has an older image or other settings; recreating it".to_owned(),
                ));
                api::container_action(port, DESKTOP_CONTAINER, ContainerAction::Remove)?;
            }
            progress(DockerProgress::Info("creating and starting the desktop container…".to_owned()));
            api::create_container(port, &desktop_spec(setup)).map_err(|e| sound_device_error(setup, e))?;
            api::container_action(port, DESKTOP_CONTAINER, ContainerAction::Start)?;
            replaced = true;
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
    if replaced {
        prune_old_builds(port, progress);
    }
    progress(DockerProgress::Info("the desktop is ready".to_owned()));
    Ok(())
}

/// Whether the desktop container `c` must be recreated for `tag` and `setup`: another image, another X11
/// setting or another keyboard. A container without the keyboard label was made before the label existed,
/// so it counts as stale too.
fn is_stale(c: &ContainerSummary, tag: &str, setup: &DesktopSetup) -> bool {
    let x11 = u8::from(setup.x11).to_string();
    let keyboard = keyboard_label(&setup.layout, &setup.variant);
    let audio = u8::from(setup.audio).to_string();
    c.image != tag
        || c.labels.get(LABEL_X11) != Some(&x11)
        || c.labels.get(LABEL_KEYBOARD) != Some(&keyboard)
        || c.labels.get(LABEL_DESKTOP_AUDIO) != Some(&audio)
}

/// The error for a desktop that could not be created with the sound device. The engine has the device only when
/// its VM booted with audio, so the fix is a restart of the engine, which the message says.
fn sound_device_error(setup: &DesktopSetup, error: String) -> String {
    if setup.audio && error.contains(SOUND_DEVICE) {
        format!(
            "the engine has no sound device ({SOUND_DEVICE}): it booted without audio. Restart the engine once \
             (myvm docker stop, then myvm docker start) so it boots with it. ({error})"
        )
    } else {
        error
    }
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
/// start is quick. The dock draws on the same Wayland socket and cannot run without the desktop, so
/// its container goes first (`dock::remove_dock`). Both the CLI and the manager card come through here.
pub fn remove_desktop(port: u16) -> Result<(), String> {
    dock::remove_dock(port)?;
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

/// Whether the compositor's Wayland socket is ready in the running desktop: it exists and the entrypoint
/// has made it connectable by other users (it then writes the marker file).
fn socket_ready(port: u16) -> Result<bool, String> {
    Ok(desktop_exec_code(port, &["test", "-f", WAYLAND_READY])? == 0)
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

    /// The desktop as the defaults make it: US keyboard, X11 on or off as the test says, no input method.
    fn setup(x11: bool) -> DesktopSetup {
        DesktopSetup { x11, layout: "us".to_owned(), variant: String::new(), ime: false, audio: false }
    }

    /// The JSON labels a running desktop of [`setup`] carries, as the engine reports them.
    fn desktop_labels(x11: bool) -> String {
        format!(
            r#"{{"io.myvm.desktop.x11":"{}","io.myvm.desktop.keyboard":"us","io.myvm.desktop.audio":"0"}}"#,
            u8::from(x11)
        )
    }

    #[test]
    fn image_tag_is_the_repo_and_a_short_hash_of_the_assets_and_the_input_choice() {
        let tag = desktop_image_tag(false);
        let (repo, hash) = tag.split_once(':').unwrap();
        assert_eq!(repo, "myvm/desktop");
        assert_eq!(hash.len(), 12);
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(tag, desktop_image_tag(false), "the tag is stable across calls");
        assert_ne!(tag, desktop_image_tag(true), "the input add-on gives a different image");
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
    fn the_build_argument_follows_the_input_choice() {
        assert_eq!(desktop_build_args(false), [("IME", "0")]);
        assert_eq!(desktop_build_args(true), [("IME", "1")]);
    }

    #[test]
    fn the_embedded_assets_are_the_spike_files_with_lf_endings() {
        for asset in [DOCKERFILE, ENTRY_SH, POLLER_SH, DOCK_RULE_SH, RC_XML, MENU_XML] {
            assert!(!asset.contains('\r'), "assets keep LF endings");
            assert!(asset.ends_with('\n'));
        }
        assert!(DOCKERFILE.starts_with("FROM alpine:"));
        assert!(DOCKERFILE.contains("COPY entry.sh poller.sh dock-rule.sh /"));
        assert!(DOCKERFILE.contains("COPY rc.xml menu.xml /etc/xdg/labwc/"));
        assert!(ENTRY_SH.contains("/run/myvm/wl") && ENTRY_SH.contains("wayland-0"));
    }

    #[test]
    fn context_tar_holds_the_assets_with_their_modes() {
        let entries = read_back(&desktop_context_tar(None).unwrap());
        let names: Vec<&str> = entries.iter().map(|(name, _, _)| name.as_str()).collect();
        assert_eq!(names, ["Dockerfile", "entry.sh", "poller.sh", "dock-rule.sh", "rc.xml", "menu.xml", "agent/"]);
        assert_eq!(entries[0].1, 0o644);
        assert_eq!(entries[1].1, 0o755);
        assert_eq!(entries[3].1, 0o755, "the rule script runs as a file");
        assert_eq!(entries[4].1, 0o644, "the configuration is data");
        assert_eq!(entries[0].2, DOCKERFILE.as_bytes());
        assert_eq!(entries[1].2, ENTRY_SH.as_bytes());
        assert_eq!(entries[2].2, POLLER_SH.as_bytes());
        assert_eq!(entries[4].2, RC_XML.as_bytes());
        assert_eq!(entries[5].2, MENU_XML.as_bytes());
    }

    #[test]
    fn the_agent_is_in_the_context_only_when_there_is_a_binary() {
        let with = read_back(&desktop_context_tar(Some(b"\x7fELF agent")).unwrap());
        let agent: Vec<&(String, u32, Vec<u8>)> = with.iter().filter(|(n, _, _)| n.ends_with("myvm-agent")).collect();
        assert_eq!(agent.len(), 1, "{with:?}");
        assert_eq!(agent[0].0, "agent/myvm-agent");
        assert_eq!(agent[0].1, 0o755, "the agent runs as a file");
        assert_eq!(agent[0].2, b"\x7fELF agent");
        assert!(with.iter().any(|(n, _, _)| n == "agent/"), "the folder is there for the COPY");

        let without = read_back(&desktop_context_tar(None).unwrap());
        assert!(without.iter().all(|(n, _, _)| !n.contains("myvm-agent")));
        assert!(without.iter().any(|(n, _, _)| n == "agent/"), "the folder is there even without the binary");
    }

    #[test]
    fn the_dockerfile_copies_the_agent_folder_and_the_entrypoint_starts_the_agent_when_it_exists() {
        assert!(DOCKERFILE.contains("COPY agent/ /usr/local/bin/"), "the image gets /usr/local/bin/myvm-agent");
        assert!(ENTRY_SH.contains("/usr/local/bin/myvm-agent") && ENTRY_SH.contains("agent.token"));
        assert!(ENTRY_SH.contains("agent.log"), "the agent logs to the runtime folder");
    }

    #[test]
    fn a_changed_agent_gives_a_new_image_tag_and_no_agent_keeps_the_old_one() {
        let none = desktop_image_tag_with(false, None);
        assert_eq!(none, desktop_image_tag_with(false, None), "stable without the agent");
        let one = desktop_image_tag_with(false, Some(b"agent build 1"));
        let two = desktop_image_tag_with(false, Some(b"agent build 2"));
        assert_ne!(none, one, "adding the agent is a new image");
        assert_ne!(one, two, "a new agent build is a new image");
        assert_ne!(one, desktop_image_tag_with(true, Some(b"agent build 1")), "the input choice still counts");
    }

    #[test]
    fn the_agent_binary_is_looked_up_next_to_the_exe_before_the_checkout() {
        let exe_dir = Path::new("install");
        let installed = exe_dir.join("myvm-agent");
        assert_eq!(find_agent_binary(exe_dir, |p| p == installed), Some(installed.clone()));
        let checkout = Path::new("repo").join("apps").join("myvm").join("assets").join("desktop").join("myvm-agent");
        let found = find_agent_binary(Path::new("repo/target/release"), |p| p == checkout);
        assert_eq!(found, Some(checkout));
        assert_eq!(find_agent_binary(exe_dir, |_| false), None, "no binary, no agent");
    }

    #[test]
    fn desktop_env_points_docker_at_the_guest_engine_and_sets_the_keyboard() {
        let env = desktop_env(&setup(false));
        assert!(env.contains(&"DOCKER_HOST=tcp://127.0.0.1:2375".to_owned()), "{env:?}");
        assert!(env.contains(&"XKB_DEFAULT_LAYOUT=us".to_owned()));
        assert!(!env.iter().any(|e| e.starts_with("XKB_DEFAULT_VARIANT") || e.starts_with("MYVM_IME")), "{env:?}");

        let de = DesktopSetup { layout: "de".into(), variant: "nodeadkeys".into(), ime: true, ..setup(false) };
        let env = desktop_env(&de);
        assert!(env.contains(&"XKB_DEFAULT_LAYOUT=de".to_owned()));
        assert!(env.contains(&"XKB_DEFAULT_VARIANT=nodeadkeys".to_owned()));
        assert!(env.contains(&"MYVM_IME=1".to_owned()));
    }

    #[test]
    fn desktop_spec_is_privileged_on_the_host_network_with_the_socket_volume() {
        let spec = desktop_spec(&setup(true));
        assert_eq!(spec.name, "myvm-desktop");
        assert_eq!(spec.image, desktop_image_tag(false));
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
        assert_eq!(spec.labels.get(LABEL_KEYBOARD).map(String::as_str), Some("us"));
        assert_eq!(spec.labels.get(LABEL_DESKTOP_IME).map(String::as_str), Some("0"));
        assert_eq!(spec.shm_size, None, "the desktop keeps the default shared memory");
    }

    #[test]
    fn desktop_spec_without_x11_shares_no_x11_directory() {
        let spec = desktop_spec(&setup(false));
        assert_eq!(spec.volumes, vec![("myvm-desktop-run".to_owned(), "/run/myvm".to_owned())]);
        assert_eq!(spec.labels.get(LABEL_X11).map(String::as_str), Some("0"));
    }

    #[test]
    fn a_variant_and_the_input_choice_show_in_the_labels_and_the_image() {
        let setup = DesktopSetup { layout: "de".into(), variant: "nodeadkeys".into(), ime: true, ..setup(false) };
        let spec = desktop_spec(&setup);
        assert_eq!(spec.image, desktop_image_tag(true), "the input add-on is a different image");
        assert_eq!(spec.labels.get(LABEL_KEYBOARD).map(String::as_str), Some("de/nodeadkeys"));
        assert_eq!(spec.labels.get(LABEL_DESKTOP_IME).map(String::as_str), Some("1"));
    }

    #[test]
    fn desktop_create_body_matches_the_golden_json() {
        let body = api::create_body(&desktop_spec(&setup(true)));
        assert_eq!(body["Image"], serde_json::json!(desktop_image_tag(false)));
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
    fn the_desktop_setup_resolves_auto_against_the_host_keyboard() {
        let settings = DockerSettings { xkb_layout: "auto".into(), desktop_x11: false, ..DockerSettings::default() };
        let setup = DesktopSetup::with_host_langid(&settings, false, || 0x0404);
        assert_eq!(setup.layout, "tw", "a Taiwanese keyboard gives tw");
        assert!(!setup.x11);
        assert!(!setup.ime);
        assert_eq!(setup.variant, "");

        let fixed = DockerSettings { xkb_layout: "fr".into(), xkb_variant: " oss ".into(), ime: true, ..Default::default() };
        let setup = DesktopSetup::with_host_langid(&fixed, true, || panic!("an explicit layout does not read the keyboard"));
        assert_eq!(setup.layout, "fr");
        assert_eq!(setup.variant, "oss", "the variant is trimmed");
        assert!(setup.ime);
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
    fn a_desktop_with_another_image_x11_or_keyboard_is_stale() {
        let tag = desktop_image_tag(false);
        let container = |image: &str, labels: &[(&str, &str)]| -> ContainerSummary {
            let labels: BTreeMap<&str, &str> = labels.iter().copied().collect();
            serde_json::from_value(serde_json::json!({
                "Id": "c1",
                "Names": ["/myvm-desktop"],
                "Image": image,
                "State": "running",
                "Labels": labels,
            }))
            .unwrap()
        };
        let good = [(LABEL_X11, "1"), (LABEL_KEYBOARD, "us"), (LABEL_DESKTOP_AUDIO, "0")];
        let want = setup(true);
        assert!(!is_stale(&container(&tag, &good), &tag, &want));
        assert!(is_stale(&container("myvm/desktop:000000000000", &good), &tag, &want), "older image");
        let x11_off = [(LABEL_X11, "0"), (LABEL_KEYBOARD, "us"), (LABEL_DESKTOP_AUDIO, "0")];
        assert!(is_stale(&container(&tag, &x11_off), &tag, &want), "x11");
        assert!(is_stale(&container(&tag, &[(LABEL_X11, "1"), (LABEL_KEYBOARD, "de"), (LABEL_DESKTOP_AUDIO, "0")]), &tag, &want), "keyboard");
        assert!(is_stale(&container(&tag, &[(LABEL_X11, "1")]), &tag, &want), "a container from before the keyboard label");
        assert!(
            is_stale(&container(&tag, &[(LABEL_X11, "1"), (LABEL_KEYBOARD, "us")]), &tag, &want),
            "a container from before the sound label"
        );
        let with_sound = DesktopSetup { audio: true, ..setup(true) };
        assert!(is_stale(&container(&tag, &good), &tag, &with_sound), "sound is turned on: the device must be added");

        let german = DesktopSetup { layout: "de".into(), variant: "nodeadkeys".into(), ..setup(true) };
        assert!(
            is_stale(&container(&tag, &[(LABEL_X11, "1"), (LABEL_KEYBOARD, "de"), (LABEL_DESKTOP_AUDIO, "0")]), &tag, &german),
            "a variant is part of the keyboard"
        );
    }

    #[test]
    fn the_sound_device_is_passed_only_when_the_setup_wants_sound() {
        let silent = desktop_spec(&setup(false));
        assert!(silent.devices.is_empty(), "no sound, no device");
        assert_eq!(silent.labels.get(LABEL_DESKTOP_AUDIO).map(String::as_str), Some("0"));
        let loud = desktop_spec(&DesktopSetup { audio: true, ..setup(false) });
        assert_eq!(loud.devices, vec!["/dev/snd".to_owned()]);
        assert_eq!(loud.labels.get(LABEL_DESKTOP_AUDIO).map(String::as_str), Some("1"));
        let body = api::create_body(&loud);
        assert_eq!(body["HostConfig"]["Devices"][0]["PathOnHost"], "/dev/snd");
        assert_eq!(body["HostConfig"]["Devices"][0]["CgroupPermissions"], "rwm");
        assert!(api::create_body(&silent)["HostConfig"].get("Devices").is_none());
    }

    #[test]
    fn sound_follows_the_desktop_setting_and_the_vm_audio_device() {
        let on = DockerSettings { desktop: true, audio: true, ..DockerSettings::default() };
        let setup_on_vm = DesktopSetup::with_host_langid(&on, true, || 0x0409);
        assert!(setup_on_vm.audio, "sound on and the VM has the device");
        assert!(!DesktopSetup::with_host_langid(&on, false, || 0x0409).audio, "the VM has no device yet");
        let muted = DockerSettings { audio: false, ..on.clone() };
        assert!(!DesktopSetup::with_host_langid(&muted, true, || 0x0409).audio, "sound off in the settings");

        assert!(wants_engine_sound(true, true, false), "desktop and sound on, VM without audio: write it");
        assert!(!wants_engine_sound(true, true, true), "already on");
        assert!(!wants_engine_sound(false, true, false), "no desktop, no change to the VM");
        assert!(!wants_engine_sound(true, false, false), "sound off, no change to the VM");
        let hint = sound_restart_hint(true, true, false, "vm.toml").expect("a hint while the VM has no audio");
        assert!(hint.contains("vm.toml") && hint.contains("myvm docker stop"));
        assert_eq!(sound_restart_hint(true, true, true, "vm.toml"), None, "nothing waits for a restart");
    }

    #[test]
    fn a_missing_sound_device_says_to_restart_the_engine() {
        let with_sound = DesktopSetup { audio: true, ..setup(false) };
        let msg = sound_device_error(&with_sound, "no such file or directory: /dev/snd".to_owned());
        assert!(msg.contains("Restart the engine") && msg.contains("/dev/snd"), "{msg}");
        let other = sound_device_error(&with_sound, "port is in use".to_owned());
        assert_eq!(other, "port is in use", "other errors pass through");
        assert_eq!(sound_device_error(&setup(false), "/dev/snd".to_owned()), "/dev/snd", "no sound, no sound error");
    }

    #[test]
    fn the_recommended_ram_is_six_gib_with_the_desktop_and_four_without() {
        assert_eq!(recommended_ram_mib(true), 6144);
        assert_eq!(recommended_ram_mib(false), 4096);
        assert!(ram_below_recommendation(4096, true), "4 GiB is too little for the desktop");
        assert!(!ram_below_recommendation(6144, true), "6 GiB is the recommendation");
        assert!(!ram_below_recommendation(8192, true), "more than the recommendation is fine");
        assert!(!ram_below_recommendation(4096, false), "4 GiB is the plain recommendation");
        assert!(ram_below_recommendation(2048, false));
    }

    #[test]
    fn the_ram_hint_names_the_setting_and_only_appears_below_the_recommendation() {
        let hint = ram_hint(4096, true, "C:/vms/docker/vm.toml").unwrap();
        assert!(hint.contains("4096 MiB") && hint.contains("ram_mib = 6144"), "{hint}");
        assert!(hint.contains("C:/vms/docker/vm.toml") && hint.contains("restart the engine"), "{hint}");
        assert_eq!(ram_hint(6144, true, "vm.toml"), None, "6 GiB is enough");
        assert_eq!(ram_hint(4096, false, "vm.toml"), None, "4 GiB is enough without the desktop");
        let plain = ram_hint(2048, false, "vm.toml").unwrap();
        assert!(plain.contains("ram_mib = 4096"), "without the desktop the target is 4 GiB: {plain}");
    }

    #[test]
    fn ensure_on_a_ready_desktop_only_probes_the_socket() {
        let tag = desktop_image_tag(false);
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("200 OK", r#"{"Id":"sha256:a"}"#)]),
            (
                "/containers/json?all=1",
                vec![http(
                    "200 OK",
                    &format!(
                        r#"[{{"Id":"c1","Names":["/myvm-desktop"],"Image":"{tag}","State":"running","Labels":{}}}]"#,
                        desktop_labels(true)
                    ),
                )],
            ),
            ("/containers/myvm-desktop/exec", vec![http("201 Created", r#"{"Id":"ex1"}"#)]),
            ("/exec/ex1/start", vec![http("200 OK", "")]),
            ("/exec/ex1/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":0}"#)]),
        ]);
        let mut logs = Vec::new();
        ensure_desktop(port, &setup(true), &mut |p| logs.push(p)).unwrap();
        assert_eq!(logs, vec![DockerProgress::Info("the desktop is ready".to_owned())]);

        let recorded = seen.lock().unwrap().clone();
        assert!(!recorded.iter().any(|(head, _)| head.starts_with("POST /build")), "nothing to build");
        let exec = recorded.iter().find(|(h, _)| h.starts_with("POST /containers/myvm-desktop/exec")).unwrap();
        let probe: serde_json::Value = serde_json::from_slice(&exec.1).unwrap();
        assert_eq!(probe["Cmd"], serde_json::json!(["test", "-f", "/run/myvm/wl/ready"]));
    }

    #[test]
    fn ensure_starts_a_stopped_desktop_and_builds_nothing() {
        let tag = desktop_image_tag(false);
        let (port, seen) = scripted_engine(vec![
            (leak(format!("/images/{tag}/json")), vec![http("200 OK", r#"{"Id":"sha256:a"}"#)]),
            (
                "/containers/json?all=1",
                vec![http(
                    "200 OK",
                    &format!(
                        r#"[{{"Id":"c1","Names":["/myvm-desktop"],"Image":"{tag}","State":"exited","Labels":{}}}]"#,
                        desktop_labels(false)
                    ),
                )],
            ),
            ("/containers/myvm-desktop/start", vec![http("204 No Content", "")]),
            ("/containers/myvm-desktop/exec", vec![http("201 Created", r#"{"Id":"ex1"}"#)]),
            ("/exec/ex1/start", vec![http("200 OK", "")]),
            ("/exec/ex1/json", vec![http("200 OK", r#"{"Running":false,"ExitCode":0}"#)]),
        ]);
        ensure_desktop(port, &setup(false), &mut |_| {}).unwrap();
        let heads: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| h.lines().next().unwrap().to_owned()).collect();
        assert!(heads.contains(&"POST /containers/myvm-desktop/start HTTP/1.1".to_owned()), "{heads:?}");
        assert!(!heads.iter().any(|h| h.contains("/build") || h.contains("/containers/create")), "{heads:?}");
    }

    #[test]
    fn ensure_replaces_a_desktop_on_an_older_image_and_builds_a_missing_one() {
        let tag = desktop_image_tag(false);
        let hash = tag.split_once(':').unwrap().1.to_owned();
        let build_path = leak(format!("/build?t=myvm%2Fdesktop%3A{hash}&rm=1&forcerm=1&buildargs=%7B%22IME%22%3A%220%22%7D"));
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
        ensure_desktop(port, &setup(true), &mut |p| logs.push(p)).unwrap();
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
