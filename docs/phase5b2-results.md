# Phase 5b-2: Windows folders in the engine and containers

Status: built and unit-tested on Windows. **Not yet run against a live engine.** This phase did not start or touch
the engine VM or any container; the live checks in section 7 are for the maintainer.

Builds on `docs/phase5b1-results.md` (the 9P2000.L server, `crates/p9`) and `docs/phase5-decisions.md` (9P over TCP
through the NAT gateway). Section 23 of `docs/docker-desktop.md` gives the summary.

## 1. What the user gets

```
myvm docker share add docs C:\Users\me\Documents --ro
myvm docker share list
myvm docker share remove docs
```

A share appears in the engine at `/mnt/host/<name>`. A container bind-mounts it like any folder:
`-v /mnt/host/docs:/data:ro`. In the dock's container editor, Volumes tab, a bind mount has a
**Windows folder…** picker that lists the mounted shares.

## 2. Configuration (`vm.toml`)

Shares are an array of tables inside `[docker]`:

```toml
[docker]
# ...
[[docker.shares]]
name = "docs"
path = 'C:\Users\me\Documents'
read_only = true            # optional, default false

[[docker.shares]]
name = "media"
path = 'D:\'
allow_root = true           # needed for a drive root, default false
```

| Field | Rule |
| --- | --- |
| `name` | Letters, digits, `-` and `_`; at most 32 characters. Unique, **ignoring case** (`Docs` and `docs` clash). |
| `path` | Absolute with a drive letter (`C:\...` or `C:/...`), must exist when checked. Normalized on write (`C:\...`, no trailing separator). |
| `read_only` | Default `false`. Enforced by the 9P server (`Config.read_only`) and by the mount flag `ro`. |
| `allow_root` | Default `false`. Without it, a drive root (`C:\`) is refused. |

Refused paths: relative (`Users\me`), a drive without a slash (`C:`), UNC (`\\server\share`), device paths
(`\\.\`, `\\?\`), any `.` or `..` component, Windows-invalid characters (`<>"|?*:` after the drive), a component
ending in a dot or space, reserved device names (`CON`, `NUL`, `COM1`…, with or without an extension), control
characters, and paths longer than 259 characters. The checks are pure and in `crates/dockerkit/src/shares.rs`.

At most 16 shares are served. A bad share is reported and skipped; the others still serve.

## 3. Design

### 3.1 Where each piece runs

| Piece | Where | Why there |
| --- | --- | --- |
| Config (`[[docker.shares]]`) | `crates/machine/src/vm_config.rs`, `ShareConfig` | Same file and serde path as the other `[docker]` settings. |
| Checks, plan, commands, parsers | `crates/dockerkit/src/shares.rs` | Portable and pure, so the Linux helper can build it. Tested without an engine. |
| 9P servers, mount reconcile | `apps/myvm/src/docker/shares.rs`, thread `myvm-shares` in the VM process | The token lives in memory for one VM start. The VM process already runs the clipboard bridge and the port publisher the same way. |
| The VM process gets the config | `myvm boot --docker-shares <vm.toml>`, passed by `ipc::build_boot_args` for every engine with `[docker]` | A share added later is picked up without a reboot. |
| Mount in the engine | One-shot helper container, `alpine:3.25`, privileged, `--pid=host`, `--network=host` | Enters the VM's mount namespace with `nsenter -t 1 -m`. See 3.3. |
| Dock list of shares | `/srv/myvm/shares.txt`, read by the dock through its existing `/srv/myvm` bind | See 3.4. |
| CLI | `myvm docker share add|list|remove` (`apps/myvm/src/docker/shares.rs`) | Edits `vm.toml` like the other `docker` commands. |

### 3.2 Serving (host side)

For each good share the thread:

1. Makes a 16-byte random token (`getrandom`), printed as 32 lowercase hex characters. It is made per share, per
   VM start, and kept in memory only.
2. Binds `127.0.0.1:0` (loopback only; `p9::serve` also refuses non-loopback peers) and starts `p9::serve` with
   `Config { root: <folder>, token, read_only, .. }` on its own thread.

Changing a share's folder or mode starts a new server with a new token. Removing a share stops its server, but only
after its mount is gone, so a mount is never left pointing at a stopped server.

### 3.3 Mounting (engine side)

The reconcile runs when:

- the shares changed (checked every 2 seconds from `vm.toml`),
- the engine answers `/_ping` and an earlier attempt is owed,
- every 60 seconds while shares are wanted (this restores a mount that vanished).

It takes these steps, each as a one-shot helper container with `--privileged --pid=host --network=host`:

1. **Read the mount table**: `nsenter -t 1 -m -- cat /proc/mounts`. The names mounted as `9p` under `/mnt/host/`
   are the current state.
2. **Plan** (`dockerkit::shares::plan`, pure). A wanted share mounted from its current endpoint is kept. One mounted
   from an older endpoint is unmounted and mounted again. A mount nothing wants is unmounted. The record is what
   this VM start mounted, so a mount from before this VM start (there should be none) is never trusted.
3. **Apply**: `nsenter -t 1 -m -- sh -c <script>`. The script runs `modprobe 9p; modprobe 9pnet_fd`, unmounts the
   planned names, and for each mount runs:

   ```
   mkdir -p /mnt/host/<name> && mount -t 9p -o trans=tcp,port=<P>,version=9p2000.L,aname=<token>,msize=65536,access=any,nodev,nosuid[,ro] 10.0.2.2 /mnt/host/<name>
   ```

   It writes `/srv/myvm/shares.txt` last (via a `.tmp` file and `mv`). A failed step prints `FAIL <what>`, and the
   script goes on. The host reads the `FAIL` lines from the container log.

The helper is removed after every run, whether or not it worked. The image is pulled once if the engine lacks it.

The gateway `10.0.2.2` is `devices::GATEWAY_IP`. A test in `apps/myvm` pins the two together. The NAT maps guest TCP to
`10.0.2.2:<port>` onto host `127.0.0.1:<port>` for any port (`devices::net_nat`, `map_host_tcp_target`). The existing
test `udp_and_tcp_nat_proxy_round_trip_via_gateway_to_host_localhost` drives a real guest TCP connection through the
gateway to a host listener on a random loopback port. So **no port forward is needed**, and none is added.

### 3.4 How the dock learns the names

The container editor offers `/mnt/host/<name>` as a bind source. It needs the names, not the mounts. The dock
(`myvm/dock`) already binds `/srv/myvm` read-write, and the reconcile writes `/srv/myvm/shares.txt` (lines
`name rw|ro`, names only, no token). The editor reads it when it opens (`dockerkit::shares::load_dock_shares`).

This was chosen over the two options the brief named:

- **An env var** `MYVM_SHARES` on the dock: the dock's spec mismatch is checked only at recreate time, so every
  share change would need a dock recreate and a new check.
- **A bind of `/mnt/host` into the dock with `rslave`**: needs shared mount propagation in the VM, which is not
  verified, and it only lists names.

The bind source is resolved by `dockerd` in the VM's own namespace, so a container bind of `/mnt/host/docs` works
without the dock seeing the mount at all.

### 3.5 Where the token is

| Place | Lifetime | Who can read it |
| --- | --- | --- |
| VM process memory | VM start | The VM process only. |
| The helper container's `Cmd` | One helper run, then removed | Anyone with the engine API (the same trust as the engine). Removed even when the run fails. |
| The helper's `sh -c` argv in the VM | Seconds, while the helper runs | Root in the engine VM, and a container with `--pid=host` (which sees the VM's processes). |
| The kernel's 9P mount options | Until unmount or VM stop | Possibly `/proc/mounts` in the VM. **Not verified**; see section 6. |

The token is **not** written to disk, **not** in `vm.toml`, and **not** in any container that lives on. It is not in
the dock, the desktop, or any user container's `docker inspect`.

## 4. Security

**What a share exposes.** Any process in the engine VM that knows a share's port and token can read the folder
(and write it, unless the share is read-only). That includes root in the VM and any container that can reach
`10.0.2.2` through the NAT, since containers on the host network and on the bridge both can. The port is not a secret
(it is in the mount options). The token is.

**What the Windows host exposes.** `p9::serve` accepts loopback peers only. A process on the Windows host can reach
`127.0.0.1:<port>` directly, but it still needs the token.

**Lifetime.** The token is made per share per VM start. A VM restart gives new tokens and new ports. A token that
leaked from one VM start is useless after the VM stops.

**Read-only is enforced twice.** The 9P server refuses every mutation when `Config.read_only` is set (`EROFS`,
`crates/p9/src/session.rs`), and the mount has the `ro` flag. The mount flag alone would not stop a client that
mounts the share itself with a token. A rw mount of a ro share needs the token, and the server refuses the write.

**Windows path confinement** is the p9 crate's (`docs/phase5b1-results.md`): every path is rebuilt from the canonical
root; symlinks and every reparse point, including junctions and cloud placeholders, are refused at each depth; names
are checked; and `Tremove` refuses a link.

**Names and paths** are checked before anything is served (section 2), so a share name never reaches the shell
unchecked (the mount script takes names only from `[A-Za-z0-9_-]`, and the token and port are never user input).

**The helper** is privileged and shares the host's PID and network namespaces. It runs only the commands built by
`dockerkit::shares`, from a fixed image, and it is removed after each run.

## 5. Tests

Run on Windows 11, `cargo 1.99.1`.

- `cargo test -p dockerkit shares`: 24 tests in `shares.rs`. Name rules, Windows path rules (relative, UNC, device, `..`, roots,
  reserved names, long paths, control characters), duplicates by case, the share limit, the token format, the
  mount command with its options, the apply script (order, `FAIL` lines, list written last), the plan (keep, mount,
  remount on a changed endpoint, unmount of an unwanted or stale mount, no unmount of a mount the table no longer
  shows), `/proc/mounts` parsing (only `9p` under `/mnt/host/`), the share list file.
- `cargo test -p dockerkit`: 711 tests, all pass (this includes the new `pid_mode` test and an editor test for the
  share list).
- `cargo test -p machine docker`: the `[[docker.shares]]` parse, the defaults, and a round trip that keeps the table last.
- `cargo test -p myvm shares`: 10 tests, including the server state machine (new share, unchanged share, changed mode
  replaces the server and keeps the old one until its mount is gone, failed mount not recorded, failed unmount kept)
  and **a real 9P exchange over loopback**: `Tversion` and `Tattach` with the token get `Rattach`, and a wrong token
  gets `Rlerror`. Also the gateway constant against `devices::GATEWAY_IP`.
- `cargo test -p myvm -- boot_args parses_clipboard_config docker_`: the `--docker-shares` flag and the boot args.
- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo test --workspace --no-fail-fast`: 1532 passed, 0 failed.

The engine is not used by any test. The `live_*` tests in `crates/dockerkit/tests` are ignored unless the maintainer
enables them, as before.

## 6. Not verified (needs a live engine)

- **The helper image has `nsenter`.** Alpine's busybox is expected to ship it; the known `alpine` + `nsenter -t 1 -m`
  pattern relies on that. If it does not, every reconcile fails with `nsenter: not found` in the logs.
- **The 9P TCP transport modules.** The script loads `9p` and `9pnet_fd`. If the VM's kernel builds them in, or names
  them differently, `mount` reports `unknown transport` or `no such device`. Check with `ls /lib/modules/*/kernel/net/9p`.
- **The mount options and `aname`.** The mount line is built from the Linux 9P client's option names. Check that the
  live mount accepts `msize=65536`, `access=any` and `version=9p2000.L`. Also check whether `/proc/mounts` shows the
  `aname` (the token) in the options, as section 3.5 notes.
- **Guest client behaviour.** `ls`, `cp`, `git`, and what the client does with `qid.version` and caching: these were
  not tested against a real Linux client (see the list in `docs/phase5b1-results.md`).
- **Propagation.** Not used by this design, so nothing to check. The dock reads a file, not a mount.
- **Idle cost.** The 60-second verify runs one helper container a minute while any share exists. Measure it with
  `docker events` during the live check.
- **Behaviour on a dropped connection.** A `umount` while a client has files open, or a TCP drop mid-write, is not
  verified.
- **The helper container is removed on every path** (`remove_container` after the run). A crash between create and
  remove leaves a container named `myvm-shares-helper` with the token in its `Cmd`; the next run removes it first.

## 7. Live checks (for the maintainer)

Run these with the engine started (`myvm docker start`) and a Windows folder you can recognize. The Windows `docker`
CLI works against the engine (`DOCKER_HOST=tcp://127.0.0.1:2375`).

1. **Add a read-only share.**
   `myvm docker share add docs C:\Users\<you>\Documents --ro`
   Expected: `share 'docs': C:\Users\<you>\Documents as /mnt/host/docs (read-only)`, then
   `the running engine applies it within a few seconds`.

2. **The list shows it mounted.** Wait about 5 seconds, then `myvm docker share list`.
   Expected:
   ```
   NAME             MODE MOUNTED  FOLDER
   docs             ro   yes      C:\Users\<you>\Documents
   ```

3. **The engine has the mount.**
   `docker run --rm --privileged --pid=host --network=host alpine nsenter -t 1 -m -- grep /mnt/host /proc/mounts`
   Expected: a line `... /mnt/host/docs 9p ro,...` (the options are the kernel's, and the token is in them only if
   the kernel shows it; see section 6).

4. **A container lists the folder.** `docker run --rm -v /mnt/host/docs:/d alpine ls /d`
   Expected: the files of the Windows folder, the same names as in Explorer.

5. **Read-only refusal.** `docker run --rm -v /mnt/host/docs:/d alpine sh -c "echo x > /d/myvm-test.txt"`
   Expected: `sh: can't create /d/myvm-test.txt: Read-only file system`, exit status 2. The file is not on Windows.

6. **Read-write share.** `myvm docker share add media D:\work\scratch` (choose a folder you can afford to change),
   then `docker run --rm -v /mnt/host/media:/d alpine sh -c "echo hello > /d/myvm-test.txt && cat /d/myvm-test.txt"`.
   Expected: `hello`, and `D:\work\scratch\myvm-test.txt` exists on Windows with that text. Delete it afterwards.

7. **The dock offers the share.** Open a container's edit window in the dock, Volumes tab, add a bind mount, and
   open the **Windows folder…** picker. Expected: `/mnt/host/docs (read-only)` and `/mnt/host/media`. Only shares
   that are mounted are listed (the list is written after a successful mount).

8. **Refused settings.** `myvm docker share add bad C:\` → refused: `a drive root (C:\) is refused; set allow_root = true`.
   `myvm docker share add net \\server\share` → refused: `network (UNC) paths cannot be shared`.
   `myvm docker share add docs C:\other` → refused: `the name is already used` (or the duplicate check, for a name
   that differs only in case).

9. **Remove.** `myvm docker share remove docs`, then within about 5 seconds `myvm docker share list` shows no `docs`,
   the `grep /mnt/host` in step 3 shows no `docs` line, and `docker run --rm -v /mnt/host/docs:/d alpine ls /d`
   fails with `no such file or directory` (no mount, no folder).

10. **Restart.** `myvm docker stop`, then `myvm docker start`: the shares mount again, with new ports and tokens. Check
    with step 2.

11. **Engine not running.** With the engine stopped, `myvm docker share list` shows `MOUNTED` as `unknown` and the note
    that the engine is not running. `share add` says it takes effect when the engine starts.

12. **Idle.** With one share mounted and nothing else running, `docker events --since 5m` shows one
    `myvm-shares-helper` create/start/die/destroy group per minute, and nothing else from MyVM.

## 8. Deviations from the brief

- **No `/run/myvm/shares.json`.** The token is not written anywhere. The mount runs from the reconcile's own
  command, in a helper that is removed afterwards. The only file written in the engine is the names list
  (`/srv/myvm/shares.txt`), which holds no secret.
- **The dock gets names from `/srv/myvm/shares.txt`**, not an env var or a `/mnt/host` bind (section 3.4).
- **No CLI reconcile.** The tokens live in the VM process, so `share add|remove` only edits `vm.toml`. The running
  VM's thread reads the file every 2 seconds. Nothing else in `myvm docker` has a control channel to the VM process
  for this, and adding one was not needed.
- **Duplicate names are refused ignoring case**, not only exact duplicates.
- **Run dialog.** The dock's container editor is the only place with bind rows (`crates/dockui/src/container_editor.rs`).
  The Docker Hub image runner (`crates/dockerkit/src/run.rs`) has no bind rows, so it does not offer shares.
- **`share add` stores the normalized path** (`C:\Users\me\Docs`), not what was typed.
- **`ContainerSpec` gained `pid_mode`** (for the helper's `--pid=host`), with a test.
- **Comments in `vm.toml`** are lost when a share is saved, as they are for every other setting this code saves
  (`def.save` re-serializes the file).
- **Dependencies:** `apps/myvm` gained `p9` (path dependency) and `getrandom = "0.3"` (already in `Cargo.lock`).

## 9. Files

- `crates/dockerkit/src/shares.rs` (new): checks, plan, commands, parsers, dock list.
- `crates/dockerkit/src/api.rs`: `ContainerSpec.pid_mode`.
- `crates/dockerkit/src/editor_state.rs`: the share list on the editor state.
- `crates/dockerkit/src/templates.rs`: `pid_mode: None` in two specs.
- `crates/dockui/src/container_editor.rs`: the **Windows folder…** picker in the bind row.
- `crates/machine/src/vm_config.rs`: `ShareConfig`, `DockerSettings.shares`.
- `apps/myvm/src/docker/shares.rs` (new): the server thread, the helper runner, the CLI.
- `apps/myvm/src/docker.rs`: `share` command, usage line.
- `apps/myvm/src/boot.rs`: `--docker-shares`.
- `apps/myvm/src/ipc.rs`: boot args.
- `apps/myvm/Cargo.toml`: `p9`, `getrandom`.
