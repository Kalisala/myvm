//! Windows folders in the engine (doc section 23, phase 5b-2): the VM-process half and `myvm docker share`.
//!
//! [`SharesHost`] runs inside the VM process (`myvm boot --docker-shares <vm.toml>`), next to the clipboard bridge.
//! Every few seconds it reads the shares from `vm.toml`. For each good share it starts a `p9::serve` on a random
//! loopback port with a token made for this VM start, then mounts it in the engine VM through a one-shot privileged
//! helper container (`dockerkit::shares` has the pure plan, commands and parsers). The helper is removed after each run,
//! so the token is not in any container that lives on. Nothing is written to disk except the share names the dock
//! reads (`/srv/myvm/shares.txt`).
//!
//! The CLI (`myvm docker share add|list|remove`) edits `vm.toml`. The running VM picks the change up within a few seconds.
//! The token is in memory only, so the CLI cannot make the mount itself; that is why it does not reconcile.
//!
//! Security: any process in the engine VM that knows a share's port and token can read the folder, and every container
//! on the host network can reach the VM's loopback-forwarded ports (so, through the NAT, the share too). The token is
//! for this VM start only. Read-only is enforced by the 9P server, not only by the mount flags.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use dockerkit::api::{self, ContainerAction, ContainerSpec};
use dockerkit::shares::{self, Endpoint, HELPER_IMAGE, HELPER_NAME, Plan, Share, ShareInput, TOKEN_BYTES, Want};
use machine::vm_config::{ShareConfig, VmDefinition};
use p9::Config;
use serde_json::Value;

use super::{DEFAULT_VM_NAME, docker_settings, load_entry, save_docker_settings};
use crate::ipc;

/// How often `vm.toml` is read for the shares.
const SETTINGS_CHECK: Duration = Duration::from_secs(2);
/// The thread checks its stop flag at least this often.
const TICK: Duration = Duration::from_millis(200);
/// The pause before a failed reconcile is tried again.
const RETRY: Duration = Duration::from_secs(10);
/// How often the mounts are checked again when nothing changed, so a mount that vanished is restored.
const VERIFY: Duration = Duration::from_secs(60);
/// How often a helper container is asked whether it has finished.
const HELPER_POLL: Duration = Duration::from_millis(100);
/// The longest a helper container may run. A mount is instant, so this only guards a hang.
const HELPER_TIMEOUT: Duration = Duration::from_secs(60);

/// One share being served: its server, the folder and mode it serves, and the endpoint a mount uses.
struct Served {
    name: String,
    path: String,
    read_only: bool,
    endpoint: Endpoint,
    stop: Arc<AtomicBool>,
}

impl Served {
    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// What the thread knows: the servers it runs, the mounts this VM start made, and servers replaced but maybe still
/// mounted.
#[derive(Default)]
struct State {
    served: BTreeMap<String, Served>,
    retired: Vec<Served>,
    recorded: BTreeMap<String, Endpoint>,
}

impl State {
    /// Bring the servers in line with `shares`. A share is served by one server while its name, folder and mode stay the
    /// same. Returns whether any share needs mounting again (a new or changed endpoint).
    fn update(&mut self, shares: &[Share]) -> bool {
        let mut changed = false;
        let wanted: BTreeMap<&str, &Share> = shares.iter().map(|s| (s.name.as_str(), s)).collect();
        let gone: Vec<String> = self
            .served
            .iter()
            .filter(|(name, served)| match wanted.get(name.as_str()) {
                Some(share) => share.path != served.path || share.read_only != served.read_only,
                None => true,
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in gone {
            if let Some(served) = self.served.remove(&name) {
                self.retired.push(served);
                changed = true;
            }
        }
        for share in shares {
            if self.served.contains_key(&share.name) {
                continue;
            }
            match start_server(share) {
                Ok(served) => {
                    log::info!("shares: serving '{}' ({}) on loopback port {}", share.name, share.path, served.endpoint.port);
                    self.served.insert(share.name.clone(), served);
                    changed = true;
                }
                Err(e) => log::warn!("shares: cannot serve '{}': {e}", share.name),
            }
        }
        changed
    }

    fn wanted(&self) -> Vec<Want> {
        self.served
            .values()
            .map(|served| Want { name: served.name.clone(), endpoint: served.endpoint.clone() })
            .collect()
    }

    /// Stop the servers whose mount is gone: a retired server stays while its endpoint is still recorded as mounted.
    fn prune_retired(&mut self) {
        let recorded = &self.recorded;
        self.retired.retain(|old| {
            let still_mounted = recorded.get(&old.name).is_some_and(|e| *e == old.endpoint);
            if !still_mounted {
                old.stop();
            }
            still_mounted
        });
    }

    fn stop_all(&mut self) {
        for served in self.served.values().chain(self.retired.iter()) {
            served.stop();
        }
    }
}

/// Start one share's server: a random token, a listener on a free loopback port, and the 9P server on its own thread.
fn start_server(share: &Share) -> Result<Served, String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(|e| format!("no random token: {e}"))?;
    let token = shares::token_hex(&bytes);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| format!("bind 127.0.0.1: {e}"))?;
    let port = listener.local_addr().map_err(|e| format!("local address: {e}"))?.port();
    let config = Config { read_only: share.read_only, ..Config::new(PathBuf::from(&share.path), token.clone()) };
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    thread::Builder::new()
        .name(format!("myvm-share-{}", share.name))
        .spawn(move || p9::serve(listener, Arc::new(config), thread_stop))
        .map_err(|e| format!("start the server thread: {e}"))?;
    Ok(Served {
        name: share.name.clone(),
        path: share.path.clone(),
        read_only: share.read_only,
        endpoint: Endpoint { port, token, read_only: share.read_only },
        stop,
    })
}

/// Make the engine VM's mounts match the wanted shares. Idempotent: a second call with nothing changed does nothing
/// beyond reading the mount table.
fn reconcile(port: u16, state: &mut State) -> Result<(), String> {
    let table = shares::mounted_shares(&run_helper(port, shares::list_mounts_command())?);
    let wanted = state.wanted();
    let plan = shares::plan(&wanted, &state.recorded, &table);
    if plan.unmount.is_empty() && plan.mount.is_empty() {
        return Ok(());
    }
    let output = run_helper(port, shares::script_command(&shares::apply_script(&plan, &wanted)))?;
    let failed = shares::failures(&output);
    apply_outcome(state, &plan, &failed);
    state.prune_retired();
    if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
}

/// Record what the apply script did: a mount that failed is not recorded (so it is tried again), and so is an unmount
/// that failed (the mount is still there). A mount nothing wants any more is forgotten once it is gone.
fn apply_outcome(state: &mut State, plan: &Plan, failed: &[String]) {
    let failed_unmounts: BTreeSet<&str> = failed.iter().filter_map(|f| f.strip_prefix("unmount ")).collect();
    for name in &plan.unmount {
        if !failed_unmounts.contains(name.as_str()) {
            state.recorded.remove(name);
        }
    }
    for want in &plan.mount {
        if !failed.iter().any(|f| f.strip_prefix("mount ") == Some(want.name.as_str())) {
            state.recorded.insert(want.name.clone(), want.endpoint.clone());
        }
    }
    let wanted: BTreeSet<String> = state.served.keys().cloned().collect();
    state.recorded.retain(|name, _| wanted.contains(name) || failed_unmounts.contains(name.as_str()));
}

/// Run one command in a one-shot privileged helper container and return what it printed. The helper is removed
/// afterwards, whatever happens.
fn run_helper(port: u16, cmd: Vec<String>) -> Result<String, String> {
    ensure_helper_image(port)?;
    // A helper left by a crash has the same name. Its absence is the normal case, so the answer is not checked.
    let _ = api::remove_container(port, HELPER_NAME, true);
    let spec = ContainerSpec {
        name: HELPER_NAME.to_owned(),
        image: HELPER_IMAGE.to_owned(),
        cmd: Some(cmd),
        privileged: true,
        network_mode: Some("host".to_owned()),
        pid_mode: Some("host".to_owned()),
        ..ContainerSpec::default()
    };
    let id = api::create_container(port, &spec)?;
    let result = run_to_exit(port, &id);
    let _ = api::remove_container(port, &id, true);
    result
}

fn ensure_helper_image(port: u16) -> Result<(), String> {
    if api::image_exists(port, HELPER_IMAGE) {
        return Ok(());
    }
    api::pull_image(port, HELPER_IMAGE, &mut |_| {}).map_err(|e| format!("pull {HELPER_IMAGE} for the shares: {e}"))
}

/// Start the container, wait until it stops, and return its output. A non-zero status is an error with the output.
fn run_to_exit(port: u16, id: &str) -> Result<String, String> {
    api::container_action(port, id, ContainerAction::Start)?;
    let deadline = Instant::now() + HELPER_TIMEOUT;
    loop {
        let info = api::inspect_container_raw(port, id)?;
        if info.pointer("/State/Running").and_then(Value::as_bool) == Some(false) {
            let code = info.pointer("/State/ExitCode").and_then(Value::as_i64).unwrap_or(-1);
            let output = api::container_logs(port, id, 0, false)?;
            return if code == 0 {
                Ok(output)
            } else {
                Err(format!("the shares helper exited with status {code}: {}", output.trim()))
            };
        }
        if Instant::now() >= deadline {
            return Err(format!("the shares helper did not finish within {} s", HELPER_TIMEOUT.as_secs()));
        }
        thread::sleep(HELPER_POLL);
    }
}

/// What the thread reads from `vm.toml`.
struct Settings {
    api_port: u16,
    inputs: Vec<ShareInput>,
}

/// The engine's API port and the shares from `vm.toml`. `None` when the file cannot be read right now (it may be half
/// written), or when the VM has no Docker settings; the thread then keeps what it had.
fn read_settings(config: &Path) -> Option<Settings> {
    let def = VmDefinition::load(config).ok()?;
    let docker = def.docker?;
    let inputs = docker.shares.into_iter().map(input_from_config).collect();
    Some(Settings { api_port: docker.api_port, inputs })
}

fn input_from_config(share: ShareConfig) -> ShareInput {
    ShareInput { name: share.name, path: share.path, read_only: share.read_only, allow_root: share.allow_root }
}

/// The thread that serves the shares and keeps the engine's mounts in step. Dropping it stops the thread and its
/// servers. It does not wait for the thread, so an exit is not held up by a helper in flight.
pub struct SharesHost {
    stop: Arc<AtomicBool>,
}

impl SharesHost {
    /// Start the `myvm-shares` thread for the engine in `config` (its `vm.toml`).
    pub fn start(config: PathBuf) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        // The handle is dropped: the thread is detached, and the stop flag is what ends it.
        let _detached = thread::Builder::new()
            .name("myvm-shares".into())
            .spawn(move || run(&config, &thread_stop))?;
        Ok(Self { stop })
    }
}

impl Drop for SharesHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn run(config: &Path, stop: &AtomicBool) {
    let mut state = State::default();
    let mut api_port: Option<u16> = None;
    let mut last_read: Option<Instant> = None;
    // `pending`: a reconcile is owed (the shares changed, or the last one failed); it may run at `retry_at`.
    let mut pending = false;
    let mut retry_at = Instant::now();
    let mut verify_at = Instant::now() + VERIFY;
    let mut problems: Vec<String> = Vec::new();
    let mut last_error: Option<String> = None;
    while !stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        if last_read.is_none_or(|at| now.duration_since(at) >= SETTINGS_CHECK) {
            last_read = Some(now);
            if let Some(settings) = read_settings(config) {
                api_port = Some(settings.api_port);
                let (good, found) = shares::check_shares(&settings.inputs, |p| Path::new(p).is_dir());
                if found != problems {
                    for problem in &found {
                        log::warn!("shares: {problem}");
                    }
                    problems = found;
                }
                if state.update(&good) {
                    pending = true;
                    retry_at = now;
                }
            }
        }
        let want_any = !state.served.is_empty() || !state.recorded.is_empty();
        let owed = pending && now >= retry_at;
        let verify = want_any && !pending && now >= verify_at;
        if let Some(port) = api_port
            && (owed || verify)
        {
            if api::ping(port) {
                match reconcile(port, &mut state) {
                    Ok(()) => {
                        pending = false;
                        last_error = None;
                    }
                    Err(e) => {
                        // Logged once per distinct failure, not once per retry.
                        if last_error.as_deref() != Some(e.as_str()) {
                            log::warn!("shares: the engine could not mount them: {e}; retrying");
                            last_error = Some(e);
                        }
                        pending = true;
                        retry_at = now + RETRY;
                    }
                }
                verify_at = now + VERIFY;
            } else {
                // The engine is not answering yet (starting, or stopped). Ask again in a few seconds.
                retry_at = now + SETTINGS_CHECK;
                verify_at = now + SETTINGS_CHECK;
            }
        }
        thread::sleep(TICK);
    }
    state.stop_all();
}

/// `myvm docker share ...`: the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareCommand {
    Add { name: String, path: String, read_only: bool, allow_root: bool },
    List,
    Remove(String),
}

/// Parsed `myvm docker share` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareOpts {
    pub command: ShareCommand,
    /// Engine VM name.
    pub engine: String,
}

const SHARE_USAGE: &str = "share takes add <name> <windows-folder> [--ro] [--allow-root], list, or remove <name>";

/// Parse the arguments after `myvm docker share`. `--name <engine>` may appear anywhere.
pub fn parse_share_args(args: &[String]) -> Result<ShareOpts, String> {
    let mut engine = DEFAULT_VM_NAME.to_owned();
    let mut read_only = false;
    let mut allow_root = false;
    let mut words: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--name" => engine = it.next().ok_or("--name needs an engine name")?.clone(),
            "--ro" => read_only = true,
            "--allow-root" => allow_root = true,
            other if other.starts_with("--") => return Err(format!("unknown option {other}")),
            _ => words.push(arg.clone()),
        }
    }
    let command = match words.as_slice() {
        [sub, name, path] if sub == "add" => {
            ShareCommand::Add { name: name.clone(), path: path.clone(), read_only, allow_root }
        }
        [sub, ..] if sub == "add" => {
            return Err("share add needs a name and a folder, for example: myvm docker share add docs C:\\Users\\me\\Documents".into());
        }
        [sub] if sub == "list" => ShareCommand::List,
        [sub, name] if sub == "remove" => ShareCommand::Remove(name.clone()),
        [sub, ..] if sub == "remove" => return Err("share remove needs one name, for example: myvm docker share remove docs".into()),
        [] => return Err(SHARE_USAGE.into()),
        [other, ..] => return Err(format!("unknown share command '{other}'; {SHARE_USAGE}")),
    };
    if (read_only || allow_root) && !matches!(command, ShareCommand::Add { .. }) {
        return Err("--ro and --allow-root apply to share add".into());
    }
    Ok(ShareOpts { command, engine })
}

/// `myvm docker share ...`: returns the process exit code.
pub fn share_cmd(args: &[String]) -> ExitCode {
    match parse_share_args(args).and_then(|opts| run_share(&opts)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("docker share: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_share(opts: &ShareOpts) -> Result<(), String> {
    let entry = load_entry(&opts.engine)?;
    let settings = docker_settings(&entry)?;
    let port = settings.api_port;
    let running = ipc::query_status(&entry.run_state_path()).is_some() && api::ping(port);
    match &opts.command {
        ShareCommand::Add { name, path, read_only, allow_root } => {
            let input = ShareInput { name: name.clone(), path: path.clone(), read_only: *read_only, allow_root: *allow_root };
            let share = shares::check_share(&input, |p| Path::new(p).is_dir()).map_err(|e| format!("share '{name}': {e}"))?;
            if settings.shares.iter().any(|s| s.name.eq_ignore_ascii_case(name)) {
                return Err(format!("a share named '{name}' exists; remove it first with myvm docker share remove {name}"));
            }
            let stored = ShareConfig {
                name: share.name.clone(),
                path: share.path.clone(),
                read_only: share.read_only,
                allow_root: *allow_root,
            };
            save_docker_settings(&entry, |s| s.shares.push(stored))?;
            let mode = if share.read_only { "read-only" } else { "read-write" };
            println!("share '{}': {} as /mnt/host/{} ({mode})", share.name, share.path, share.name);
            println!("{}", applies_when(running, &entry.def.name));
            Ok(())
        }
        ShareCommand::List => {
            let mounted = if running {
                match run_helper(port, shares::list_mounts_command()) {
                    Ok(text) => Some(shares::mounted_shares(&text)),
                    Err(e) => {
                        eprintln!("docker share: could not read the engine's mounts: {e}");
                        None
                    }
                }
            } else {
                None
            };
            if settings.shares.is_empty() {
                println!("no shares for '{}' (add one with myvm docker share add <name> <folder>)", entry.def.name);
                return Ok(());
            }
            let header = format!("{:<16} {:<4} {:<8} {}", "NAME", "MODE", "MOUNTED", "FOLDER");
            println!("{header}");
            for share in &settings.shares {
                let mode = if share.read_only { "ro" } else { "rw" };
                let state = match &mounted {
                    Some(set) if set.contains(&share.name) => "yes",
                    Some(_) => "no",
                    None => "unknown",
                };
                println!("{:<16} {:<4} {:<8} {}", share.name, mode, state, share.path);
            }
            if !running {
                println!("(the engine is not running: MOUNTED is unknown until it starts)");
            }
            Ok(())
        }
        ShareCommand::Remove(name) => {
            if !settings.shares.iter().any(|s| &s.name == name) {
                return Err(format!("no share named '{name}' for '{}'", entry.def.name));
            }
            save_docker_settings(&entry, |s| s.shares.retain(|x| &x.name != name))?;
            println!("share '{name}' removed");
            println!("{}", applies_when(running, &entry.def.name));
            Ok(())
        }
    }
}

/// What the user is told about when a change reaches the engine.
fn applies_when(running: bool, engine: &str) -> String {
    if running {
        "the running engine applies it within a few seconds (see myvm docker share list)".to_owned()
    } else {
        format!("it takes effect when '{engine}' starts (myvm docker start)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    fn share(name: &str, path: &str, read_only: bool) -> Share {
        Share { name: name.into(), path: path.into(), read_only }
    }

    #[test]
    fn share_commands_parse_and_the_flags_apply_only_to_add() {
        let add = parse_share_args(&args("add docs C:\\Users\\me\\Docs --ro")).unwrap();
        assert_eq!(
            add.command,
            ShareCommand::Add { name: "docs".into(), path: "C:\\Users\\me\\Docs".into(), read_only: true, allow_root: false }
        );
        assert_eq!(add.engine, DEFAULT_VM_NAME);
        assert_eq!(parse_share_args(&args("list")).unwrap().command, ShareCommand::List);
        assert_eq!(parse_share_args(&args("remove docs")).unwrap().command, ShareCommand::Remove("docs".into()));
        let root = parse_share_args(&args("add media D:\\ --allow-root --name other")).unwrap();
        assert_eq!(root.engine, "other");
        assert!(matches!(root.command, ShareCommand::Add { allow_root: true, .. }));
        assert!(parse_share_args(&args("list --ro")).unwrap_err().contains("apply to share add"));
    }

    #[test]
    fn share_commands_name_what_is_missing() {
        assert!(parse_share_args(&args("add docs")).unwrap_err().contains("needs a name and a folder"));
        assert!(parse_share_args(&args("remove")).unwrap_err().contains("one name"));
        assert!(parse_share_args(&args("")).unwrap_err().contains("share takes"));
        assert!(parse_share_args(&args("dance")).unwrap_err().contains("unknown share command 'dance'"));
        assert!(parse_share_args(&args("list --bogus")).unwrap_err().contains("unknown option"));
        assert!(parse_share_args(&args("list --name")).unwrap_err().contains("engine name"));
    }

    #[test]
    fn a_new_share_is_mounted_and_a_removed_one_is_unmounted_and_its_server_stopped() {
        let mut state = State::default();
        let shares = vec![share("docs", "C:\\docs", true)];
        assert!(state.update(&shares), "a new share changes the set");
        assert!(!state.update(&shares), "the same share changes nothing");
        assert_eq!(state.served.len(), 1);
        let wanted = state.wanted();
        let table = BTreeSet::new();
        let p = shares::plan(&wanted, &state.recorded, &table);
        assert_eq!(p.mount.len(), 1);
        assert!(p.mount[0].endpoint.read_only);
        assert_eq!(p.mount[0].endpoint.token.len(), 32);

        // The mount succeeded: the endpoint is recorded, and nothing is planned for it any more.
        apply_outcome(&mut state, &p, &[]);
        assert!(state.recorded.contains_key("docs"));
        let stable = shares::plan(&state.wanted(), &state.recorded, &BTreeSet::from(["docs".to_owned()]));
        assert_eq!(stable.keep, ["docs"]);
        assert!(stable.mount.is_empty() && stable.unmount.is_empty());

        // The share is removed from vm.toml: its server moves to `retired`, and the mount is planned for removal.
        assert!(state.update(&[]));
        assert!(state.served.is_empty());
        assert_eq!(state.retired.len(), 1);
        let gone = shares::plan(&[], &state.recorded, &BTreeSet::from(["docs".to_owned()]));
        assert_eq!(gone.unmount, ["docs"]);
        apply_outcome(&mut state, &gone, &[]);
        state.prune_retired();
        assert!(state.retired.is_empty(), "the server is stopped once its mount is gone");
        assert!(state.recorded.is_empty());
    }

    #[test]
    fn a_changed_folder_or_mode_replaces_the_server_and_keeps_the_old_one_until_unmounted() {
        let mut state = State::default();
        state.update(&[share("docs", "C:\\a", false)]);
        let first = state.served["docs"].endpoint.clone();
        let first_plan = shares::plan(&state.wanted(), &state.recorded, &BTreeSet::new());
        apply_outcome(&mut state, &first_plan, &[]);
        assert!(state.update(&[share("docs", "C:\\a", true)]), "a new mode is a new server");
        let second = state.served["docs"].endpoint.clone();
        assert_ne!(first.port, second.port);
        assert!(second.read_only);
        assert_eq!(state.retired.len(), 1, "the old server stays while the old mount may exist");
        let p = shares::plan(&state.wanted(), &state.recorded, &BTreeSet::from(["docs".to_owned()]));
        assert_eq!(p.unmount, ["docs"], "the old mount is removed first");
        assert_eq!(p.mount[0].endpoint, second);
        apply_outcome(&mut state, &p, &[]);
        state.prune_retired();
        assert!(state.retired.is_empty());
    }

    #[test]
    fn a_failed_mount_is_not_recorded_so_it_is_tried_again() {
        let mut state = State::default();
        state.update(&[share("docs", "C:\\a", false)]);
        let p = shares::plan(&state.wanted(), &state.recorded, &BTreeSet::new());
        apply_outcome(&mut state, &p, &["mount docs".to_owned()]);
        assert!(state.recorded.is_empty());
        let again = shares::plan(&state.wanted(), &state.recorded, &BTreeSet::new());
        assert_eq!(again.mount.len(), 1);
    }

    #[test]
    fn a_failed_unmount_keeps_the_record_and_the_retired_server() {
        let mut state = State::default();
        state.update(&[share("docs", "C:\\a", false)]);
        let endpoint = state.served["docs"].endpoint.clone();
        state.recorded.insert("docs".into(), endpoint.clone());
        state.update(&[]);
        let p = shares::plan(&[], &state.recorded, &BTreeSet::from(["docs".to_owned()]));
        apply_outcome(&mut state, &p, &["unmount docs".to_owned()]);
        state.prune_retired();
        assert!(state.recorded.contains_key("docs"), "the mount still exists, so it is still recorded");
        assert_eq!(state.retired.len(), 1, "and its server keeps serving it");
    }

    #[test]
    fn a_share_with_an_unusable_folder_is_skipped_and_the_rest_serve() {
        let mut state = State::default();
        let (good, problems) = shares::check_shares(
            &[
                ShareInput { name: "bad".into(), path: "C:\\nope".into(), read_only: false, allow_root: false },
                ShareInput { name: "ok".into(), path: "C:\\yes".into(), read_only: false, allow_root: false },
            ],
            |p| p == "C:\\yes",
        );
        assert_eq!(problems.len(), 1);
        state.update(&good);
        assert_eq!(state.served.keys().collect::<Vec<_>>(), ["ok"]);
    }

    /// The wiring from a share to the 9P server: the loopback port answers an attach with the right token and refuses a
    /// wrong one. The folder is a real temporary folder. The protocol bytes are the 9P2000.L messages for `Tversion` and
    /// `Tattach`, built by hand so the test does not need the server's own encoder.
    #[test]
    fn a_served_share_accepts_its_token_and_refuses_another() {
        let dir = std::env::temp_dir().join(format!("myvm-share-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let served = start_server(&share("docs", &dir.display().to_string(), true)).unwrap();
        let port = served.endpoint.port;
        let token = served.endpoint.token.clone();
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()) && token.len() == 32);

        let attach = |aname: &str| -> u8 {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            // Tversion: msize 8192, "9P2000.L", tag 0xffff.
            let version = b"9P2000.L";
            let mut tv = vec![0u8; 4];
            tv.push(100);
            tv.extend_from_slice(&0xffffu16.to_le_bytes());
            tv.extend_from_slice(&8192u32.to_le_bytes());
            tv.extend_from_slice(&(version.len() as u16).to_le_bytes());
            tv.extend_from_slice(version);
            let len = tv.len() as u32;
            tv[..4].copy_from_slice(&len.to_le_bytes());
            stream.write_all(&tv).unwrap();
            let mut head = [0u8; 7];
            stream.read_exact(&mut head).unwrap();
            let rest = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize - 7;
            let mut body = vec![0u8; rest];
            stream.read_exact(&mut body).unwrap();
            assert_eq!(head[4], 101, "Rversion");
            // Tattach: fid 0, afid NOFID, uname "", aname, n_uname 0.
            let mut ta = vec![0u8; 4];
            ta.push(104);
            ta.extend_from_slice(&1u16.to_le_bytes());
            ta.extend_from_slice(&0u32.to_le_bytes());
            ta.extend_from_slice(&u32::MAX.to_le_bytes());
            ta.extend_from_slice(&0u16.to_le_bytes());
            ta.extend_from_slice(&(aname.len() as u16).to_le_bytes());
            ta.extend_from_slice(aname.as_bytes());
            ta.extend_from_slice(&0u32.to_le_bytes());
            let len = ta.len() as u32;
            ta[..4].copy_from_slice(&len.to_le_bytes());
            stream.write_all(&ta).unwrap();
            let mut head = [0u8; 7];
            stream.read_exact(&mut head).unwrap();
            let rest = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize - 7;
            let mut body = vec![0u8; rest];
            stream.read_exact(&mut body).unwrap();
            head[4]
        };
        assert_eq!(attach(&token), 105, "Rattach with the token");
        assert_eq!(attach("not-the-token"), 7, "Rlerror (type 7) for a wrong token");
        served.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_mount_address_is_the_nat_gateway_the_host_listens_behind() {
        // The guest mounts from GATEWAY_ADDR, and the NAT maps guest TCP to that address on 127.0.0.1 (the NAT test
        // `udp_and_tcp_nat_proxy_round_trip_via_gateway_to_host_localhost` checks the port mapping itself).
        assert_eq!(shares::GATEWAY_ADDR, devices::GATEWAY_IP.to_string());
    }

    #[test]
    fn the_engine_commands_are_built_from_the_pure_module() {
        assert_eq!(shares::list_mounts_command()[0], "nsenter");
        assert_eq!(applies_when(false, "docker"), "it takes effect when 'docker' starts (myvm docker start)");
        assert!(applies_when(true, "docker").contains("within a few seconds"));
    }
}
