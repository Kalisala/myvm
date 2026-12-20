# Phase 4c results: files dropped on the window, and a Desktop popover in the dock

Date: 2026-12-20. Branch `t3/e9718855`, from `371a74c` (the `docker-desktop` line). The plan is section 3.8 and the
Phase 4 notes of `docs/docker-desktop.md`; the agent is `docs/phase4a-results.md`, the clipboard is
`docs/phase4b-results.md`.

This phase has two parts:

1. **Drop files on the display window.** Files and folders dropped on the VM's window are copied into the engine's
   inbox, `/srv/myvm/inbox`. The dock binds `/srv/myvm` from the engine, so the user finds them in the dock's Files
   window. `myvm docker copy-in <path>...` does the same copy from the command line.
2. **A Desktop popover in the dock.** A button beside Settings lists the windows open on the desktop and shows a small
   picture of it. Both are read from the desktop agent, only while the popover is open.

**Nothing here was run live.** No engine VM, container or `myvm docker ...` command was started or run. The checks are
unit tests, clippy and the workspace test run. The live checks are in section 7. (The workspace test run includes
`crates/hv/tests/whpx_smoke.rs`, which boots an eight-byte guest in a bare WHPX partition. It does not start the
engine, and it is part of the gate. It passed.)

## 1. Gates

- `cargo clippy --workspace --all-targets -- -D warnings`: clean (exit 0), on the final tree.
- `cargo test --workspace --no-fail-fast`: 41 test binaries, **1538 passed, 0 failed, 9 ignored**. The ignored tests are
  the existing live tests (`#[ignore]`) and were not run.
- `rustfmt` is not installed for this toolchain, so the code was not formatted by it. New lines were kept to 120
  columns except a few long string literals in `dockui::i18n` and in the tests.

## 2. Part 1: drop and copy into the inbox

### 2.1 The rules: `crates/dockerkit/src/drop_copy.rs` (new, pure, 14 tests)

The planner decides what is copied, under which names, and what is refused. It reads no file and makes no engine call.

- **Input** is a `Scan`: the dropped paths' names, and one `ScanItem` per entry (`File { size }`, `Dir`, `Link`,
  `Special`, `Unreadable`, `BadName`), with `rel` as `/`-separated path under the dropped path (`""` for the path itself).
  Folders come before their contents. `truncated` says the walk stopped early.
- **Output** is a `CopyPlan`: directories and files to create (tar entry names), the dropped paths placed (with the name
  they got), the skipped entries with a reason, and the byte total. `CopyPlan::summary()` gives the counts for the result
  line.
- **Names**: every tar name starts with `srv/myvm/inbox/`. It is relative (never a leading `/`) and holds no `..`. Each
  component must be one plain name: not empty, not `.` or `..`, no `/`, `\` or NUL, at most 100 bytes. A whole path is
  at most 255 bytes (USTAR name plus prefix). A longer path is skipped with `TooLong`.
- **Collisions**: a dropped path whose name is taken in the inbox, or by an earlier item of the same drop, gets the first
  free `name (2).ext`, `name (3).ext`, ... The suffix goes before the last extension; a dotfile such as `.env` gets it at
  the end. After 1000 tries the item is refused (`NoFreeName`). Collisions are checked against the live inbox with a
  `stat` per candidate, so nothing is overwritten.
- **Refused**: symbolic links, junctions and other reparse points (this includes cloud-placeholder files, see section 5),
  special files, entries that cannot be read, and names that are not plain text. A refused folder takes everything
  under it with it, and only one line is reported for it. If every dropped item is refused, the drop is
  `NothingToCopy`.
- **Size**: `MAX_DROP_BYTES` is 512 MiB, counted over the files that are copied. A drop over the limit (or a walk that
  stopped at it) is refused as a whole, with `TooLarge`, and nothing is copied. Refused links do not count.
- **Errors** (`DropError`) have English `Display` text for the CLI. The window localizes each variant (section 2.6).

Tests: a plain drop with a folder, a missing inbox that is created first, collision numbering (one and two taken, a
collision within one drop), names with and without extensions, two dropped paths with one name, refused links and
special files with their siblings copied, a refused folder that takes its contents, all-refused as nothing to copy,
invalid names, the component and path length limits (exactly the limit accepted), archive names relative and inside the
inbox, the size limit (exactly the limit accepted, one byte over refused, a refused link not counted), a truncated
scan, and the error texts.

### 2.2 The I/O: `apps/myvm/src/docker/inbox.rs` (new)

- **`scan_paths(paths, limit)`** walks the dropped paths with `symlink_metadata`, so no link is followed. On Windows a
  reparse point (attribute `0x400`) is a link. The walk uses an explicit stack, and it lists each folder before its
  contents, names sorted, so the planner sees parents first. It stops once the files passed the limit.
- **`copy_into_inbox(port, paths)`** runs in this order, and stops at the first failure before anything is uploaded:
  1. `api::ping` (else `NotRunning`);
  2. the dock container must exist in the engine's container list (else `NoDock`, which says to turn the desktop on);
  3. `/srv/myvm/inbox` is `stat`ed: it must be a folder, not a symlink (else `InboxNotFolder`);
  4. the walk, then the plan, whose `exists` callback is a `stat` per candidate name. A failed `stat` counts as taken
     and is reported after the plan, so the plan never picks a name it could not check;
  5. a tar archive: the directories, then each file's bytes read from disk, with mode `0644` (folders `0755`), sent as
     one `PUT /containers/<dock>/archive?path=/` with the 600-second timeout of the new
     `api::put_archive_timeout`.
- **The copy goes through the dock.** Only the dock container binds the engine's `/srv/myvm` (`dock_spec`), so this is
  the only container that can put files there. Turning the Docker desktop off removes the dock, so the window then says
  the desktop is off.

### 2.3 The window: `crates/frontend` (`window.rs`, `lib.rs`)

- `pub trait FileDrop` with `dropped(PathBuf)` and `hovered(bool)` (default no-op). It is installed with
  `DisplayController::set_file_drop`. Without a sink, drops are ignored.
- `WindowEvent::DroppedFile` calls `dropped`, and `HoveredFile` / `HoveredFileCancelled` call `hovered(true)` /
  `hovered(false)`. Each runs on the event loop's thread, and each returns at once.
- `DisplayController::set_notice(Option<String>)` and `notice()` hold one line that the window title shows after the key
  hint (` [Click to grab keyboard | F12: HUD] — <notice>`). A notice change wakes the loop, and the title is set again on
  the next reconcile. The frontend holds no text of its own, so the words are the app's (in English and zh-TW).
- Test: a notice is kept until cleared, and drops reach the sink.

### 2.4 The bridge: `DropBridge` in `inbox.rs`

- It is the window's `FileDrop` sink. Each `dropped` pushes the path onto a batch and starts one collector thread
  (`myvm-drop`) when none is waiting. The collector wakes every 100 ms and copies the batch once no file has arrived for
  300 ms, because Windows reports a multi-file drop as one event per file.
- The copy runs on that thread, never on the window's thread. A `copy_lock` serializes copies, so two copies never pick
  the same free name.
- `hovered(true)` shows the hint line; `hovered(false)` clears it only if it is still the hint.
- Each copy shows a progress line, then its result for 6 seconds. A serial number stops an older timer from clearing a
  newer line.
- The engine's port comes from the engine's `vm.toml`, read when the copy starts (`[docker] api_port`). The language is
  read once at boot from `manager.toml` (two folders above the VM folder, as the manager finds it).
- Boot: `myvm boot --gui` gets a new flag, `--docker-config <vm.toml>` (`boot.rs`), which `build_boot_args` passes
  whenever the engine has a `[docker]` table (`ipc.rs`). `boot_gui` starts the bridge beside the clipboard bridge.

### 2.5 The CLI: `myvm docker copy-in <path>... [--name <engine>]`

It runs the same `copy_into_inbox`, and prints the counts, each renamed item (`renamed a.txt to a (2).txt`) and each
refused entry with its reason. It needs no window. It is in `docker.rs` (dispatch and usage text). Its argument parser
is tested (`--name` anywhere, a path is required, unknown options refused).

### 2.6 Strings: `crates/dockui/src/i18n.rs`

`drop_hint_text`, `drop_progress_text`, `drop_result_text` (counts, renames, refusals), `drop_error_text` (one sentence per
`DropError`), in en-US and zh-TW. Tested: every drop error differs between the two languages, the result carries its
counts, renames and refusals in both, and the progress and hint read in both.

## 3. Part 2: the Desktop popover in the dock

### 3.1 The state: `crates/dockerkit/src/desktop_view_state.rs` (new, pure, 10 tests)

`DesktopView` holds the popover's state: whether it is open, whether a read is running, when the last one started, the
window list, the PNG picture with a version number, and the one error sentence to show.

- `read_due(now)`: true only while the popover is open, no read is running, and the last read started at least 3 s
  ago (or never). Closing the popover stops the reads, and reopening reads at once when the last one is old.
- `finish_read(Reading)`: a failed window list empties the list. A failed picture clears the picture. The error shown
  is the window call's first, then the picture's.
- `ViewError` is the sentence a failure maps to: `NotRunning`, `Unauthorized`, `Disabled`, `Timeout`, `Other`. It maps
  from `AgentError`, and only `NotRunning` and `Unauthorized` say the token must be read again (`forgets_token`).
- `REFRESH` is 3 s and `THUMBNAIL_WIDTH` is 320 px.

### 3.2 The reads: `apps/myvm-dock/src/desktop_read.rs` (new, 2 tests)

- `spawn_read` runs one read on a thread (`myvm-dock-desktop`). The result goes back on a channel that the app polls,
  and the thread wakes the window with `request_repaint`. Only one read runs at a time, because `read_due` checks
  `is_fetching`.
- `read()` gets the token, then calls `AgentClient::windows()` and `AgentClient::screenshot_scaled(Some(320))`, with
  `AgentClient` from `dockerkit::agent` (the same std-only client the host uses).
- **The token comes from the engine, not from the file** (deviation 1). It is kept between reads until a call says it
  is wrong.

### 3.3 The app: `apps/myvm-dock/src/app.rs`

- The Desktop button sits left of Settings, and it is drawn only when `config.agent_port` is not 0.
- `poll_desktop` takes the finished read, starts the next one when `read_due`, and asks for a repaint every 3 s while
  the popover is open. Nothing runs while the agent is off.
- `logic::Config` gains `agent_port` from `MYVM_AGENT_PORT` (absent or blank means 0: off). `main.rs` reads the variable.

### 3.4 The container: `apps/myvm/src/docker/dock.rs`

- `dock_spec(image, agent_port)` adds `MYVM_AGENT_PORT=<port>` to the dock's environment, only when the agent is on.
  `agent_env_entry` is the one place that builds it.
- `dock_spec_mismatch(inspect, agent_port)` now also compares the dock's `Config.Env`: a dock with another agent port, or
  with no port while the agent is on, is recreated; a dock that has the variable while the agent is off is recreated.
  This is the "update the spec mismatch check" part of the brief. The one-time effect is that the dock restarts once on
  the first desktop start after the upgrade.
- `ensure_dock(port, ime, agent_port, progress)` takes the port. Its five callers (`docker.rs`, `docker_panel.rs`) pass
  `settings.agent_port`.
- The desktop image is **not** rebuilt, so its tag does not change.

### 3.5 The popover: `crates/dockui/src/desktop_popover.rs` (new, 5 tests)

- `show(ui, l, &mut DesktopView, &mut Picture)` draws the button and the popover below it. It sets `view.set_open` from the
  popup's state, so the reads follow the popover.
- The list shows each window's title and app id. An empty desktop says so. A loaded state with no windows and no error
  says "No windows are open."; before the first read, "Reading the desktop…".
- The picture is decoded when `thumbnail_version` changes, into an egui texture, and drawn at 320 px wide. A picture
  that does not decode shows a sentence instead.
- A failure shows its one sentence in amber.
- `decode_png` accepts 8-bit RGB and RGBA only; other PNGs are refused, and the popover says the picture could not be
  read.
- **The `png` crate.** It is added as a direct dependency of `dockui` (`png = "0.18"`), at the version already in
  `Cargo.lock` through `image` (`eframe` and `arboard`). This is the only `Cargo.lock` change: one `png 0.18.1` line
  under `dockui`. No new crate was downloaded.

### 3.6 Strings

`DockLabel` gains `DesktopButton`, `DesktopWindows`, `DesktopNoWindows`, `DesktopLoading`, `DesktopPicture`,
`DesktopPictureBad`, `DesktopRefreshHint`; and `desktop_error_text(l, ViewError)` gives the five error sentences. All are
in en-US and zh-TW. The existing completeness test covers the labels (`DockLabel::ALL`), and a new test covers the error
sentences (one sentence each, differing between languages).

## 4. Tests

| Where | New tests | What they cover |
|---|---|---|
| `dockerkit::drop_copy` | 14 | the planner rules in section 2.1 |
| `dockerkit::desktop_view_state` | 10 | when a read is due, the error mapping, the state after each reading |
| `apps/myvm` `docker::inbox` | 5 | `copy-in` arguments, the walk's order and sizes, the truncation, a missing path, the manager locale |
| `apps/myvm` `docker::dock` | 1 | the agent port in the spec, and the mismatch rules (old dock recreated, agent off) |
| `apps/myvm` `ipc` | +1 assertion | `--docker-config` is passed when there is a `[docker]` table |
| `apps/myvm` `boot` | 1 | `--docker-config` parses and is optional |
| `apps/myvm-dock` `logic` | 1 | `MYVM_AGENT_PORT` absent is off, numbers parse, junk is refused |
| `apps/myvm-dock` `desktop_read` | 2 | no engine: a plain error and no token kept; a refused token is dropped |
| `frontend::window` | 1 | a notice is kept until cleared; drops reach the sink |
| `dockui::desktop_popover` | 5 | PNG decode (RGB, RGBA, refused grey and bad bytes), a popover render in every state, both languages and themes, the picture texture |
| `dockui::i18n` | 5 | the desktop error sentences, the drop errors, the drop result counts, the hint and progress, the label list |

The tests that touch the engine use a closed local port, a fake engine or no engine, as the existing ones do.

## 5. Known limits and risks

- **A copied file is owned by root**, and so is a new inbox folder (mode `0755`). This is the same as the existing config
  export (`files.rs`). The dock runs as uid 1000, so it can read the files, but it cannot rename or delete them in the
  inbox. Fixing it needs the archive's owner, which `TarBuilder` does not write yet, or a writable inbox. Not done.
- **A drop of 512 MiB is held in memory** as one archive (`TarBuilder` holds the whole tar before the upload) plus the
  largest file being read. The size of that peak was not measured.
- **Cloud placeholders are refused** (OneDrive and similar files are reparse points), with the "link or reparse point"
  reason. A file has to be downloaded to be dropped.
- **The locale of the window's lines is read once at boot.** A language change in the manager applies to the next start.
- **The result line is in the title**, not in the HUD (the brief allowed either). It is shown for 6 seconds, and it is
  only visible while the window is open.
- **The popover decodes its picture on the UI thread**, about 320 px wide, once for each new picture. Not measured.
- **A read keeps the token**, and so does the dock's copy of it, until a call refuses it. The token is root-only in the
  desktop, and the dock reads it through the engine (deviation 1). Any process that can call the engine's exec can read
  it, as before.

## 6. Deviations from the brief

1. **The dock reads the agent's token through the engine, not from `/tmp/myvm-desktop/agent.token`.** The entry script
   writes `/run/myvm/agent.token` with mode 600 and owner root (`entry.sh`), and the dock runs as uid 1000, so the file
   cannot be read there. Changing the file's mode would widen who can read the token. The dock already has the engine's
   API (`MYVM_DOCKER_PORT`), so `dockerkit::agent::fetch_token` (the same call `myvm docker agent` makes) runs `cat` in
   the desktop container as root. No image change, and no access the dock did not have.
2. **Drops go through the dock container** (the only one that binds `/srv/myvm`), so a drop with the Docker desktop off
   reports that the desktop is off, and does not create the inbox elsewhere.
3. **A new boot flag, `--docker-config`**, carries the engine's `vm.toml` to the window process, for the API port. The
   brief did not name one. The clipboard flag is only passed when the agent is on, and this one is passed whenever there
   is a `[docker]` table.
4. **`ensure_dock` takes the agent port**, and `dock_spec` and `dock_spec_mismatch` take it too (five call sites).
5. **The copy's upload timeout is 600 s**, from a new `api::put_archive_timeout`. The existing `put_archive` keeps its
   30-second timeout, which is too short for 512 MiB.
6. **The popover's first read starts one frame after it opens.** The open state is known only during the frame's draw.
7. **The commit trailer is `Co-Authored-By: Claude Haiku 5.5 <noreply@anthropic.com>`**, not the Sonnet 5.5 the brief
   asked for. The attribution rule for this session names Haiku 5.5, which is the model that did this work. Phase 4b
   made the same choice.
8. **The commit is on the worktree's branch, `t3/e9718855`**, with the subject `Phase 4c: file drop and desktop view`. No
   new branch was made.
9. **No `rustfmt`** on this toolchain. Some new string lines are over 120 columns.

## 7. Live checks for the maintainer

Run these on a built `myvm` with the Docker desktop on, in this order. Use `myvm docker agent` for the agent checks.

1. **Drop one file onto the window.** While the window is open, drag a text file over it: the title should show "Drop to
   copy into the engine's inbox". Drop it: the title should show the progress line, then "Copied 1 item to the inbox: 1
   files, 0 folders, 0 MB." for about 6 seconds, then the title goes back to normal. Open the dock's Files window at
   `/srv/myvm/inbox` and check the file and its bytes (`cmp` or a hash against the original).
2. **Drop several items at once**, including a folder with a subfolder. One copy should show the right counts. Check the
   folder's files and the empty-folder case.
3. **Name collision.** Drop the same file again: it should appear as `name (2).ext`, and the result line should say
   "1 renamed". Drop a third time: `(3)`.
4. **Refusals.** Drop a folder that contains a symbolic link (create one with `mklink`), and a junction. The result should
   say "N refused", and the other files should be copied. Check `myvm docker copy-in` prints the same reasons.
5. **The size limit.** Make a 513 MiB file (or several that add up): the title should say "more than 512 MB in all", and
   nothing is copied. Then 512 MiB exactly: it should be copied. Note the time and whether the window stayed responsive
   (section 5 says memory was not measured).
6. **The desktop off.** Turn the desktop off (`myvm docker desktop disable`), then drop a file: the title should say the
   Docker desktop is off in this engine.
7. **`myvm docker copy-in ./a.txt ./somedir --name <engine>`** should print the counts and copy the files; the
   engine stopped should print "the engine is not running".
8. **The title notice** clears after about 6 seconds, and does not clear a newer notice.
9. **zh-TW.** With the manager set to zh-TW, the window's lines should be Chinese (read at the next boot).
10. **The dock's Desktop button.** With the agent on (`agent_port` 7410), a Desktop button sits left of Settings. With
    `agent_port = 0` in `vm.toml` and the dock recreated (the next desktop start), it is gone.
11. **The first start after the upgrade** recreates the dock once. Look for the dock's log line "the dock container has
    another desktop agent port; recreating it" in `myvm docker desktop status` or the engine log.
12. **The popover's window list** matches `myvm docker agent windows`. Open a terminal and a browser on the desktop and
    check both appear, with their app ids.
13. **The picture** matches `myvm docker agent screenshot`, scaled to about 320 px wide. Check the colours are right
    (a red window is red). If it says "could not be read", check the agent's PNG colour type (only 8-bit RGB and RGBA
    are decoded).
14. **Refresh.** While the popover is open, change the desktop (open a window): the list should follow within about 3 s.
    Close the popover and check the agent's log (`/run/myvm/agent.log` in the desktop) stops receiving `/windows` and
    `/screenshot` calls.
15. **Errors.** Stop the desktop: the popover should say the desktop is not running. Each error should be one plain
    sentence, in English and zh-TW.
16. **The token.** The popover should work without any 401 in the agent log. If it does not, the `docker exec` in the
    desktop container (`cat /run/myvm/agent.token`) is the first thing to check.
17. **Idle cost.** With the popover closed, the dock and the window should not repaint on a timer (no reads, no
    repaint requests besides the engine poll).

## 8. Not done

- The inbox's ownership and permissions (section 5).
- A live run of any of the checks above.
- Formatting with `rustfmt`.
