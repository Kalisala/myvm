# Docker desktop: GUI apps and a desktop for any image

Second half of the Docker work. The first half (0.2.0 engine VM, 0.2.1 one-click apps) lets a
person run containers without a terminal, but every app is still a web page or a console. This
half gives containers a **graphical desktop** on Windows: GUI apps open as windows, and an image
that only has a shell (`ubuntu`, `python`, `node`) can still be used graphically.

Status: **phases 0, 0b, 1, 1b and 2 done 2026-12-18** (results in sections 12 to 14). Phases 2b to 5 are not started. Plan written on `docker-apps`; spikes run on
`docker-desktop` (from 0.2.2). Results are in sections 10 and 11; the spikes' working files are in
`docs/p0-desktop-spike/`. On 2026-12-18 the user also chose a native GUI Docker manager on the
desktop as the main way to edit containers (section 3.9, phases 1b and 2b).

## 1. Goals and non-goals

Goals

1. Click an app card (Firefox, GIMP, LibreOffice, VLC, a code editor) and its window appears
   on screen. No terminal, no X server to install on Windows.
2. Run **any image** "with a desktop": a terminal window into the container, plus anything the
   user installs there (`apt install firefox && firefox`) shows up as a window.
3. Meet the responsiveness budgets in PLAN.md section 2 (input to photon under 25 ms, no
   stalls). The desktop reuses the existing display path, so this is a regression check, not
   new work.
4. Work on engines that already exist. No "delete and recreate your engine" step.
5. English and zh-TW for every string, like the rest of the manager.
6. **Manage containers from the desktop without typing.** A native Docker manager runs on the
   desktop and does these nine jobs with forms and buttons (decided 2026-12-18, section 3.9):
   environment variables, config files (bind mounts and files inside a container), named
   volumes, command override, port mappings, compose override files, a derived image from a
   Dockerfile, installing software inside a running container, and `docker commit`. `foot` and
   the `docker` CLI stay available as the advanced and backup path, not the main one.

Non-goals (this half)

- 3D acceleration. The guest has no GPU; Mesa `llvmpipe` renders in software. Playing games
  or 4K video is out of scope, and the UI says so.
- Seamless per-window integration with the Windows taskbar (RemoteApp style). One desktop
  window, like VirtualBox or VMware without seamless mode.
- Windows containers, macOS guests, GPU passthrough.
- Replacing full desktop VMs. Installing Ubuntu/Windows from an ISO already works and stays
  the answer for "a whole OS".

## 2. What exists today (verified 2026-12-18)

| Piece | State | Consequence |
|---|---|---|
| Display | Bochs framebuffer in guest RAM, dirty-page upload to wgpu, EDID preferred size (`crates/devices/src/bochs_display.rs`, `edid.rs`) | Reuse as is. |
| Input | USB tablet (absolute pointer) on xHCI plus PS/2 keyboard (i8042) | Reuse as is. |
| Window | `--gui` opens it at VM start. **Closing the window stops the VM** (`GuiBridge::request_close`, `boot.rs` `boot_gui`). No IPC to show or hide it (`ipc.rs` has Status, SwapIso, AttachUsb, forwards, Shutdown, Reset, Stop). | The engine runs headless today. A desktop needs a window that can come and go without stopping the VM. This is the main code change. |
| Engine VM | Alpine 3.25 `tiny` cloud image, kernel `7.3.9-0-virt`, 4 GiB RAM, 2 vCPUs, headless, NAT + port forwards, Docker 29 | Single VM, shared by all containers. |
| Guest kernel | `DRM_BOCHS=m`, `DRM_SIMPLEDRM=m`, `DRM_FBDEV_EMULATION=y`, `FRAMEBUFFER_CONSOLE=y`, `USB_HID=m`, `HID_GENERIC=m`, `INPUT_EVDEV=m`, `KEYBOARD_ATKBD=y`, `SND_HDA_INTEL=m` (probed on the live engine) | **No custom kernel needed.** Modules just have to be loaded at boot. |
| Alpine packages | `labwc` 467 KiB, `cage` 54 KiB, `foot` 479 KiB, `xwayland` 1.7 MiB, `seatd`, `mesa-dri-gallium`, `mesa-gbm`, `wayvnc`, `wl-clipboard`, `pipewire` all present in 3.25 | A Wayland desktop is roughly 20 to 30 MB, not 1 GB. |
| Apps UI | Catalogue (`docker/templates.rs`), `Open::{Browser,Shell,None}` stored in the `io.myvm.open` label, run window, Docker Hub image runner, `docker/shell.rs` console | New `Open::Desktop` variant and a "Run in the desktop" option slot in here. |
| Engine settings | `[docker]` in vm.toml: `api_port`, `auto_publish`, `publish_addr` | Gains `desktop` settings. |
| Uncommitted | `tray.rs`, plus edits in `manager.rs`, `docker_panel.rs`, `main.rs`, `manager_settings.rs` (tray work, not part of this plan) | Commit or stash before branching. |

## 3. Design

### 3.1 One shared desktop, not one VM per container

All containers already share the engine VM. They share one desktop too: a Wayland compositor
shows every GUI container's windows side by side, and the user switches between them like normal
windows. This matches the earlier decision (a shared desktop VM running containers) and costs one
compositor's worth of RAM instead of a VM per app.

```
Windows host                                   Engine VM (Alpine)
 MyVM window  <── Bochs framebuffer ────────── labwc (Wayland) ── Xwayland (optional)
 keyboard/tablet ─ USB tablet + PS/2 ─────────► libinput        ▲
                                                     /run/myvm/wl/ (sockets, bind-mounted)
                                                     ▲           │
                                          container "firefox"   container "ubuntu" ── foot
                                          WAYLAND_DISPLAY=...   `docker exec -it` terminal
```

### 3.2 The desktop runs as a privileged container (`myvm-desktop`)

Two ways to start the compositor in the guest:

- **A. Native OpenRC service in the VM.** Needs the guest provisioned again (new packages,
  service files). Existing engines would need a "repair" path, and the VM disk drifts from the
  pinned image.
- **B. A container (recommended).** `myvm/desktop` image (built locally by MyVM from `alpine` +
  `labwc foot xwayland seatd mesa-dri-gallium eudev wl-clipboard docker-cli`), run with
  `--privileged`, host network, `/dev` and a shared socket volume. MyVM drives it entirely
  through the Docker API it already has: start, stop, upgrade (rebuild the image), and
  `exec` to open a terminal or launch an app inside the session.

B is recommended because it needs no change to the pinned base image or to first-boot
provisioning, upgrades with MyVM, and keeps "everything is a container" true. The cost is that
the compositor must become DRM master from inside a container (needs `/dev/dri/card0`,
`/dev/tty0`, `/dev/input/*`, libseat builtin backend). That is risk R1 and is the first thing the
spike (phase 0) proves. If it fails, fall back to A with the same container-facing contract
(socket directory, env vars), so nothing above the compositor changes.

Kernel modules (`bochs`, `evdev`, `usbhid`, `hid-generic`, later `snd-hda-intel`) are loaded by
the desktop container's entrypoint with `modprobe` against the bind-mounted `/lib/modules`, so
the VM image is untouched.

### 3.3 Showing the desktop: an on-demand window in the engine process

The engine VM process keeps running headless. A new IPC pair makes its window optional:

- Launch the engine with `--gui-on-demand`. `main` still owns the winit event loop (it must be
  the main thread on Windows), but creates **no window** until asked.
- IPC `ShowDisplay { title, size }` creates (or raises) the window; `HideDisplay` closes it.
  Closing the window with the X button means **hide**, never stop. A confirmation is not needed
  because nothing is lost: the desktop and its apps keep running.
- While hidden, the render thread is parked and dirty-page polling is skipped, so a hidden
  desktop costs the guest nothing extra on the host.
- `Status` reports `display: Hidden | Visible { w, h }`.

Rejected alternative: a separate viewer process sharing the framebuffer through shared memory
(the PLAN.md process model). It is the right long-term shape (many viewers, crash isolation) but
needs a shared-memory framebuffer, an input channel back and a re-architected `GuiBridge`. Keep it
as a later refactor; the on-demand window is days, the viewer is weeks.

Window behaviour to settle in the spike: grab policy (the current `start_grabbed: true` makes
sense for a VM, but a desktop of containers should start ungrabbed so Alt-Tab still works until
the user clicks in), HUD toggle (F12, exists), host cursor, DPI scaling.

### 3.4 Giving containers access to the desktop

A container opts in. When it does, the runner adds:

- bind mount of the socket volume `myvm-desktop-run` at `/tmp/myvm-desktop`;
- env `WAYLAND_DISPLAY=/tmp/myvm-desktop/wayland-0`, `XDG_RUNTIME_DIR=/tmp/myvm-desktop`,
  `DISPLAY=:0` and the X11 socket mount only when "X11 compatibility" is on;
- `--shm-size=1g` (Firefox and Chromium crash with the 64 MB default), `--ipc=private`;
- `GDK_BACKEND`/`QT_QPA_PLATFORM`/`MOZ_ENABLE_WAYLAND` hints so toolkits pick Wayland;
- the label `io.myvm.open=desktop:<cmd>` so the UI knows how to open it.

Why Wayland first: X11 lets any client read every other client's keystrokes and screen.
Wayland does not. X11 stays an opt-in per container, for old apps.

For **any image**, the opt-in is on by default in the custom image runner (the mounts are
cheap), so a terminal-only image can become graphical later without being recreated: the user
opens its terminal, `apt install firefox`, runs `firefox`, and the window appears. Containers
created before this feature lack the mounts and cannot gain them; the UI offers "Recreate with
desktop", which `docker commit`s the container to a local image and starts it again with the
mounts. Named volumes survive.

### 3.5 App sources

1. **Build on demand from Alpine (recommended default).** The catalogue entry lists apk
   packages and a launch command, for example `firefox` (`apk add firefox font-dejavu ...`),
   `gimp`, `libreoffice`, `vlc`, `mousepad`, `thunar`, `evince`. MyVM builds
   `myvm/app-<id>:<hash>` in the engine through the Docker build API from an in-memory tar
   (Dockerfile generated from the template, hash covers packages and base tag so changes
   rebuild). No registry to publish to, small musl images, one place for fonts and CJK.
2. **Pulled images.** Entries that point at an upstream image that already speaks Wayland/X11.
   Fewer exist and many are VNC-in-a-container, which is the web-desktop fallback below.
3. **Bring your own image** through the existing Docker Hub runner, with "show windows on the
   desktop" ticked.

### 3.6 Terminal into any container

`Open::Shell` today attaches a console window (`docker/shell.rs`). With a desktop it can instead
run `foot -e docker exec -it <container> sh` inside `myvm-desktop`, which is a real terminal
with copy and paste, scrollback and resizing. The old console remains for when the desktop is
off.

### 3.7 Fallback and quick win: web desktops (no engine changes)

`lscr.io/linuxserver/webtop` (XFCE or KDE in a browser over KasmVNC) and similar images already
fit `Open::Browser`: one port, `--shm-size`, a hint. They are a catalogue-only change, deliver a
"GUI desktop in a container" in a day, and stay as the option for people who prefer the browser
or whose guest cannot run the native desktop. Latency is worse (network plus encoding), so they
are the fallback, not the main path.

### 3.8 Desktop agent (phase 4)

A tiny HTTP service inside `myvm-desktop`, published on `127.0.0.1:<agent port>`, gives the host
a control channel the framebuffer and input do not:

- `POST /mode {w,h,scale}` to resize the guest output when the window resizes (R2);
- clipboard text both ways, using `wl-copy`/`wl-paste`, synced on window focus changes;
- `POST /launch {container, cmd}` and a window list for the manager to show running apps;
- `GET /screenshot` (`grim`) for thumbnails in the manager and for automated tests.

Files can go in without the agent: drag a file onto the window and the host uses the Docker
archive endpoint (`PUT /containers/{id}/archive`) to place it in the container.

### 3.9 The in-desktop Docker manager (`myvm-dock`)

Decision (2026-12-18, from the user's side-chat answer "option 3, foot and cli can stay as
backup"): the main way to change containers from the desktop is a **native GUI app that runs on
the desktop**, not a terminal. `foot` and the CLI remain for advanced use.

**Shape.** `myvm-dock` is a Wayland client in its own unprivileged container (`myvm/dock`),
started by the desktop service and opened at desktop start. It shares the Wayland volume with
the desktop and a data volume `myvm-dock-data` (compose files, Dockerfiles, saved forms). It uses
host networking, so it reaches the engine at `127.0.0.1:2375`. The existing client in
`docker/api.rs` speaks plain HTTP to a TCP port, so **no daemon socket mount and no `DOCKER_HOST`
are needed**. (The desktop container needs neither; it only has `docker-cli` for the terminal.)
Guest paths that bind-mount config files live under a `/srv/myvm` directory that the dock
mounts read-write.

**Toolkit: egui (eframe, glow, Wayland), sharing code with the Windows manager.** Reasons: the
manager's Docker UI is already egui (about 3,500 lines in `docker_apps_ui.rs` and
`docker_panel.rs`, with en-US and zh-TW strings, themes and icons), `docker/api.rs`, `templates.rs`,
`state.rs` and `ui_state.rs` have almost no Windows dependencies, and one UI means a feature added
once appears in both places. A GTK or Qt app would be a rewrite and a second place to translate.
The price is software OpenGL (Mesa `llvmpipe`) in the dock's image and weaker input-method
support than GTK. The phase 0b spike (section 11) tested this on 2026-12-18 and **the gates
passed**: egui runs as a Wayland client on `llvmpipe`, a full repaint costs about 28 ms, idle
costs nothing measurable, and mouse, keyboard and CJK text work. The one gate left open is a
Chinese IME (R13). If that fails, the fallback is paste-from-clipboard and the guest IME in phase 3,
and only then a GTK4 rewrite of the input fields.

**Code layout.** Move the portable parts of `apps/myvm/src/docker/` (`api`, `templates`, `state`,
`ui_state`, `run`, `hub`, `publish`'s pure helpers) into a workspace crate (working name
`crates/dockerkit`), and the egui panels, theme, icons and i18n that do not touch Win32 into a
UI crate. `shell.rs`, the tray and the manager shell stay in `apps/myvm`. A new binary crate
`apps/myvm-dock` is the Linux front end. The dev host has only the `x86_64-pc-windows-msvc` Rust
target, so the Linux binary is **built inside Alpine in the engine** (multi-stage Dockerfile, musl
with `-C target-feature=-crt-static` so it can load Mesa) and the resulting binary is shipped in
the installer; a user's PC never needs a Rust toolchain.

**The nine jobs.** Docker cannot change environment, ports, mounts or the command of an existing
container, so every "edit" is **recreate**: stop, rename the old one, create from the new spec,
start, delete the old one only after the new one runs, and roll back on failure. Named volumes
survive; the container's own filesystem does not, so the dock offers to commit first and shows
`GET /containers/{id}/changes` (what differs from the image).

| Job | In the dock | Engine API | Client status |
|---|---|---|---|
| Environment variables | Edit form with a key/value table, secret masking, "apply = recreate" | create container | `create_container`, `ContainerSpec` exist; inspect gives the current values |
| Config files, bind mounts | A files tab maps `/srv/myvm/<name>` to a container path; built-in text editor with open and save | create (binds) | binds exist; editor and file dialog are new |
| Config files inside a container with no volume | Copy out, edit, copy back; a warning that recreate loses it unless it is committed or in a volume | `GET/PUT /containers/{id}/archive` | new (tar read and write). **Verified**: `docker cp` worked both ways on the engine |
| Named volumes | List, create, attach at a path, browse, delete with an in-use check | volumes | `volume_labels`, `remove_volume` exist; create, list and browse are new |
| Command override | Entrypoint and command fields with a preview | create | `ContainerSpec` has `cmd`; add `entrypoint` |
| Port mappings | Host:container/proto table, free-port suggestions, the localhost link | create; the existing auto-publisher adds the Windows forward | `taken_resources`, `free_host_port` exist |
| Compose override files | Project list; editor for `compose.yaml` plus override files; "merged result" preview; Up and Down with live output | `docker compose` in the dock container (Alpine `docker-cli-compose`, about 32 MiB), `DOCKER_HOST=tcp://127.0.0.1:2375` | new (process runner and log streaming). **Verified** the package exists in Alpine 3.25 |
| Derived image from a Dockerfile | Dockerfile editor with templates (`FROM x`, `RUN apk add ...`), build with streamed progress, "run it" | `POST /build` with a tar context | new (tar build context, JSON progress). **Verified**: `docker build` worked, API 1.57 |
| Install inside a running container | Package box: detects `apk`, `apt-get` or `dnf` from the container, runs the install with streamed output, then offers commit | exec | `exec_create`, `exec_start_hijacked` exist; the package-manager detection is new |
| `docker commit` | Dialog: repository, tag, comment, author, pause; shows the changes list first; then "run the new image" or "replace this container" | `POST /commit` | new. **Verified**: `docker commit` worked |

New client calls in total: commit, build, archive get and put, changes, volume create and list,
container rename, and a compose runner. Everything else is reuse.

**Terminal.** "Open terminal" on any container runs `foot -e docker exec -it <id> sh` in the
desktop container (3.6). It is a button, not the main path.

## 4. Phases

Each phase ends with something a person can use and with all checks green
(`cargo test`, `cargo clippy -- -D warnings`, release build), like the previous half. Phase 0
is exploratory, so the primary session does it; phases 1 to 5 are implementation briefs for
Haiku 5.5 high subagents (see the delegation memory), one per bullet group.

### Phase 0. Spike: prove a desktop on Bochs (done, see section 10)

By hand on the live engine, with `myvm run docker --gui` (the existing flag) and a throwaway
script.

1. Load `bochs`, `evdev`, `usbhid` in the VM. Start `labwc` + `foot` in a privileged container
   with seatd's builtin backend. Does it become DRM master and draw?
2. Keyboard, tablet pointer and wheel work; key repeat; layout switch; cursor shape and speed.
3. Resolution: boot with EDID size, then resize the window. Does `/sys/class/drm/card0-*/status`
   need a `detect` write and `wlr-randr --custom-mode` to follow? Measure the poller cost.
4. Measure with the HUD: idle CPU, RAM, input to photon, frame pacing while dragging windows
   and scrolling Firefox. Compare to the 25 ms budget.
5. A container with `/tmp/myvm-desktop` mounted draws a window (`foot`, then Firefox from an
   `apk add` image). Check `--shm-size`, fonts, and a zh-TW glyph.

Exit: a recorded go/no-go for A vs B (3.2), a list of the exact kernel/seatd/labwc settings that
worked, measured numbers for section 6, and the answer to R2.

### Phase 1. Desktop service and on-demand window (about 3 to 4 days)

- `machine::vm_config`: `DockerSettings` gains `desktop: bool`, `desktop_size: Option<(u16,u16)>`,
  `x11: bool`, `audio: bool`. Defaults keep today's behaviour (`desktop = false`).
- `docker/desktop.rs` (new): build the `myvm/desktop` image through the build API, create and
  start the `myvm-desktop` container, readiness check (socket exists, compositor answers),
  stop, upgrade. Pure functions for the Dockerfile, container spec and entrypoint so they are
  unit-tested without a VM.
- Engine start passes `--gui-on-demand`. New `ipc` requests `ShowDisplay`, `HideDisplay`, and
  `display` in `Status`. `boot.rs` / `gui.rs` / `frontend::window` get a window that is created
  lazily, hides on close, and re-attaches to the same `GuiBridge`.
- Manager: Docker panel gains a **Desktop** card (status, Open desktop, Settings: size,
  start with the engine, X11 compatibility). CLI: `myvm docker desktop enable|disable|open|status`.
  Tray entry "Open desktop".
- Productise the spike files in `docs/p0-desktop-spike/` (entrypoint, poller, Dockerfile) and
  slim the image from 567 MB: the pixman compositor probably needs neither the Mesa gallium
  drivers nor LLVM (189 MB). Keep `xwayland`, `seatd`, `eudev`, `kmod`, `labwc`, `foot`,
  `wlr-randr`, `grim`, `lswt`.
- Fix the window lifecycle gaps the spike found: the window and process now outlive a guest
  power-off (`boot_gui` waits for the event loop), and closing the window stops the VM. For the
  engine the window must close when the VM stops, and closing it must only hide it.
- Quiet the mouse-stall watchdog when no guest process has the tablet open. It logged a
  55 s "stall" (injected 244, consumed 1) on an idle guest that simply had nothing reading
  `/dev/input`.
- Tests: spec/Dockerfile generators; the IPC request round trip; a state-machine test for the
  card (engine off, desktop off, building, ready, failed); window hide/show unit test through a
  fake `DisplaySource`.

Exit: with a running engine, one click builds the desktop (first time) and opens a window with
an empty labwc desktop and a terminal. Closing the window leaves the engine and desktop running.

### Phase 1b. Dock foundation: the manager runs on the desktop (about 4 to 5 days)

The phase 0b toolkit gates have passed (section 11), so this can start.

- Extract the portable Docker code and the egui panels into shared crates (3.9). The Windows
  manager keeps working from the same code; its tests must stay green, and the move is done
  before any new feature so that review is a pure refactor.
- `apps/myvm-dock`: a Linux front end that opens the containers table (the same panel as on
  Windows, over `127.0.0.1:2375`), with en-US and zh-TW. Event-driven repaint only, so an idle dock
  costs nothing.
- Build pipeline for the Linux binary inside the engine (multi-stage Dockerfile from the spike),
  a script that places it under `assets/` for the installer, and `myvm/dock` image generation from
  it (`docker/dock.rs`: build, create `myvm-dock` with the Wayland volume, host network, a data
  volume and `/srv/myvm`, autostart with the desktop).
- Desktop service change: autostart the dock next to the terminal (`foot` stays), keep the socket
  `chmod 666` rule, add `docker-cli` and `docker-cli-compose` to the dock image.
- Tests: the shared crates' existing unit tests run unchanged; a layout test for the dock panel
  state; image and container spec generators (golden strings).

Exit: with the desktop open, the dock window lists containers, starts, stops and removes them, and
opens a terminal; closing and reopening it is instant; idle CPU is not above the phase 0 baseline.

**Phase 1b progress (2026-12-18, `docker-desktop`; steps 3a committed as `d6c7122`, step 3b uncommitted).**
Step 3a: `crates/dockerkit`, `crates/dockui` (the shared egui UI, behind the `dockui::host` seam),
`apps/myvm-dock` (the Linux dock: containers table, images, apps gallery, terminals; 18 unit tests) and the build
pipeline (`apps/myvm/assets/dock/Dockerfile.build`, `scripts/build-dock.ps1`).
Step 3b: `docker/dock.rs`. The `myvm/dock:<hash>` image is built `FROM ${BASE}` on the desktop image, so it adds
about 144 MB rather than a second 600 MB. `ensure_dock` runs after `ensure_desktop` in `start_engine`.
`remove_desktop` removes the dock container too, so the CLI disable and the manager card both do it.
`myvm docker desktop status` prints a `dock:` line. Installer: `myvm-dock` is an optional WiX component
(`HasDockBinary`). `wix/build-msi.ps1 -Publish` refuses to run without the binary. Tests: 19 new (tag, context tar,
spec and create body, locator order, ensure and status against the fake engine, `buildargs` in `POST /build`).

Live on 2026-12-18 (engine Alpine 3.25, Docker 29.10.2): the first start with the dock built took 88 s, which
includes the dock image build (about a minute of it: `apk add` of the missing packages). A later stop and start
took 24 s, and the dock container was not recreated. `lswt` lists a "MyVM Docker" window. Disable removed both
containers and enable brought both back.

Open: (1) right after a fresh desktop starts, the dock restarted up to three times within about a second
("Could not find wayland compositor"). The restart policy recovers it. The cause is not pinned down. (2) The
manager card's Desktop on/off (`docker_panel.rs`, not touched in this step) calls `ensure_desktop` directly, so
turning the desktop on from the card starts no dock until the next engine start. (3) `scripts/build-dock.ps1
-Image` and the WiX component are not run end to end. (4) A change to `dock_spec` alone does not recreate a running
dock: the image tag covers the Dockerfile, the base and the binary only. (5) The spike's `myvm/dock:latest` (667 MB)
is still on the engine; it can be removed. Left: the dock's own features (phase 2b), the browser for links, and `/srv/myvm`.

### Phase 2. GUI apps and terminals (about 3 to 4 days)

- `Open::Desktop { cmd }` (label `desktop:<json>`) alongside Browser, Shell, None, with
  parse/format round-trip tests like the existing ones.
- Template additions: `gui_packages: &[&str]`, `desktop_cmd`, `x11: bool`, `needs_audio: bool`.
  `docker/appimage.rs` (new): generate a Dockerfile from the template, build through the API,
  tag by content hash, report progress into the existing run-progress UI.
- Runner: add the desktop mounts/env/shm for opted-in containers (3.4); on run, ensure the
  engine and the desktop are up, start the container, then `ShowDisplay`.
- First catalogue entries, each verified live: Firefox, Chromium, GIMP, LibreOffice, VLC,
  a text editor, a file manager, and the "Linux terminal" (a desktop-enabled `ubuntu`/`debian`).
- Terminal: `foot -e docker exec -it <ctr> sh` via the desktop container; wired to the table row
  and to `Open::Shell` when the desktop is on.
- UI: a "Desktop apps" category in the gallery; "Show windows on the desktop" checkbox in the
  custom image run window (default on); "Recreate with desktop" for old containers.
- Tests: the Dockerfile and container-spec generators (golden strings), label round trips,
  runner ordering with the fake Docker API used by `api.rs` tests, i18n key coverage.

Exit: click Firefox in the gallery on a stopped PC and, within the time budget, a Firefox window
is on the desktop. `ubuntu:24.04` from Docker Hub opens a terminal; `apt install -y xeyes &&
xeyes` shows a window.

### Phase 2b. Dock features: the nine jobs (about 8 to 10 days, four slices)

Each slice is one Haiku brief, ships on its own, and has a live check on the dev host. All edits
use the recreate flow described in 3.9.

- **A. Recreate engine and the container form** (environment variables, command and entrypoint
  override, port mappings, named volumes): the spec editor, inspect-to-spec conversion, the
  stop, rename, create, start, remove-old sequence with rollback, rename and volume create/list
  calls. Tests: spec round trips from inspect output, the recreate state machine including a
  failure at each step.
- **B. Files** (config files, bind mounts and files inside containers): archive get and put, a tar
  reader and writer, a text editor with an open and save dialog, `/srv/myvm` handling and the
  "lost on recreate" warning. Tests: tar round trips, path-traversal rejection when unpacking.
- **C. Images** (Dockerfile build, install inside a running container, commit): build context tar,
  JSON progress parser, the package-manager detection (`/etc/os-release`, `which apk apt-get
  dnf`), streamed exec output, changes list, commit dialog and "replace this container".
- **D. Compose** (project list, editor, override files, merged preview, up and down): a process
  runner with streamed output and cancel, compose file storage in `myvm-dock-data`. Tests:
  the argument builder for `-f a.yml -f b.yml`, output line parsing.

Exit: each of the nine jobs is done end to end in the dock without opening a terminal, on a stock
engine, and the container still comes back with its volumes after every recreate.

### Phase 3. Polish that makes it feel native (about 3 days)

- Follow the window size (the poller or the agent from phase 4, whichever the spike chose), DPI
  scale setting (100/125/150/200 %), fullscreen toggle, "fit window" vs "scale to fit".
- Keyboard: layout follows the host (US, zh-TW, others) through `XKB_DEFAULT_LAYOUT`; a guest IME
  (`fcitx5` plus a zh-TW chewing/pinyin engine and Noto CJK fonts) as a switchable add-on,
  because Windows IMEs cannot compose into a guest that receives scancodes.
- Window title/icon, ungrabbed start, grab/release hint, resume the desktop where it was on the
  next open (it never stopped).
- Memory: engine RAM suggestion rises to 6 GiB when the desktop is on (Firefox plus desktop do not fit
  comfortably in 4 GiB with containers running); the settings card warns before the engine is
  restarted for the change.

### Phase 4. Desktop agent: clipboard, resize, thumbnails (about 4 days)

Section 3.8. Adds the agent binary (a small static Rust or Go program, built with the repo, copied
into the desktop image), the forwarded port with the same localhost-only rule as the API, clipboard
sync with a size limit and a setting to turn it off, exact resizing, `grim` screenshots for the
manager, and drag-and-drop file copy through the archive endpoint.

### Phase 5. Audio and extras (as needed)

- Audio: enable the existing HDA device (`audio: true`), `pipewire-pulse` in the desktop
  container, the Pulse socket in the shared volume, per-container opt-in. Mute/volume in the
  manager.
- Shared host folders into containers. There is no virtio-fs or 9p, so this is SMB or a managed
  sync to a volume; needs its own design before it is promised.
- virtio-gpu 2D (PLAN phase 8) to cut copying and enable a proper cursor plane.
- Separate viewer process sharing the framebuffer.

## 5. Interfaces that change

| Where | Change |
|---|---|
| `[docker]` in vm.toml | `desktop`, `desktop_size`, `x11`, `audio`, `agent_port`, `clipboard_sync` (all defaulted, old files still load) |
| IPC (`ipc.rs`) | `ShowDisplay`, `HideDisplay`; `Status.display` |
| CLI | `myvm docker desktop enable\|disable\|open\|status\|term <container>`, `myvm docker run --desktop <image>`, `myvm run --gui-on-demand` |
| Container labels | `io.myvm.open=desktop:<json>`, `io.myvm.desktop=1` |
| `docker/templates.rs` | new fields, `OpenSpec::Desktop`, `Open::Desktop` |
| New files | `docker/desktop.rs`, `docker/appimage.rs`, desktop card in `docker_panel.rs`, strings in `i18n.rs` |
| New crates and binaries (3.9) | `crates/dockerkit` (portable Docker client, templates and state), a UI crate shared by the manager and the dock, `apps/myvm-dock` (Linux, built inside Alpine), `docker/dock.rs` (image and container for it) |
| New Docker API calls (3.9) | `POST /commits`, `POST /build`, `GET` and `PUT /containers/{id}/archive`, `GET /containers/{id}/changes`, volume create and list, `POST /containers/{id}/rename`, compose through the CLI plugin |
| `myvm/dock` container | unprivileged, host network, Wayland volume, `myvm-dock-data`, `/srv/myvm`; no daemon socket and no `DOCKER_HOST` |

## 6. Budgets and acceptance (measured in phase 0, enforced after)

| Metric | Target |
|---|---|
| Input to photon on the desktop | under 25 ms (HUD) |
| Idle desktop, nothing moving | under 5 % of one host core, no VM exit storm |
| Extra guest RAM for the idle desktop | under 300 MB |
| Open desktop with the engine running and the desktop built | window visible in under 3 s |
| First build of the desktop image | under 90 s on the dev network |
| Open Firefox from a cold click (engine off) | engine 30 s + desktop 5 s + app 5 s, with a progress UI throughout |
| Manager UI | never blocks on any of this; every call runs on a worker thread |

## 7. Risks

| # | Risk | Mitigation |
|---|---|---|
| R1 | Compositor cannot become DRM master from a container (VT, seat, permissions) | **Resolved (phase 0).** labwc + `seatd` in a privileged container works. No fallback needed |
| R2 | The guest does not follow window resizes | **Resolved (phase 0).** The kernel re-reads the new EDID on `detect`; a 250 ms poller applies it with `wlr-randr --custom-mode`. The phase-4 agent can replace the poller with a push |
| R3 | Absolute pointer through libinput/wlroots maps wrongly | **Resolved for one output.** The tablet maps 1:1 (500/1280 px reported as 39.06 %). Scaled (HiDPI) setups still need a check in phase 3 |
| R4 | Software rendering is slow for video and WebGL | Documented limitation; llvmpipe thread count tied to vCPUs; virtio-gpu 2D later |
| R5 | RAM pressure (4 GiB default) | Raise suggestion to 6 GiB with the desktop on; show guest memory in the card |
| R6 | CJK input does not work through scancodes | Guest IME add-on (phase 3); fonts bundled with the desktop image |
| R7 | Clipboard and window agent widen the attack surface | localhost only, off-by-default clipboard, size limits, no file paths accepted from the guest |
| R8 | X11 compatibility lets containers snoop each other | Wayland by default, X11 per container |
| R9 | A privileged desktop container is root in the VM | Already true of the unauthenticated daemon; the VM is the boundary, not the container. Same note as docker-runtime.md |
| R10 | The on-demand window changes the process model (event loop on the main thread of a detached process) | Spike it in phase 1 behind `--gui-on-demand`; the headless path is unchanged |
| R11 | Old containers cannot get desktop access | "Recreate with desktop" via commit; say so in the UI |
| R12 | egui over software OpenGL is slow or fails to start in the guest | **Resolved (phase 0b).** About 28 ms per full repaint (egui 6 ms, the rest rasterising), idle cost near zero. Keep repaints event-driven and avoid spinners that repaint continuously, because a continuous repaint uses both vCPUs |
| R13 | egui's text input does not cope with a Chinese IME | **Still open.** Latin typing works. Typing zh-TW needs a guest IME (phase 3) and egui's IME support, which the spike did not test. Paste from the clipboard (phase 4) is the workaround |
| R14 | "Edit" recreates containers and can lose data in the container layer | Commit offer and the `changes` list before every recreate; rename-first, delete-last with rollback; volumes always preserved |
| R15 | The Linux dock binary must be built in the engine, which makes the release build depend on a running engine | A script builds it once per release and the installer ships the binary; CI can do the same in a Linux job later |
| R16 | The dock has write access to everything in the engine (it is the Docker API) | Same trust boundary as the unauthenticated daemon (R9); it runs unprivileged, mounts only the Wayland and data volumes and `/srv/myvm` |

## 8. Decisions

Defaults chosen here; the first three are worth a conscious yes or no. Items 6 to 8 were added
on 2026-12-18 after the user chose the in-desktop manager:

1. **Desktop as a privileged container in the shared engine VM**, not a separate desktop VM or a
   native guest service. (3.2)
2. **The window lives in the engine process and is shown on demand**, not a separate viewer yet.
   (3.3)
3. **Apps are built on demand from Alpine packages**, not mirrored to a registry. (3.5)
4. Wayland first, X11 per container. (3.4)
5. Ship phases 0, 1, 1b and 2 as 0.3.0; the dock features (2b slices A to D) follow as 0.3.1 to
   0.3.4, one slice each; phases 3 to 5 after that. The web desktop entries (3.7) can go into
   0.2.x or 0.3.0 independently.
6. **A native GUI Docker manager on the desktop is the main way to edit containers; `foot` and the
   CLI stay as the backup.** Decided by the user on 2026-12-18 in a side chat ("option 3, foot and
   cli can stay as backup"). (3.9)
7. **Toolkit: egui, sharing code with the Windows manager,** subject to the phase 0b gates.
   (3.9, section 11)
8. **Editing a container means recreating it**, with commit offered first and rollback on failure.
   (3.9)

## 9. Delivery

- Branch `docker-desktop` from `docker-apps` after the tray work is committed or stashed.
- One Haiku 5.5 high subagent per bullet group in phases 1 to 4, each with the exit criterion
  above and the existing check commands; the primary session reviews diffs and does the live
  verification on the dev host (WHPX is available), as in the first half.
- Live checks to repeat per phase: boot the engine, enable the desktop, open it, run an app,
  confirm in the HUD, read a `grim` screenshot (or a framebuffer dump) to prove the window
  actually drew, stop the engine cleanly. Screenshots of the host window via the earlier helper
  failed, so the proof of drawing must come from the guest or the framebuffer, not from a desktop
  screenshot.
- Update README.md (Docker section) and this document's status block at the end of each phase.

## 10. Phase 0 results (2026-12-18)

Run on the dev host (WHPX) with the 0.2.2 release build, `myvm run docker --gui`, the existing
engine VM (Alpine 3.25, kernel 7.3.9-virt, 4 GiB, 2 vCPUs). Files: `docs/p0-desktop-spike/`.

**Verdict: go.** A labwc desktop in a privileged container draws on the Bochs display, takes
keyboard and pointer input from the host window, follows window resizes, hosts Wayland and X11
containers (including Firefox with Traditional Chinese, Japanese and Korean text), and stays far
inside the latency budget. The native OpenRC fallback (3.2 option A) is not needed.

### What worked

| Check | Result |
|---|---|
| Compositor | `labwc` 0.20.3, `WLR_RENDERER=pixman`, DRM master on `Virtual-1` through a `seatd` VT-bound seat, all inside `--privileged` with `/lib/modules` mounted read-only |
| Display | 1280x800 chosen from the EDID at start; `wlr-randr` lists the Bochs modes |
| Input | libinput sees the USB tablet (absolute pointer), the AT keyboard, the PS/2 mouse and the power button. Posting window messages to the MyVM window delivered a click and the text `echo hello from host` into `foot`; the tablet reported 39.06 % / 37.50 % for a click at 500,300 in a 1280x800 window |
| Resize | Window resized to 1100x700, 900x620, 1280x820 and 1000x700 (outer): the kernel re-read the EDID on `echo detect > .../status` and `wlr-randr --custom-mode` made the guest fill the new client area 1:1 (1084x661, 884x581, 1264x781, 984x661). The 250 ms poller in `poller.sh` does this unattended |
| Container clients | A separate container, uid 1000, with the socket volume mounted, drew a `foot` window with `中文 繁體 測試 日本語` |
| Firefox | Alpine `firefox` image, uid 1000, `--shm-size=1g`: first window about 12 s after `docker start` (warm image), full UI and a local page with CJK text and a CSS gradient rendered correctly |
| X11 | `xterm` from another non-root container showed up as a toplevel through Xwayland (`lswt` lists it) |
| Proof of drawing | `grim` screenshots from inside the guest and `PrintWindow` of the host window both showed the desktop. Neither needs the window to be on top |

### Measured

| Metric | Result | Budget |
|---|---|---|
| Input to photon, idle desktop | 2.7 to 3.3 ms, p95 13.2 to 13.8 ms | under 25 ms |
| Input to photon, full-window scrolling terminal | 4.6 ms, p95 13.2 ms, 60 FPS, frame 16.3 ms | under 25 ms, steady 60 fps |
| Host CPU, desktop idle | 5.5 to 7.3 % of one core (window open) | under 5 %, see open items |
| Host CPU, scrolling load | about 250 % of one core (two vCPUs painting in software plus the render thread) | none |
| Extra guest RAM, idle desktop | about 25 to 30 MB (container 25 MB; guest used 175 MB before, 198 MB after) | under 300 MB |
| Firefox | +about 630 MB guest RAM (container 654 MiB), 862 MB used of 3920 MB with the desktop | n/a |
| Desktop image | 567 MB as built in the spike (Mesa and LLVM still to trim) | slim in phase 1 |
| Firefox + noto-cjk app image | 1.17 GB, built in 2 min 15 s | n/a |

### Gotchas to build in

1. **libseat `builtin` is missing in Alpine.** Run the `seatd` daemon and set `LIBSEAT_BACKEND=seatd`.
2. **The Wayland socket is mode 755.** A non-root client in another container fails with "failed to
   connect to wayland; no compositor running?". `chmod 666` the socket after the compositor starts
   (verified: uid 1000 then connects).
3. **Xwayland drops X access control on every restart**, so `xhost +local:` does not stick. Wrap
   Xwayland (`WLR_XWAYLAND=/usr/local/bin/xwayland-ac`, `exec Xwayland "$@" -ac`), and `chmod 666`
   `X0`. X11 stays opt-in per container (3.4).
4. **Mount the shared volumes at the same path in both containers**: the Wayland dir (set
   `XDG_RUNTIME_DIR` to its path in the app) and `/tmp/.X11-unix`.
5. **Kernel modules** load with `modprobe` against the bind-mounted `/lib/modules`; `usbhid` and
   `hid-generic` already auto-load at boot (dmesg shows `hid-generic` bound to "MyVM USB Tablet").
6. **Firefox needs `--shm-size=1g`** and its own profile directory; the unencoded `data:` URL I
   tried first rendered a blank page, a real file rendered fine, so test with files.
7. **Do not poll `grim`.** One capture took 11 s while Firefox loaded both vCPUs. Use `lswt`
   (`wlr-foreign-toplevel`) for cheap window lists and time-to-first-window checks.
8. **Piping from PowerShell sends CRLF** into `docker exec ... sh -s` and breaks scripts. The
   product code builds scripts and specs as strings with `\n` and passes them through the API.
9. The window and process **stay open after a guest power-off** (`boot_gui` runs the event loop
   until the window closes), and **closing the window stops the VM**. A silent exit during the
   spike was most likely someone closing the window: GUI mode reports a `Requested` stop as a
   success without printing anything. Both are phase 1 work (3.3).
10. The mouse-stall watchdog logs a long "stall" when the guest has not opened `/dev/input`.
    Harmless but noisy; quiet it (phase 1).
11. `wgpu_hal::vulkan` logs "Unrecognized present mode" about every 12 s. Cosmetic.

### Changes to the plan

- 3.2: **container design confirmed**; option A dropped.
- R1, R2, R3 resolved (section 7). Poller first, agent later for R2.
- Phase 1 gains the image slimming, the window lifecycle fix and the watchdog change (section 4).
- Budgets: heavy apps get 15 s to first window instead of 5 s; "idle under 5 %" needs a headless
  baseline (below) before it is enforced.

### Still open for later phases

- Host CPU baseline of the engine with **no** window attached, to see what the desktop really costs
  (the 14.1 % fbcon-only reading right after stopping the container was noisy).
- HiDPI scale, scale-to-fit, fullscreen.
- Whether the `gles2` renderer on llvmpipe beats pixman for heavy apps; GL for WebGL in app images.
- Exact resize latency (busybox `date` has no nanoseconds; log from the poller with `/proc/uptime`).
- Clipboard, audio, drag-and-drop, guest IME (phases 3 to 5).

## 11. Phase 0b results: toolkit spike for the in-desktop manager (2026-12-18)

Question from the side chat: native egui app on the desktop, or something Linux-native? A minimal
eframe app (`docs/p0-desktop-spike/egui-spike/`: heading, button, multiline text box, a 300-row
table with Stop and Remove buttons and `中文 繁體 測試`) was built inside Alpine in the engine and
run as an unprivileged container on the phase 0 desktop.

**Verdict: egui is viable. Decision 7 stands.**

| Gate | Result |
|---|---|
| Starts and renders | Yes. `GL_RENDERER llvmpipe (LLVM 23.1.5, 256 bits)`, OpenGL 4.6 core, Mesa 26.3.1, winit on Wayland; the window appears in `lswt` |
| Frame cost, full-window continuous repaint at 1000x640 | Non-virtualised 300-row table: 45 to 56 ms per frame (18 to 22 fps). Virtualised rows (`show_rows`): 28 to 31 ms (32 to 36 fps), of which egui's own CPU is about 6 ms and the rest is software rasterising and compositing. vsync on or off makes no difference |
| Idle cost | The container used 0.00 % CPU and 85 MiB RAM. Host CPU with the window open rose about 2.4 points over the desktop alone (14.8 to 17.2 % of one core; the baseline itself drifts between about 5 and 15 %, see open items) |
| Pointer and keyboard | Three clicks on a button gave `clicks: 3`; clicking the text box and typing `hello docker 123` showed the text |
| CJK | Boxes with egui's built-in fonts; correct once `/usr/share/fonts/noto/NotoSansCJK-Regular.ttc` (Alpine `font-noto-cjk`) is loaded with `FontDefinitions` |
| Image size | Runtime image 182 MB (Mesa, wayland libs, Noto CJK, DejaVu) |
| Chinese IME | **Not tested.** Open (R13) |

What it means for the build:

1. **The Linux binary must be linked dynamically against musl** (`RUSTFLAGS="-C target-feature=-crt-static"`)
   or it cannot load `libEGL`/`libwayland` at run time. Needs `mesa-egl mesa-gles mesa-gl
   mesa-dri-gallium mesa-gbm libxkbcommon wayland-libs-client wayland-libs-egl wayland-libs-cursor
   libgcc xkeyboard-config` in the runtime image.
2. **A cold build in the engine takes about 17 minutes** (2 vCPUs, about 300 crates). Do not rebuild
   dependencies per change: with a cached dependency stage an edit rebuilt in 8 to 15 s. Put the
   build in a multi-stage Dockerfile whose first stage builds dependencies from the manifests
   alone, `docker build --target build` to reuse it, and keep the binary as a release asset
   (R15). A `rust:alpine` pull adds about 1 GB to the engine's disk while it is there.
3. **Virtualise long lists** (`ScrollArea::show_rows`) and **repaint on events only**. A spinner
   that calls `request_repaint` every frame saturates both vCPUs.
4. **Load a CJK font from the image**; the Windows manager uses a system font for zh-TW today.
5. **Host networking works for an unprivileged client**, so the dock reaches `127.0.0.1:2375`
   directly. The desktop container also ran fine with `--network host`.
6. **Measure responsiveness with the app's own frame time, not the HUD.** The HUD's
   input-to-photon number stops at the next framebuffer change, and the compositor moves the
   pointer in about 3 ms whatever the app does.
7. Test helpers: the title pattern in `docs/p0-desktop-spike/tools/*.ps1` now matches only the
   VM window (`MyVM*F12: HUD*`). A bare `MyVM*` also matches other windows whose title starts the
   same way and captures the wrong one.

What the side chat asked to have checked, now verified on the engine (Docker 29.10.2, API 1.57):

| Item | Result |
|---|---|
| `docker commit` | Works (`POST /commit`) |
| File copy in and out of a container | `docker cp` worked both ways (archive `GET` and `PUT`) |
| Build from a Dockerfile | Works (`POST /build`); a two-line derived image (`FROM alpine:3.25`, `RUN echo`) built and was removed |
| Compose | Not in the engine image. Alpine 3.25 has `docker-cli-compose` (about 32 MiB) and `docker-cli-buildx`; the dock image carries them |
| Daemon access from the dock | The client in `docker/api.rs` uses TCP only, so host networking replaces both `DOCKER_HOST` and a socket mount |

## 12. Phase 1 results (2026-12-18)

Delivered on `docker-desktop`: the `myvm/desktop` image built through the engine's build API, the
`myvm-desktop` container service (`docker/desktop.rs`), `--gui-on-demand` with `ShowDisplay` and
`HideDisplay` over the IPC, the CLI (`myvm docker desktop enable|disable|status|open|term`,
`myvm ctl <vm> display show|hide|status`), the manager's Desktop card and the tray's "Open desktop".

Checked live on the real engine: cold start with the desktop 103 s (image build included), warm start
about 23 s; `display show` shows the live frame (not black); closing the window only hides it;
`show` while visible raises it and keeps its size; sizes outside 320 to 4096 are refused; `desktop
disable` removes the container and keeps image and volumes; `desktop_x11 = false` recreates the
container without the X11 volume; an engine idle for 20+ minutes with no window logs no watchdog
noise and has no 60 s timeout; `myvm docker stop` takes 5 s.

Found and fixed:

- **Stop took 16 s.** `entry.sh` is PID 1 and ignored SIGTERM, so Docker waited its 10 s grace. It now traps TERM.
- **Docker sends `"ExitCode": null` for an exec that is still running.** `exec_exit_code` parsed it as
  `i64` and failed; the readiness poll then misreported a slow desktop start. It is now `Option<i64>`.
- **The poller was the whole idle cost.** Re-reading the EDID (`echo detect`) is expensive: about 5
  points of one host core at 4 polls a second. The engine alone idles at about 6 %. The poller now
  polls once a second, and at 4 a second for 4 s after a change (a resize drag gives a run of
  changes), and uses `read` instead of forking `head`. The desktop now adds about 1.5 points (7.5 %
  against 6.1 % with no poller), and a resize is applied within about 1 s. The 5 % idle budget in
  section 6 is therefore not met by the engine VM itself (about 6 % with no desktop); that is a
  separate item (timer and guest idle wakeups), not the desktop's.

Image size: **570 MB to 511 MB** by dropping `libinput-tools` and `evtest` (they pulled in Python).
Dropping Mesa and LLVM, as the plan hoped, does **not** work: `wlroots` depends on `mesa-egl` and
`xwayland` on `mesa-gbm`, and `libEGL` links `libgallium`, which links `libLLVM`. A multi-stage build
that deleted them gave a 243 MB image, but `libEGL` failed to load ("symbol not found") and `labwc`
never started. Revisit only with a wlroots built without EGL, which Alpine does not ship.

Still open: plain `--gui` mode was not re-run after the window change; Chinese input in the dock (R13).

## 13. Phase 1b results (2026-12-18)

Delivered: `crates/dockerkit` (portable client, state, run, publish planner, terminal helpers),
`crates/dockui` (theme, icons, i18n, the apps gallery and container list, behind `dockui::host`),
`apps/myvm-dock` (the Linux Wayland client), `scripts/build-dock.ps1`, the `myvm/dock` image on top of
the desktop image, and `docker/dock.rs`, which starts the dock with the desktop.

Checked live on the real engine: the Linux binary built inside Alpine on the first try (14.7 MiB, about
25 min cold); the dock window lists containers with the same look as the Windows manager; Terminal on a
container opens `foot -e docker exec -it ...` on the desktop; the dock idles at 0.03 % guest CPU and
63 MiB, which is about one point of host CPU; the dock image adds 144 MB to the shared desktop base; it
starts with the engine and the desktop (`dock: running`), with no restart loop.

Found and fixed: the dock raced the entrypoint's `chmod` on the Wayland socket and restarted three times
("Could not find wayland compositor"). The desktop now writes `/run/myvm/wl/ready` after the chmod, and
the host waits for that file instead of for the socket.

Known gaps, none blocking:

- The dock's restart policy is `unless-stopped`, so closing its window re-opens it within a second. A way
  to reopen a closed dock belongs with the launcher in phase 3.
- No browser in the dock image: "Open" on a web link does nothing. Phase 2 adds Firefox as an app.
- The gallery says "Docker is stopped. Running an app starts it automatically" when the engine is
  unreachable; inside the dock that wording is wrong. Needs a `dockui` flag.
- The dock is dark only, and Chinese input (R13) is untested.
- A change to `dock_spec` alone does not recreate a running dock (the tag covers Dockerfile, base and binary).
- Not run end to end: the WiX build, and `build-dock.ps1 -Image`.

## 14. Phase 2 results (2026-12-18)

Delivered: `Open::Desktop` (label `desktop:<json>`), `AppTemplate.gui`, app images built on the engine
`FROM` the running desktop image plus `apk add` (tag from a content hash, so they share its Mesa,
Wayland and font layers), the desktop mounts, environment and 1 GiB shared memory for GUI containers,
no restart policy for them, `dockui::host::{prepare_desktop, show_desktop, desktop_available}`, a
"Desktop apps" gallery category first, and a "Show windows on the desktop" option on the custom-image form.

Run live on the real engine with `myvm docker run <id>` (the window appears and the display is shown
automatically); first run includes the image build:

| App | First run | Window | Notes |
|---|---|---|---|
| Firefox | 82 s | "Welcome to Firefox" | content sandbox warnings only |
| Mousepad | 37 s | `*Untitled 1 - Mousepad` | |
| PCManFM | 23 s | `pcmanfm` | |
| Chromium | 102 s | `Chromium` | needs `--no-sandbox` as root; DBus errors are harmless |
| VLC | 104 s | `VLC media player` | needs the `vlc-qt` package, `vlc` alone is console only |
| LibreOffice | 146 s | `LibreOffice` Start Center | needs `libreoffice-gtk`; without it "Failed to open display" |
| GIMP | 57 s | `GNU Image Manipulation Program` | |

With all of them open the guest used under 300 MB for the apps (GIMP 83 MiB, LibreOffice 48 MiB at the
Start Center). The engine disk is 30 GB; the 30 images (12 GB, 73 % of it reclaimable) show that the app
images add up, so an "unused images" cleanup belongs in the manager (phase 3).

Not done, by decision: the Windows Terminal button still opens a Windows console. `myvm docker desktop
term <container>` opens `foot` on the desktop; making the button choose between them is a phase 3
setting, because a console is the better default for a Windows user. Not done yet: "Recreate with
desktop" for old containers (it is the recreate flow of phase 2b slice A), audio (phase 5), and clicking
the gallery in the Windows manager was not driven by hand: the CLI path and the unit tests cover the
same launch code.

## 15. Phase 2b slice A results (2026-12-18): edit a container by recreating it

Delivered: `dockerkit::{edit, recreate, editor_state}` and the Edit window in `dockui`
(`container_editor.rs`), shared by the Windows manager and the dock. An Edit button on every row opens
tabs for General (name, restart policy, tty), Environment (masked secrets, Paste .env), Command
(entrypoint and command), Ports and Volumes (named volumes from the engine, binds). Review shows the
diff and the warning about files that live only in the container; apply runs stop, rename aside,
create, start, wait, remove old, with a rollback at every failure point. "Recreate with desktop" adds
the desktop mounts, environment, shared memory and label to an existing container.

Checked live on the real Docker 29 engine: an ignored test (`crates/dockerkit/tests/live_recreate.rs`)
changes env and a port, keeps the named volume, labels and restart policy, and rolls a bad image back to
the same running container; then, in the dock window on the desktop, a container was edited by mouse
(Edit, Environment, Add variable, Review changes, Recreate: the new variable and the kept volume and port
are on the new container) and "Recreate with desktop" added the Wayland environment (the review listed the
variables, the two volumes, the label and 1 GiB of shared memory).

Known limits: the form shows only the variables a container sets itself (the image's are inherited);
anonymous volumes are not re-attached (they stay behind as dangling volumes); taken host ports come from
running containers only (a clash on a stopped one is caught by the rollback); the window cannot reorder
rows; engine error text is English. Commit-before-recreate arrives with slice C.

## 16. Phase 2b slice B1 results (2026-12-19): files engine for container file editing

Delivered (engine only, no UI): `dockerkit::tar` reads USTAR, pax and GNU archives (long names, base-256
sizes, checksum checks, and path cleaning that rejects absolute paths, `..`, backslashes, drive prefixes
and NUL) and writes names longer than 100 bytes through the prefix field, plus directories and symlinks.
`dockerkit::api` gains `stat_path` (a HEAD request whose base64 `X-Docker-Container-Path-Stat` header
is decoded), `get_archive`, `put_archive`, `exec_capture` (stdout and stderr demultiplexed, output capped
at 1 MiB) and a case-insensitive response header accessor. The new `dockerkit::files` module has a
`FileEngine` trait with a `Live` implementation and an in-memory `Fake` for tests; it validates paths
inside a container, reads and writes text while keeping line endings and the final newline, lists
directories, follows symlinks, detects where a file persists (volume, bind or layer) and exports a file
from a container into the dock's `/srv/myvm`. `FileSession` is the editor state machine, with typed
problem kinds. `edit::add_config_bind` adds a config-file bind to a container form. `dock.rs` binds
`/srv/myvm` read-write into the dock (`SRV_MYVM`), and `dock_needs_recreate` recreates a running dock
that lacks that mount. `DOCK_CONTAINER` moved into dockerkit's `common` module.

Checked: unit tests only. `cargo clippy --workspace --all-targets -- -D warnings` is clean, and
`cargo test --workspace` gives 929 passed, 0 failed, 6 ignored (837 passed before this slice). No live
test was added, and no engine was started or stopped and no container was touched.

Not verified live: the exec stream closing behaviour, `CreateMountpoint` creating a missing host folder
for a bind, the export into the dock's `/srv/myvm`, and the archive endpoints on the real engine.

Decisions and limits: `create_body` sets `BindOptions.CreateMountpoint` on every read-write bind, so
docker.sock-style binds are affected too. `unpack` returns only the entries it keeps; hard links, devices
and FIFOs are dropped without a count. Exceeding the exec output cap is an error, not truncation. Saved
files are owned by root (archive uid 0), and saves have no conflict detection (the last write wins). The
engine returns 404 for both a missing container and a missing path, so `stat_path` reports both as
`None`. `list_dir` refuses symlinks instead of following them. A backup name for a config file keeps its
extension (`nginx-2.conf`). A running dock without the `/srv/myvm` mount still shows as Running in the
status until `ensure_dock` recreates it.

## 17. Phase 2b slice B2 results (2026-12-19): file editor window and keep as config file

Delivered: `dockerkit::file_editor_state`, a pure state module around the B1 `FileSession` (places, the
container's context, folder listing, new-file step, symbolic-link follow, and the config-file copy). The
engine additions are `FileError::AlreadyExists`, `files::covering_mount`, `files::encoded_len` and
`files::export_new_config`, which refuses to overwrite a file already at the destination on the dock.
`edit::is_config_bind` and `EditorState::apply_config_bind` add a config-file bind to a container form,
and `ContainerAction::Restart` restarts a container after a save. The window itself is
`dockui::file_editor` (`file_editor.rs`), shared by the Windows manager and the dock.

Entry points: a Files button on every container row (also for a stopped container, where listing waits
for a running one but a typed path still opens), an Open button on each volume row of the container
editor's Volumes tab, and Browse files on its review screen when there are changes.

The window has a path bar (Enter or Open: a folder browses, a file opens), a Places list (each mount, the
working directory, `/etc`, `/`), a folder listing with `..`, and a monospace text editor that scrolls both
ways. Save, Save and restart (running containers only), Revert and Close are at the bottom; Ctrl+S saves
while the text has focus. Unsaved edits ask before the window leaves the file, reloads or closes. A missing
file opens locked behind "Create this file"; a symbolic link offers "Follow the link". A file on a read-only
volume or read-only bind is shown read-only and cannot be typed in.

Keep as config file copies the file to `/srv/myvm/<container>/<file name>` on the dock, with a number before
the extension when another container already binds that name. The copy is refused when the file is in a
named volume, is already under `/srv/myvm`, has unsaved edits, when the dock is stopped or lacks the
`/srv/myvm` mount, or when the container name cannot name a folder. After a successful copy the file editor
asks the container editor to add a bind from that copy to the same path. The bind is applied on the review
step, which shows a hint that the file now lives in `/srv/myvm`. The file editor never changes the
container itself.

Strings: every visible string is in en-US and zh-TW. Typed errors and labels come from `dockui::i18n`
(`file_error_text`, `path_problem_text`, `file_problem_text`, `open_error_text`, `config_block_text`,
`config_path_problem_text`, `persistence_label`, `save_status_text`, `file_stats_text`, `place_label`,
`config_copy_intro`, `config_bind_hint`, `file_read_only_text`). Engine messages pass through unchanged. The
window's buttons and short labels use inline `pick`, as the container editor does. A config bind in a diff
reads "Config file /srv/myvm/… -> /etc/… added" (zh-TW: 已新增設定檔).

Checked: unit tests only. `cargo clippy --workspace --all-targets -- -D warnings` is clean. `cargo test
--workspace` gives 979 passed, 0 failed, 7 ignored (929 passed, 0 failed, 7 ignored before this slice). The
window draws in both locales and both themes in every state the tests reach: no file, read-only, editing,
new file, listing, symbolic link, config dialog, and the unsaved-changes question. No live test was added,
no engine was started or stopped, and no container was touched.

Not verified live: reading and writing through the archive endpoints from the window, the restart after a
save, the folder listing, following a link, the copy into the dock's `/srv/myvm`, and the bind that the
container editor applies. These need the live check.

Decisions and deviations from the brief:
- `ContainerAction::Restart` (`POST /containers/{id}/restart`) was added; the brief assumed it existed. Both
  hosts have its done message.
- `AppsRequest::OpenFiles` and `AppsRequest::ConfigBind` carry the container name, since the windows are titled
  by it and the container editor is opened by it. `ConfigBind` also carries `read_only`, which the file editor
  always sets to false.
- A read-only volume blocks editing as well as a read-only bind (both are found through `covering_mount`).
- A config bind waits while the container editor is loading or editing. If that window is applying or done,
  the bind waits for the next time the form is editing; if the window is closed first, the bind is dropped.
  This is a limit of this slice.
- `export_new_config` refuses to overwrite a leftover file on the dock, so a copy never replaces an unbound
  file silently.
- No line-wrap toggle: long lines scroll sideways.
### 17.1 Slice B live results (2026-12-19)

Run on the real engine (Docker 29.10.2) after a release build and a rebuilt dock image (`myvm/dock:863961b728c5`).

- `crates/dockerkit/tests/live_files.rs` (ignored test, `rtest-files*` containers) passed: read, edit with the mode kept,
  create with parents, error variants, `list_dir`, `persistence_of` on real inspect output, and `export_to_srv`.
- `ensure_dock` recreated a running dock that lacked the `/srv/myvm` bind; `CreateMountpoint` made the missing folder.
- By mouse in the dock window on a throwaway nginx container: Files opened the window with the Places list and the folder
  listing; typing `/etc/nginx/conf.d/default.conf` loaded it (45 lines, UTF-8, LF); the badge said "Container layer: lost
  when the container is recreated…"; typing marked the title dirty and enabled Revert and Save and restart, and disabled
  "Keep as config file…"; Save wrote the file (`grep` in the container saw the edit, the result line said "Saved.").
- "Keep as config file…" proposed `/srv/myvm/rtest-files/default.conf`; Copy put the file in the dock's `/srv/myvm` (on the
  engine's filesystem) and opened the container editor on the Volumes tab with the new bind row. The review screen said
  "Config file /srv/myvm/rtest-files/default.conf -> /etc/nginx/conf.d/default.conf added", the "14 files will be lost"
  warning, and the hint. Recreate gave a container whose only mount is that bind and whose file still held the edit.
- Fixed after the check: saved files had mtime 1970 (the tar writer's default); `write_file` and `export_to_srv` now stamp
  the current time.
- Seen, not fixed: the dock cannot delete the root-owned files it exports (it runs unprivileged), so cleanup needs a
  throwaway container (`docker run --rm -v /srv/myvm:/s alpine rm -rf /s/<name>`); a future "forget config file" action must
  use the archive API or a helper container. The dock window opened partly off-screen after an engine restart at a 125 %
  host scale (guest 1600x1000 shown in a 1280x800 logical window); phase 3 (window placement and DPI) covers it.
- Test harness note: at 125 % host scaling, injected client coordinates map to guest pixels at 1.25x, and `PrintWindow`
  only captures the top-left logical area; use `grim` inside the desktop container and `docker cp` for a full screenshot.

## 18. Phase 2b slice C1 results (2026-12-19): images engine (install, commit, build, replace)

Delivered (engine and state only, no UI; the C2 brief covers the windows). `dockerkit::api` gains `CommitSpec`,
`commit_path` and `commit_container` (`POST /commit`, `pause` on by default in the form), the validators
`valid_image_repo` and `valid_image_tag`, `exec_create_as` and `exec_capture_as` (environment and user), and
`exec_stream`, which passes stdout and stderr chunks on as they arrive (`FrameDecoder` for the framed stream, `LineSplitter`
for lines, with `\r` progress lines reduced to their last segment). `container_changes_summary` counts added, modified
and deleted paths. Builds take `BuildOptions` (no cache, pull) and return the image id, from the aux event when the engine
sends one and otherwise from the `Successfully built` line. A build or exec can be cancelled with `CANCELLED`.

New modules: `pkgmgr` detects the package manager (apk, apt-get, dnf, yum, zypper) from `/etc/os-release`, falling back to
a probe, validates package names, builds install and remove steps (apt refreshes its index first and runs
non-interactive; names come after `--`), and runs them through `PkgEngine` with an `InstallSession` state machine.
`log_buffer` keeps the newest 5000 lines and counts the dropped ones. `commit_flow` holds the commit form (default repository
`myvm/<container>`, tag `latest`, pause on), its validation, the changes view (`/proc`, `/sys`, `/dev`, `/run` and `/tmp` are
hidden until asked for), Dockerfile instruction helpers, `replace_container_image` and `commit_then_recreate`. `dockerfile`
stores projects in `/srv/myvm/dockerfiles/<name>/Dockerfile` through the files engine, deletes them as root, offers four
templates (alpine, debian-slim, node, python), lints a Dockerfile, reads its `FROM` lines, and runs builds (`BuildForm`,
`run_build`, `BuildSession`). `editor_state` gains `keep_layer_changes` (refused unless the container has changed files),
the commit form, `commit_problems`, and `committed_image`. With the flag on, `run_apply` creates the new volumes, commits,
and recreates from the new image.

Checked: unit tests only. `cargo clippy --workspace --all-targets -- -D warnings` is clean, and `cargo test --workspace`
gives 1071 passed, 0 failed, 8 ignored (979 passed, 7 ignored before this slice). The one new ignored test is
`crates/dockerkit/tests/live_images.rs`; it installs `jq` in an `rtest-img` container from `nginx:alpine`, commits it as
`myvm/rtest-img:t1`, builds `FROM myvm/rtest-img:t1` running `jq --version`, and replaces the container's image. It was
not run, and no engine was started or stopped and no container was touched.

Not verified live: the install and its streamed output, the commit endpoint's `pause` and `changes` handling, the build
stream's aux id and cancellation, `exec_stream` closing on cancel, and the image replacement on the real engine.

Deviations and limits:
- Resolved in C2: `RecreateStep::Committing` is the first step of a keep-my-changes apply, and a failed commit is reported
  as `RecreateError` with step `Committing`, `rolled_back` true and no kept name. The stepper shows the commit step.
- Resolved in C2: `run_apply` returns an `ApplyRun` with the committed image, so `committed_image` is known after a failed
  recreate and after a failed inspect too. The Failed screen says "The changes were saved as image <tag>".
- `replace_container_image` takes an extra image-inspect closure, so the environment an image brings can be told apart
  from the container's own (the same rule as the editor form).
- `InstallSession` stores success as `Phase::Done(InstallOutcome)`, not `Done { ok }`; a failure is `Phase::Failed`.
- The package probe runs a `sh -c` loop over the managers in a fixed order, not `command -v a b c`. Its behaviour on
  non-Alpine images is covered only by unit tests of the probe's command and its result parsing.
- Cancelling `exec_stream` closes the connection. The command keeps running in the container, since the engine does not
  stop it.
- `commit_problems` does not check whether the tag exists, because it does not know the image list. The UI has to warn
  about that (`CommitProblem::TagExists` is a warning).
- The volumes for a keep-my-changes apply are created before the commit and report no progress, so a failed volume
  creation is still reported before anything is stopped.

## 19. Phase 2b slice C2 results (2026-12-19): image windows (install, commit, build, keep my changes)

Delivered: the windows over the C1 engine and state, all in `dockui` and shared by the Windows manager and the dock.
Nothing in `apps/` changed: the hosts route every new request through `AppsUi::dispatch`.

- Container row: a "…" menu (tooltip "More actions") with "Install packages…" (running containers only) and
  "Commit as image…". The menu is text, not a new icon.
- Install packages (`install_window`): one window per container. It reads the package manager, takes a package box
  that checks names as the user types, streams the install's output into a log, offers Cancel while it runs, and says
  when the change persists (or not) after a restart. When the install succeeds, "Commit these changes…" opens the
  commit window for the same container. The window stays open while the install runs.
- Commit as image (`commit_window`): one window per container. It lists the changes (noisy system paths hidden until
  asked), shows the commit form (repository, tag, comment, author, pause), and warns when the tag already exists. The
  "Advanced" box holds the image's instructions; quick-insert adds a CMD, ENV, EXPOSE, WORKDIR or LABEL line from a kind
  selector and two fields, and the engine checks each line. After a commit the window offers "Run a new container from
  it" (opens the Docker Hub run form prefilled with the image), "Replace this container" (asks first, then shows the
  recreate steps), and "Close". A failed replacement says whether the old container is back and offers a retry when it
  rolled back. The window stays open while a commit or a replacement runs.
- Build image (`dockerfile_window`): opened from "Build image…" in the Images header, enabled when the engine runs. It
  lists the projects in `/srv/myvm/dockerfiles` when the dock runs; otherwise it works unsaved, with the reason shown.
  New (asks for a name), Delete (asks first), the four starter templates inserted at the cursor, the lint list, the base
  images, a tag, No cache, Pull, Save, Build with a log, Cancel, and after a build "Run it" and "Build again". Switching
  projects with unsaved text asks first.
- Container editor: "Keep these changes" on the General tab (only when the container has changed files), with a
  compact commit form (repository, tag, comment). The confirm step says which image the container is committed as. The
  steps list starts with "Committing the container to an image". The Done and Failed screens say where the changes were
  saved when a commit ran.
- `AppsRequest` gains `InstallPackages { id, name }`, `CommitContainer { id, name }`, `BuildImage` and
  `RunPrefilled { image }`. `AppsUi` keeps the install and commit windows (one per container, focused when reopened,
  polled each frame, pruned when closed) and the Dockerfile window (at most one).

Engine and state changes: `RecreateStep::Committing` is first in the enum. `commit_flow` reports it before the commit, and
`commit_failure` builds the error with that step. `editor_state::run_apply` returns `ApplyRun { committed, result }`, so
the committed image is kept when the recreate fails. `pkgmgr` gains `draft_problem`, `can_start`, `can_cancel` and
`ready_again`. The two new state modules are `commit_window_state` (phases, buttons, the commit form, the changes
view, the replacement steps) and `dockerfile_window_state` (storage, projects, the text and build box, buttons). The
i18n texts for all of these are in `i18n.rs`, in English and Traditional Chinese.

Checked: unit tests only, with no engine started or stopped and no container touched. `cargo clippy --workspace
--all-targets -- -D warnings` is clean. `cargo test --workspace` gives 1127 passed, 0 failed, 8 ignored (section 18
recorded 1071 at the end of C1; the brief's baseline was 1072). The tests cover: the button enable matrix of each window
per phase; install sessions with a fake streamed install; the commit form (TagExists warning, the form locks during a
commit, a failed commit that keeps the form for a fix, the replacement steps and the retry); the Dockerfile window's
storage modes, save, delete, build and the stopped-dock case; `editor_state` for the Committing step and the committed
image after a failed recreate; i18n completeness for the new keys in both languages; and an egui render smoke test per
new window in both locales and themes (the same pattern as the file and container editors).

Not verified live: all of it on a real engine. Specifically: the package install and its streamed output, the commit
endpoint's `pause` and `changes` handling, a commit followed by "Run a new container from it", the build stream and its
cancel, the image replacement from a commit, and the keep-my-changes apply end to end. The live test
`crates/dockerkit/tests/live_images.rs` exists from C1 and was not run. The render tests check only that the screens draw
without panicking; the layout has not been looked at on screen.

Deviations and limits:
- The new requests carry the container's id as well as its name, so two containers with the same name stay apart.
- "…" is text, not an icon; no icon was added for the menu.
- The lint list is a list only: clicking a lint line does not move the cursor to it.
- `commit_problems` in the container editor does not check whether the tag exists (the editor has no image list). The
  commit window does check it, against the images the engine lists.
- "Run a new container from it" reads the image's ports and environment (the same as choosing it in Docker Hub) before
  the run form is shown, so it needs a running engine; the request is only raised from a window that already needs one.
- If the worker thread dies during a keep-my-changes apply, the failure reports no committed image, since the worker did
  not say whether the commit ran.
- Cancel sets a flag that `run_build` checks while the build stream arrives; the build's connection then closes, and the
  C1 notes say the engine stops the build when that happens. Not checked live.
- Closing the Dockerfile window or an install window while it runs keeps it open. Closing a commit window while it
  replaces the container keeps it open too, so the recreate is not left without a window showing its steps.

### 19.1 Slice C live results (2026-12-19)

Run on the real engine after a release build and a rebuilt dock image, by mouse in the dock window.

- `crates/dockerkit/tests/live_images.rs` (ignored) passed: apk detection, streamed install of `jq`, changes list,
  commit, Dockerfile build from the commit, replace-image.
- The live test found a real bug in `recreate`: called with a container **name**, it removed the new container (the name
  moved to it after the rename) instead of the old one. `recreate_with_timing` now resolves the id from the first inspect
  and uses it for every later call; regression test added. The editor always passed ids, so it was never hit there.
- Install window: detected `apk`, installed `jq nano` with the output streaming into the log, "Installed. 1 step ran.",
  then "Commit these changes…". Note: the package box shows a hint (`jq curl nano`) that is not a value, so Install stays
  disabled until something is typed.
- Commit window: 14 added, 21 modified, 0 deleted listed; form proposed `myvm/<name>` and a timestamp tag; Commit made the
  image; "Replace this container" showed the explanation and "Replace now"; the new container ran from the commit and
  still had `jq`.
- Build image window: Insert template, New project; **found and fixed**: creating a project folder ran `mkdir -p` as the
  dock's unprivileged user and failed on `/srv/myvm` (root-owned). `write_file` with `create_parents` now makes the
  missing folders in the same archive (the engine unpacks as root), also for stopped containers. After the fix the project
  was saved to `/srv/myvm/dockerfiles/app/Dockerfile`, Build streamed the log and tagged `myvm/app:latest`, Run it opened the
  Run dialog with the image filled in, and Delete project removed the folder (as root through exec).
- Container editor "Keep these changes": with TTY toggled on a container holding a new file, the review screen said 16 files
  would be lost and that the container is committed first; Recreate gave a container with TTY on, the old environment,
  and the file intact; the done screen said "The changes were saved as image …".
- Seen, not fixed: the review screen shows the red "files will be lost" line even when Keep is ticked (it should be
  softened then); the dock image from every rebuild stays on the engine (718 MB each, five so far), so the unused-image
  cleanup in phase 3 matters; cancelling a build was not exercised.

## 20. Phase 2b slice D1 results (2026-12-19): compose engine (projects, files, preview, up and down)

Delivered (engine and state only, no window; the D2 brief covers the window). Nothing in `crates/dockui` or `apps/`
changed.

`dockerkit::compose` (new) stores projects under `/srv/myvm/compose/<project>/` with the files engine, the way
Dockerfile projects are stored: `compose.yaml` (always first and always active), override files `*.yml` or `*.yaml`
(any name but `compose.yaml`), an optional `.env`, and `myvm-compose.json` with the ordered active list. Deleting a
file or a project runs `rm` as root through `dockerfile::RootExec`. `list_projects` lists a folder without
`compose.yaml` as broken; `load_project` keeps only listed names that are override files in the folder. Templates:
two projects (web and database with `.env`, and a single service) and three override files (publish another host
port with `!override`, extra environment variables, a bind-mounted config file). `lint_yaml` is a light check (an
empty file, tabs used for indentation, no `services:` in a main file, duplicate top-level keys, and the obsolete
`version:` key as information only). It is not a YAML parser; `docker compose config` is the real check.

Running: `compose_argv` builds the argv for up, down, stop, start, restart, pull, ps, config and logs, with the
`-f` files in order and `--progress plain` before up, down and pull. `compose_env` sets `DOCKER_HOST`, colour and menus
off, and `HOME=/tmp`. `ComposeEngine` has a `Live` implementation (exec in `myvm-dock`, streamed through
`api::exec_stream`, captured through the new `api::exec_capture_env`) and a fake for tests. `run_action` streams
each line with `classify_line` (progress, error, warning or plain) and returns `ComposeError` for a stopped dock,
an engine failure, a cancel, a non-zero exit (with the last error line) or an invalid name. `ComposeSession` holds
the phase and the `LogBuffer`. `parse_ps_json` reads both `ps` shapes (one object per line, or one array) and the
`Publishers` or `Ports` fields. `summarize`, `parse_config_problem` and `merged_preview` are the parsers for the
status and preview.

`compose_window_state` is the pure UI state: the project list, the editor's dirty tracking, `set_active` and
`reorder_up`/`reorder_down` (the main file is always first and active), the `can_run` rules with `ProblemKind`
(no project, dock stopped, busy, broken, unsaved for up and config, and the `down --volumes` confirmation), the
preview state, the status refresh (every 5 s, not while an action runs, and refreshed at once after one), and the
choice to run the saved files.

Checked: unit tests only, with no engine started or stopped and no container touched. `cargo clippy --workspace
--all-targets -- -D warnings` is clean. `cargo test --workspace` gives 1191 passed, 0 failed, 9 ignored (1127
passed, 8 ignored before this slice). The 64 new tests are 63 in `compose` and `compose_window_state` and one in
`api` (the capture body with its environment). The live test `crates/dockerkit/tests/live_compose.rs` is ignored
and was not run. It creates `rtest-compose` on port 18095, runs config, up, ps, an override that moves it to 18096,
up again, ps, down with volumes, and delete, and it cleans up even after a failure.

Not verified live: all of it. Specifically: whether the image's `docker compose` accepts `--pull`, `--no-color`,
`--progress plain` and `ps --format json` in the shape the parser reads; which Compose version the dock ships
and whether it supports `!override` (2.24 or newer); the plain progress lines that `classify_line` expects;
the relative bind mounts resolving on the engine; `exec_stream` closing on cancel and whether the command keeps
running; the 120 second silence limit of `exec_stream` during a long pull; and the root `rm` of a project folder.

Deviations and limits:
- `compose_argv` returns a `Result` (a bad or duplicate override name is refused, not dropped), and `lint_yaml` takes
  a second argument, `main`, because only a main file must have `services:`. Storage errors are `ProjectError`, and
  run errors are `ComposeError` (with `Invalid` for a bad name).
- `delete_file` also removes the name from the active list and rewrites the settings. `add_override` does not
  activate the file; `save_settings` checks that each listed file exists and rejects duplicates.
- A malformed settings file reads as nothing active (not an error), and the next save replaces it.
- `run_action` streams every action, but the window reads `config` and `ps` through `merged_preview` and
  `fetch_status`, which capture the output. Actions run with the saved active list (`run_files`), so an unsaved
  change to the list never reaches a command.
- The template's `./config/app.conf` needs a `config/` folder next to `compose.yaml`, which the flat file storage
  cannot create. Until the file exists, up fails or Docker creates a folder at that path.
- `delete_project` does not stop containers; the window must run down first. Cancel closes the stream, and the
  command keeps running in the dock (the engine offers no way to stop an exec from here).
- A file that is not valid UTF-8 cannot be saved through `save_file`, because the save reads the file first.
- The error text of `merged_preview` for a bad name is debug text. The window avoids that case, since names are
  checked before the action is offered.
- `unique_project_name` is the Dockerfile rule, reused.

## 21. Phase 2b slice D2 results (2026-12-19): compose window (projects, files, merged result, up and down)

Delivered: the Compose window in `dockui`, shared by the Windows manager and the dock. It is opened from "Compose…" in the
Images header, which is enabled when the engine runs and says so when it does not. The window is single: a second open
raises the first. The hosts change nothing; `apps/myvm-dock/src/logic.rs` gains an assertion that `OpenCompose` reaches
the shared UI.

- Projects (left): one dot per project. Grey is stopped or not read yet, amber is partly running, green is all running,
  red is a service that exited or is unhealthy. The dots are read every 30 seconds, each from the project's saved
  overrides. New project… checks the name and offers the starter templates or an empty project. Delete project… asks
  first; a running project is stopped with `down` (volumes kept), then its folder is removed as root. Each step is named
  in the window, and a failed step stops the delete there.
- Files: `compose.yaml`, then the override files with an Active box and ↑/↓ order, then `.env`. Add override file… checks
  the name and offers a blank file or an example. Add .env appears when the file is missing. Delete file… asks first, and
  `compose.yaml` cannot be deleted.
- Editor: monospace text with a dirty marker, Save, Save all, and Ctrl+S while the editor has focus. Under the text, the
  light lint list (information lines in amber).
- Merged result: the output of `docker compose config`, read-only and selectable. A problem shows its line number.
- Action bar: Up (with options: build images first, pull policy, recreate all, remove orphans), Down (asks first, with
  "Also delete the volumes" and a red warning), Restart, Stop, Pull, Logs (the last 200 lines), and Cancel run while an
  action runs, with the note that the command may keep running in the dock. With unsaved edits, Up and the merged result
  stay off, a "Run the saved files anyway" choice appears, and the window says to save first.
- Log: monospace, coloured by line kind, following the end while an action runs. The status line reads Running, Done with
  the exit code, or Failed with the last error line. The lines are kept in the session's `LogBuffer`.
- Services: service, state and health, ports, and image. A port published on localhost (or on all addresses) is a link
  that opens `http://localhost:<port>/` through the host's browser. The table is read every 5 seconds while a project is
  selected and no action runs, and Refresh reads it at once.
- The active override list is saved as soon as it changes (`myvm-compose.json`). A failed save shows its error and is not
  retried until the list changes again.
- Engine text passes through as it came. Typed errors (`ProjectError`, `ComposeError`, `ProblemKind`, `StorageReason`,
  lint kinds, `ComposePhase`, `ComposeProblem`) are translated.

State and i18n: `compose_window_state` gains the storage read (the dock must run and `/srv/myvm` must be a folder, or the
reason is shown and the body stays off), status tones, the Up options, the name checks, the delete steps and failures,
the service rows with their port links, and the template lists. `ProblemKind` gains `StorageUnavailable`. `i18n` gains
`ComposeLabel` (about 90 short labels) and the typed-error and state functions, all with en-US and zh-TW texts.

Checked: unit tests and render smoke tests only, with no engine started or stopped and no container touched.
`cargo clippy --workspace --all-targets -- -D warnings` is clean. `cargo test --workspace` gives 1231 passed, 0 failed, 9
ignored (1191 passed, 9 ignored at the start of this slice). The tests cover the window state's rules (storage, dock,
busy, broken, unsaved, the volume confirmation, delete steps and failures, save and settings races, names, file deletes,
lint, port links, service rows and templates), i18n completeness for every label and error in both languages, and an
egui render smoke test of the window in both locales and both themes: nothing read yet, dock stopped, `/srv/myvm` missing,
the new project form with a refused name, a project selected with services and the delete confirmation, the discard
prompt, a broken project, a failed merged result with the Down dialog, and a running action with the options open.

Not verified live: all of it on a real engine and in a real window. Specifically: the dots and the services table with
real `ps` output; the merged result from a real `config`; Up, Down with volumes, Restart, Stop, Pull, Logs and Cancel;
deleting a running project (down, then the root removal); Ctrl+S focus; the links opening the browser; the active-list
save on the real folder; and the layout at small window sizes and in zh-TW. The render tests check only that the screens
draw without panicking.

Deviations and limits:
- The options are an inline row under the action bar, opened by an Options toggle, not a popover.
- The override order buttons are the characters ↑ and ↓ with tooltips, not icons.
- A project that is not selected gets its dot from its saved overrides (its settings are read, then its status). A
  project whose settings cannot be read has no dot.
- The new project form stays open until the create succeeds. The new override form closes when Create is pressed, so a
  failed add is reported in the notice and the form has to be opened again.
- The active list saves itself; there is no Save button for it.
- "Save first" for Up and the merged result is a line under the action bar and the buttons' hover text, not a line beside
  Up.
- The projects, the dots and the services wait while an action or a delete runs. A project cannot be switched during an
  action or a delete.
- Repaints happen every 5 seconds while the window is open (for the timers), not continuously.
- Cancel is a flag that the output stream checks. The command may keep running in the dock, as in slice D1.
- The discard prompt keeps the editor's text until the user chooses, as the Dockerfile window does.

## 21.1 Slice D2 and Phase 3b: live results (2026-12-20)

Run on the real engine, by mouse in the dock window, after merging Phase 3b (`docs/phase3b-results.md`).

**Compose window (D2), verified:**
- New project from the "Web app with a database" template; the editor, the Files list and `.env`.
- Up with a port that was already taken (8080 held by `myvm-nginx`): the streamed log ended with the engine's message and
  the status line said it failed. Up again with the override active: Done, port 8082 answered HTTP 200, the project dot
  turned green, the services table showed `db running` and `web created` then running.
- Override from the "Publish another host port" template, "Active" checkbox, and the merged result from a real
  `docker compose config`.
- Down with "Also delete the volumes": the red warning showed, the containers, the network and the volume were gone.
- Delete project: `/srv/myvm/compose` was empty afterwards.

**Bugs found live and fixed in the same pass:**
1. A long error line (a port bind failure is about 300 characters) widened the whole window and pushed the layout
   sideways. The status line is now wrapped and the log lines wrap.
2. A pull printed one row per chunk ("Extracting 1B" many times). Runs of progress lines now show only their last line.
3. The override templates are written for a service called `app`; on a project without one the merged result failed with
   "service app has neither an image nor a build context". Adding an override now renames the placeholder to the first
   service of `compose.yaml` (`first_service`, `retarget_override`).
4. The order buttons drew empty boxes: the font has no arrow glyphs. They are `^` and `v` now.
5. The log pane kept its full 160 px height with four lines in it; it shrinks to its content now.
6. "Could not list the images: Resource temporarily unavailable": the image list takes about a second with 40 images and the
   shared 2 s limit was too tight for the dock. The list has its own 15 s limit (`IMAGE_LIST_TIMEOUT`).

**Phase 3b, verified live:**
- Root menu on the desktop (right click): Docker manager, Terminal, Reload settings. Terminal opened foot.
- Super+D: closing the dock window leaves the container `Exited (0)` (policy `on-failure:5` keeps it closed), Super+D
  started it again.
- Window rule: the dock opens centered at 80 % of the output (`ResizeTo`/`MoveTo` work in labwc 0.20.3).
- Keyboard: `XKB_DEFAULT_LAYOUT=tw` taken from the Windows keyboard.
- Bug: `labwc --reconfigure` needs `LABWC_PID`, which only labwc's own children have, so the poller's reload did nothing.
  The poller now sends SIGHUP (`kill -HUP $(pidof labwc)`), which reloads the rule on a mode change.

**Not verified live:** the RAM "Set to 6 GiB" button and the terminal choice in the Windows panel, IME (fcitx5 and
chewing), the Super+Return key, and the compose Pull, Restart, Stop, Logs and Cancel buttons.

**Idle host CPU (open item from section 20).** The engine VM costs about 17 % of one core while idle with nothing
running in the guest (guest 95 % idle). By thread: the two vCPU threads 10 %, `myvm-timers` 2.8 %, `myvm-net-nat` 2.8 %,
`myvm-renderer` 2.5 %. Stopping the guest's resize poller changed nothing (18.4 % to 16.8 %). The NAT worker polled the
API forward's listener every 2 ms; it now polls every 10 ms when only listeners are open, and the renderer polls every
16 ms after 2 s without a frame (was 8 ms). The vCPU share comes from guest timer interrupts (about 118 Hyper-V timer
events a second per vCPU and as many function-call IPIs), which needs a guest-side look (tick rate, what wakes the
CPUs).

## 22. Phases 3a, 4a, 4b, 3a-2, 5b-1: live results and decisions (2026-12-20)

Results documents: `docs/phase3a-results.md`, `docs/phase4a-results.md`, `docs/phase4b-results.md`,
`docs/phase3a2-results.md`, `docs/phase5b1-results.md`; the Phase 5 choices are in `docs/phase5-decisions.md`.

**Verified live (real engine, mouse and CLI):**
- Settings popover: scale 100/125/150/200 % and Dark/Light apply at once, are saved in `/data/settings.json` on the
  `myvm-dock-data` volume, and survive a restart of the dock container. F11 toggles full screen and back.
- Desktop agent (4a): `agent status`, `screenshot`, `windows`, `clipboard get|set`, `launch`, `mode` all work against the
  real desktop; `mode 1600 1000` changed the output (`wlr-randr` parser is right, `current` is found).
- Chinese input (R13): Ctrl+Space then `su3` committed one character in the Docker Hub search field, drawn with Noto
  Sans CJK TC (face 3 of the Alpine collection); search results with Chinese descriptions draw correctly.
- Firefox quick app: runs from the catalogue; "Open" with no Firefox shows the amber line and "Open the Firefox app",
  which opens the catalogue filtered to Firefox.

**Found by the live check and fixed:**
1. The settings could not be saved: `/data` on the volume was owned by root and the dock runs as `app` ("Permission
   denied (os error 13)"). The image now creates `/data` owned by `app`, and `ensure_dock` chowns it as root for volumes
   that already exist (`fix_data_owner`).
2. `agent windows` was always empty: `lswt -c ta` separates the fields with a comma, not a tab. Parser and tests fixed.
3. "Open" showed Firefox's own dialog "already running, but not responding": on Wayland a second `firefox <url>` can only
   reach the running one over DBus. The Firefox app now starts a session bus (`dbus-daemon` on a fixed socket) and sets
   `MOZ_DBUS_REMOTE=1`; verified: the link opens as a new tab in the running window.
4. That tab said "Unable to connect" for `localhost:8080`: the browser container had its own network, so `localhost` was
   itself. Firefox and Chromium now run on the engine's network (`network_mode: host`).

**Decisions:** shared folders are 9P over TCP (crate `crates/p9`, 5b-1 merged; engine mount and UI are 5b-2); virtio-gpu is
not built (see `docs/phase5-decisions.md`).

**Not verified live yet:** unused-image cleanup window and auto-prune (3a-2), clipboard sync (4b), the stale amber
Keep note, Chromium and the other browsers' DBus-less Open, the idle-CPU effect of the 10 ms / 16 ms polling changes.

## 23. Phase 5b-2: Windows folders in the engine and containers (not yet live-checked)

Results and the live-check list: `docs/phase5b2-results.md`. The design in short:

- **Config:** `[[docker.shares]]` in `vm.toml` (`name`, `path`, `read_only`, `allow_root`). Names are letters, digits,
  `-` and `_` (32 at most), unique ignoring case. Paths must be absolute Windows folders that exist; UNC, device, relative
  and `..` paths are refused, and a drive root needs `allow_root = true`. The checks are in `dockerkit::shares`.
- **Serving:** the VM process (`myvm boot --docker-shares`, thread `myvm-shares`) starts one `p9::serve` per share on a
  random loopback port, with a token made for that VM start, held in memory. It reads `vm.toml` every 2 s, so a change
  applies without a reboot.
- **Mounting:** a one-shot privileged helper (`alpine:3.25`, `--pid=host --network=host`) enters the engine VM's mount
  namespace (`nsenter -t 1 -m`) and mounts each share at `/mnt/host/<name>`, from the NAT gateway `10.0.2.2` (which the
  NAT maps to the host's `127.0.0.1` port for any port, so no port forward is added). The reconcile is idempotent: it
  reads `/proc/mounts`, keeps what is current, unmounts what is removed or changed, and mounts what is missing. The
  helper is removed after each run, so the token is not in a container that lives on.
- **Dock:** the names come from `/srv/myvm/shares.txt`, written by the reconcile (names only, no token) and read by the
  container editor's bind row ("Windows folder…"), through the dock's existing `/srv/myvm` bind. No recreate is needed.
- **CLI:** `myvm docker share add <name> <folder> [--ro] [--allow-root]`, `share list` (mounted yes/no from the engine),
  `share remove <name>`. They edit `vm.toml`; the running VM applies the change within a few seconds.
- **Security:** the token is per share per VM start. Any process in the engine VM that knows the port and token can read
  the folder; read-only is enforced by the 9P server as well as the mount flag. See the results doc, section 4.

### 22.1 Second live pass (2026-12-20, evening): 3a-2, 4c, 5a, 5b-2

**Verified live:**
- **Image cleanup (3a-2):** the "Clean up…" window listed four older app images (5.4 GB) and the untagged layers as an
  off-by-default group; Remove selected → amber confirm → all four removed, summary "Removed 4 images". Auto-prune had
  already left one `myvm/dock` and one `myvm/desktop` image.
- **Shared folders (5b-2):** `share add demo <folder>` → mounted within seconds at `/mnt/host/demo`; a container
  bind-mounting it read the Windows file, wrote a file that appeared in the Windows folder, and `ln -s` was refused
  ("Operation not permitted"). A `--ro` share refused create and delete ("Read-only file system"). `share remove` unmounted
  both (no 9p entries left). `nsenter` in `alpine:3.25` and the 9p module names work as assumed.
- **Copy-in (4c):** `myvm docker copy-in` put a file and a folder into `/srv/myvm/inbox`; a second copy of the same file
  became `hello (2).txt`.
- **Desktop popover (4c):** window list (foot, MyVM Docker) and a live thumbnail of the desktop.
- **Sound (5a):** pactl shows the HDA sink, sink state `RUNNING` while a stream plays, the dock's Sound popover shows
  Mute and a 100 % slider, Mute toggles `pactl get-sink-mute` yes/no, and an unprivileged container reaches the socket
  at `/tmp/myvm-desktop/pulse/native`.

**Bugs the live pass found, fixed:**
1. `/run/myvm/pulse` was owned by root, so PulseAudio (user `pulse`) could not bind its socket; `entry.sh` now chowns it.
2. `module-alsa-sink` with no device opens ALSA's `default`, which routes back to PulseAudio and fails; it uses
   `device=plughw:0,0` now.
3. The dock gave up reading the sound state after 15 tries; it retries every 5 s while no state was read, and shows the
   failure notice once.

**Not verified here:** clipboard sync (4b): the Windows clipboard is closed to this session ("Access is denied" from
`clip.exe` and `Set-Clipboard`), so neither direction could be driven; the guest side (`agent clipboard set/get`) works.
Dropping a file on the display window (4c, winit `DroppedFile`) was not driven (no drop injection); its copy path is the
verified `copy-in`. Hearing the sound on the speakers; Firefox playing through the socket. Each `docs/phaseXX-results.md`
has the live-check list for these.

### 22.2 Idle host CPU after the polling changes (2026-12-20, measured)

Host `myvm.exe` CPU, 30 s windows, nothing being done: **14.8 %** of one core with the display window visible, **9.9 %**
with it hidden (budget in the plan: 5 %). The 10 ms NAT tick and 16 ms idle renderer poll did not move the total (it was
about 12 % before), so the cost is the guest: it takes about 270-370 local timer interrupts a second with the desktop on.
Findings, so the next person does not repeat them:
- Guest kernel is Alpine `virt` 7.3.9 with `NO_HZ_FULL`, `HZ=1000`, clock event device `lapic-deadline`, clocksource `tsc`.
- Stopping the dock container takes the rate from about 370 to 173 a second, yet the dock process itself shows only about
  4 context switches a second. Stopping nginx too gives 134. So the interrupts are not the dock's own threads; the
  likely source is a visible Wayland client making labwc and the Bochs display keep a frame or vblank timer.
- PulseAudio's `module-suspend-on-idle` (sink goes SUSPENDED) made no measurable difference (377 against 273 a second,
  inside the noise); `rcu_preempt` wakes 20-60 times a second.
- Next experiment, not done: with a window open, check whether labwc commits frames continuously (`WAYLAND_DEBUG=1` on the
  dock, or `wlr` frame logging), and try `nohz=on`/`rcu_nocbs` on the guest command line.

### 22.3 Installer (2026-12-20)

The MSI did not carry the desktop agent from phase 4a (only `myvm-dock`), so an installed copy would have had no
clipboard sync, Desktop view or `myvm docker agent`. `wix/main.wxs` and `wix/build-msi.ps1` now ship `myvm-agent` next
to `myvm.exe` (`find_agent_binary` already looks there), with the same rule as the dock: a release (`-Publish`) refuses to
build without it, a development build warns. `wix\build-msi.ps1` was run end to end (16.6 MB MSI, validated); an
administrative extract (`msiexec /a`) shows `myvm.exe`, `myvmw.exe`, `myvm-img.exe`, `myvm-dock` and `myvm-agent` in
`PFiles64\MyVM`. Installing it was not done (it would replace the working copy). `build-dock.ps1 -Image` was run: it builds `myvm/dock` (a Dockerfile warning about the empty default `BASE` is harmless, the script passes it). The plain
`--gui` mode is the same window code as the on-demand display that every check above used, and was not run separately.

### 22.4 Firefox with sound and links (2026-12-20, last check)

A fresh `myvm docker run firefox` (image `myvm/app-firefox:39fe91ea9bf5`) has `HostConfig.NetworkMode=host`, `PULSE_SERVER`,
`MOZ_DBUS_REMOTE=1` and the session bus address. `docker exec myvm-firefox firefox <url>` opened a new tab in the
running window, and the tab for `http://localhost:8080/` showed the nginx welcome page (the earlier "Unable to connect"
is gone). Playing a WAV from a page in Firefox created a PulseAudio sink input (`protocol-native.c`, 1 channel 44.1 kHz)
and the ALSA sink went to `RUNNING`: Firefox plays through the desktop's sound socket. Still not checked by ear.

### 22.5 Idle host CPU, second look (2026-12-20, supersedes 22.2)

Measurements swing by several points between runs, so each figure below is one 30 s window and read as ±2.
- No containers at all, display hidden: **4.8 %** (the engine VM alone is inside the 5 % budget).
- Desktop only 5.6 %, desktop and nginx 6.8 %, nothing else changes much: a simulated dock that calls `/_ping` and
  `/containers/json?all=1` every 2 s adds under 0.5 point, so the dock's polling is not the cost.
- PulseAudio without `module-suspend-on-idle` keeps the ALSA sink open (state IDLE), and the HDA stream keeps the host
  audio path busy. Loading the module (sink goes SUSPENDED) took 7.8 % to 6.8 % with the display hidden. It is in the
  `myvm.pa` that `entry.sh` writes now.
- Display window visible: 9.3-9.5 %, hidden: 6.8 %. The first readings in 22.2 (14.8 % and 9.9 %) were taken just after
  container starts and the kernel's timer-interrupt counts (270-370 a second) were also high then.
So with a desktop running the engine costs about 7 % hidden and 9-10 % while its window is open, against the 5 % budget;
without the desktop it meets the budget. The remaining cost is the desktop's own guest wakeups (labwc, fcitx5, the
agent, PulseAudio), and a lower figure needs a guest-side look at them one by one.

### 22.6 The dock waits for events (measured)

The dock used to ask the engine for `/_ping` and `/containers/json?all=1` every
two seconds. Commit `9387ce4` replaces that with a `/events` stream (container
type) and a 30 s safety poll. The 2 s poll stays only while the engine does not
answer.

Measured on the live engine (desktop, nginx and dock running, one run each,
noisy):

| | before | after |
|---|---|---|
| guest timer interrupts/s with the dock | 325–345 | 205–242 |
| guest timer interrupts/s without the dock | about 150 | 179 |
| dock's share | about 145/s | about 26/s |
| host `myvm.exe`, display hidden | 6.8–10.5 % | 6.1 % |
| host `myvm.exe`, display visible | 9.3–14.8 % | 10.4 % |

Live check: `docker stop myvm-nginx` showed in the dock table as "Exited (0) Less
than a second ago" within the two seconds it took to take the screenshot.

Still above the 5 % budget with the desktop and a visible window. The remaining
leads are the host-side 2 s publisher poll (`publish.rs`), the 1 s clipboard
bridge poll while the display is visible, and the render loop of the display
window itself. None of them is a guest wakeup cost of the dock.

### 22.7 The agent watches the clipboard instead of reading it

The host's clipboard bridge asks the agent for the desktop clipboard once a second while the display window is open.
Each answer ran `wl-paste`, and measured with the window open that cost the guest about 50 timer interrupts a second
(275 against 228 with `clipboard_sync = false`, and 218–235 with the window hidden).

`SystemHost` now starts one `wl-paste --type text --watch` on the first read and keeps the last text it reported.
A read answers from that cache; `clipboard set` updates the cache too. While the watcher is down (compositor not up
yet, or restarted) reads fall back to a fresh `wl-paste`, and the watcher starts again after 5 s.

Live check against the real desktop: host-side `clipboard set` then `get` round-trips; a `wl-copy` run inside the
desktop container shows up in the next `get`, including a multi-line text with Chinese characters.

Measured after the change (host `myvm.exe`, three 30 s windows each): display hidden 6.6–6.8 %, display visible
8.1–9.0 % (visible was 9.3–14.8 % before 22.6 and 10.4–11.7 % after it). Guest timer interrupts with the window open:
about 246 a second. Two things that did not help and were reverted: lengthening the renderer's idle poll from 16 ms
to 50 ms, and (clipboard sync off) nothing else changed. The budget of 5 % still holds only for the engine without
the desktop (4.8 %).

### 22.8 The publisher asks rarely unless someone is using the engine

`auto_publish` asked the engine for `/containers/json` every 2 s through the NAT. Each ask keeps dockerd and containerd
awake in the guest for a while, and it was the largest remaining idle cost: guest timer interrupts per second with the
display hidden fell from about 218 to about 143 when the poll was 6 s, and to about 105 with the pacing below.

`dockerkit::publish::PollPacer` decides when to ask. While nobody uses the engine it asks every 10 s. The NAT counts the
connections each forward accepts (`NetControl::forward_accepts(host_port)`); a connection to the API forward that the
publisher did not make itself (the Docker CLI, the manager panel) makes it ask at once and then every second for 30 s.
A new machine starts hot too. The clipboard bridge talks to a different forward (the agent's), so it does not keep the
publisher hot. The wait loop also wakes every 200 ms instead of 100 ms.

Live check: `docker run -d -p 18081:80 nginx:alpine` from the host answered on `127.0.0.1:18081` 1.2 s and 0.2 s after
the command returned (two runs, from idle). Note for measuring: any `docker run` from the host counts as use and keeps the
publisher hot for 30 s, so the guest interrupt rate was read from a detached container that samples after the wait.

Measured: guest timer interrupts about 105 a second (hidden, desktop and nginx running). Host `myvm.exe` with the window
hidden 4.5–6.8 % over several 30 s windows (mean about 5.5 %, host noise is large); visible 8.5–9.2 %.

### 22.9 A stale PulseAudio pid file, and what is left of the visible-window cost

**Bug found while measuring:** after the engine restarted, the desktop container came back with its old filesystem,
including `/run/pulse/pid`. The pid had been reused, so PulseAudio refused to start ("Daemon already running") and the
sound state stayed unreadable. The dock then retried `pactl get-sink-mute` through an engine `exec` every 5 s, which is
expensive in the guest and showed up as `exec_create` events once a few seconds. `entry.sh` now removes the pid file
before starting PulseAudio. Checked live: after `docker restart myvm-desktop`, `pactl` answers (`Mute: no`) and the
`exec` events stop.

**Clipboard bridge:** it now reads the Windows clipboard only when `GetClipboardSequenceNumber` has moved (it used to
open the clipboard every 250 ms). With `clipboard_sync` toggled live in `vm.toml` (read every 2 s) on the same running
engine, the sync cost about 1 point of host CPU before this change. The later A/B runs were done while the PC was at
65–90 % load and are not usable.

**Where it stands** (host `myvm.exe`, 30 s windows, PC otherwise quiet): hidden 5.0–6.3 %, visible 8.4–9.8 %. Guest
timer interrupts with the window open: about 117 a second, so the guest itself is quiet. The 3–4 points that the open
window adds are on the host: the render thread's 16 ms poll and the hypervisor dirty-page queries. Lengthening the poll
to 50 ms made no difference I could measure, so it stays at 16 ms. A change that wakes the renderer from the display
device would need a notification when the guest writes to VRAM, and the hypervisor only offers dirty bitmaps, so it
is not planned.

### 22.10 The NAT worker no longer ticks at 2 ms for idle flows

Per-thread CPU of `myvm.exe` (threads identified by writing `GetCurrentThreadId` from each named thread, temporary code)
showed that with the window open the biggest single thread was the NAT worker (about 3 % of a core), ahead of the
renderer (0.5 %). It ticked every 2 ms whenever any TCP or UDP flow existed, and a flow can exist without traffic: a
DNS answer waits out a 60 s idle timeout, and the clipboard bridge opens a connection to the agent every second while the
window is open. The worker now counts bytes and connections that moved and, after 50 ms with nothing moving, ticks at
10 ms instead of 2 ms; the fast tick is back as soon as data flows (guest frame, host read or write, accept, connect).

Measured (host `myvm.exe`, 30 s windows): window visible 9.0 % before, 6.6–7.6 % after; window hidden 5.3 % (5.1–5.4).
Throughput is unchanged (20 MB download in a container in 0.9 s). Tried and not kept: a 100 ms listener tick, which saves
only about 0.4 point and would add up to 100 ms to every first connection.

With this the idle desktop with the window hidden is at the 5 % budget (5.1–5.4 %), and 7 % with the window open.

### 22.11 The HPET no longer fires 1000 times a second for nothing

Counting callbacks on the host timer thread (temporary instrumentation, then removed) showed about 1000 fires a second,
all from the HPET, with the guest using the local APIC timer. Linux shuts its HPET clock event down by clearing the
timer's interrupt enable but leaves the periodic bit set. The emulation kept matching every millisecond: no pulse
(the interrupt is off, the guest saw 85 timer interrupts in total on IRQ 0), but the timer thread woke each time.
`arm()` now schedules nothing for an edge-triggered timer whose interrupt enable is clear; writing the timer's
configuration arms it again. A unit test covers both directions.

Measured (host `myvm.exe`, 30 s windows, desktop + nginx running): window hidden 5.3 % before, 2.8–4.4 % after (mean
3.8 %); window visible 6.6 % before, 6.1–7.4 % after (mean 6.6 %). The idle desktop with the window hidden is now under the 5 % budget.

Follow-up to 22.10: the quiet threshold is 50 ms, not 200 ms. The clipboard bridge opens a connection every second while
the window is open, and each one kept the worker on the 2 ms tick for 200 ms afterwards (about 100 wake-ups a second).
With 50 ms: window visible 5.8–6.2 %, window hidden 3.0–3.8 % (mean 3.4 %); an API request after idle still takes 5–15 ms.

**Found and fixed: `docker exec` and `docker run` from the host took 10 s.** A client that half-closes its side of a
hijacked stream (the Docker CLI does, when it has no stdin to send) got its EOF 10 s late; a 20-line socket script
reproduced it (`shutdown(SHUT_WR)` right after the upgrade request: EOF after 10.08 s, against 0.04 s without it).
Cause: the host side closed first, so the NAT's smoltcp socket sat in `FinWait`, and when the guest's FIN arrived it went
to `TimeWait`, which the host-side shutdown check did not list, so the FIN was only passed to the host when smoltcp's
10 s TIME-WAIT ended. `TimeWait` and `Closing` now count as "the guest has closed". After the fix: socket script 0.04 s in
all three modes, `docker exec myvm-nginx true` 0.37 s (was 10.5 s), `docker run --rm alpine echo hi` 0.62 s (was 10.6 s).
(It predates this stretch: 9387ce4 showed the same 10.3 s.)

### 22.12 The renderer asks the hypervisor less often when the screen is still

Per-thread CPU with the window open showed the render thread at about 1 % of a core, mostly the dirty-page query it makes
on every poll (about 150 µs). After 2 s without a frame it polled every 16 ms; it now polls every 50 ms. Input still
wakes it at once, so only a frame that the guest starts by itself waits for the next tick (50 ms at most). A click on the
dock's Settings button was drawn within a second in a live check. Measured, window visible: 4.0–5.3 % (four 30 s windows,
mean 4.9 %), against 5.8–6.2 % before. With the window hidden it is 3.0–3.8 %. Both are now at or under the 5 % budget.
(An earlier test of the same change, made while the NAT worker was still ticking at 2 ms, showed no gain: the NAT thread's
cost hid it.)

### 22.13 Sound reaches the host (measured with Windows' own meter)

Until now "sound works" meant that PulseAudio showed the sink running. Reading the Windows audio session of the VM
process (`IAudioMeterInformation::GetPeakValue` for the `myvm.exe` session, a small C# COM script) while a full-volume
noise stream played in the desktop container showed a peak of **1e-9: silence**. The virtual HDA codec starts with its
output amp muted (`Amp-Out vals: [0x80 0x80]` in `/proc/asound/card0/codec#0`, and `Master Playback Switch` off), and
nothing in the image restores a mixer state.

Fix: the image installs `alsa-utils`, and `entry.sh` runs `amixer -c 0 sset Master 100% unmute` before PulseAudio starts.
Measured after a fresh engine boot and a rebuilt desktop image: Master `[100%] [on]`, and the VM's Windows audio session
peak is **1.0** with a full-volume noise stream (0.0018 at 12 % stream volume), 1e-9 when nothing plays. That is evidence
that samples leave the VM and reach the Windows mixer; whether they are audible depends on the PC's output device and
volume, which cannot be heard from here.

**File drop onto the window (4c), attempted from the host side:** a WinForms drag source script moved the cursor over the
display window (`SetCursorPos` works) and called `DoDragDrop` with a file-drop list. `mouse_event` presses never reached
a test window in this sandbox, and `DoDragDrop` without a real button press never returns, so no drop was delivered.
The copy path behind the drop (`copy-in`, collision names, folders) is verified; the `WindowEvent::DroppedFile` wiring
is winit's own OLE drop target and is not exercised by this session.

### 22.14 Clipboard sync (4b) and file drop (4c), verified live

The sandbox of the coding session blocks `OpenClipboard` and synthetic mouse input, so these two were run with the
sandbox switched off for those commands only (the user agreed to that). The engine was restarted that way too, so the
clipboard bridge inside `myvm.exe` could use the Windows clipboard.

**4b, both directions** (display window open, `clipboard_sync = true`):
- Windows `Set-Clipboard "host-to-guest-4b-ALPHA"`, 4 s later `myvm docker agent clipboard get` returned exactly that.
- In the desktop container `printf "guest-to-host-4b-BETA 你好" | wl-copy`, 4 s later Windows `Get-Clipboard` returned
  `guest-to-host-4b-BETA 你好`.

**4c, drop onto the window:** a WinForms drag source (scratchpad `drop.ps1`) pressed the left button over its own window,
dragged to the middle of the MyVM display window and released there. `DoDragDrop` returned `Copy`; the cursor at release
was over the `myvm.exe` window (pid check), and `real-drop-unique.txt` appeared in `/srv/myvm/inbox` in the dock container
within 3 s. Two earlier attempts failed only because another app's always-on-top windows sat over the drag source or the
target, so the press or the drop went to them; the script now looks for a clear spot first.

What is still not checked by a person: that sound is audible on the speakers (the Windows mixer shows the signal, 22.13).

**Sound, one step further (22.13 follow-up):** the default Windows playback endpoint that the VM's audio session renders to
was not muted (`muted=False`) and had master volume 46 %; its device-level peak was 1.0 while the VM played noise (it
also reads 0.72 with the VM silent, because other apps on this PC are using the same endpoint, so the endpoint meter alone
proves nothing; the per-session meter in 22.13 is the discriminating one). So the signal leaves the VM, is routed to an
unmuted, non-zero-volume device and is not blocked on the way. That the speakers or headphones behind that device make it
audible is the one thing left that needs ears.

**Sound confirmed by ear (2026-12-21):** the user started `myvm-firefox`, played a YouTube Short in the desktop and
reported that it sounds normal. This closes the last open item of 22.13 and 22.14.
