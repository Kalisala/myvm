# Phase 4b results: clipboard sync between Windows and the desktop

Date: 2026-12-20. Branch `t3/phase-4b-clipboard-sync`, from `6c5a902` (the docker-desktop line). The design is section 3.8
of `docs/docker-desktop.md`; this file records what was built, what is tested, and what is **not** verified live. No
engine VM, container or `myvm docker ...` command was run. The checks were tests and clippy only.

## Gate

- `cargo clippy --workspace --all-targets -- -D warnings`: clean (exit 0, on the final tree).
- `cargo test --workspace --no-fail-fast`: exit 0. Every test binary reports `0 failed`. The live tests are `#[ignore]`
  and were not run.
- `rustfmt` is not installed for this toolchain, so the new files were not run through it. Lines were kept to the
  120-column style of the existing code; three lines in `clipboard.rs` are 121 columns.

## What was built

### 1. The agent: no change

The agent already refuses the clipboard endpoints while `/run/myvm/clipboard.off` exists (`SystemHost::clipboard_enabled`,
403 from `GET` and `POST /clipboard`). The test `routes::tests::the_clipboard_answers_403_when_the_flag_is_set` covers it,
and it passes. Nothing in `apps/myvm-agent` or the desktop image changed, so the image tag does not change.

### 2. The decision: `crates/dockerkit/src/clipboard_sync.rs` (new, pure)

`ClipboardSync` is fed each side's reading, `host_text(now, Option<&str>)` and `guest_text(now, Option<&str>)`, and
returns `Action::Nothing`, `Action::PushToGuest(text)` or `Action::PullToHost(text)`.

Rules, as implemented:

- **Text only, non-empty, at most 256 KiB** (`MAX_TEXT_BYTES`, the agent's own limit, inclusive). Anything else is "no
  text": it does not change the side's state. Clearing a clipboard is not synced, and copying an image does not wipe the
  text on the other side.
- **Baseline.** The first reading of each side is recorded and not sent. What each side held when sync started never
  moves on its own.
- **Direction.** A change on one side is written to the other. When both sides changed since the last sync point, the
  change observed most recently wins; a tie goes to the host.
- **Loop prevention.** The machine keeps the text both sides last agreed on. A side that already holds the agreed text
  is not written again, and the write it just made is not echoed back. A write the caller could not make (agent down,
  clipboard locked) is returned again on the next reading, so retry needs no state of its own.
- **Disabled** means `Nothing` on every call. `set_enabled` starts from a fresh baseline when the value changes.
- **Hash or compare.** Readings are compared as strings; nothing is resent unless the side changed.
- **Fake clock.** Time is a `Duration` argument, so the tests drive it directly. There is no clock trait.

### 3. The thread: `apps/myvm/src/docker/clipboard.rs` (new)

- `ClipboardBridge::start(vm.toml, DisplayController)` starts a detached `myvm-clipboard` thread in the VM process,
  next to the display window. Dropping the bridge sets a stop flag and does not join, so a call in flight never holds up
  the window's exit.
- **Active only** while the display window is `Visible`, `[docker] desktop` is on, `clipboard_sync` is on, and
  `agent_port` is not 0. The settings are read from the `vm.toml` every 2 s, so a change in the manager applies within
  seconds, without a reboot.
- **Cadence.** The Windows clipboard is read every 250 ms. The desktop is polled every 1 s through `AgentClient`.
- **Failures are silent retries.** An agent failure sets a 2 s back-off (5 s when the agent answers 403, the clipboard
  is off). `NotRunning` and `Unauthorized` also drop the token, so it is read again. A locked Windows clipboard is retried
  on the next tick. Each state change is logged once through `Note`, not once per retry. Nothing panics or blocks the UI
  thread.
- **Win32** (CF_UNICODETEXT, in `win`): `IsClipboardFormatAvailable`, `OpenClipboard`, `GetClipboardData`, `GlobalLock`,
  `GlobalSize`, `GlobalUnlock`, `CloseClipboard`; and for writes `GlobalAlloc`, `EmptyClipboard`,
  `SetClipboardData`, `GlobalFree` only when the set fails. The features `Win32_System_DataExchange`,
  `Win32_System_Memory` and `Win32_System_Ole` were added to the `windows` dependency already in `apps/myvm/Cargo.toml`.
  No new crate. A non-Windows stub returns an error.

### 4. The setting: `[docker] clipboard_sync` (default true)

- `crates/machine/src/vm_config.rs`: `DockerSettings.clipboard_sync`, `serde` default true, next to `agent_port`. Its doc
  comment carries the privacy point.
- The Windows panel (desktop card) has a checkbox under "X11 compatibility". Its tooltip, in en-US and zh-TW, says that
  text copied on Windows, passwords included, appears in the desktop's clipboard, where apps in the desktop can read it,
  and that `myvm docker agent clipboard off` also stops the desktop side. The saved notice says it applies within a few
  seconds while the window is open. Strings: `crates/dockui/src/i18n.rs` (`desktop_clipboard_label`,
  `desktop_clipboard_tooltip`, `desktop_clipboard_saved`).
- Boot: `build_boot_args` passes `--clipboard-config <vm.toml>` when the engine has an agent port. `boot.rs` parses the
  flag into `Options.clipboard_config`, and `boot_gui` starts the bridge.

### 5. The CLI: `myvm docker agent clipboard on|off` (`apps/myvm/src/docker/agent.rs`)

The toggle runs `docker exec` in `myvm-desktop`, not the agent:

- `off`: `sh -c "mkdir -p /run/myvm && touch /run/myvm/clipboard.off"`
- `on`: `rm -f /run/myvm/clipboard.off`

It needs the engine running and the desktop container, not the agent's token. The agent cannot do it itself: while the
flag is set it refuses every clipboard call, including the one that would clear the flag. The command builder
(`clipboard_flag_command`) is tested; the exec itself is not.

## What is tested (all passing)

| Where | Tests |
|---|---|
| `dockerkit::clipboard_sync` (new, 22) | baseline not sent; host copy pushed; guest copy pulled; no echo of a write in either direction; an unchanged side not resent; a push or pull that did not land is offered again; the more recent change wins; tie goes to host; host wins when later; no text on a side changes nothing; clearing does not wipe the other side; a guest with no text at start gets the host copy; a guest copy after a text-free baseline is pulled; a host copy with no guest text is pushed; disabled never syncs; turning on starts a fresh baseline; the same value keeps state; the 256 KiB limit is inclusive and text-only; unicode passes through unchanged; the flag path matches the agent. |
| `myvm::docker::clipboard` (new, 6) | UTF-16 round trip with a terminating NUL; a lone surrogate is no text; agent errors map to back-offs and token reads; the off reason names the flag; a `Note` logs only a change of state; the settings read needs a `[docker]` table and an agent port. |
| `myvm::docker::agent` (1 new) | `clipboard on`/`off` parse, and the flag command. |
| `myvm::boot` (1 new) | `--clipboard-config` parses and is optional. |
| `myvm::ipc` (1 new) | the boot args carry the config path, and the path stays while the setting is off (the bridge reads it from the file); no arg when the agent is off or there is no docker table. |
| `machine::vm_config` (existing test extended) | an old `[docker]` table shares the clipboard; `clipboard_sync = false` turns it off; the default is true. |
| `myvm-agent` (existing, unchanged) | the 403 when the flag is set; clipboard text round trip; 413 over the limit. |

## Not verified live (the user's checks)

Nothing here has run against a real desktop, Windows clipboard or engine. In this order:

1. **Win32 clipboard.** Copy text in Notepad and check the desktop receives it; copy in the desktop and check Notepad
   pastes it. Check a copy of an image does not clear the text on the other side. Check a copy of 256 KiB and of 256 KiB
   + 1 byte. Check emoji and zh-TW text survive the round trip.
2. **Locked clipboard.** Hold the clipboard open in another process and check the sync retries and then recovers, with
   one log line per state change. The retry path was not exercised.
3. **The agent round trip.** `wl-copy` returning promptly after `POST /clipboard`, and `wl-paste --no-newline` reading
   what was written; the 5 s call timeout under load.
4. **The flag.** `myvm docker agent clipboard off` against a running desktop: the file appears, the agent answers 403,
   the host logs once that the clipboard is off, and `on` removes it. The commands `sh`, `touch`, `rm` and `mkdir` are
   assumed in the desktop image (busybox); not checked against it.
5. **The checkbox.** Its position and label in the desktop card, the tooltip in both languages, the saved notice, and
   that the change applies within a few seconds while the window is open. Check the privacy wording with the user.
6. **Window show and hide.** Hiding and showing the window: sync stops and restarts from a fresh baseline. Text copied
   while the window is hidden is not carried across when it is shown again (see deviation 6).
7. **The boot flag on a real engine.** `--clipboard-config` is accepted by `myvm boot --gui` on the installed build.

## Deviations from the brief

1. **Commit trailer.** The brief asked for `Co-Authored-By: Claude Sonnet 5.5`. The attribution rule in this session
   names Claude Haiku 5.5 for commits from here on, and that is the model that did this work, so the trailer is
   `Claude Haiku 5.5`.
2. **Where the bridge runs.** The brief said "the Windows side in `apps/myvm/src/docker/`". It runs in the VM process
   (`myvm boot --gui`) rather than the manager. The display window and its visibility are owned by that process, and
   sync should keep working without the manager open. The module is in `docker/clipboard.rs` as asked.
3. **The setting reaches the bridge through `vm.toml`,** read every 2 s, not through IPC. One source of truth, no new IPC
   request. The bridge takes the API and agent ports from the same file at start, so changing `agent_port` still needs a
   reboot, as the agent's forward does.
4. **Two switches, one feature.** The checkbox (`clipboard_sync` in `vm.toml`) stops the host. The CLI flag
   (`clipboard.off` in the desktop) stops the guest side. They are not linked: the checkbox on with the flag set means
   nothing syncs, and the host logs once that the clipboard is off. The flag is not kept in `vm.toml`, and a desktop
   restart that recreates the container clears it. Both are stated in the CLI and tooltip text.
5. **The flag is set by `docker exec`, not the agent.** While the flag is set the agent refuses everything, so it cannot
   clear the flag. The brief allowed either; the exec was the simple one.
6. **Baseline on each show.** Sync starts from a fresh baseline whenever the window becomes visible. Text copied while the
   window is hidden is not carried across. This keeps a stale host copy from overwriting the desktop when the window
   reopens. It is the design, not a bug.
7. **Clearing is not synced.** An empty or image-only clipboard is "no text" and changes nothing. The brief's "ignore
   empty" is taken to mean this.
8. **Fake clock.** The state machine takes a `Duration` argument; there is no clock trait.
9. **No thread join on drop.** `ClipboardBridge` detaches its thread. The window's exit is never held up by an agent call
   in flight (up to 5 s).
10. **No change to the agent, the desktop image, or `build-agent.ps1`.** The brief's list of agent work was already
    covered by 4a, so the image tag does not change and no desktop rebuild is needed.
11. **Logging.** The log lines go to the VM process's log (`log` crate). They are not in the manager's log view.
