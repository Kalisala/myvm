//! Files dropped on the display window, and `myvm docker copy-in`, go into the engine's inbox `/srv/myvm/inbox` (phase
//! 4c, part 1). The dock binds the engine's `/srv/myvm` folder, so the copy is made through the dock's archive
//! endpoint, and the user finds the files in the dock's Files window.
//!
//! The rules (what is copied, under which names, what is refused, the size limit) are in
//! `dockerkit::drop_copy`, pure and tested there. This module does the I/O: it walks the dropped paths without
//! following links, reads the files, builds the tar and sends it. [`DropBridge`] runs the copies on a worker thread,
//! one at a time, and shows each copy's result in the window title for a few seconds.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dockerkit::api;
use dockerkit::common::DOCK_CONTAINER;
use dockerkit::drop_copy::{
    self, COPIED_DIR_MODE, COPIED_FILE_MODE, CopyPlan, DropError, INBOX_DIR, MAX_DROP_BYTES, NodeKind, Scan, ScanItem,
};
use dockerkit::tar::TarBuilder;
use dockui::i18n::{self, Locale};
use frontend::{DisplayController, FileDrop};
use machine::vm_config::VmDefinition;

use super::{docker_settings, load_entry};
use crate::manager_settings::{self, ManagerSettings};

/// How long the archive upload may take: a drop of the largest size on a slow link.
const COPY_TIMEOUT: Duration = Duration::from_secs(600);
/// The quiet time after the last file of a drop before its copy starts. Windows reports a drop as one event per file.
const SETTLE: Duration = Duration::from_millis(300);
/// How often the collector looks at the drop it is waiting for.
const POLL: Duration = Duration::from_millis(100);
/// How long a copy's result stays in the title.
const RESULT_TIME: Duration = Duration::from_secs(6);
/// The `FILE_ATTRIBUTE_REPARSE_POINT` bit: junctions, symbolic links and cloud placeholders are reparse points.
#[cfg(windows)]
const REPARSE_POINT: u32 = 0x400;

// ---------------------------------------------------------------------------------------------
// Walking the dropped paths
// ---------------------------------------------------------------------------------------------

/// What `path` is, without following a link. A reparse point is a link too.
fn kind_of(path: &Path) -> Result<NodeKind, ()> {
    let meta = fs::symlink_metadata(path).map_err(|_| ())?;
    if meta.file_type().is_symlink() || is_reparse_point(&meta) {
        return Ok(NodeKind::Link);
    }
    if meta.is_dir() {
        return Ok(NodeKind::Dir);
    }
    if meta.is_file() {
        return Ok(NodeKind::File { size: meta.len() });
    }
    Ok(NodeKind::Special)
}

#[cfg(windows)]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_meta: &fs::Metadata) -> bool {
    false
}

/// The dropped path's own name, and whether it is usable as text. A name that is not valid text is kept lossy and
/// flagged, so the planner refuses it.
fn root_name(path: &Path) -> (String, bool) {
    match path.file_name().and_then(|name| name.to_str()) {
        Some(name) => (name.to_owned(), true),
        None => (path.display().to_string(), false),
    }
}

/// Walk the dropped paths into a [`Scan`]. Links are recorded and not followed. A folder that cannot be read is
/// recorded as unreadable, and a name that is not text as [`NodeKind::BadName`] (the planner refuses both). The walk
/// stops once the files seen pass `limit`, and the scan says so.
pub fn scan_paths(paths: &[PathBuf], limit: u64) -> Scan {
    let mut scan = Scan::default();
    let mut total: u64 = 0;
    for (root, path) in paths.iter().enumerate() {
        let (name, text_ok) = root_name(path);
        scan.roots.push(name);
        if !text_ok {
            scan.items.push(ScanItem { root, rel: String::new(), kind: NodeKind::BadName });
            continue;
        }
        // Each pending entry: its path below the dropped path (`""` for the path itself), and the path on disk.
        let mut pending: Vec<(String, PathBuf)> = vec![(String::new(), path.clone())];
        while let Some((rel, on_disk)) = pending.pop() {
            let kind = match kind_of(&on_disk) {
                Ok(NodeKind::Dir) => match read_children(&on_disk) {
                    Ok(children) => {
                        // Pushed in reverse, so the first child by name is popped, and so emitted, first.
                        for (child_name, child_path, child_text_ok) in children.into_iter().rev() {
                            let child_rel =
                                if rel.is_empty() { child_name.clone() } else { format!("{rel}/{child_name}") };
                            if child_text_ok {
                                pending.push((child_rel, child_path));
                            } else {
                                scan.items.push(ScanItem { root, rel: child_rel, kind: NodeKind::BadName });
                            }
                        }
                        NodeKind::Dir
                    }
                    Err(_) => NodeKind::Unreadable,
                },
                Ok(NodeKind::File { size }) => {
                    total = total.saturating_add(size);
                    NodeKind::File { size }
                }
                Ok(kind) => kind,
                Err(()) => NodeKind::Unreadable,
            };
            scan.items.push(ScanItem { root, rel, kind });
            if total > limit {
                scan.truncated = true;
                return scan;
            }
        }
    }
    scan
}

/// The entries of a folder, sorted by name, as `(name, path, is_text)`. A name that is not text is returned lossy, with
/// `is_text` false, so the walk records it as refused and does not go into it.
fn read_children(dir: &Path) -> io::Result<Vec<(String, PathBuf, bool)>> {
    let mut children = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let text_ok = file_name.to_str().is_some();
        children.push((file_name.to_string_lossy().into_owned(), entry.path(), text_ok));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(children)
}

/// The host path of `rel` under dropped path `root`. The planner's `rel` uses `/`, which Windows accepts in a path.
fn host_path(paths: &[PathBuf], root: usize, rel: &str) -> PathBuf {
    if rel.is_empty() { paths[root].clone() } else { paths[root].join(rel) }
}

// ---------------------------------------------------------------------------------------------
// The copy
// ---------------------------------------------------------------------------------------------

/// The seconds since 1970, for the archive's entries.
fn now_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Copy the dropped `paths` into the inbox of the engine on `port`. Nothing is copied unless every step before the
/// upload succeeds. Returns the plan, which says what was copied and what was refused.
pub fn copy_into_inbox(port: u16, paths: &[PathBuf]) -> Result<CopyPlan, DropError> {
    if !api::ping(port) {
        return Err(DropError::NotRunning);
    }
    let containers = api::all_containers(port).map_err(DropError::Engine)?;
    if !containers.iter().any(|c| c.names.iter().any(|name| name.trim_start_matches('/') == DOCK_CONTAINER)) {
        return Err(DropError::NoDock);
    }
    let inbox = api::stat_path(port, DOCK_CONTAINER, INBOX_DIR).map_err(DropError::Engine)?;
    if inbox.as_ref().is_some_and(|stat| !stat.is_dir || stat.is_symlink) {
        return Err(DropError::InboxNotFolder);
    }

    let scan = scan_paths(paths, MAX_DROP_BYTES);
    // The planner asks whether each candidate name is taken. A failed engine call is kept and reported after the plan,
    // and counts as taken, so the plan never picks a name it could not check.
    let failure = Mutex::new(None::<String>);
    let plan = drop_copy::plan(&scan, inbox.is_some(), &mut |name| {
        match api::stat_path(port, DOCK_CONTAINER, &format!("{INBOX_DIR}/{name}")) {
            Ok(found) => found.is_some(),
            Err(e) => {
                *failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
                true
            }
        }
    })?;
    if let Some(e) = failure.into_inner().unwrap_or_else(PoisonError::into_inner) {
        return Err(DropError::Engine(e));
    }

    let mut tar = TarBuilder::new();
    tar.set_mtime(now_seconds());
    for dir in &plan.dirs {
        tar.add_dir(&dir.tar_name, COPIED_DIR_MODE).map_err(DropError::Engine)?;
    }
    for file in &plan.files {
        let item = &scan.items[file.item];
        let source = host_path(paths, item.root, &item.rel);
        let data = fs::read(&source).map_err(|e| DropError::Engine(format!("read {}: {e}", source.display())))?;
        tar.add_file(&file.tar_name, COPIED_FILE_MODE, &data).map_err(DropError::Engine)?;
    }
    // The archive is unpacked in `/`, so every name in it is relative to `/`.
    api::put_archive_timeout(port, DOCK_CONTAINER, "/", &tar.finish(), COPY_TIMEOUT).map_err(DropError::Engine)?;
    Ok(plan)
}

// ---------------------------------------------------------------------------------------------
// `myvm docker copy-in <path>...`
// ---------------------------------------------------------------------------------------------

/// The arguments of `copy-in`: the engine's name (`--name`, default the default VM) and the paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyInOpts {
    pub engine: String,
    pub paths: Vec<PathBuf>,
}

/// Parse the arguments after `myvm docker copy-in`. `--name <engine>` may come anywhere; every other argument is a
/// path.
pub fn parse_copy_in_args(args: &[String]) -> Result<CopyInOpts, String> {
    let mut engine = super::DEFAULT_VM_NAME.to_owned();
    let mut paths = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--name" {
            engine = iter.next().ok_or("--name needs an engine name")?.clone();
        } else if arg.starts_with("--") {
            return Err(format!("unknown option '{arg}'"));
        } else {
            paths.push(PathBuf::from(arg));
        }
    }
    if paths.is_empty() {
        return Err(
            "copy-in needs at least one file or folder, for example: myvm docker copy-in ./notes.txt".to_owned(),
        );
    }
    Ok(CopyInOpts { engine, paths })
}

/// `myvm docker copy-in <path>...`: copy files and folders into the engine's inbox. Returns the exit code.
pub fn copy_in_cmd(args: &[String]) -> ExitCode {
    let opts = match parse_copy_in_args(args) {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("docker copy-in: {e}");
            return ExitCode::from(2);
        }
    };
    let result = load_entry(&opts.engine)
        .and_then(|entry| docker_settings(&entry))
        .map_err(DropError::Engine)
        .and_then(|settings| copy_into_inbox(settings.api_port, &opts.paths));
    match result {
        Ok(plan) => {
            print_plan(&plan);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("docker copy-in: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The result of a copy, as the CLI prints it.
fn print_plan(plan: &CopyPlan) {
    let s = plan.summary();
    println!(
        "copied {} item(s) to {INBOX_DIR}: {} file(s), {} folder(s), {} MiB",
        s.items,
        s.files,
        s.folders,
        s.bytes >> 20
    );
    for placed in plan.placed.iter().filter(|p| p.renamed_from.is_some()) {
        println!("  renamed {} to {}", placed.renamed_from.as_deref().unwrap_or(""), placed.name);
    }
    for skipped in &plan.skipped {
        let what = if skipped.rel.is_empty() {
            skipped.root.clone()
        } else {
            format!("{}/{}", skipped.root, skipped.rel)
        };
        println!("  refused {what}: {}", skipped.reason);
    }
}

// ---------------------------------------------------------------------------------------------
// The bridge: drops on the window, copied on a worker thread
// ---------------------------------------------------------------------------------------------

/// The state the window's drop events and the copy threads share.
struct Shared {
    config: PathBuf,
    display: DisplayController,
    locale: Locale,
    batch: Mutex<Batch>,
    /// Held while a copy plans and uploads, so two copies never pick the same free name.
    copy_lock: Mutex<()>,
    /// Goes up with each notice that times out, so an older timer does not clear a newer notice.
    notice_serial: AtomicU64,
}

#[derive(Default)]
struct Batch {
    paths: Vec<PathBuf>,
    last: Option<Instant>,
    /// A collector thread is waiting for this batch.
    collecting: bool,
}

/// Copies the files dropped on the display window into the inbox. It is the window's [`FileDrop`] sink: a drop
/// starts one collector thread, which waits for the drop to settle, then copies everything in one archive. The
/// result is shown in the window title for a few seconds.
pub struct DropBridge {
    shared: Arc<Shared>,
}

impl DropBridge {
    /// Route the window's drops to a new bridge that reads the engine's settings from `config`, the engine's `vm.toml`.
    pub fn start(config: PathBuf, display: DisplayController) -> Self {
        let locale = manager_locale(&config);
        let shared = Arc::new(Shared {
            config,
            display: display.clone(),
            locale,
            batch: Mutex::new(Batch::default()),
            copy_lock: Mutex::new(()),
            notice_serial: AtomicU64::new(0),
        });
        display.set_file_drop(Arc::new(Self { shared: Arc::clone(&shared) }));
        Self { shared }
    }
}

/// The language of the manager, read from `manager.toml` beside the VM folders. English when it cannot be read.
fn manager_locale(config: &Path) -> Locale {
    match config.parent().and_then(Path::parent) {
        Some(vms_dir) => ManagerSettings::load(&manager_settings::settings_path(vms_dir)).locale,
        None => Locale::default(),
    }
}

impl FileDrop for DropBridge {
    fn dropped(&self, path: PathBuf) {
        let start = {
            let mut batch = self.shared.batch.lock().unwrap_or_else(PoisonError::into_inner);
            batch.paths.push(path);
            batch.last = Some(Instant::now());
            !std::mem::replace(&mut batch.collecting, true)
        };
        if start {
            let shared = Arc::clone(&self.shared);
            // Detached: the thread ends after one copy, and the window never waits for it.
            let _ = thread::Builder::new().name("myvm-drop".into()).spawn(move || collect(&shared));
        }
    }

    fn hovered(&self, on: bool) {
        let hint = i18n::drop_hint_text(self.shared.locale).to_owned();
        if on {
            self.shared.display.set_notice(Some(hint));
        } else if self.shared.display.notice().as_deref() == Some(hint.as_str()) {
            self.shared.display.set_notice(None);
        }
    }
}

/// Wait for the drop to settle, then copy it. Runs on its own thread, one per settled drop.
fn collect(shared: &Arc<Shared>) {
    loop {
        thread::sleep(POLL);
        let ready = {
            let mut batch = shared.batch.lock().unwrap_or_else(PoisonError::into_inner);
            match batch.last {
                Some(last) if last.elapsed() >= SETTLE => {
                    batch.collecting = false;
                    Some(std::mem::take(&mut batch.paths))
                }
                _ => None,
            }
        };
        if let Some(paths) = ready {
            copy_batch(shared, &paths);
            return;
        }
    }
}

/// Copy one settled drop and show the result. A notice that is replaced in the meantime is not cleared by this copy.
fn copy_batch(shared: &Arc<Shared>, paths: &[PathBuf]) {
    let locale = shared.locale;
    shared.display.set_notice(Some(i18n::drop_progress_text(locale, paths.len())));
    let result = {
        let _guard = shared.copy_lock.lock().unwrap_or_else(PoisonError::into_inner);
        match VmDefinition::load(&shared.config) {
            Ok(def) => match def.docker {
                Some(docker) => copy_into_inbox(docker.api_port, paths),
                None => Err(DropError::NoDock),
            },
            Err(e) => Err(DropError::Engine(format!("read {}: {e}", shared.config.display()))),
        }
    };
    let text = i18n::drop_result_text(locale, &result);
    log::info!("file drop: {text}");
    let serial = shared.notice_serial.fetch_add(1, Ordering::SeqCst) + 1;
    shared.display.set_notice(Some(text));
    let shared = Arc::clone(shared);
    let _ = thread::Builder::new().name("myvm-drop-notice".into()).spawn(move || {
        thread::sleep(RESULT_TIME);
        if shared.notice_serial.load(Ordering::SeqCst) == serial {
            shared.display.set_notice(None);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_copy_arguments_take_a_name_anywhere_and_need_a_path() {
        let args = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<String>>();
        let opts = parse_copy_in_args(&args(&["a.txt", "--name", "dev", "dir"])).unwrap();
        assert_eq!(opts.engine, "dev");
        assert_eq!(opts.paths, vec![PathBuf::from("a.txt"), PathBuf::from("dir")]);
        assert_eq!(parse_copy_in_args(&args(&["a.txt"])).unwrap().engine, super::super::DEFAULT_VM_NAME);
        assert!(parse_copy_in_args(&args(&["--name", "dev"])).is_err(), "no path");
        assert!(parse_copy_in_args(&args(&["--name"])).is_err(), "--name needs a value");
        assert!(parse_copy_in_args(&args(&["--force", "a"])).is_err(), "unknown option");
    }

    #[test]
    fn a_scan_lists_the_folder_before_what_is_in_it_and_keeps_names_and_sizes() {
        let dir = std::env::temp_dir().join(format!("myvm-inbox-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("b.txt"), b"bbb").unwrap();
        fs::write(dir.join("a.txt"), b"a").unwrap();
        fs::write(dir.join("sub").join("c.txt"), b"cc").unwrap();
        let scan = scan_paths(std::slice::from_ref(&dir), MAX_DROP_BYTES);
        assert_eq!(scan.roots.len(), 1);
        let shape: Vec<(String, NodeKind)> = scan.items.iter().map(|i| (i.rel.clone(), i.kind.clone())).collect();
        assert_eq!(shape[0], (String::new(), NodeKind::Dir));
        assert_eq!(shape[1], ("a.txt".to_owned(), NodeKind::File { size: 1 }));
        assert_eq!(shape[2], ("b.txt".to_owned(), NodeKind::File { size: 3 }));
        assert_eq!(shape[3], ("sub".to_owned(), NodeKind::Dir));
        assert_eq!(shape[4], ("sub/c.txt".to_owned(), NodeKind::File { size: 2 }));
        assert!(!scan.truncated);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_walk_past_the_limit_stops_and_says_so() {
        let dir = std::env::temp_dir().join(format!("myvm-inbox-limit-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("one"), b"12345").unwrap();
        fs::write(dir.join("two"), b"12345").unwrap();
        let scan = scan_paths(std::slice::from_ref(&dir), 7);
        assert!(scan.truncated, "10 bytes pass a limit of 7");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_path_is_unreadable_not_a_crash() {
        let missing = std::env::temp_dir().join("myvm-inbox-does-not-exist-4c");
        let scan = scan_paths(std::slice::from_ref(&missing), MAX_DROP_BYTES);
        assert_eq!(scan.items.len(), 1);
        assert_eq!(scan.items[0].kind, NodeKind::Unreadable);
    }

    #[test]
    fn the_manager_locale_is_english_without_a_manager_file() {
        assert_eq!(manager_locale(Path::new("C:/no/such/home/vms/x/vm.toml")), Locale::EnUs);
    }
}
