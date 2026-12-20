# Phase 3a-2 results: unused-image cleanup

Phase 3a-2 of `docker-desktop.md`, built on `docker-desktop` at `6c5a902`. It adds a safe way to remove the images MyVM
leaves behind, an automatic removal of the superseded dock and desktop images after a start, and one fix to the dock's
repaint rule.

Nothing here was run live: no VM, no engine, no container, and no `myvm docker ...` command was run. Every check is a
unit or render test. The live items are listed in section 8.

`docs/docker-desktop.md` was not edited.

## 1. The problem

Each rebuild of the dock (`myvm/dock:<hash>`, about 750 MB), the desktop (`myvm/desktop:<hash>`), the dock build helper
(`myvm/dock-build`) and a GUI app (`myvm/app-<id>:<hash>`) leaves the previous image behind. Nothing removed them.

## 2. The planner (`crates/dockerkit/src/image_cleanup.rs`, pure, no I/O)

`plan_cleanup(images, containers) -> CleanupPlan` returns the images that are offered. An image is offered only when all
of these hold:

1. **No container uses it.** A container uses an image when its image reference is one of the image's tags, or the full
   image id, or a short id of at least 12 hex digits. Running and stopped containers both count (`container_uses`,
   `is_in_use`).
2. **Every tag is ours.** The repository is exactly `myvm/dock`, `myvm/desktop` or `myvm/dock-build`, or it starts with
   `myvm/app-` and has an id after it (`repo_of`, `is_our_repo`). An image with any other tag, such as `nginx:alpine`, is
   never offered, even when it also carries an old `myvm/dock` tag.
3. **It is not the kept image of any of its repositories.** The kept image of a repository is the newest by `created`,
   among the images whose tags are all ours. Every image tied for newest is kept. For `myvm/dock-build` the kept image is
   the one tagged `myvm/dock-build:latest`. An image with a foreign tag is never offered, and it does not count as the
   newest either (`kept_for`).

**Rule 4 (base of a kept image).** A `myvm/dock` image is built on a desktop image. The planner keeps the newest desktop by
rule 3, and so a dock's base is not offered while the newest desktop exists. The planner does not read image history, so
an older desktop that an older dock was built on can be offered. Removing a tag from such an image leaves its layers for
the dock that uses them, and the engine refuses a removal that is not allowed (see 3).

**Untagged images** are a separate group, `Group::Dangling`, with `selected` false. They are offered only when no
container uses them. They come after the MyVM images in the list.

Each `Candidate` has `id`, `tags`, `size`, `created`, `reason` (`Superseded { repo }` or `Dangling`), `group` and
`selected`. `Candidate::label()` is the first tag, or the short id for an untagged image. `removal_rank()` orders the
removals: the dock and the build helper first (the dock is built on the desktop), then the apps, then the desktop, then
dangling layers.

**`old_build_tags(images, containers) -> Vec<String>`** is the pure helper for the automatic removal (section 4). It is the
planner's `myvm/dock` and `myvm/desktop` candidates that have no tag of another kind. The name follows the brief; the
result is image ids.

### The state (same file, also pure)

`CleanupState` holds the phase (`Loading`, `LoadFailed`, `Ready`, `Confirming`, `Removing`, `Finished`) and one `Row` per
candidate with its `RowStatus` (`Waiting`, `Removing`, `Removed`, `Failed(RemoveFailure)`). The methods are the window's
rules:

- `toggle` only works in `Ready`, so the selection cannot change during the confirm step or a run.
- `ask_remove` needs at least one selected row. `back` returns from the confirm step.
- `start_removal` returns the selected ids in removal order and marks them `Waiting`. It only works from `Confirming`, so a
  second press during a run does nothing.
- `mark_finished` with an error classifies it with `classify_remove_error`: a conflict (HTTP 409, or the engine's
  "conflict" or "being used" wording) is `InUse`; anything else keeps the engine's text.
- `finish` fails the rows that have no outcome when the worker stops, so the window never shows a row as still waiting.
- `summary()` counts removed and failed rows. `freed` is the sum of the removed sizes. That sum is an upper bound, since
  layers shared with kept images stay on disk.

## 3. The removal: never forced

`api::remove_image(port, id, false)` is used for every removal. The window never forces. The engine refuses an image that
a container uses (running or stopped), and that row shows "A container uses this image, so the engine kept it." The run
goes on with the next row. The planner also never offers an image in use, so the refusal is a second check, not the first.

Removals are by id, one at a time, on a background thread (`cleanup_window::spawn_remove`). Each row is marked `Removing`
when it starts and gets its outcome when it ends.

## 4. Automatic removal after a start (`apps/myvm/src/docker/prune.rs`)

`prune_old_builds(port, progress)` reads the images and the containers, then removes the ids that `old_build_tags` names.
It logs one line per removal (`removed the old image <tag>`) through `DockerProgress::Log`. Any error, from the reads or a
removal, is ignored.

- `ensure_dock_with` (`apps/myvm/src/docker/dock.rs`) calls it at the end of a successful start, after the dock container
  is created and started. A current dock that is left alone does not call it, since nothing new was started.
- `ensure_desktop` (`apps/myvm/src/docker/desktop.rs`) calls it after the desktop is ready, but only when this call built
  the image or created the container (`replaced`). An unchanged start makes no extra engine calls.

## 5. The window (`crates/dockui/src/cleanup_window.rs`)

- A "Clean up…" button in the Images section header, next to "Build image…", enabled while the engine runs. It opens
  `AppsRequest::OpenImageCleanup`, which `AppsUi::dispatch` handles (at most one window; raised when it is open).
- The window reads the images and the containers on a `Task`, then shows the plan. Each row has a checkbox, the image, its
  size (`size_mib`, the Images section's formatter), its age (`i18n::relative_age`), why it is offered and its status.
  Untagged layers are in their own group under a heading and note, with their boxes off.
- The footer says how many are selected and up to how much they may free. "Remove selected…" moves to the confirm step.
- The confirm step is amber. It names the count and the size, and says that the images are removed from the engine and
  that MyVM can rebuild them, which takes a few minutes each time. "Back" returns to the list.
- While the run goes, the window shows a spinner and the status of each row. The Close button and Esc are disabled while a
  run is in progress, so the window stays open until it finishes. Esc closes the window otherwise.
- After a run that removed an image, `AppsUi::tick` clears the Images list so the next open of the section reads it again.
- All text is in `dockui::i18n`: `CleanupLabel` (with `ALL` for the completeness test), `cleanup_selected_text`,
  `cleanup_confirm_title`, `cleanup_load_failed_text`, `cleanup_reason_text`, `cleanup_failure_text`,
  `cleanup_row_status_text` and `cleanup_summary_text`, in en-US and zh-TW.

## 6. The dock's repaint rule (`apps/myvm-dock/src/logic.rs`, `dockerkit::ui_state::status_without_uptime`)

The dock published a new snapshot whenever a container's `Status` changed, and a young container's `Up N seconds` changes
every second, so the dock repainted every poll. `changed` now compares the snapshots with the uptime taken out of each
status: `Up 12 seconds` is `Up`, and `Up 3 minutes (healthy)` is `Up (healthy)`, so the health still counts.
Only the change check is affected. When something else changes, the snapshot published is the fresh one, so the displayed
uptime is current from then on. Between real changes the list keeps the text it had.

Not changed: an `Exited (0) 5 seconds ago` status still changes each second for a short time after a container stops.
The brief named only `Up`, so only `Up` is handled.

## 7. Tests

- `cargo clippy --workspace --all-targets -- -D warnings`: clean (no errors, no warnings).
- `cargo test --workspace --no-fail-fast` (the clean run): **1461 passed, 0 failed, 9 ignored**. Per crate: `dockerkit` 662,
  `dockui` 108, `myvm-dock` 25. The 9 ignored tests carry `#[ignore]` in the source and were not run.
- New tests, by what they check:
  - `image_cleanup` (29, pure): the repository and tag parsing, which repositories are ours, the container checks by tag,
    full id and short id, the newest-per-repository rule with ties, the build helper's `latest` rule and its fallback,
    one newest per app, untagged images in their own group and off by default, the list order, a foreign tag keeping an
    image out, `old_build_tags` (dock and desktop only, not in use, no foreign tags), the in-use and other error texts,
    and the state: the planned selection, toggles only while ready, the confirm step and back, the removal order (dock,
    desktop, dangling), a run that goes on past a failed row, a worker that stops, a second start that does nothing.
  - `ui_state::status_without_uptime` (1): the uptime is taken out, the health is kept, the other texts are unchanged.
  - `apps/myvm-dock/src/logic.rs` (3): a status that only gains uptime is not a change; a health or state change is one
    and publishes the fresh text; a real change publishes the new uptime.
  - `i18n` (4): every cleanup label has a zh-TW text that differs from the en-US one; every reason and failure has both;
    the sentences carry their counts and names in both locales; every row status has both.
  - `cleanup_window` (4): the read flag; the window renders every phase (loading, load failed, empty, ready, confirm,
    running, finished with a failure) in both locales and both themes.
- Existing tests: the dock and desktop start tests still pass with the prune call in place. The fake engine answers the
  prune's list call with 404, so the prune does nothing there. The prune's own wrapper (`prune.rs`) has no test; its
  decision is in `old_build_tags`, which is tested.
- **Two dockerkit tests failed in the first full run**: `api::tests::client_reads_ping_version_and_containers_from_a_fake_engine`
  and `run::tests::wait_for_port_rejects_a_forward_that_closes_at_once`. Both are TCP timing tests, the machine was loaded by
  other sessions' builds at the time, and the code they test is unchanged by this slice. Each passes alone, and both pass in
  the clean run above.
- **One test of this slice failed in the first run** (`cleanup_window`'s render test): its expected failure count was wrong
  (three rows fail when a run ends with two ticked rows never started, not one). The test now expects the three, and the
  code was right.
- `rustfmt` is not installed on this machine, so no formatting pass was run.

## 8. Not verified live (needs a live check on the dev host)

- The "Clean up…" button, the window and its layout on a real screen, in both themes and both languages.
- A removal against the real engine: the in-use refusal text, a stopped container that uses an image, and the order.
- The automatic removal after a dock or desktop start: the log lines, and that a running container's image is never
  removed.
- Whether the engine keeps the layers of an older desktop that a kept dock was built on, when that desktop is removed
  (section 2, rule 4).
- The dock's repaint count: that a young container no longer repaints the dock every two seconds.

## 9. Deviations and decisions

- **`myvm/dock-build` without a `latest` tag.** The brief says to keep the one tag `latest`. When no image has that tag,
  the planner keeps the newest image of the repository instead, so there is always one kept. Documented in
  `kept_for`.
- **Mixed-tag images do not count for "newest".** An image with a foreign tag is never offered. It also does not count as
  the newest of a repository, so the older MyVM image of that repository is kept. Counting it would make the older MyVM
  images removable because of an image the planner never offers, which is the less conservative choice.
- **Desktop variants share one repository.** The desktop image's tag depends on the input choice (IME on or off), but the
  repository is the same. The automatic removal keeps only the newest desktop of either variant. Switching the input
  choice back therefore costs a desktop rebuild (a few minutes). The brief asked for this rule, so it is kept; the cost is
  noted here.
- **Sizes.** `size_mib` (the Images section's formatter) is used for every size, so a 2 GB total reads "2048 MB". The
  existing formatters have no GB tier; adding one was not asked for.
- **Dangling layers are not checked for children.** The engine decides whether an untagged parent of another image can
  go. A refused one is reported on its row.
- **No `docker` command or container was touched.** The gate is `cargo clippy` and `cargo test` only.
