# Phase 3a results: dock-side polish

Phase 3a of `docker-desktop.md` (sections 3.9 and 12 to 21, and `phase3b-results.md`), built on commit `5bffe7c`.
This document records what was built, the tests, and what is **not verified**. Nothing here was run live: no VM, no
engine, no container, no `docker` command, and the dock image was not built in Alpine. Every item below that touches the
dock's window on Wayland, the engine's exec, or the data volume is unverified until a live check.

`docs/docker-desktop.md` was not edited.

## 1. Dock settings store

- `crates/dockerkit/src/dock_settings.rs` (new, portable): `DockSettings { ui_scale_percent, theme, language }`,
  `Theme { Dark, Light }` (default Dark), `UI_SCALE_CHOICES = [100, 125, 150, 200]` (default 100), `SETTINGS_PATH =
  "/data/settings.json"`. `DockSettings::load(text)` is tolerant: unknown keys are ignored, a scale that is not offered
  or a theme that is not `dark`/`light` takes its default, a language that is not a short plain tag is dropped, and text
  that is not a JSON object gives the defaults. `to_text()` writes pretty JSON with a final newline.
  `write_atomic(path, text)` writes `path.tmp` beside the file, syncs it and renames it over the file; a failed write
  removes the temporary file and returns the error. `read_file` returns `Ok(None)` for a missing file.
- `apps/myvm/src/docker/dock.rs`: the dock container gets a named volume `myvm-dock-data` at `/data` (`DATA_VOLUME`,
  `DATA_DIR`), added to `dock_spec`. `dock_spec_mismatch` now also requires that volume at `/data`, so
  `dock_needs_recreate` recreates a dock made before this change (the same way the `/srv/myvm` bind works).
- `apps/myvm-dock/src/app.rs`: the settings are read in `DockApp::new` and their theme and language applied before the
  first frame. Each change saves through `write_atomic`. A failed read (other than a missing file) or a failed write
  becomes one notice under the top bar; the next change saves again.

## 2. UI scale

- `dock_settings::pixels_per_point(native, percent)` is `native × percent / 100`, never below 0.5, with a host value that
  is missing or not positive counted as 1.0. The dock's `update` sets `ctx.set_pixels_per_point` from
  `ctx.native_pixels_per_point()` every frame; egui does nothing when the value is unchanged.
- `crates/dockui/src/settings_popover.rs` (new): a settings button with a popover, placed in the dock's top bar to the
  left of the language button. It has four scale choices, Dark and Light, and the F11 hint. It only shows the settings
  and reports the choice; the dock applies and saves it (`apply_change` is the pure rule).
- The Windows manager (`apps/myvm/src/docker_panel.rs`) does not use the popover and was not changed. Its dark look is
  unchanged (see section 3 for the one visible change, the light theme).

## 3. Light theme and the palette guard

- **Correction to the brief:** `theme.rs` already had a `LIGHT` palette and light visuals (the Windows manager's light
  mode). The work was to check it and make the dock use it.
- Contrast was measured with a WCAG helper, `theme::contrast_ratio`. Seven coloured texts (accent, green, red, amber on
  the faint and chip surfaces) were below 4.5:1 in `LIGHT`. Four colours in `LIGHT` were darkened: accent `#2563eb` to
  `#1d4ed8`, green `#15803d` to `#166534`, red `#dc2626` to `#b91c1c`, amber `#b45309` to `#98460b`. Dark palette and
  the Windows default are unchanged. **The Windows manager's light mode text colours shift slightly.**
- Tests: `the_dark_palette_reads_on_every_surface` and `the_light_palette_reads_on_every_surface` check every text colour
  (text, secondary, muted, accent, green, red, amber) against every surface of the theme (panel, window, faint, extreme,
  chip), and the text on the accent and green buttons, at 4.5:1 or more. The check reports every failing pair.
- `window_modules_take_their_colours_from_the_palette_only` reads the source of the eight window modules (docker_apps_ui,
  container_editor, file_editor, compose_window, commit_window, install_window, dockerfile_window, widgets) and fails
  if any `Color32::` is used other than `Color32::TRANSPARENT`. Its scanner has its own test. No window module used a
  literal. The one literal palette that did exist, `icons::palette` (dark values, used only by a test), was removed, and
  the test uses `theme::DARK`.
- The dock applies the saved theme with `theme::apply(ctx, Theme::from(saved))`. The `From` impl is in `theme.rs` and
  is tested.

## 4. F11 fullscreen

- `apps/myvm-dock/src/app.rs` `update`: on F11 it reads the window's `fullscreen` state from `ctx.input(viewport)` and
  sends `ViewportCommand::Fullscreen(!current)`. The hint is in the settings popover.
- Not unit tested (it is egui input and a viewport command). Not verified live.

## 5. Gallery wording inside the dock

- `AppsUi` has an `inside_engine` flag. `AppsUi::for_dock(cache)` (used by the dock) sets it; `AppsUi::with_cache_path`
  (used by the Windows manager) leaves it off. The stopped line now comes from `i18n::gallery_stopped_text(l, inside)`:
  inside the dock it is "The engine is not answering. Try again in a moment." (zh-TW: 引擎尚未回應，請稍後再試。), and
  elsewhere the old "Docker is stopped..." line.
- Tests: `the_dock_says_the_engine_is_not_answering_and_the_manager_keeps_its_own_wording` (the flag) and the i18n test
  `the_gallery_says_the_engine_is_not_answering_inside_the_dock_and_keeps_its_own_wording_elsewhere` (both wordings, both
  languages).

## 6. Open links through Firefox

- `crates/dockerkit/src/open_link.rs` (new, pure):
  - `check_link(url)`: trims, then accepts only `http://` or `https://` followed by a host, with no whitespace or control
    characters and at most 2048 bytes. Returns `LinkProblem` otherwise.
  - `firefox_container(containers)`: the running container labelled `io.myvm.app=firefox` and on the desktop
    (`io.myvm.desktop`). With several, the first by name.
  - `browser_argv(link)`: `["firefox", link]`, two elements, no shell.
  - `plan_open(url, containers)`: `OpenPlan::Run { container: <id>, argv }`, `OpenPlan::NoBrowser`, or
    `OpenPlan::Refused(problem)`. A refused link is refused even when Firefox runs.
- Routing: `logic::route` sends `AppsRequest::OpenUrl` (published-port links, compose links) and
  `AppsRequest::Open` with `OpenAction::Browser` (the Open button on a web container) to `Action::OpenLink`. Copy and
  shell requests still go to the shared UI.
- `DockApp::open_link`: plans from the last engine reading. If the engine is not reachable, a notice says so. On `Run`,
  a job calls `api::exec_start_detached(port, <id>, argv, [])`, which is detached with no shell and the container's
  environment, and its result becomes the notice ("Opened <url> in Firefox." or the engine's error). On `NoBrowser`, the
  notice says Firefox is not running and has a button "Open the Firefox app", which calls
  `AppsUi::open_quick_app("firefox")`: the Run window on the Quick Apps tab, filtered to "Firefox". On `Refused`, the
  notice gives the reason.
- `host::open_url` (the shared UI's call after a finished run with a link) plans the same way on a thread and writes
  any failure to the dock's log.
- Words are in `dockui::i18n` (`DockLabel`, `link_problem_text`, `opened_link_text`, `link_failed_text`), because
  `dockerkit` has no strings. The decision (which container, which argv, which notice) is in `dockerkit` and tested
  there (11 tests).
- Tests: `open_link` has 11 unit tests (link checks, the container choice, the argv, the plans). `logic` has route tests
  for each kind of request. i18n has completeness tests for every new label.
- **Not verified live:** that `docker exec -d` into the Firefox container opens the URL in the running Firefox (its
  remote protocol and profile), that the exec inherits the container's Wayland environment, and the notice's button.

## 7. Container editor: amber when the changes are kept

- `EditorState::warning()` now passes "files kept" to `loss_warning`: true when "Keep these changes" is ticked and the
  commit form has no blocking problem (the apply can then start). Two new variants, `ChangedFilesKept` and
  `KeptFilesAndAnonymousVolumes`. `LossWarning::data_is_lost()` is false only for `ChangedFilesKept`.
- `container_editor.rs` draws the warning in amber when it is not a loss and red when it is. Text (en-US, zh-TW): "N files
  changed inside this container are kept in a new image." Anonymous volumes stay red, since they are not attached to the
  new container.
- Tests (dockerkit): the combination table, `only_the_kept_note_is_not_data_loss`,
  `keeping_the_changes_turns_the_files_warning_into_a_note`, `a_kept_commit_with_a_problem_keeps_the_red_warning`,
  `a_kept_commit_with_anonymous_volumes_still_shows_the_volumes_in_red`. i18n: `every_loss_warning_reads_in_both_locales`
  covers the new variants. Not seen on screen.

## 8. Window title and icon

- `apps/myvm-dock/src/logic.rs`: `APP_ID = "myvm-dock"`, `WINDOW_TITLE = "MyVM Docker"`, and `window_icon()` =
  `dockui::icons::app_icon_data(64)`. `main.rs` uses them. The app id, title and icon were already set; now they are in
  one place and tested.
- Tests: `the_window_keeps_the_app_id_the_desktop_rule_matches_and_its_title` (the constant, and that
  `apps/myvm/assets/desktop/dock-rule.sh` matches `identifier="myvm-dock"`); `the_window_icon_is_the_logo_at_64_pixels`.
- **Not verified live:** the title and app id on the Wayland window, and whether the icon shows. winit's Wayland backend
  may ignore window icons; this was not checked.

## 9. Gate

- `cargo clippy --workspace --all-targets -- -D warnings`: clean (exit 0).
- `cargo test --workspace --no-fail-fast`: **1303 passed, 0 failed, 9 ignored** (exit 0). Baseline was about 1250. Per crate: dockerkit 616,
  dockui 100, myvm-dock 22.
- `rustfmt` is not installed on this machine, so no formatting pass was run.

## 10. Not verified live (needs the live check)

- The dock image built in Alpine with the new binary; the dock's start with the `myvm-dock-data` volume and the
  recreate of an existing dock.
- The settings file on the volume: that it is written, survives a dock recreate, and that a write error shows.
- HiDPI: the scale on a real host with a non-100 % Windows scale, and the popover's placement.
- F11 on the desktop.
- The Light theme on screen. The render tests only check that the popover draws without panicking.
- Open: `exec -d` into Firefox, the notice's "Open the Firefox app" button, and the Run window filter.
- The container editor's amber line on screen.
- The Windows manager, which was not run.

## 11. Deviations and known gaps

- **Light palette values changed** for four colours (section 3). The Windows manager's light mode is slightly darker. The
  dark look and the Windows default are unchanged. Revert the four values only if that matters more than the 4.5:1
  contrast in the dock's light theme.
- **The brief said the dock's light palette was missing; it existed.** Only its contrast was fixed.
- **A run result's link:** the shared UI says "Opened <url> in your browser." after a run with a web link. In the dock
  that call now tries Firefox, so the message can be wrong when no Firefox app runs. The dock writes that failure to its
  log but shows no notice. A fix belongs in the shared UI (its message should depend on whether the open worked).
- **Notice words are in `dockui`, not `dockerkit`:** `dockerkit` keeps the decision and the typed reason; the text is in
  `i18n.rs`, as the rule for user-visible strings requires.
- **The gallery's "Open the Firefox app" button** filters the Run window to "Firefox" rather than opening its card, since
  the Run window has no way to select one card from outside.
- `icons::palette` was removed; nothing in the Windows host used it.
- A settings file that is not valid JSON, or that has a bad value, gives the defaults silently (by design); the next
  change overwrites it.
- Nothing was built for Linux (the dock binary is built in Alpine), so the Linux compile is not confirmed by this run;
  the workspace build compiles `myvm-dock` on Windows, which uses the same code.
