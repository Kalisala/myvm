//! Cleaning up the images MyVM leaves behind (doc 3a-2): the planner and the state of the cleanup window. Nothing here
//! does I/O. The window (`dockui::cleanup_window`) reads the engine, shows the plan and runs the removals.
//!
//! MyVM builds a new `myvm/dock`, `myvm/desktop`, `myvm/dock-build` or `myvm/app-<id>` image when its inputs change, and the
//! old one stays. The planner keeps the newest image of each repository, so the next start is quick, and offers the rest.
//! It never offers an image that a container uses (running or stopped), an image with a tag that is not MyVM's, or an
//! untagged image unless the user ticks it in the separate "dangling" group, which is off by default.
//!
//! The rules, all of which must hold for an image to be offered:
//! 1. no container uses it (its id, or one of its tags, is a container's image);
//! 2. every tag is one of ours: the repository is exactly `myvm/dock`, `myvm/desktop` or `myvm/dock-build`, or it starts
//!    with `myvm/app-` and has an id after it;
//! 3. it is not the kept image of any of its repositories: the newest by `created` (every image tied for newest is kept).
//!    For `myvm/dock-build` the kept image is the one tagged `myvm/dock-build:latest`, and when no image has that tag the
//!    newest is kept instead.
//!
//! The newest desktop is always kept by rule 3, so a dock image's base is not offered while its newer dock is kept. An
//! older desktop that a kept dock was built on can still be offered; removing it only untags it when the engine keeps its
//! layers for the dock, and the engine refuses a removal that is not allowed (removals never force).

use std::collections::BTreeSet;

use crate::api::{ContainerSummary, ImageSummary};

/// The dock image's repository (`myvm/dock:<hash>`).
pub const DOCK_REPO: &str = "myvm/dock";
/// The desktop image's repository (`myvm/desktop:<hash>`).
pub const DESKTOP_REPO: &str = "myvm/desktop";
/// The dock build helper's repository.
pub const DOCK_BUILD_REPO: &str = "myvm/dock-build";
/// The one tag of the build helper that is kept.
pub const DOCK_BUILD_LATEST: &str = "myvm/dock-build:latest";
/// The prefix of the GUI app images: one repository per app, `myvm/app-<id>`.
pub const APP_PREFIX: &str = "myvm/app-";

/// How many hex digits of an image id a container's reference may give and still count as that image.
const MIN_SHORT_ID: usize = 12;

/// The repository part of a tag (`myvm/dock:abc` gives `myvm/dock`), or `None` when the text has no tag part. A colon
/// before the last `/` is a registry port, not a tag separator (`localhost:5000/x` has no tag).
pub fn repo_of(tag: &str) -> Option<&str> {
    let colon = tag.rfind(':')?;
    if colon + 1 == tag.len() || tag.rfind('/').is_some_and(|slash| slash > colon) {
        return None;
    }
    Some(&tag[..colon])
}

/// Whether `repo` is one MyVM builds: `myvm/dock`, `myvm/desktop`, `myvm/dock-build`, or `myvm/app-<id>`.
pub fn is_our_repo(repo: &str) -> bool {
    matches!(repo, DOCK_REPO | DESKTOP_REPO | DOCK_BUILD_REPO)
        || repo.strip_prefix(APP_PREFIX).is_some_and(|id| !id.is_empty())
}

/// The id without its `sha256:` algorithm prefix.
fn hex_of(text: &str) -> &str {
    text.strip_prefix("sha256:").unwrap_or(text)
}

/// Whether container `c` runs from `image`: its image reference is one of the image's tags, or its id. A short id counts
/// when it is at least [`MIN_SHORT_ID`] hex digits of the image's id.
pub fn container_uses(c: &ContainerSummary, image: &ImageSummary) -> bool {
    let reference = c.image.as_str();
    if reference.is_empty() {
        return false;
    }
    if image.id == reference || image.tags.iter().any(|tag| tag == reference) {
        return true;
    }
    let short = hex_of(reference);
    short.len() >= MIN_SHORT_ID && hex_of(&image.id).starts_with(short)
}

/// Whether any container, running or stopped, uses `image`.
pub fn is_in_use(image: &ImageSummary, containers: &[ContainerSummary]) -> bool {
    containers.iter().any(|c| container_uses(c, image))
}

/// The repositories of the image's tags when it has tags and every one of them is ours; `None` for an untagged image or
/// one with any other tag.
fn our_repos(image: &ImageSummary) -> Option<Vec<&str>> {
    if image.tags.is_empty() {
        return None;
    }
    image.tags.iter().map(|tag| repo_of(tag).filter(|repo| is_our_repo(repo))).collect()
}

/// The indices of the images kept for `repo`: the newest by `created` (all images tied for newest), except for the build
/// helper, where it is the image tagged [`DOCK_BUILD_LATEST`] when one exists. Only images whose tags are all ours count
/// as candidates for "newest": an image that also carries a foreign tag is never offered, and must not make an older
/// MyVM image look removable either.
fn kept_for(images: &[ImageSummary], repo: &str) -> Vec<usize> {
    let holders: Vec<usize> = (0..images.len())
        .filter(|&i| our_repos(&images[i]).is_some_and(|repos| repos.contains(&repo)))
        .collect();
    if repo == DOCK_BUILD_REPO {
        let latest: Vec<usize> =
            holders.iter().copied().filter(|&i| images[i].tags.iter().any(|tag| tag == DOCK_BUILD_LATEST)).collect();
        if !latest.is_empty() {
            return latest;
        }
    }
    match holders.iter().map(|&i| images[i].created).max() {
        Some(newest) => holders.into_iter().filter(|&i| images[i].created == newest).collect(),
        None => Vec::new(),
    }
}

/// Which group an offered image is in. Dangling images are off by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    /// A MyVM image that is not the kept one of any of its repositories. Selected by default.
    Ours,
    /// An untagged image. Not selected by default.
    Dangling,
}

/// Why an image is offered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// An older build of `repo`, or for the build helper, one that is not `myvm/dock-build:latest`.
    Superseded { repo: String },
    /// An untagged image.
    Dangling,
}

/// One image the cleanup offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub id: String,
    pub tags: Vec<String>,
    pub size: u64,
    pub created: i64,
    pub reason: Reason,
    pub group: Group,
    /// Whether the removal includes it. [`plan_cleanup`] sets it: true for [`Group::Ours`], false for dangling.
    pub selected: bool,
}

impl Candidate {
    /// The name the list shows: the first tag, or the short id of an untagged image.
    pub fn label(&self) -> String {
        match self.tags.first() {
            Some(tag) => tag.clone(),
            None => hex_of(&self.id).chars().take(MIN_SHORT_ID).collect(),
        }
    }

    /// The order the removals run in: the dock (and the build helper) first, since the dock is built on the desktop, then
    /// the apps (built on the desktop too), then the desktop, then dangling layers.
    pub fn removal_rank(&self) -> u8 {
        if self.group == Group::Dangling {
            return 3;
        }
        match self.tags.first().and_then(|tag| repo_of(tag)) {
            Some(DOCK_REPO | DOCK_BUILD_REPO) => 0,
            Some(DESKTOP_REPO) => 2,
            _ => 1,
        }
    }
}

/// The images the cleanup offers, in the order the list shows them: MyVM images first, then dangling ones.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CleanupPlan {
    pub items: Vec<Candidate>,
}

impl CleanupPlan {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// The planner: which images the cleanup offers, given the engine's images and containers. Pure.
pub fn plan_cleanup(images: &[ImageSummary], containers: &[ContainerSummary]) -> CleanupPlan {
    let mut kept = vec![false; images.len()];
    let mut repos: BTreeSet<&str> = [DOCK_REPO, DESKTOP_REPO, DOCK_BUILD_REPO].into_iter().collect();
    for image in images {
        for tag in &image.tags {
            if let Some(repo) = repo_of(tag).filter(|repo| repo.starts_with(APP_PREFIX) && is_our_repo(repo)) {
                repos.insert(repo);
            }
        }
    }
    for repo in repos {
        for i in kept_for(images, repo) {
            kept[i] = true;
        }
    }

    let mut items = Vec::new();
    for (i, image) in images.iter().enumerate() {
        if is_in_use(image, containers) {
            continue;
        }
        if image.tags.is_empty() {
            items.push(candidate(image, Reason::Dangling, Group::Dangling));
            continue;
        }
        let Some(own) = our_repos(image) else { continue };
        if kept[i] {
            continue;
        }
        let repo = own[0].to_owned();
        items.push(candidate(image, Reason::Superseded { repo }, Group::Ours));
    }
    items.sort_by(|a, b| {
        (a.group != Group::Ours, a.removal_rank(), a.label()).cmp(&(b.group != Group::Ours, b.removal_rank(), b.label()))
    });
    CleanupPlan { items }
}

fn candidate(image: &ImageSummary, reason: Reason, group: Group) -> Candidate {
    Candidate {
        id: image.id.clone(),
        tags: image.tags.clone(),
        size: image.size,
        created: image.created,
        reason,
        group,
        selected: group == Group::Ours,
    }
}

/// The image ids the dock and the desktop remove after they start (doc 3a-2): the `myvm/dock` and `myvm/desktop` images that
/// are older than the newest of their repository, used by no container, and carry no tag of any other kind. Pure.
pub fn old_build_tags(images: &[ImageSummary], containers: &[ContainerSummary]) -> Vec<String> {
    plan_cleanup(images, containers)
        .items
        .into_iter()
        .filter(|c| c.group == Group::Ours && c.tags.iter().all(|t| matches!(repo_of(t), Some(DOCK_REPO | DESKTOP_REPO))))
        .map(|c| c.id)
        .collect()
}

/// What a failed removal means. The engine refuses an image a container uses, and the window says so for that row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveFailure {
    /// A container (running or stopped) uses the image, so the engine kept it.
    InUse,
    /// Any other engine error, with the engine's text.
    Engine(String),
}

/// Read an engine error from a removal. A conflict (HTTP 409, or the engine's "conflict" or "being used" wording) is
/// [`RemoveFailure::InUse`]; anything else keeps its text.
pub fn classify_remove_error(message: &str) -> RemoveFailure {
    let lower = message.to_ascii_lowercase();
    let in_use = ["conflict", "409", "being used", "must be forced", "is using"].iter().any(|word| lower.contains(word));
    if in_use { RemoveFailure::InUse } else { RemoveFailure::Engine(message.to_owned()) }
}

/// Where a row is in the removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowStatus {
    Waiting,
    Removing,
    Removed,
    Failed(RemoveFailure),
}

/// The window's phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    /// The engine is read.
    Loading,
    /// The engine could not be read, with the reason.
    LoadFailed(String),
    /// The list is shown, and rows can be ticked.
    Ready,
    /// The user asked to remove the selected rows and has not yet confirmed.
    Confirming,
    /// The removals run, one row at a time.
    Removing,
    /// Every selected row has an outcome.
    Finished,
}

/// One row of the window: the candidate (with its selection) and where its removal is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub item: Candidate,
    pub status: RowStatus,
}

/// The totals after a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Summary {
    pub removed: usize,
    pub failed: usize,
    /// The size of the removed images. An upper bound: layers shared with kept images stay on disk.
    pub freed: u64,
}

/// The window's state: the phase, the rows, and what is still to remove. Pure; the window calls its methods and runs the
/// engine calls itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupState {
    phase: Phase,
    rows: Vec<Row>,
}

impl Default for CleanupState {
    fn default() -> Self {
        Self::loading()
    }
}

impl CleanupState {
    /// The state before the engine has been read.
    pub fn loading() -> Self {
        Self { phase: Phase::Loading, rows: Vec::new() }
    }

    /// Take the planned rows. Only from [`Phase::Loading`]; the rows start selected as the plan says.
    pub fn set_plan(&mut self, plan: CleanupPlan) {
        if self.phase == Phase::Loading {
            self.rows = plan.items.into_iter().map(|item| Row { item, status: RowStatus::Waiting }).collect();
            self.phase = Phase::Ready;
        }
    }

    /// The engine could not be read. Only from [`Phase::Loading`].
    pub fn set_load_failed(&mut self, reason: String) {
        if self.phase == Phase::Loading {
            self.phase = Phase::LoadFailed(reason);
        }
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// Tick or untick row `index`. Only in [`Phase::Ready`]; a row that is not there is ignored.
    pub fn toggle(&mut self, index: usize) -> bool {
        if self.phase != Phase::Ready {
            return false;
        }
        match self.rows.get_mut(index) {
            Some(row) => {
                row.item.selected = !row.item.selected;
                true
            }
            None => false,
        }
    }

    /// How many rows are ticked.
    pub fn selected_count(&self) -> usize {
        self.rows.iter().filter(|row| row.item.selected).count()
    }

    /// The size of the ticked rows, which is what the removal may free.
    pub fn selected_size(&self) -> u64 {
        self.rows.iter().filter(|row| row.item.selected).map(|row| row.item.size).sum()
    }

    /// Whether the Remove button may be pressed: some row is ticked and nothing runs.
    pub fn can_remove(&self) -> bool {
        self.phase == Phase::Ready && self.selected_count() > 0
    }

    /// Move to the confirm step. Returns false when [`can_remove`](Self::can_remove) is false.
    pub fn ask_remove(&mut self) -> bool {
        if self.can_remove() {
            self.phase = Phase::Confirming;
            true
        } else {
            false
        }
    }

    /// Back from the confirm step to the list.
    pub fn back(&mut self) -> bool {
        if self.phase == Phase::Confirming {
            self.phase = Phase::Ready;
            true
        } else {
            false
        }
    }

    /// Confirmed: start the removals. Returns the ids of the ticked rows in removal order, and marks them waiting. Only from
    /// [`Phase::Confirming`].
    pub fn start_removal(&mut self) -> Option<Vec<String>> {
        if self.phase != Phase::Confirming {
            return None;
        }
        self.phase = Phase::Removing;
        let mut order: Vec<usize> = (0..self.rows.len()).filter(|&i| self.rows[i].item.selected).collect();
        order.sort_by_key(|&i| self.rows[i].item.removal_rank());
        let mut ids = Vec::with_capacity(order.len());
        for i in order {
            self.rows[i].status = RowStatus::Waiting;
            ids.push(self.rows[i].item.id.clone());
        }
        Some(ids)
    }

    /// The removal of image `id` has started.
    pub fn mark_started(&mut self, id: &str) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.item.id == id) {
            row.status = RowStatus::Removing;
        }
    }

    /// The removal of image `id` has an outcome: removed, or failed with the engine's error.
    pub fn mark_finished(&mut self, id: &str, outcome: Result<(), String>) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.item.id == id) {
            row.status = match outcome {
                Ok(()) => RowStatus::Removed,
                Err(message) => RowStatus::Failed(classify_remove_error(&message)),
            };
        }
    }

    /// The run ended. Rows that have no outcome yet (the worker stopped) are failed with `reason`.
    pub fn finish(&mut self, reason: Option<&str>) {
        if self.phase != Phase::Removing {
            return;
        }
        for row in &mut self.rows {
            if matches!(row.status, RowStatus::Waiting | RowStatus::Removing) && row.item.selected {
                row.status = RowStatus::Failed(RemoveFailure::Engine(
                    reason.unwrap_or("the removal did not finish").to_owned(),
                ));
            }
        }
        self.phase = Phase::Finished;
    }

    /// Whether a removal is running, so the window must stay open.
    pub fn is_busy(&self) -> bool {
        self.phase == Phase::Removing
    }

    /// The totals of the rows that were removed or failed.
    pub fn summary(&self) -> Summary {
        let mut summary = Summary::default();
        for row in &self.rows {
            match row.status {
                RowStatus::Removed => {
                    summary.removed += 1;
                    summary.freed += row.item.size;
                }
                RowStatus::Failed(_) => summary.failed += 1,
                RowStatus::Waiting | RowStatus::Removing => {}
            }
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    const DOCK_OLD: &str = "myvm/dock:old1";
    const DOCK_NEW: &str = "myvm/dock:new2";

    fn image(id: &str, tags: &[&str], size: u64, created: i64) -> ImageSummary {
        ImageSummary { id: id.to_owned(), tags: tags.iter().map(|t| (*t).to_owned()).collect(), size, created }
    }

    fn container(image: &str) -> ContainerSummary {
        ContainerSummary {
            id: "c".to_owned(),
            names: vec!["/c".to_owned()],
            image: image.to_owned(),
            state: "exited".to_owned(),
            status: "Exited (0) 1 hour ago".to_owned(),
            ports: Vec::new(),
            labels: BTreeMap::new(),
            mounts: Vec::new(),
        }
    }

    fn ids(items: &[Candidate]) -> Vec<&str> {
        items.iter().map(|c| c.id.as_str()).collect()
    }

    #[test]
    fn repo_of_splits_the_tag_and_refuses_registry_ports_and_empty_tags() {
        assert_eq!(repo_of("myvm/dock:abc"), Some("myvm/dock"));
        assert_eq!(repo_of("localhost:5000/myvm/dock:abc"), Some("localhost:5000/myvm/dock"));
        assert_eq!(repo_of("localhost:5000/myvm/dock"), None);
        assert_eq!(repo_of("myvm/dock:"), None);
        assert_eq!(repo_of("myvm/dock"), None);
    }

    #[test]
    fn only_the_four_kinds_of_our_repositories_are_ours() {
        for repo in ["myvm/dock", "myvm/desktop", "myvm/dock-build", "myvm/app-firefox", "myvm/app-a-b"] {
            assert!(is_our_repo(repo), "{repo}");
        }
        for repo in ["myvm/app-", "myvm/dock2", "myvm/dock/x", "nginx", "alpine", "user/myvm/dock", "myvm/desktop-old"] {
            assert!(!is_our_repo(repo), "{repo}");
        }
    }

    #[test]
    fn a_container_uses_an_image_by_tag_full_id_or_a_long_enough_short_id() {
        let img = image("sha256:0123456789abcdef0123", &["myvm/dock:h"], 1, 1);
        assert!(container_uses(&container("myvm/dock:h"), &img));
        assert!(container_uses(&container("sha256:0123456789abcdef0123"), &img));
        assert!(container_uses(&container("0123456789ab"), &img), "a 12-digit short id");
        assert!(container_uses(&container("sha256:0123456789ab"), &img));
        assert!(!container_uses(&container("0123"), &img), "too short to be an id");
        assert!(!container_uses(&container("myvm/dock:other"), &img));
        assert!(!container_uses(&container(""), &img));
    }

    #[test]
    fn the_newest_of_each_repository_is_kept_and_the_older_offered() {
        let images = [
            image("sha256:old", &[DOCK_OLD], 750, 100),
            image("sha256:new", &[DOCK_NEW], 750, 200),
            image("sha256:desk-old", &["myvm/desktop:d1"], 900, 50),
            image("sha256:desk-new", &["myvm/desktop:d2"], 900, 80),
        ];
        let plan = plan_cleanup(&images, &[]);
        assert_eq!(ids(&plan.items), vec!["sha256:old", "sha256:desk-old"], "dock before desktop");
        assert!(plan.items.iter().all(|c| c.selected && c.group == Group::Ours));
        assert_eq!(plan.items[0].reason, Reason::Superseded { repo: DOCK_REPO.to_owned() });
    }

    #[test]
    fn images_tied_for_newest_are_all_kept() {
        let images = [image("sha256:a", &[DOCK_OLD], 1, 100), image("sha256:b", &[DOCK_NEW], 1, 100)];
        assert!(plan_cleanup(&images, &[]).is_empty());
    }

    #[test]
    fn an_image_in_use_by_a_stopped_or_running_container_is_never_offered() {
        let images = [image("sha256:old", &[DOCK_OLD], 1, 100), image("sha256:new", &[DOCK_NEW], 1, 200)];
        assert!(plan_cleanup(&images, &[container(DOCK_OLD)]).is_empty());
        assert!(plan_cleanup(&images, &[container("sha256:old")]).is_empty());
    }

    #[test]
    fn a_container_on_the_newest_image_does_not_change_the_rest() {
        let images = [image("sha256:old", &[DOCK_OLD], 1, 100), image("sha256:new", &[DOCK_NEW], 1, 200)];
        let plan = plan_cleanup(&images, &[container(DOCK_NEW)]);
        assert_eq!(ids(&plan.items), vec!["sha256:old"]);
    }

    #[test]
    fn images_with_any_foreign_tag_are_never_offered_even_when_older() {
        let images = [
            image("sha256:user", &["nginx:alpine", "myvm/dock:mine"], 1, 1),
            image("sha256:new", &[DOCK_NEW], 1, 200),
            image("sha256:nginx", &["nginx:old"], 1, 1),
        ];
        assert!(plan_cleanup(&images, &[]).is_empty());
    }

    #[test]
    fn a_newer_image_with_a_foreign_tag_does_not_make_the_older_ones_removable() {
        // The newest image of `myvm/dock` that is all ours is the old one, so it is kept. The newer mixed image is
        // never offered, and it does not count as the newest either.
        let images = [
            image("sha256:old", &[DOCK_OLD], 1, 100),
            image("sha256:newer-mixed", &["myvm/dock:x", "nginx:alpine"], 1, 300),
        ];
        assert!(plan_cleanup(&images, &[]).is_empty());
        let with_a_newer_ours = [images[0].clone(), image("sha256:new", &[DOCK_NEW], 1, 200)];
        assert_eq!(ids(&plan_cleanup(&with_a_newer_ours, &[]).items), vec!["sha256:old"]);
    }

    #[test]
    fn the_build_helper_keeps_only_its_latest_tag() {
        let images = [
            image("sha256:latest", &["myvm/dock-build:latest"], 1, 10),
            image("sha256:tagged", &["myvm/dock-build:abc"], 1, 99),
            image("sha256:tagged-older", &["myvm/dock-build:def"], 1, 5),
        ];
        let plan = plan_cleanup(&images, &[]);
        assert_eq!(ids(&plan.items), vec!["sha256:tagged", "sha256:tagged-older"]);
        assert_eq!(plan.items[0].reason, Reason::Superseded { repo: DOCK_BUILD_REPO.to_owned() });
    }

    #[test]
    fn without_a_latest_tag_the_build_helper_keeps_its_newest() {
        let images = [image("sha256:a", &["myvm/dock-build:x"], 1, 10), image("sha256:b", &["myvm/dock-build:y"], 1, 20)];
        assert_eq!(ids(&plan_cleanup(&images, &[]).items), vec!["sha256:a"]);
    }

    #[test]
    fn each_app_is_its_own_repository_with_its_own_newest() {
        let images = [
            image("sha256:f1", &["myvm/app-firefox:1"], 1, 10),
            image("sha256:f2", &["myvm/app-firefox:2"], 1, 20),
            image("sha256:t1", &["myvm/app-tool:1"], 1, 5),
        ];
        assert_eq!(ids(&plan_cleanup(&images, &[]).items), vec!["sha256:f1"]);
    }

    #[test]
    fn an_app_repository_name_with_nothing_after_the_prefix_is_not_ours() {
        let images = [image("sha256:x", &["myvm/app-:1"], 1, 1), image("sha256:y", &["myvm/app-:2"], 1, 2)];
        assert!(plan_cleanup(&images, &[]).is_empty());
    }

    #[test]
    fn untagged_images_form_a_dangling_group_off_by_default() {
        let images = [
            image("sha256:dangle", &[], 300, 10),
            image("sha256:dangle-used", &[], 300, 10),
            image("sha256:new", &[DOCK_NEW], 1, 200),
        ];
        let plan = plan_cleanup(&images, &[container("sha256:dangle-used")]);
        assert_eq!(ids(&plan.items), vec!["sha256:dangle"]);
        let dangling = &plan.items[0];
        assert_eq!(dangling.group, Group::Dangling);
        assert_eq!(dangling.reason, Reason::Dangling);
        assert!(!dangling.selected);
        assert_eq!(dangling.label(), "dangle", "the short id, without its algorithm prefix");
    }

    #[test]
    fn dangling_images_come_after_the_ours_in_the_list() {
        let images = [
            image("sha256:d", &[], 1, 1),
            image("sha256:o", &[DOCK_OLD], 1, 1),
            image("sha256:n", &[DOCK_NEW], 1, 2),
        ];
        let plan = plan_cleanup(&images, &[]);
        assert_eq!(ids(&plan.items), vec!["sha256:o", "sha256:d"]);
    }

    #[test]
    fn the_label_is_the_first_tag() {
        let c = plan_cleanup(&[image("sha256:o", &["myvm/dock:a", "myvm/dock:b"], 1, 1), image("sha256:n", &[DOCK_NEW], 1, 2)], &[])
            .items
            .remove(0);
        assert_eq!(c.label(), "myvm/dock:a");
    }

    #[test]
    fn old_build_tags_picks_only_superseded_dock_and_desktop_images() {
        let images = [
            image("sha256:dock-old", &[DOCK_OLD], 1, 100),
            image("sha256:dock-new", &[DOCK_NEW], 1, 200),
            image("sha256:desk-old", &["myvm/desktop:d1"], 1, 50),
            image("sha256:desk-new", &["myvm/desktop:d2"], 1, 80),
            image("sha256:app-old", &["myvm/app-x:1"], 1, 1),
            image("sha256:app-new", &["myvm/app-x:2"], 1, 2),
            image("sha256:build-old", &["myvm/dock-build:old"], 1, 1),
            image("sha256:build-latest", &["myvm/dock-build:latest"], 1, 2),
            image("sha256:dangle", &[], 1, 1),
            image("sha256:mixed-old", &["myvm/dock:m", "nginx:x"], 1, 1),
        ];
        assert_eq!(old_build_tags(&images, &[]), vec!["sha256:dock-old", "sha256:desk-old"]);
    }

    #[test]
    fn old_build_tags_skips_an_image_a_container_uses() {
        let images = [image("sha256:dock-old", &[DOCK_OLD], 1, 100), image("sha256:dock-new", &[DOCK_NEW], 1, 200)];
        assert!(old_build_tags(&images, &[container(DOCK_OLD)]).is_empty());
        assert_eq!(old_build_tags(&images, &[]), vec!["sha256:dock-old".to_owned()]);
    }

    #[test]
    fn an_in_use_error_is_recognised_and_other_errors_keep_their_text() {
        assert_eq!(
            classify_remove_error("Docker said: conflict: unable to delete abc (must be forced) - image is being used by stopped container d"),
            RemoveFailure::InUse
        );
        assert_eq!(classify_remove_error("Docker answered HTTP 409"), RemoveFailure::InUse);
        assert_eq!(
            classify_remove_error("Docker said: container x is using its referenced image y"),
            RemoveFailure::InUse
        );
        assert_eq!(
            classify_remove_error("Docker said: No such image: abc"),
            RemoveFailure::Engine("Docker said: No such image: abc".to_owned())
        );
    }

    fn ready_state() -> CleanupState {
        let images = [
            image("sha256:dock-old", &[DOCK_OLD], 100, 100),
            image("sha256:dock-new", &[DOCK_NEW], 1, 200),
            image("sha256:desk-old", &["myvm/desktop:d1"], 200, 50),
            image("sha256:desk-new", &["myvm/desktop:d2"], 1, 80),
            image("sha256:dangle", &[], 400, 1),
        ];
        let mut state = CleanupState::loading();
        state.set_plan(plan_cleanup(&images, &[]));
        state
    }

    #[test]
    fn the_state_starts_ready_with_the_planned_selection() {
        let state = ready_state();
        assert_eq!(state.phase(), &Phase::Ready);
        assert_eq!(state.rows().len(), 3);
        assert_eq!(state.selected_count(), 2, "dangling is off");
        assert_eq!(state.selected_size(), 300);
        assert!(state.can_remove());
    }

    #[test]
    fn toggling_changes_the_selection_only_while_ready() {
        let mut state = ready_state();
        assert!(state.toggle(0));
        assert_eq!(state.selected_count(), 1);
        assert!(!state.toggle(99), "a row that is not there");
        assert!(state.toggle(2), "the dangling row can be ticked");
        assert_eq!(state.selected_count(), 2);
        state.ask_remove();
        assert!(!state.toggle(0), "no changes during the confirm step");
    }

    #[test]
    fn nothing_selected_means_no_remove() {
        let mut state = ready_state();
        state.toggle(0);
        state.toggle(1);
        assert!(!state.can_remove());
        assert!(!state.ask_remove());
    }

    #[test]
    fn confirm_then_back_returns_to_the_list() {
        let mut state = ready_state();
        assert!(state.ask_remove());
        assert_eq!(state.phase(), &Phase::Confirming);
        assert!(state.back());
        assert_eq!(state.phase(), &Phase::Ready);
        assert!(!state.back());
    }

    #[test]
    fn the_removals_run_dock_before_desktop_and_dangling_last() {
        let mut state = ready_state();
        state.toggle(2);
        state.ask_remove();
        let order = state.start_removal().expect("a run starts");
        assert_eq!(order, vec!["sha256:dock-old".to_owned(), "sha256:desk-old".to_owned(), "sha256:dangle".to_owned()]);
        assert!(state.is_busy());
    }

    #[test]
    fn a_run_keeps_going_after_one_row_fails_and_totals_the_outcomes() {
        let mut state = ready_state();
        state.ask_remove();
        let order = state.start_removal().expect("a run starts");
        assert_eq!(order, vec!["sha256:dock-old".to_owned(), "sha256:desk-old".to_owned()]);
        state.mark_started("sha256:dock-old");
        state.mark_finished("sha256:dock-old", Err("Docker said: conflict: image is being used".into()));
        state.mark_started("sha256:desk-old");
        state.mark_finished("sha256:desk-old", Ok(()));
        state.finish(None);
        assert_eq!(state.phase(), &Phase::Finished);
        assert!(!state.is_busy());
        assert_eq!(state.summary(), Summary { removed: 1, failed: 1, freed: 200 });
        assert_eq!(state.rows()[0].status, RowStatus::Failed(RemoveFailure::InUse));
        assert_eq!(state.rows()[2].status, RowStatus::Waiting, "an unticked row is not touched");
    }

    #[test]
    fn a_worker_that_stops_fails_the_rows_without_an_outcome() {
        let mut state = ready_state();
        state.ask_remove();
        state.start_removal();
        state.mark_finished("sha256:dock-old", Ok(()));
        state.finish(Some("the background task stopped unexpectedly"));
        assert_eq!(
            state.rows()[1].status,
            RowStatus::Failed(RemoveFailure::Engine("the background task stopped unexpectedly".to_owned()))
        );
        assert_eq!(state.summary().removed, 1);
    }

    #[test]
    fn a_second_start_or_a_start_without_confirm_does_nothing() {
        let mut state = ready_state();
        assert_eq!(state.start_removal(), None, "not confirmed");
        state.ask_remove();
        assert!(state.start_removal().is_some());
        assert_eq!(state.start_removal(), None, "already running");
        assert!(!state.ask_remove());
    }

    #[test]
    fn a_failed_load_is_kept_and_a_late_plan_is_ignored() {
        let mut state = CleanupState::loading();
        state.set_load_failed("no engine".into());
        assert_eq!(state.phase(), &Phase::LoadFailed("no engine".into()));
        state.set_plan(CleanupPlan::default());
        assert_eq!(state.phase(), &Phase::LoadFailed("no engine".into()));
    }

    #[test]
    fn an_empty_plan_is_ready_with_nothing_to_remove() {
        let mut state = CleanupState::loading();
        state.set_plan(CleanupPlan::default());
        assert_eq!(state.phase(), &Phase::Ready);
        assert!(!state.can_remove());
        assert_eq!(state.summary(), Summary::default());
    }
}
