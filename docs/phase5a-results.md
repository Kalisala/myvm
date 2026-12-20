# Phase 5a: sound for the MyVM desktop

Branch `t3/phase-5a-desktop-audio`, based on `docker-desktop` (7d525c5). Status: **implemented and unit-tested; not run
live.** Nothing here has been started in the engine VM. Section 6 lists what the maintainer must check on the dev host.

## 1. Design

The path of a sound, from an app to the Windows speakers:

```
Firefox (libpulse)  --PULSE_SERVER=unix:/tmp/myvm-desktop/pulse/native-->
  socket in the shared run volume myvm-desktop-run (the desktop sees it at /run/myvm/pulse/native)
  PulseAudio 17 in the desktop container (system mode, root, started by entry.sh)
  module-alsa-sink (ALSA "default") --> /dev/snd in the desktop container (the engine VM's HDA codec)
  guest snd-hda-intel --> Intel ICH9 HDA device in crates/devices --> cpal --> Windows speakers
```

- **The VM** already has the HDA device when `audio = true` in the engine's `vm.toml`. The guest kernel has
  `snd-hda-intel` (verified before this phase).
- **The desktop container** gets the host device `/dev/snd` (`HostConfig.Devices`, `rwm`) only when the engine's VM has
  audio and the desktop's sound setting is on. Its entrypoint starts PulseAudio only when `/dev/snd` exists, so a
  desktop without the device is the same as before.
- **The socket** lives in the runtime volume that the desktop and every desktop app already share. The apps need no new
  mount. Access is anonymous, like the Wayland socket: only containers on this PC can reach it.
- **The apps** get `PULSE_SERVER=unix:/tmp/myvm-desktop/pulse/native` (in `desktop_access`, next to `WAYLAND_DISPLAY`).
  Without a sound server, libpulse fails at once and the app falls back, as it did before. The variable is therefore not
  gated on the desktop's sound, which keeps the image and template code simple.
- **The VM's audio is managed by MyVM**, so the user does not edit `vm.toml` by hand. When the desktop is on and
  `[docker] audio` is on, the next engine boot writes `audio = true` into `vm.toml` before it starts the VM
  (`engine_for_boot` in `apps/myvm/src/docker.rs`). A running engine keeps the device it booted with, so a change made
  while it runs takes effect at its next start. The CLI and the card say so (`sound_restart_hint`, the notice after
  turning the checkbox on).
- **Recreate rule.** The desktop container carries the label `io.myvm.desktop.audio` (`1` or `0`). `is_stale` compares it,
  so a desktop whose device setting changed is recreated, as it already is for x11, the keyboard and the image. A desktop
  made before this label existed is recreated once.
- **Mute and volume.** The dock (`apps/myvm-dock`) shows a sound button beside the settings button, only when the
  desktop has the device. The popover has a mute switch and a volume slider (0 to 100 %). The dock runs `pactl` in the
  desktop container through the engine's exec API, on its own threads.

## 2. Packages

From the Alpine 3.25 `community` index (`APKINDEX`, `v3.25`), checked by downloading the packages:

| Package | Version | Why |
|---|---|---|
| `pulseaudio` | 17.0-r10 | The sound server: `pulseaudio --system`, `module-native-protocol-unix`, `module-always-sink` |
| `pulseaudio-alsa` | 17.0-r10 | Ships `module-alsa-sink`, which opens the ALSA card. Without it there is no output |
| `pulseaudio-utils` | 17.0-r10 | `pactl`, used by the dock and for the live checks |
| `libpulse` | 17.0-r10 | Pulled in by `pulseaudio`. Firefox needs it listed (below) |

Firefox 3.25 depends on `pipewire-libs` and not on `libpulse`, so `libpulse` is added to its `GuiSpec` packages. Chromium
and VLC already depend on `libpulse` in Alpine 3.25 (checked in the index), so they are not changed.

**Why PulseAudio and not PipeWire.** The brief named PipeWire first, or the minimal PulseAudio-compatible set. PipeWire
needs `wireplumber` as its session manager before it creates any ALSA node, and it has more moving parts to run as root
inside a container. PulseAudio is one daemon, and `--system` mode is meant for root. The cost is a little more size.

**Image size (estimate, not measured).** The packages' installed sizes, from the index, resolved against the desktop
image's own packages: about **24 MiB** more for PulseAudio, including the GStreamer libraries the `pulseaudio` package
requires. PipeWire would be about 17 MiB by the same estimate. The image is about 567 MB, so this is about 4 %. The first
live build measures it: `docker image inspect myvm/desktop:<tag> --format '{{.Size}}'`, before and after.

## 3. Files changed

- `apps/myvm/assets/desktop/Dockerfile`: the three packages.
- `apps/myvm/assets/desktop/entry.sh`: when `/dev/snd` exists, write `/etc/pulse/myvm.pa` (ALSA sink, native socket with
  anonymous auth, always-sink), start `pulseaudio --system` in the background with its log in `/run/myvm/pulse.log`,
  and, in a background subshell, wait for the socket and make it 0666. The desktop is marked ready before this runs and
  the wait does not block the agent or the poller, so a sound failure never delays or blocks the desktop.
- `crates/dockerkit/src/api.rs`: `ContainerSpec.devices`, serialised as `HostConfig.Devices` with `CgroupPermissions: rwm`.
- `crates/dockerkit/src/desktop_access.rs`: `LABEL_DESKTOP_AUDIO`, `DESKTOP_PULSE_SOCKET`, `APP_PULSE_SOCKET`,
  `APP_PULSE_ENV`; the app environment gets `PULSE_SERVER`.
- `crates/dockerkit/src/templates.rs`: `libpulse` in the Firefox packages.
- `crates/dockerkit/src/audio.rs` (new, pure): the default sink's mute and volume, the `pactl` argv builders, the
  parsers of `pactl get-sink-mute` / `get-sink-volume`, the clamp to 0..=100.
- `crates/machine/src/vm_config.rs`: `[docker] audio` (bool, default true, `serde(default)`, so old files load).
- `apps/myvm/src/docker/desktop.rs`: `DesktopSetup.audio` (the setting and the VM's device together), the device in
  `desktop_spec`, the label, the stale check, `wants_engine_sound`, `sound_restart_hint`, `sound_device_error`.
- `apps/myvm/src/docker.rs`: `engine_for_boot` (the managed VM setting), `set_desktop_audio`, the CLI `desktop status`
  line and enable hint; `prepare_desktop` takes the VM's audio flag. `apps/myvm/src/docker/run.rs` passes it.
- `apps/myvm/src/docker_panel.rs`: the "Sound through the Windows speakers" checkbox in the Desktop card.
- `crates/dockui/src/audio_popover.rs` (new): the dock's sound button and popover, and its render test.
- `crates/dockui/src/i18n.rs`: en-US and zh-TW strings for the card and the dock (`DockLabel::Sound`, `Mute`, `Unmute`,
  `Volume`, `SoundReading`, `SoundFailed`).
- `apps/myvm-dock/src/sound.rs` (new, I/O): the device check, the state reads with a retry while the sound server starts,
  the changes. `apps/myvm-dock/src/app.rs` wires them into the top bar.

## 4. Deviations from the brief

- **PulseAudio, not PipeWire** (section 2).
- **The sound server runs as root**, in system mode, not as uid 1000. Using uid 1000 would need group access to the
  device nodes, which Docker creates with the host's permissions. The desktop container is already privileged and
  runs root for the compositor; the apps stay unprivileged. Untested either way.
- **`PULSE_SERVER` is not gated on the desktop's sound.** The brief said the GUI apps get it, and it is cheap without a
  server (section 1). Apps created before this change have no `PULSE_SERVER`, because their environment is fixed at
  create; they need recreating to get sound.
- **Device detection by label, not by inspection.** The desktop has the device exactly when its `io.myvm.desktop.audio`
  label says so, and the label follows the VM's audio, which the boot reads. A `/dev/snd` that is missing at create time
  (a VM booted without audio while the setting says on) gives an error that says to restart the engine
  (`sound_device_error`).
- **Dock detection.** The dock checks `test -e /dev/snd` once, at its start (as the brief said), and then reads the state
  with a retry for up to 15 s while the sound server starts. The button shows only after the check succeeds.
- **The VM's `audio` is written only at a boot**, not when the checkbox changes. Writing it while the engine runs would
  make the saved file and the running VM disagree.
- **No CLI subcommand** for the sound setting. The status line shows it (`myvm docker desktop status`); the change is in
  the panel's checkbox, or in `[docker] audio` in `vm.toml`.
- **No volume control in the card**, only in the dock's popover (the brief said the dock).

## 5. What is tested (no VM, no engine)

Run with `cargo test --workspace --no-fail-fast`. Gates: `cargo clippy --workspace --all-targets -- -D warnings`.

- `dockerkit::audio`: the mute and volume parsers on real `pactl` output (stereo, uneven channels, rounding, clamp,
  missing lines); the argv builders (each argument is one element; the volume is clamped in the command); the `pactl`
  environment points at the desktop socket.
- `dockerkit::api`: `Devices` is serialised as `PathOnHost` / `PathInContainer` / `CgroupPermissions: rwm`, and absent
  when the list is empty.
- `dockerkit::desktop_access`: the app environment has `PULSE_SERVER` at the same path as the desktop's socket inside the
  shared volume, and sound adds no mount.
- `dockerkit::templates`: Firefox has `libpulse`; the GUI spec test pins the new environment.
- `machine::vm_config`: `audio` defaults to true; an old `[docker]` table without it loads with true.
- `apps/myvm/src/docker/desktop.rs`: the spec has `/dev/snd` only with sound, and its label; the stale check recreates the
  desktop when the label changes, and for a desktop made before the label; the setup needs both the setting and the VM's
  device; `wants_engine_sound` and the restart hint; the missing-device error. The existing golden create body is
  unchanged for a desktop without sound.
- `dockui::audio_popover`: draws closed and open in both languages, with no state and with a state, without a change.
- `dockui::i18n`: the completeness test covers the new `DockLabel` variants.
- The desktop image's embedded assets keep LF endings (the existing test).

Not tested by any test: the PulseAudio start-up in the container, the sound itself, the Firefox behaviour with
`PULSE_SERVER`, the image size, the dock's popover in a real window.

## 6. What the maintainer must check live (dev host)

Run on the Windows host with the engine running. Replace `<tag>` with the desktop image tag
(`docker images myvm/desktop`). `docker` here is the Windows CLI pointed at the engine (`$env:DOCKER_HOST="tcp://127.0.0.1:2375"`).

1. **Turn it on.** In the Docker panel, tick *Sound through the Windows speakers*. If the engine was already running, the
   notice says to restart it. Then `myvm docker stop` and `myvm docker start`. Expect `sound: on (the engine's VM audio:
   on)` in `myvm docker desktop status`, and `audio = true` in the engine's `vm.toml`.
2. **Device passed.** `docker inspect myvm-desktop --format '{{json .HostConfig.Devices}}'` → `[{"PathOnHost":"/dev/snd","PathInContainer":"/dev/snd","CgroupPermissions":"rwm"}]`.
   With sound off, the same command prints `null` or `[]` after the desktop is recreated.
3. **Server up.** `docker exec myvm-desktop tail -n 20 /run/myvm/pulse.log` (no errors); `docker exec myvm-desktop ls -l /run/myvm/pulse/native`
   (a socket, mode `srwxrwxrwx`).
4. **Server sees the card.** `docker exec myvm-desktop sh -c 'PULSE_SERVER=unix:/run/myvm/pulse/native pactl info'`
   → a default sink; `pactl list short sinks` lists `alsa_output…`. If there is no sink, `module-always-sink` gives a null
   sink; then `pactl list short sinks` shows `auto_null`, which means the ALSA module failed: read `pulse.log`.
5. **Volume and mute from the CLI.** `pactl get-sink-volume @DEFAULT_SINK@` and `pactl get-sink-mute @DEFAULT_SINK@` (same
   `PULSE_SERVER`) print what the dock reads. Then `pactl set-sink-mute @DEFAULT_SINK@ 1` silences it and `0` restores it.
6. **Playback runs at real speed.** `docker exec myvm-desktop sh -c 'time (head -c 352800 /dev/zero | PULSE_SERVER=unix:/run/myvm/pulse/native pacat --playback --format=s16le --rate=44100 --channels=2)'`
   → about 2 s of real time, with no error (2 s of silence, the same test as the aplay run).
7. **An app reaches it.** Open Firefox from the gallery (it is rebuilt with `libpulse`, so the first run takes a while).
   Then `docker exec <firefox container> sh -c 'echo $PULSE_SERVER; pactl info'` (the container is `myvm-firefox` or the name
   the gallery shows) → `unix:/tmp/myvm-desktop/pulse/native` and a default sink. Run it as the app user with
   `docker exec -u app …` to check the socket's access.
8. **A real sound.** Play a video or an audio file in Firefox (a YouTube page or a local `.ogg`). While it plays,
   `docker exec myvm-desktop sh -c 'PULSE_SERVER=unix:/run/myvm/pulse/native pactl list short sink-inputs'` lists a
   stream, and the Windows speakers play it.
9. **The dock.** The sound button appears in the top bar (with sound on). Opening it shows the state; the mute switch and
   the slider change `pactl get-sink-mute` and `get-sink-volume`. A failed change shows a notice, not a stuck slider.
   With sound off the button is absent.
10. **Recreate on change.** Untick the checkbox: the desktop is recreated (its window closes and reopens) and the
    `HostConfig.Devices` check in step 2 shows none.
11. **Image size.** `docker image inspect myvm/desktop:<tag> --format '{{.Size}}'`, before and after this change. Expect
    about 24 MiB more (section 2), with the caveat that it is an estimate.
12. **Restart.** After `myvm docker stop` and `start` the volume is back at its default (PulseAudio starts without saved
    state, by design, because the script is `-n`). Sound still works after the restart.

Known limits to watch: the volume is not saved across a restart; a second engine (not the default one) gets its own
`vm.toml` and its own check; sound from an app that was created before this change has no `PULSE_SERVER` until it is
recreated.
