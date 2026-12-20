# Phase 4a results: the desktop agent (myvm-agent), built and unit-tested, not run live

Date: 2026-12-20. Branch `t3/phase4a-desktop-agent`, from `5bffe7c` (docker-desktop). The design is section 3.8 of
`docs/docker-desktop.md`; this file records what was built, what the endpoints are, what the unit tests cover, and what
is **not** verified live. No VM, engine or container was started, and docker was not run. The agent binary was not
built, and no desktop image was built.

## Gate

- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo test --workspace --no-fail-fast`: all 36 test binaries pass (exit 0). The timing test
  `frontend::renderer::tests::hires_timer_wakes_promptly_on_timeout_and_event` failed once in an earlier run and passed on
  the next two; it is untouched by this work and is timing-sensitive.
- `cargo clippy -p myvm-agent --target x86_64-unknown-linux-gnu --all-targets -- -D warnings`: clean. The agent is
  compiled for Linux (the target where it runs), so its `cfg(unix)` paths are checked. The Linux tests were not run
  (no Linux linker on this host).

## What was built

### 1. The agent: `apps/myvm-agent` (new workspace member)

| File | What |
|---|---|
| `src/http.rs` | HTTP/1.1 reading and writing on `Read`/`Write`. Head limit 8 KiB, body limit 1 MiB, a total deadline of 5 s per request (`Deadline` wrapper, plus the socket's per-read timeout), chunked bodies refused (501), every reply closes. |
| `src/routes.rs` | The route table, the bearer check (constant-time compare), the handlers, and `App::process` (route, then token, then body, then handler). |
| `src/parse.rs` | Parsers for `lswt` and `wlr-randr` output, the argv and mode and clipboard body validators. Pure, tested on sample text. |
| `src/host.rs` | `Host` trait (every process spawn goes through it), `SystemHost` (`grim`, `lswt`, `wlr-randr`, `wl-paste`, `wl-copy`, detached launch), `fake::FakeHost` for tests. |
| `src/server.rs` | Accept loop, one thread per connection, cap 8 (over the cap: an immediate 503), a slot guard that releases on panic. |
| `src/main.rs` | Reads `MYVM_AGENT_PORT` (default 7410) and the token at `/run/myvm/agent.token`, binds, serves. |
| `src/lib.rs` | Constants: `DEFAULT_PORT = 7410`, `LISTEN_HOST = "0.0.0.0"` (see deviation 1), `TOKEN_PATH`. |

JSON is parsed and written with `serde_json`, which the workspace already uses (deviation 3).

### 2. Build and image

- `scripts/build-agent.ps1` (new): the same flow as `build-dock.ps1` (engine check, generated one-crate workspace,
  build on the engine, `docker cp` the binary out, ELF check), writing `apps/myvm/assets/desktop/myvm-agent`. Not run.
- `apps/myvm/assets/desktop/Dockerfile.agent-build` (new): `rust:alpine`, static musl build, stub-layer caching, the
  export stage holds only the binary. Not run.
- `.gitignore`: `/apps/myvm/assets/desktop/myvm-agent`. `.gitattributes`: `**/Dockerfile.agent-build` is LF.
- `apps/myvm/assets/desktop/Dockerfile`: `COPY agent/ /usr/local/bin/`. The `agent/` folder is always in the build
  context (empty when there is no binary), so the same Dockerfile builds with or without the agent, and the binary
  lands at `/usr/local/bin/myvm-agent`.
- `entry.sh`: after the `ready` marker and before the poller. When `/usr/local/bin/myvm-agent` is executable, it writes
  `/run/myvm/agent.token` (`head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n'`, then `chmod 600`) and runs the agent
  in a background loop (up to 5 runs, 2 s apart) with output to `/run/myvm/agent.log`. Without the binary, nothing
  changes.
- `apps/myvm/src/docker/desktop.rs`:
  - `agent_binary()` reads the binary once per process: next to `myvm.exe` first, then `apps/myvm/assets/desktop`
    in a checkout (`find_agent_binary`, tested with a fake file check).
  - `desktop_image_tag(ime)` = `desktop_image_tag_with(ime, agent_binary())`. The agent's bytes join the hash when
    present, so a new agent build is a new image tag. The dock builds on the same tag, so it follows.
  - `desktop_context_tar(agent: Option<&[u8]>)` adds `agent/` and, when given, `agent/myvm-agent` (mode 0755).
  - `ensure_desktop` prints one warning line per image build when there is no agent, and builds the image without it.
  - Every desktop image changes tag once, because the Dockerfile and `entry.sh` changed. That is one rebuild per
    engine on the next desktop start.

### 3. Host client: `crates/dockerkit/src/agent.rs` (new)

- `AgentClient { port, token }` with `health()`, `screenshot()`, `screenshot_scaled(Option<u32>)`, `windows()`,
  `launch(&[String]) -> pid`, `clipboard_get()`, `clipboard_set(&str)`, `set_mode(w, h)`.
- Calls go through `api::request_full` (the existing plain-HTTP helper, with timeouts: health 2 s, calls 5 s,
  screenshot 15 s). Every call except health sends `Authorization: Bearer`.
- `AgentError`: `NotRunning`, `Unauthorized`, `Disabled`, `Timeout`, `Invalid(String)`, `Engine(String)`, with plain
  sentence `Display` text. Status mapping: 401 unauthorized, 403 disabled, 408/504 timeout, 400/404/405/411/413/431/501
  invalid, others engine. Socket mapping: connection refused and any failed probe are "not running"; a timed-out
  read is a timeout.
- `fetch_token(engine_port) -> Result<String, AgentError>`: `api::exec_capture` of `cat /run/myvm/agent.token` in the
  `myvm-desktop` container. A stopped container or a missing file is `NotRunning`. The token must be hex.
- `agent_forward_spec(port)` = `tcp:127.0.0.1:P:P`.

### 4. Host forward and config

- `crates/machine/src/vm_config.rs`: `DockerSettings.agent_port: u16`, serde default 7410, `0` means off, and
  `DEFAULT_AGENT_PORT`. The test covers an old `[docker]` table (defaults to 7410), an explicit `0`, and the default.
- `apps/myvm/src/ipc.rs` `build_boot_args`: adds `--forward tcp:127.0.0.1:<agent_port>:<agent_port>` when `agent_port`
  is not 0, unless `vm.toml` already forwards that port. It is derived at each boot, so existing engines get it without
  a migration. The test covers the default, `0`, the no-doubling rule, and no `[docker]` table.

### 5. CLI: `apps/myvm/src/docker/agent.rs` (new), wired as `myvm docker agent`

```
myvm docker agent status
myvm docker agent screenshot <file.png>
myvm docker agent windows
myvm docker agent clipboard get
myvm docker agent clipboard set <text...>
myvm docker agent launch <argv...>
myvm docker agent mode <width> <height>
[--name <engine>]   (before the command, or anywhere except after `launch`)
```

Parsing is pure and tested (commands, `--name` placement, `launch` taking its argv verbatim, `mode` bounds, `.png`
check). The run path checks: `agent_port` not 0, the engine running and answering (`ping`), then the token, then the
call. Each failure prints one line that says what to start.

## Endpoints (as built)

All except `GET /health` need `Authorization: Bearer <token>`. Errors are `{"error": "..."}` with the status shown.

| Method and path | Request | Reply | Errors |
|---|---|---|---|
| `GET /health` | none | `{"ok":true,"version":"0.2.2"}` | |
| `GET /screenshot[?w=N]` | `w` in 1..8192 scales to N px wide (`grim -s`, factor = N / current width from `wlr-randr`) | `image/png` | 400 bad w, 500 no current mode, 504 grim timeout (10 s) |
| `GET /windows` | none | `{"windows":[{"app_id","title"}]}` from `lswt -c ta` | 500, 504 (5 s) |
| `POST /launch` | `{"argv":[...]}`: at least 1, at most 32 elements, each at most 4 KiB, no NUL; argv[0] is a bare name (`[A-Za-z0-9._+-]`) or absolute; the program must exist and be executable | `{"pid":N}`; detached, own process group, output appended to `/run/myvm/apps.log`; a reaper thread | 400 |
| `GET /clipboard` | none | `{"text":"..."}` from `wl-paste --no-newline --type text` (2 s, 256 KiB) | 403 when `/run/myvm/clipboard.off` exists; an empty clipboard is `""` |
| `POST /clipboard` | `{"text":"..."}`, at most 256 KiB | `{"ok":true,"bytes":N}` via `wl-copy` on stdin (2 s; stdout is not read, because `wl-copy` forks) | 403, 413, 400 |
| `POST /mode` | `{"width":W,"height":H}`, both 320..8192 | `{"ok":true,"output":"...","width":W,"height":H}` via `wlr-randr --output <first> --custom-mode WxH@60` (5 s) | 400, 500 no output |

Limits: head 8 KiB (431), body 1 MiB (413), `Content-Length` required on body endpoints (411), a 5 s total
deadline per request (408), 8 connections at once (503 beyond that). Unknown path 404; known path with the wrong method
405 with `Allow`. A missing or wrong token is 401 with `WWW-Authenticate: Bearer`, and the token check runs before the
body is read.

## Unit tests (all pass)

- `myvm-agent` (43 tests): auth (missing, wrong, prefix of the right token, no `Bearer` scheme, right), constant-time
  compare, size limits (head over the limit, body over the limit, a declared body length checked before reading),
  411 for a body endpoint without a length, malformed JSON on every body endpoint, 404, 405 with `Allow`, launch
  validation (empty, relative path, shell-looking name, non-string element, unknown program, over 4 KiB, over 32
  elements, exact 4 KiB and 32 accepted, NUL), mode validation (both bounds, missing field, non-number, no
  truncation), clipboard (round trip, 403 off, 413 over the limit), screenshot scale and bad widths, windows JSON, the
  `lswt` and `wlr-randr` parsers on sample text, the `Deadline` reader, the response writer, and a loopback test of the
  accept loop (a reply that closes, and a silent client cut off with 408).
- `dockerkit` agent (16 tests, against a local fake agent and the scripted engine): health with no token, launch with
  the token and JSON body, the status-to-error map, socket-to-error map, a closed port reads as not running, the
  clipboard size check before any request, clipboard set and get, windows, set_mode body, screenshot bytes, 401
  surfaced, the forward spec, `fetch_token` (the file read, a stopped desktop, a missing file, a non-hex token).
- `myvm` (desktop 4 new tests, docker agent 7 tests, ipc 1 new test): the agent in the context only when
  present, the Dockerfile copy line and the entrypoint start, a changed agent changes the tag, the lookup order, the
  CLI parsers, and the boot forward rules.
- `dockerkit::tar::read_back` now accepts directory entries (typeflag 5). This was needed for the `agent/` folder in
  the context, and the existing assertion that only regular files exist had no reason to hold for the desktop.

## NOT verified live (the user's checks)

Nothing below has run. The first live checks should be these, in this order:

1. **`lswt -c ta` output format.** The parser assumes one window per line, the title then the app-id, separated by a
   tab. I could not confirm this from a sample: the man pages I found describe `-c` as a per-character field selector
   and describe the TSV layout differently by version. If the format differs, `/windows` returns an empty list
   without an error. Run `lswt -c ta` in the desktop container and check the bytes first.
2. **`wlr-randr` output format.** The parser assumes the layout the tests use (`WxH px, R Hz (current)` under an output name), written from what I know of wlr-randr, not from a captured run. Check it against
   a real `wlr-randr` run.
3. **The forward.** `127.0.0.1:7410` on Windows to the guest's `0.0.0.0:7410` (deviation 1). Check `myvm docker status`
   shows the forward, and `curl` `/health` from the host.
4. **The desktop image build** with `COPY agent/ /usr/local/bin/` when `myvm-agent` is present, and when it is absent
   (the empty folder). Check the warning line on the absent build.
5. **The token and the start.** The `od`/`tr` token in busybox ash, `chmod 600`, the agent's first start, and its log.
6. **Each endpoint against the real tools**: `grim -s` at a scale, `wl-paste --no-newline --type text` with and without
   a clipboard, `wl-copy` returning promptly (the fork and the pipe), a detached `foot` surviving the agent's requests,
   and `wlr-randr --custom-mode` with the poller running at the same time.
7. **The 8-connection cap** and the 5 s deadline under load. Only the constants and one silent-client test are covered.
8. **The clipboard flag.** The agent honours `/run/myvm/clipboard.off`, but nothing on the host writes it in this phase
   (see deviation 5).

## Deviations from the brief

1. **The agent binds `0.0.0.0`, not `127.0.0.1`.** The brief said loopback. The host forward connects to the guest's own
   address (as the engine's `0.0.0.0:2375` does), so a loopback listener would refuse it. The bearer token guards every
   endpoint except `/health`. The constant is `LISTEN_HOST` in `lib.rs`, with its reason.
2. **`fetch_token` returns `AgentError`, not `Result<String, String>`.** The typed error gives the CLI the
   "not running" case directly.
3. **`serde_json` in the agent**, not a hand-written JSON parser. It is already in the workspace and in `Cargo.lock`,
   and parsing arbitrary clipboard text by hand is the kind of code that goes wrong. The HTTP server is hand-written on
   `std::net`, as the brief asked.
4. **The agent forward is derived at boot, not written to `vm.toml`'s `forwards`.** So it does not show in the forward
   list, and engines made before this phase get it without a migration. **Risk:** boot binds every forward first, so
   something else on the Windows host using 7410 stops the engine from starting. This is the same risk the API port
   already has. Set `agent_port` to another port, or to 0, on a clash.
5. **The clipboard flag is honoured but not written.** The brief said the host writes `clipboard.off`. Nothing in 4a
   toggles it. It belongs with the manager's clipboard setting in phase 4b. Until then the file can be written by hand
   with `docker exec myvm-desktop touch /run/myvm/clipboard.off`.
6. **`screenshot?w=N` is a width, not a factor.** The brief said "w= to scale (use grim -s)". `grim -s` takes a factor,
   so the agent divides N by the current mode width (from `wlr-randr`) to get it.
7. **The agent is not built, and the image is not rebuilt.** Per the brief, `build-agent.ps1` was written but not run.
   Without the binary the desktop builds as before, except for the one-time tag change (deviation 8).
8. **The desktop image's tag changes once for everyone.** The Dockerfile and `entry.sh` changed, so each engine rebuilds
   the desktop image on its next start. The agent's bytes join the hash only when present.
9. **`agent_binary()` is read once per process** (a `OnceLock`). A rebuilt agent takes effect at the next `myvm.exe`
   start, not live.
10. **The launched apps' output** goes to `/run/myvm/apps.log`, not to nothing. The brief did not say; it is the
    only way to see why an app dies.
11. **`scripts/build-agent.ps1` and `Dockerfile.agent-build` are new files in this phase.** The brief said generalise
    or copy the dock script, and I copied it: the dock script is specific to the dock's crates and its image step.

## Not done (out of scope for 4a, as the brief said)

- No UI, so no strings in `i18n.rs`. The manager's thumbnails, clipboard sync on focus change, drag-and-drop through
  the archive endpoint, and `POST /launch {container, cmd}` are phase 4b.
- The poller is unchanged.
- `crates/frontend` is untouched.
