//! Planning a copy of host files into the engine's inbox (`/srv/myvm/inbox`, phase 4c, part 1). Pure: it decides
//! what is copied, under which names, and what is refused. It touches no file and no engine.
//!
//! The host side (`apps/myvm/src/docker/drop.rs`) walks the dropped paths into a [`Scan`], asks [`plan`] what to copy,
//! builds the tar archive from the plan and sends it to the dock, which binds `/srv/myvm` from the engine. A file that
//! is already in the inbox is never overwritten: the copy gets the first free `name (2).ext`, `name (3).ext`, ...
//!
//! Refused, and reported in the plan: symbolic links, reparse points (junctions, cloud placeholders), special files,
//! entries that cannot be read, names that are not one plain path component, and paths too long for a tar header.
//! A folder that is refused takes everything under it with it. A drop larger than [`MAX_DROP_BYTES`] is refused as a
//! whole, with nothing copied.

use std::collections::HashSet;
use std::fmt;

/// The inbox in the engine. The dock binds the engine's `/srv/myvm` folder at the same path.
pub const INBOX_DIR: &str = "/srv/myvm/inbox";
/// The inbox as an archive entry name. The archive endpoint unpacks relative to `/`, so the names carry no leading `/`.
const INBOX_TAR_DIR: &str = "srv/myvm/inbox";
/// Most bytes of file data one drop may copy: 512 MiB, counted over the files that are copied.
pub const MAX_DROP_BYTES: u64 = 512 << 20;
/// Longest archive path (USTAR name plus prefix).
pub const TAR_PATH_MAX: usize = 255;
/// Longest single component of an archive path (the USTAR name field).
pub const TAR_NAME_MAX: usize = 100;
/// Permission bits of a copied file. The host has no Unix modes, so every file is `rw-r--r--`.
pub const COPIED_FILE_MODE: u32 = 0o644;
/// Permission bits of a copied folder, and of the inbox when the copy creates it.
pub const COPIED_DIR_MODE: u32 = 0o755;
/// How many names a copy tries for one item before it gives up (`name (2)` to `name (1000)`).
const NAME_TRIES: usize = 1000;

/// What the host found at one path of a drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeKind {
    /// A regular file of this size in bytes.
    File { size: u64 },
    /// A folder whose entries are the items that follow it.
    Dir,
    /// A symbolic link, junction or other reparse point. Never followed.
    Link,
    /// Anything that is neither a file, a folder nor a link (a pipe, a socket, a device).
    Special,
    /// A folder or file the host could not read.
    Unreadable,
    /// A name that is not one plain component: not valid text, `.`, `..`, or with `/`, `\` or NUL in it.
    BadName,
}

/// One entry under a dropped path. `rel` is `""` for the dropped path itself and `/`-separated below it otherwise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanItem {
    /// Index into [`Scan::roots`]: which dropped path this entry belongs to.
    pub root: usize,
    pub rel: String,
    pub kind: NodeKind,
}

/// What the host found under the dropped paths, in an order where every folder comes before what is in it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scan {
    /// The file name of each dropped path, in the order they were dropped.
    pub roots: Vec<String>,
    pub items: Vec<ScanItem>,
    /// The walk stopped early because the files already passed [`MAX_DROP_BYTES`].
    pub truncated: bool,
}

/// Why an entry is not copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    Link,
    Special,
    Unreadable,
    BadName,
    /// The archive path would be longer than a tar header holds.
    TooLong,
    /// No free name was found for the item in the inbox.
    NoFreeName,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Link => "it is a link or a reparse point, which is never followed",
            Self::Special => "it is not a file or a folder",
            Self::Unreadable => "it could not be read",
            Self::BadName => "its name is not a plain file name",
            Self::TooLong => "its path is too long for the copy",
            Self::NoFreeName => "no free name was left in the inbox",
        };
        f.write_str(text)
    }
}

/// An entry that is not copied, and why. Entries under a refused folder are not listed one by one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// The file name of the dropped path the entry belongs to.
    pub root: String,
    /// The entry's path below the dropped path, or `""` for the dropped path itself.
    pub rel: String,
    pub reason: SkipReason,
}

/// A folder to create in the engine: the inbox itself (`item` is `None`) or a dropped folder (`item` indexes the scan).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedDir {
    pub item: Option<usize>,
    pub tar_name: String,
}

/// A file to copy: `item` indexes the scan, so the host knows which path to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    pub item: usize,
    pub tar_name: String,
    pub size: u64,
}

/// A dropped path that is copied, under `name` in the inbox. `renamed_from` is the name it was dropped with, when a
/// file already had that name in the inbox or an earlier item of the same drop did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    pub root: usize,
    pub name: String,
    pub renamed_from: Option<String>,
}

/// What a drop will do, in an order the archive can be unpacked in.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CopyPlan {
    pub dirs: Vec<PlannedDir>,
    pub files: Vec<PlannedFile>,
    pub placed: Vec<Placed>,
    pub skipped: Vec<Skipped>,
    /// Bytes of file data in [`CopyPlan::files`].
    pub bytes: u64,
}

/// The counts a result line shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Summary {
    /// Dropped paths copied (a file or a folder counts once).
    pub items: usize,
    pub files: usize,
    /// Folders copied below the dropped paths (the inbox does not count).
    pub folders: usize,
    pub bytes: u64,
    /// Dropped paths that got a new name.
    pub renamed: usize,
    /// Entries refused, not counting the ones under a refused folder.
    pub skipped: usize,
}

/// Why a drop, or a step of it, did not happen. The text is English; the window localizes each variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropError {
    /// The engine does not answer.
    NotRunning,
    /// The dock is not there, so nothing binds `/srv/myvm`. Turning the Docker desktop on creates it.
    NoDock,
    /// `/srv/myvm/inbox` exists but is not a folder.
    InboxNotFolder,
    /// Every dropped item was refused: nothing to copy.
    NothingToCopy,
    /// The files are more than `limit` bytes in all. Nothing is copied.
    TooLarge { limit: u64 },
    /// The engine or a file step failed, with its message.
    Engine(String),
}

impl fmt::Display for DropError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("the engine is not running, so nothing was copied"),
            Self::NoDock => f.write_str(
                "the Docker desktop is not set up in this engine, so there is no inbox \
                 (turn it on with `myvm docker desktop enable`)",
            ),
            Self::InboxNotFolder => f.write_str("/srv/myvm/inbox exists and is not a folder"),
            Self::NothingToCopy => f.write_str("nothing could be copied: every dropped item was refused"),
            Self::TooLarge { limit } => write!(
                f,
                "the dropped files are more than {} MiB in all, the limit for one drop; nothing was copied",
                limit >> 20
            ),
            Self::Engine(text) => write!(f, "the copy failed: {text}"),
        }
    }
}

impl CopyPlan {
    /// The counts for a result line.
    pub fn summary(&self) -> Summary {
        Summary {
            items: self.placed.len(),
            files: self.files.len(),
            folders: self.dirs.iter().filter(|dir| dir.item.is_some()).count(),
            bytes: self.bytes,
            renamed: self.placed.iter().filter(|placed| placed.renamed_from.is_some()).count(),
            skipped: self.skipped.len(),
        }
    }
}

/// Is `name` one plain path component that can be a file name in the inbox?
pub fn valid_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= TAR_NAME_MAX
        && !name.contains(['/', '\\', '\0'])
}

/// The name a candidate gets at attempt `n`: `name` for the first, then `stem (n).ext`. A name with an extension keeps
/// it at the end; a name that starts with a dot and has no other dot (`.env`) gets the suffix at its end.
pub fn numbered_name(name: &str, n: usize) -> String {
    if n <= 1 {
        return name.to_owned();
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{} ({n}){}", &name[..dot], &name[dot..]),
        _ => format!("{name} ({n})"),
    }
}

/// Plan the copy of `scan` into the inbox. `inbox_exists` says whether the inbox folder is already there, and
/// `exists(name)` says whether `/srv/myvm/inbox/<name>` is taken. A name is free when `exists` says no and no
/// earlier item of this drop took it.
pub fn plan(scan: &Scan, inbox_exists: bool, exists: &mut dyn FnMut(&str) -> bool) -> Result<CopyPlan, DropError> {
    if scan.truncated {
        return Err(DropError::TooLarge { limit: MAX_DROP_BYTES });
    }
    let mut out = CopyPlan::default();
    // The dest name of each dropped path, once it is placed.
    let mut dest: Vec<Option<String>> = vec![None; scan.roots.len()];
    let mut taken: HashSet<String> = HashSet::new();
    // Folders refused, and everything under a refused item: `(root, rel)`, with `""` for the dropped path itself.
    let mut refused: HashSet<(usize, String)> = HashSet::new();
    // The files that are accepted, to check the size limit before anything is placed.
    let mut accepted_bytes: u64 = 0;
    let mut dirs = Vec::new();
    let mut files = Vec::new();

    for (index, item) in scan.items.iter().enumerate() {
        let root_name = scan.roots.get(item.root).cloned().unwrap_or_default();
        let parent = parent_rel(&item.rel);
        if refused.contains(&(item.root, parent.to_owned())) {
            if matches!(item.kind, NodeKind::Dir) {
                refused.insert((item.root, item.rel.clone()));
            }
            continue;
        }
        let refuse = |out: &mut CopyPlan, refused: &mut HashSet<(usize, String)>, reason: SkipReason| {
            out.skipped.push(Skipped { root: root_name.clone(), rel: item.rel.clone(), reason });
            refused.insert((item.root, item.rel.clone()));
        };
        let reason = match &item.kind {
            NodeKind::Link => Some(SkipReason::Link),
            NodeKind::Special => Some(SkipReason::Special),
            NodeKind::Unreadable => Some(SkipReason::Unreadable),
            NodeKind::BadName => Some(SkipReason::BadName),
            NodeKind::File { .. } | NodeKind::Dir => None,
        };
        if let Some(reason) = reason {
            refuse(&mut out, &mut refused, reason);
            continue;
        }

        if item.rel.is_empty() {
            // A dropped path: it takes a free name in the inbox, or is refused.
            if !valid_component(&root_name) {
                refuse(&mut out, &mut refused, SkipReason::BadName);
                continue;
            }
            match free_name(&root_name, exists, &taken) {
                Ok(name) => {
                    taken.insert(name.clone());
                    dest[item.root] = Some(name);
                }
                Err(reason) => {
                    refuse(&mut out, &mut refused, reason);
                    continue;
                }
            }
        }
        let Some(dest_name) = dest[item.root].clone() else {
            // Its dropped path was refused, so nothing under it is copied.
            refused.insert((item.root, item.rel.clone()));
            continue;
        };
        let tar_name = if item.rel.is_empty() {
            format!("{INBOX_TAR_DIR}/{dest_name}")
        } else {
            format!("{INBOX_TAR_DIR}/{dest_name}/{}", item.rel)
        };
        // The dropped path's own name was checked above; the components below it are checked here.
        let components_ok = item.rel.is_empty() || item.rel.split('/').all(valid_component);
        if !components_ok || tar_name.len() > TAR_PATH_MAX {
            refuse(&mut out, &mut refused, if components_ok { SkipReason::TooLong } else { SkipReason::BadName });
            continue;
        }
        match &item.kind {
            NodeKind::Dir => dirs.push(PlannedDir { item: Some(index), tar_name }),
            NodeKind::File { size } => {
                accepted_bytes = accepted_bytes.saturating_add(*size);
                files.push(PlannedFile { item: index, tar_name, size: *size });
            }
            _ => unreachable!("every other kind was refused above"),
        }
    }

    // A dropped path's own placement is recorded once, with its rename, in the order the drop named them.
    for (root, name) in dest.iter().enumerate() {
        if let Some(name) = name {
            let original = scan.roots[root].clone();
            out.placed.push(Placed {
                root,
                name: name.clone(),
                renamed_from: (*name != original).then_some(original),
            });
        }
    }
    if accepted_bytes > MAX_DROP_BYTES {
        return Err(DropError::TooLarge { limit: MAX_DROP_BYTES });
    }
    if out.placed.is_empty() {
        return Err(DropError::NothingToCopy);
    }
    if !inbox_exists {
        out.dirs.push(PlannedDir { item: None, tar_name: INBOX_TAR_DIR.to_owned() });
    }
    out.dirs.extend(dirs);
    out.files = files;
    out.bytes = accepted_bytes;
    Ok(out)
}

/// The parent of a `rel` path: `""` for a path directly under the dropped path, and for the dropped path itself.
fn parent_rel(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(index) => &rel[..index],
        None => "",
    }
}

/// The first free name for `name`: `name` itself, then `name (2)`, ... Refused when no free name fits the tar header or
/// [`NAME_TRIES`] names are taken.
fn free_name(name: &str, exists: &mut dyn FnMut(&str) -> bool, taken: &HashSet<String>) -> Result<String, SkipReason> {
    for n in 1..=NAME_TRIES {
        let candidate = numbered_name(name, n);
        if candidate.len() > TAR_NAME_MAX {
            return Err(SkipReason::TooLong);
        }
        if !taken.contains(&candidate) && !exists(&candidate) {
            return Ok(candidate);
        }
    }
    Err(SkipReason::NoFreeName)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(root: usize, rel: &str, kind: NodeKind) -> ScanItem {
        ScanItem { root, rel: rel.to_owned(), kind }
    }

    fn scan(roots: &[&str], items: Vec<ScanItem>) -> Scan {
        Scan { roots: roots.iter().map(|r| (*r).to_owned()).collect(), items, truncated: false }
    }

    /// A taken-name set: the names listed are in the inbox already.
    fn inbox<'a>(names: &'a [&'a str]) -> impl FnMut(&str) -> bool + 'a {
        move |candidate| names.contains(&candidate)
    }

    fn file(size: u64) -> NodeKind {
        NodeKind::File { size }
    }

    #[test]
    fn files_and_a_folder_are_placed_under_the_inbox_with_their_own_names() {
        let s = scan(
            &["notes.txt", "photos"],
            vec![
                item(0, "", file(5)),
                item(1, "", NodeKind::Dir),
                item(1, "a.jpg", file(100)),
                item(1, "sub", NodeKind::Dir),
                item(1, "sub/b.jpg", file(7)),
            ],
        );
        let plan = plan(&s, true, &mut inbox(&[])).unwrap();
        assert_eq!(plan.placed.len(), 2);
        assert_eq!(plan.placed[0].name, "notes.txt");
        assert_eq!(plan.placed[0].renamed_from, None);
        assert_eq!(plan.bytes, 112);
        let files: Vec<&str> = plan.files.iter().map(|f| f.tar_name.as_str()).collect();
        assert_eq!(
            files,
            ["srv/myvm/inbox/notes.txt", "srv/myvm/inbox/photos/a.jpg", "srv/myvm/inbox/photos/sub/b.jpg"]
        );
        let dirs: Vec<&str> = plan.dirs.iter().map(|d| d.tar_name.as_str()).collect();
        assert_eq!(dirs, ["srv/myvm/inbox/photos", "srv/myvm/inbox/photos/sub"], "the inbox exists, so it is not made");
        let summary = plan.summary();
        assert_eq!(summary, Summary { items: 2, files: 3, folders: 2, bytes: 112, renamed: 0, skipped: 0 });
    }

    #[test]
    fn a_missing_inbox_is_created_first() {
        let s = scan(&["a.txt"], vec![item(0, "", file(1))]);
        let plan = plan(&s, false, &mut inbox(&[])).unwrap();
        assert_eq!(plan.dirs[0], PlannedDir { item: None, tar_name: "srv/myvm/inbox".to_owned() });
        assert_eq!(plan.summary().folders, 0, "the inbox is not one of the dropped folders");
    }

    #[test]
    fn a_name_already_in_the_inbox_gets_the_first_free_number_before_the_extension() {
        let s = scan(&["photo.jpg"], vec![item(0, "", file(1))]);
        let one_taken = plan(&s, true, &mut inbox(&["photo.jpg"])).unwrap();
        assert_eq!(one_taken.placed[0].name, "photo (2).jpg");
        assert_eq!(one_taken.placed[0].renamed_from.as_deref(), Some("photo.jpg"));
        let two_taken = plan(&s, true, &mut inbox(&["photo.jpg", "photo (2).jpg"])).unwrap();
        assert_eq!(two_taken.placed[0].name, "photo (3).jpg");
        assert_eq!(two_taken.summary().renamed, 1);
        assert_eq!(two_taken.files[0].tar_name, "srv/myvm/inbox/photo (3).jpg");
    }

    #[test]
    fn names_without_an_extension_and_dotfiles_get_the_suffix_at_the_end() {
        assert_eq!(numbered_name("notes", 2), "notes (2)");
        assert_eq!(numbered_name(".env", 2), ".env (2)", "a leading dot is not an extension");
        assert_eq!(numbered_name("archive.tar.gz", 2), "archive.tar (2).gz");
        assert_eq!(numbered_name("notes", 1), "notes", "the first attempt keeps the name");
    }

    #[test]
    fn two_dropped_paths_with_one_name_do_not_collide_with_each_other() {
        let s = scan(&["a.txt", "a.txt"], vec![item(0, "", file(1)), item(1, "", file(2))]);
        let plan = plan(&s, true, &mut inbox(&[])).unwrap();
        let names: Vec<&str> = plan.placed.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["a.txt", "a (2).txt"]);
        assert_eq!(plan.placed[1].renamed_from.as_deref(), Some("a.txt"));
    }

    #[test]
    fn links_special_files_and_unreadable_entries_are_refused_and_their_siblings_copied() {
        let s = scan(
            &["tree", "pipe", "link.txt"],
            vec![
                item(0, "", NodeKind::Dir),
                item(0, "good.txt", file(3)),
                item(0, "shortcut", NodeKind::Link),
                item(0, "locked", NodeKind::Unreadable),
                item(1, "", NodeKind::Special),
                item(2, "", NodeKind::Link),
            ],
        );
        let plan = plan(&s, true, &mut inbox(&[])).unwrap();
        assert_eq!(plan.placed.iter().map(|p| p.root).collect::<Vec<_>>(), [0]);
        assert_eq!(plan.files.len(), 1);
        let reasons: Vec<(&str, &str, SkipReason)> =
            plan.skipped.iter().map(|s| (s.root.as_str(), s.rel.as_str(), s.reason)).collect();
        assert_eq!(
            reasons,
            [
                ("tree", "shortcut", SkipReason::Link),
                ("tree", "locked", SkipReason::Unreadable),
                ("pipe", "", SkipReason::Special),
                ("link.txt", "", SkipReason::Link),
            ]
        );
        assert_eq!(plan.summary().skipped, 4);
    }

    #[test]
    fn a_refused_folder_takes_everything_under_it_without_a_line_each() {
        let s = scan(
            &["tree"],
            vec![
                item(0, "", NodeKind::Dir),
                item(0, "junction", NodeKind::Link),
                item(0, "junction/inside.txt", file(9)),
                item(0, "junction/deeper", NodeKind::Dir),
                item(0, "junction/deeper/x", file(9)),
                item(0, "after.txt", file(1)),
            ],
        );
        let plan = plan(&s, true, &mut inbox(&[])).unwrap();
        assert_eq!(plan.skipped.len(), 1, "one line for the link, none for what is under it");
        assert_eq!(plan.files.len(), 1, "only after.txt is copied");
        assert_eq!(plan.files[0].tar_name, "srv/myvm/inbox/tree/after.txt");
        assert_eq!(plan.bytes, 1);
    }

    #[test]
    fn a_refused_dropped_path_copies_nothing_under_it_and_all_refused_is_nothing_to_copy() {
        let s = scan(&["link"], vec![item(0, "", NodeKind::Link), item(0, "x", file(1))]);
        assert_eq!(plan(&s, true, &mut inbox(&[])), Err(DropError::NothingToCopy));
        let only_dirs = scan(&["d"], vec![item(0, "", NodeKind::Dir)]);
        assert!(plan(&only_dirs, true, &mut inbox(&[])).is_ok(), "an empty folder is copied, it is not nothing");
    }

    #[test]
    fn names_that_are_not_one_plain_component_are_refused() {
        for bad in ["..", ".", "", "a\\b", "a/b", "nul\0byte"] {
            assert!(!valid_component(bad), "{bad:?}");
        }
        assert!(valid_component(".hidden"));
        assert!(valid_component("two words.txt"));
        let s = scan(&["..", "fine.txt"], vec![item(0, "", file(1)), item(1, "", file(2))]);
        let plan = plan(&s, true, &mut inbox(&[])).unwrap();
        assert_eq!(plan.skipped[0].reason, SkipReason::BadName);
        assert_eq!(plan.placed.len(), 1);
        assert_eq!(plan.placed[0].name, "fine.txt");
    }

    #[test]
    fn a_name_longer_than_a_tar_component_is_refused_and_a_long_path_too() {
        let long = "n".repeat(TAR_NAME_MAX + 1);
        let s = scan(&[long.as_str()], vec![item(0, "", file(1))]);
        assert_eq!(plan(&s, true, &mut inbox(&[])), Err(DropError::NothingToCopy));
        let exact = "n".repeat(TAR_NAME_MAX);
        let ok = scan(&[exact.as_str()], vec![item(0, "", file(1))]);
        assert!(plan(&ok, true, &mut inbox(&[])).is_ok(), "exactly the limit is accepted");

        // A deep path: the folder is copied, and the file under it is too long for one archive path.
        let deep: String = (0..12).map(|_| "d".repeat(20)).collect::<Vec<_>>().join("/");
        let s = scan(
            &["tree"],
            vec![item(0, "", NodeKind::Dir), item(0, &deep, file(1)), item(0, "short.txt", file(2))],
        );
        let plan = plan(&s, true, &mut inbox(&[])).unwrap();
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!(plan.skipped[0].reason, SkipReason::TooLong);
        assert_eq!(plan.files.len(), 1);
        assert!(plan.files.iter().all(|f| f.tar_name.len() <= TAR_PATH_MAX));
    }

    #[test]
    fn every_archive_name_is_relative_and_inside_the_inbox() {
        let s = scan(
            &["x", "y"],
            vec![item(0, "", NodeKind::Dir), item(0, "a", file(1)), item(1, "", file(1))],
        );
        let plan = plan(&s, false, &mut inbox(&[])).unwrap();
        let names: Vec<&str> = plan
            .dirs
            .iter()
            .map(|d| d.tar_name.as_str())
            .chain(plan.files.iter().map(|f| f.tar_name.as_str()))
            .collect();
        for name in names {
            assert!(name.starts_with("srv/myvm/inbox"), "{name}");
            assert!(!name.starts_with('/'), "{name}");
            assert!(name.split('/').all(|part| part != ".."), "{name}");
        }
    }

    #[test]
    fn a_drop_over_the_limit_is_refused_as_a_whole_and_one_at_the_limit_is_not() {
        let at_limit = scan(&["big.bin"], vec![item(0, "", file(MAX_DROP_BYTES))]);
        assert!(plan(&at_limit, true, &mut inbox(&[])).is_ok());
        let over = scan(
            &["a.bin", "b.bin"],
            vec![item(0, "", file(MAX_DROP_BYTES)), item(1, "", file(1))],
        );
        assert_eq!(plan(&over, true, &mut inbox(&[])), Err(DropError::TooLarge { limit: MAX_DROP_BYTES }));
        // A refused link does not count toward the size.
        let with_link = scan(
            &["big.bin", "link"],
            vec![item(0, "", file(MAX_DROP_BYTES)), item(1, "", NodeKind::Link)],
        );
        assert!(plan(&with_link, true, &mut inbox(&[])).is_ok());
    }

    #[test]
    fn a_scan_the_walk_cut_short_is_too_large() {
        let mut s = scan(&["x"], vec![item(0, "", file(1))]);
        s.truncated = true;
        assert_eq!(plan(&s, true, &mut inbox(&[])), Err(DropError::TooLarge { limit: MAX_DROP_BYTES }));
    }

    #[test]
    fn the_error_texts_say_what_happened() {
        assert!(DropError::TooLarge { limit: MAX_DROP_BYTES }.to_string().contains("512 MiB"));
        assert!(DropError::NoDock.to_string().contains("desktop enable"));
        assert!(DropError::NotRunning.to_string().contains("not running"));
    }
}
