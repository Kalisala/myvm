# Phase 3b results: launcher, dock restart, keyboard, Chinese input, RAM, terminal

Phase 3 of `docker-desktop.md` (section 4), built on the Phase 2b slices. This document records what was built,
which files changed, the tests, and what is **untested**. Nothing here was run live: the engine is shared
with the user, so the desktop image was not built and no container was started. Every item below that touches
the guest (labwc, fcitx5, the Alpine packages, the window rule) is unverified until the live check.

Branch `t3/phase3b-desktop-launcher-ime`, based on `8d86baf`.

## 1. Launcher and window behaviour (labwc, in the desktop container)

- **Root menu** (right click on the empty desktop): Docker manager, Terminal, a separator, Reload settings.
  `apps/myvm/assets/desktop/labwc/menu.xml` is copied to `/etc/xdg/labwc/menu.xml`. The strings are English only
  (a guest config).
- **Keybindings** (`labwc/rc.xml`): `Super+Return` opens foot, `Super+D` starts the Docker manager. The Docker
  manager command is `env DOCKER_HOST=tcp://127.0.0.1:2375 docker start myvm-dock`: the desktop container has
  `docker-cli` and host networking, so it reaches the engine on the loopback. `Reload settings` is labwc's
  `Reconfigure` action.
- **Window rule for the dock.** The dock sets its Wayland app id to `myvm-dock` (`apps/myvm-dock/src/main.rs`,
  `ViewportBuilder::with_app_id`, egui 0.31.1; egui-winit passes it to winit as the Wayland app id). The rule is
  generated, not static, because the size depends on the output mode: `dock-rule.sh` reads the mode (or takes it as
  an argument), computes 80 % of it, and centers the window with `ResizeTo` and `MoveTo` inside a `windowRule`. It
  runs from `entry.sh` before labwc starts, and from `poller.sh` after every mode change, followed by
  `labwc --reconfigure`.
- Files: `apps/myvm/assets/desktop/{Dockerfile, entry.sh, poller.sh, dock-rule.sh (new), labwc/rc.xml (new),
  labwc/menu.xml (new)}`, `apps/myvm-dock/src/main.rs`. The desktop image's tag hashes all of them, so a changed
  file gives a new image on the next start (`desktop.rs`, `desktop_image_tag`).

## 2. Dock restart policy: `on-failure:5`

- `dock_spec` no longer uses `unless-stopped`. It sets `ContainerSpec.restart_on_failure = Some(5)`, a new
  field (`crates/dockerkit/src/api.rs`) that takes precedence over `restart_unless_stopped` when set. A window the
  user closes exits 0, so the dock stays closed. The desktop's menu entry and `Super+D` start it again, and
  `ensure_dock` still starts it when the engine starts.
- `dock_spec_mismatch` (new) reports why a dock does not match the spec: no `/srv/myvm` bind, or a restart policy
  other than `on-failure`. `dock_needs_recreate` is true for any mismatch, so `ensure_dock` recreates a running dock
  made with the old policy and logs "has another restart policy".
- File: `apps/myvm/src/docker/dock.rs`.

## 3. Keyboard follows the host

- `DockerSettings.xkb_layout` (default `auto`) and `xkb_variant` (default empty), in `crates/machine/src/vm_config.rs`.
- `apps/myvm/src/docker/keyboard.rs` (new): `layout_for_langid` is the pure table (LANGID to xkb layout, the list in
  the brief, Dutch and the rest give `us`). `resolve_layout` resolves `auto` and an empty setting through a closure, so
  the Windows call is not made for an explicit layout. `host_langid` is the only Win32 call: `GetKeyboardLayout(0)`
  (the feature `Win32_UI_Input_KeyboardAndMouse` was added to `apps/myvm/Cargo.toml`). `LAYOUTS` is the dropdown list.
- The desktop container gets `XKB_DEFAULT_LAYOUT` and, when set, `XKB_DEFAULT_VARIANT`. `entry.sh` already passes
  them on, because labwc reads them. A new label `io.myvm.desktop.keyboard` records the layout, and
  `is_stale` recreates the desktop when it differs (a container without the label counts as stale, once).
- UI: a Keyboard dropdown on the Desktop card (`docker_panel.rs`), with names from `dockui::i18n::keyboard_layout_label`.
  The change applies the next time the desktop starts, like X11. CLI: `myvm docker desktop layout <xkb|auto>`
  (validated by `valid_layout_name`), and `desktop status` prints the setting and the layout in use.
- Apps started on the desktop inherit the compositor's layout; nothing more was needed.

## 4. Chinese input add-on (IME)

- `DockerSettings.ime` (default `false`). The desktop Dockerfile gets `ARG IME=0` and a conditional layer:
  `apk add fcitx5 fcitx5-chewing fcitx5-gtk fcitx5-qt font-noto-cjk`. `desktop_image_tag(ime)` hashes the choice, and
  the build passes `IME` as a build argument (`desktop_build_args`), so the two images have different tags.
- `entry.sh`, when `MYVM_IME=1` (set in the container's environment) and `fcitx5` exists: it exports
  `GTK_IM_MODULE=fcitx QT_IM_MODULE=fcitx XMODIFIERS=@im=fcitx` for labwc's session, writes a profile and a config
  only when they are missing (`/root/.config/fcitx5/profile`: US keyboard and chewing, `DefaultIM=keyboard-us`;
  `config`: `[Hotkey/TriggerKeys] 0=Control+space`), and adds `fcitx5 -d` to the autostart before foot.
- Apps: `desktop_access_with(x11, ime)` and `apply_desktop_access_with` (`crates/dockerkit/src/desktop_access.rs`)
  add the three variables when `ime` is on. The old `desktop_access(x11)` and `apply_desktop_access` are the `ime =
  false` wrappers, so the existing callers compile. The desktop container carries a label `io.myvm.desktop.ime`,
  `taken_resources` reads it into `Taken.desktop_ime` (`templates.rs`), and the catalog's GUI apps get the variables.
- The dock: `ensure_dock(port, ime, ...)` builds the dock on the desktop image of the same choice.
- UI: a checkbox "Chinese input (adds about 150 MB)" with a tooltip that says the desktop restarts. A running desktop
  is restarted in a job when it is toggled, as Enable does; a stopped one takes the choice at its next start.
  `desktop::IME_ADDON_MB` is 150, **an estimate**, not a measured size.

## 5. Memory: 6 GiB with the desktop

- `recommended_ram_mib(desktop)` is 6144 with the desktop and 4096 without. `ram_below_recommendation` decides
  when to hint (`desktop.rs`).
- Desktop card: when the desktop is on and the engine's `ram_mib` is below 6144, a hint and a "Set to 6 GiB"
  button. The button writes `ram_mib` into the engine's `vm.toml` (`docker::set_engine_ram`). It does **not**
  restart the engine, and the notice says to restart it.
- CLI: `myvm docker desktop enable` prints `ram_hint`, which names the `vm.toml` file and the value.

## 6. Terminal choice

- `DockerSettings.terminal` (`console` default, or `foot`; `TERMINAL_CONSOLE` and `TERMINAL_FOOT` in `vm_config.rs`).
- `shell::pick_terminal(setting, desktop_on)` is the pure choice: foot only when chosen and the desktop is on, else
  the console. `shell::open_shell_for_manager` is the manager's `HostActions.open_shell` (in `manager.rs`). Console
  opens the Windows console shell as before. Foot opens `dockerkit::terminal::open_terminal_with` on the engine's API
  port (the same `docker exec` as `myvm docker desktop term`).
- Card: a Terminal dropdown. The Linux dock's own terminal buttons still use foot, as before.

## 7. Files changed

| File | Change |
|---|---|
| `crates/machine/src/vm_config.rs` | `DockerSettings`: `xkb_layout`, `xkb_variant`, `ime`, `terminal`; defaults; `XKB_LAYOUT_AUTO`, `TERMINAL_*`; tests for old and new `[docker]` tables |
| `crates/dockerkit/src/api.rs` | `ContainerSpec.restart_on_failure`; `create_body` writes `on-failure` with `MaximumRetryCount`; test |
| `crates/dockerkit/src/desktop_access.rs` | `desktop_access_with`, `apply_desktop_access_with`, `IME_ENV`, `LABEL_DESKTOP_IME`; tests |
| `crates/dockerkit/src/templates.rs` | `Taken.desktop_ime` read from the desktop label; GUI apps get the IME variables; tests |
| `crates/dockui/src/i18n.rs` | Strings: keyboard names and labels, IME label and tooltip, terminal choices, RAM hint and button, saved notices (en-US and zh-TW) |
| `apps/myvm/src/docker/keyboard.rs` (new) | LANGID table, `resolve_layout`, `host_langid`, `LAYOUTS`, `valid_layout_name`; tests |
| `apps/myvm/src/docker/desktop.rs` | `DesktopSetup`; `desktop_image_tag(ime)`; build args; environment (keyboard, IME); spec with labels; `ensure_desktop(port, &DesktopSetup, ...)` recreates on keyboard change; `recommended_ram_mib`, `ram_hint`; `IME_ADDON_MB`; tests |
| `apps/myvm/src/docker/dock.rs` | `on-failure:5`; `dock_spec_mismatch`, `dock_needs_recreate`; `ensure_dock(port, ime, ...)`; tests |
| `apps/myvm/src/docker/shell.rs` | `TerminalChoice`, `pick_terminal`, `open_shell_for_manager`; test |
| `apps/myvm/src/docker.rs` | Engine start uses `DesktopSetup` and `ime`; CLI `layout`, status line, RAM hint on enable; setting helpers (`set_desktop_layout`, `set_desktop_ime`, `set_terminal`, `set_engine_ram`) |
| `apps/myvm/src/docker_panel.rs` | Desktop card: keyboard, Chinese input, terminal dropdowns and checkbox; RAM hint and button; handlers; watcher reads the IME flag |
| `apps/myvm/src/manager.rs` | `HostActions.open_shell` is `open_shell_for_manager` |
| `apps/myvm/Cargo.toml` | `windows` feature `Win32_UI_Input_KeyboardAndMouse` |
| `apps/myvm/assets/desktop/Dockerfile` | `ARG IME`, the conditional package layer, COPY of the new scripts and labwc files |
| `apps/myvm/assets/desktop/entry.sh` | Autostart is generated; IME environment and profile; `dock-rule.sh` at start |
| `apps/myvm/assets/desktop/poller.sh` | Rewrites the window rule on a mode change and reconfigures labwc |
| `apps/myvm/assets/desktop/dock-rule.sh` (new) | Writes `/root/.config/labwc/rc.xml` with the window rule at 80 % |
| `apps/myvm/assets/desktop/labwc/rc.xml` (new) | labwc template: root menu binding, keybindings, `DOCK_RULE` placeholder |
| `apps/myvm/assets/desktop/labwc/menu.xml` (new) | Root menu |
| `apps/myvm-dock/src/main.rs` | `with_app_id("myvm-dock")` |

`docs/docker-desktop.md`, `crates/dockerkit/src/lib.rs` and the compose files were not touched.

## 8. Test results

- Before (HEAD `8d86baf`, clean export, `cargo test --workspace --no-fail-fast`): 1127 passed, 0 failed.
- After: 1146 passed, 0 failed (`test result: ok` for every target).
- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `rustfmt` is not installed on this machine, so the code was not formatted with it.

## 9. Not tested (everything live)

Each of these needs the live check, on the engine, by mouse:

- The desktop image builds with `IME=0` and `IME=1`, and the size of the add-on (the 150 MB estimate).
- The Alpine package names `fcitx5-chewing`, `fcitx5-gtk` and `fcitx5-qt` were **not verified offline**. `font-noto-cjk`
  is already installed by the dock's Dockerfile, so that name is known to exist.
- labwc: the `ResizeTo` and `MoveTo` actions inside `windowRule`, the `Reconfigure` and `Execute` actions, the
  `W-` modifier spelling, and `labwc --reconfigure` (used by the poller). If a name is wrong labwc may ignore the
  rule, and the dock opens where labwc puts it.
- The root menu on a right click, `Super+Return` and `Super+D`, and that `docker start myvm-dock` starts a dock that
  exited after its window was closed.
- That the dock stays closed after its window is closed (exit 0 with `on-failure`).
- fcitx5: the profile and config keys (`DefaultIM`, `[Hotkey/TriggerKeys]`), that `Ctrl+Space` toggles, and that
  GTK and Qt apps take the input method. The dock (egui, winit) was not given the IME variables and is expected to
  use the compositor's text-input protocol instead.
- The keyboard: that `auto` gives the layout of the Windows keyboard, and that the desktop types it.
- The Terminal choice: foot opens on the desktop from the manager's buttons, and a stopped desktop falls back to the
  console.
- The RAM hint and the "Set to 6 GiB" button writing `vm.toml`.
- The poller's cost with `labwc --reconfigure` on each mode change. It was not measured.

## 10. Deviations and known gaps

- **`auto` keyboard from a background thread.** `GetKeyboardLayout(0)` answers for the calling thread. The desktop
  is set up in background job threads (the manager) and in the CLI, so in the manager the value may be the thread's
  layout, not the one the user is typing with. Live check needed. If it is wrong, resolve on the UI thread and pass
  the value into the job.
- **Input method only for catalog apps.** The Windows manager's custom-image path (`ui_state.rs`, `apply_desktop_access`
  with `true`) and "Recreate with desktop" (`edit.rs`, `apply_desktop`) still pass `ime = false`. Their apps do not get
  the input method variables. Wiring them needs the desktop's IME state at those call sites.
- **Portugal (pt-PT)** maps to `us`, as the table gives "anything else"; there is no `pt` entry in the list.
- **No keyboard variant in the UI.** `xkb_variant` is read from `vm.toml` and set by the layout command (which clears
  it); the dropdown does not offer variants.
- **Restart on IME change.** Toggling Chinese input restarts a running desktop, which closes the windows on it. The
  checkbox's tooltip says so.
- **Layout and X11 apply at the next start.** A layout change does not restart a running desktop. This matches X11.
- **Dock and IME.** The dock is not given the IME variables (see section 9).
- The menu's strings are English only, as the brief allowed.
- The desktop image itself is not rebuilt until the next start, so the new labwc and entry files do nothing until then.
- The worktree branch is `t3/phase3b-desktop-launcher-ime`, not `docker-desktop` as the brief named. Its HEAD is the
  `8d86baf` the brief gave.
