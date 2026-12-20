# Phase 5b-1: 9P2000.L file server (`crates/p9`)

Status: library crate built and tested on Windows. It is not yet wired into the VM,
the TCP port, or the guest mount. Nothing in this phase starts a VM, engine or container.

## What it is

`crates/p9` is a self-contained library. It exports one host directory over any
`Read + Write` stream using the 9P2000.L dialect, the one the Linux `v9fs` client
uses with `version=9p2000.L`. The intended use is a localhost TCP listener that the
guest mounts with:

```
mount -t 9p -o trans=tcp,port=P,version=9p2000.L,aname=<token> <tag> <mountpoint>
```

Public API (`crates/p9/src/lib.rs`):

- `Config { root, token, read_only, max_msize, uid, gid, file_mode, dir_mode }`,
  with `Config::new(root, token)` for defaults (1 MiB msize, `0644`/`0755`, uid/gid 0).
- `serve_connection(Arc<Config>, impl Read + Write) -> io::Result<()>`: one session,
  until the peer closes the stream.
- `serve(TcpListener, Arc<Config>, Arc<AtomicBool>)`: accept loop. Loopback peers
  only, at most 4 concurrent sessions (thread each), 1 s accept poll so the stop flag
  is honoured.

The crate uses only `std` plus `log`, which is already in the workspace. It has
`#![forbid(unsafe_code)]`.

## Design

### Modules

| File | Role |
| --- | --- |
| `src/lib.rs` | Public API, `serve_connection`, `serve`, connection slot guard |
| `src/wire.rs` | Message numbers, `Framer` (frame reassembly with size checks), `Reader`/`Out` (bounds-checked body codec), `Fail` |
| `src/session.rs` | Fid table, version/attach negotiation, one handler per request |
| `src/tree.rs` | Confined host access: `confined`, link detection, qids, times, directory snapshots, positional I/O |
| `src/names.rs` | Component validation |
| `src/errno.rs` | Linux errno constants and the pure host-error mapping |

### Framing and size limits

- Every frame starts with a 4-byte size. A size below 7 or above the current limit
  closes the connection with `InvalidData`. The check happens before any further
  bytes are read, so a hostile header cannot force an allocation.
- The limit is 8192 bytes until `Tversion` succeeds, then the negotiated msize.
- The negotiated msize is `min(client msize, Config.max_msize)`. `Config.max_msize`
  must lie in `512..=16 MiB`, otherwise `serve_connection` returns `InvalidInput`.
- A body that does not parse (short field, string length past the end) closes the
  connection. An unparseable string that is valid length but invalid UTF-8 yields
  `EINVAL` on that request instead.
- `Tread`/`Treaddir` counts are clamped to `msize - 11`. `Tread` and `Twrite`
  payloads are bounded by the frame size.

### Fids

- Each fid stores its components below the root as `Vec<String>`. No host path is
  stored, so a fid cannot keep a stale path.
- The table holds at most 4096 fids. Further attaches or walks return `EMFILE`.
- Open state per fid is either a `File` (with read/write flags) or a directory
  snapshot. `Tclunk` drops it. `Tremove` drops it before deleting, because Windows
  refuses to delete open files.

### Confinement (the security core)

Every path is rebuilt from the canonical root plus validated components. `confined`
calls `symlink_metadata` on each component in turn and refuses any link:

- Unix: `is_symlink()` refuses with `EACCES`.
- Windows: `is_symlink()` or the `FILE_ATTRIBUTE_REPARSE_POINT` (`0x400`) attribute
  refuses with `EACCES`. That covers symlinks and junctions.
- After the walk, when the target exists, `canonicalize` must still start with the
  canonical root (defence in depth).
- `..` pops a component; at the root it stays at the root. `.` is a no-op. Other
  components go through name validation first.

Because the check runs on every operation rather than once at walk time, a link
created inside the share after a fid was walked is still refused.

### Name validation

`names::validate_name` applies to every platform:

- At most 255 bytes (`ENAMETOOLONG`).
- Empty, `.` and `..` are rejected as create names (`.`/`..` are handled by the walker).
- `/`, NUL, control characters, and `\ : * ? " < > |` are rejected (`EINVAL`).
- A trailing `.` or space is rejected, because Windows strips it and two names would alias.
- Reserved device names are rejected on the stem, case-insensitively, with or without
  an extension: `CON PRN AUX NUL CONIN$ CONOUT$ COM1..COM9 LPT1..LPT9`.

Deliberate deviation: the spec said the Windows rules apply "on Windows". They are
applied on every platform so that a share populated on Linux stays usable from
Windows, and so the test expectations are the same on all hosts.

### Qids, cookies and directory listings

- `qid.path` is FNV-1a over the component path joined with `/`. It is stable for a
  path. A rename changes the qid path of the renamed object.
- `qid.version` is `size ^ mtime_sec ^ mtime_nsec` (low 32 bits), so clients that
  cache by version see changes.
- `qid.type` is `0x80` for directories, `0` otherwise. Links are never produced.
- `Treaddir` takes a snapshot when the offset is 0 (or when no snapshot exists):
  `.`, `..`, then children sorted by name. Entry `i` has cookie `i + 1`. Later pages
  reuse the snapshot, so cookies stay valid while the fid is open. A rewind to offset
  0 takes a fresh snapshot.
- Children that are links, have non-UTF-8 names, or fail name validation are omitted.

### Attributes and policy

- `Tgetattr`: `mode` = type bits (`S_IFDIR`/`S_IFREG`) plus permission bits from
  `file_mode`/`dir_mode`. In read-only mode, or when the host file is read-only, the
  write bits are removed. `uid`/`gid` come from the config, `nlink` is 1, `rdev` 0,
  `blksize` 4096, `blocks` is `ceil(size/4096)*8`. `atime`/`mtime` come from the
  host. On Unix `ctime` comes from the host. On Windows `ctime` is the modification
  time. `btime`, `gen` and `data_version` are 0. Only the fields in the request mask
  (intersected with `0x7ff`) are reported as valid.
- `Tsetattr`: `SIZE` truncates or extends (refused above 64 GiB, see limits);
  `ATIME`/`MTIME` with or without `*_SET` set times, using server time when `*_SET` is
  absent. `MODE`, `UID` and `GID` are accepted and ignored: ownership and permission
  come from the policy. Times on directories are ignored (std cannot open a directory
  for attribute writes on Windows). Any change in a read-only share returns `EROFS`.
- `Tstatfs`: block size 4096, 2^26 blocks, 2^25 free, 2^20 files, 2^19 free files,
  name length 255. These are fixed constants, because std has no free-space query.
  Real free space is not reported.

### Errno mapping

`errno::errno_for` is a pure function of `(io::ErrorKind, Option<raw OS code>)`:

1. The raw code is used if the current platform's table recognises it. On Windows that
   is the Win32 table (`2,3 -> ENOENT`, `5,32,33 -> EACCES`, `19 -> EROFS`,
   `39,112 -> ENOSPC`, `80,183 -> EEXIST`, `87,123,161 -> EINVAL`, `145 -> ENOTEMPTY`,
   `206 -> ENAMETOOLONG`, `267 -> ENOTDIR`, `50 -> ENOTSUP`). On Linux the raw value
   is a Linux errno and is passed through when it is one of the constants used here.
2. Otherwise the kind decides (`NotFound -> ENOENT`, `PermissionDenied -> EACCES`,
   `AlreadyExists -> EEXIST`, `NotADirectory -> ENOTDIR`, `IsADirectory -> EISDIR`,
   `DirectoryNotEmpty -> ENOTEMPTY`, `ReadOnlyFilesystem -> EROFS`,
   `StorageFull -> ENOSPC`, `FileTooLarge -> EFBIG`, `InvalidInput`/`InvalidData -> EINVAL`,
   `Unsupported -> ENOTSUP`, anything else `EIO`).

`ErrorKind::FilenameTooLong` is not stable on the toolchain used here, so long names
are caught by name validation instead.

## Supported operations

| Request | Reply | Behaviour |
| --- | --- | --- |
| `Tversion` | `Rversion` | Accepts only `9P2000.L`; anything else replies `unknown`. Resets the session. |
| `Tattach` | `Rattach` | `afid` must be `NOFID` (else `EINVAL`). `aname` must equal the token (constant-time compare), else `EACCES`. `uname`/`n_uname` ignored. |
| `Twalk` | `Rwalk` | Up to 16 names. Clone with zero names. Partial walk on a later failure; first-element failure is an error. `newfid` must be unused unless equal to `fid`. |
| `Tlopen` | `Rlopen` | Directories: read only (`EISDIR` for write). Files: read/write per flags, `O_TRUNC` honoured. `O_CREAT` is ignored here, as in Linux. Devices and FIFOs refused (`EACCES`). |
| `Tlcreate` | `Rlcreate` | `O_EXCL` gives `EEXIST`. The fid becomes the new open file. Mode and gid are ignored. |
| `Tread` | `Rread` | Positional. Count clamped to msize-11. Directories `EISDIR`. |
| `Twrite` | `Rwrite` | Positional. Partial writes return the count written. Refused above offset 64 GiB (`EFBIG`). |
| `Tclunk` | `Rclunk` | Drops the fid. |
| `Tremove` | `Rremove` | Removes the file or empty directory and clunks the fid even on failure. Root gives `EPERM`. |
| `Tgetattr` | `Rgetattr` | See above. |
| `Tsetattr` | `Rsetattr` | See above. |
| `Treaddir` | `Rreaddir` | Snapshot cookies, honours count, `.` and `..` included. |
| `Tmkdir` | `Rmkdir` | Fid stays on the parent. |
| `Tunlinkat` | `Runlinkat` | Files; with `AT_REMOVEDIR` empty directories. Unlink of a directory without the flag gives `EISDIR`; remove of a file with the flag gives `ENOTDIR`. Links are refused (`EACCES`). |
| `Trenameat` | `Rrenameat` | Both parents must be directories. Source and target links refused. Replacing an existing directory depends on the host (Windows may give `EEXIST`). |
| `Tstatfs` | `Rstatfs` | Fixed geometry, see above. |
| `Tfsync` | `Rfsync` | `sync_all` on a writable open file; `EBADF` if not open. |
| `Tlock` | `Rlock` | Always succeeds (`P9_LOCK_SUCCESS`). Locks are not enforced. |
| `Tgetlock` | `Rgetlock` | Always reports `F_UNLCK`, echoing the request. |
| `Tflush` | `Rflush` | Acknowledged. Requests are handled serially, so there is nothing to cancel. |
| `Treadlink` | `Rlerror` | `ENOSYS`. |
| `Tsymlink`, `Tmknod`, `Tlink` | `Rlerror` | `EPERM`. Symlinks and links are not supported. |
| `Txattrwalk`, `Txattrcreate` | `Rlerror` | `ENOTSUP`. |
| any other type | `Rlerror` | `ENOSYS`. A malformed body of a known type closes the connection instead. |

Before a successful `Tversion`, any other request returns `EINVAL`.

## Limits and known gaps

- **Loopback only, one token.** The token is the only authentication. It is compared
  in constant time and must be non-empty. TCP `serve` drops non-loopback peers.
  `Tauth` is not implemented (`ENOSYS`), so the token is the `aname` in `Tattach`.
- **No symlinks, no hard links.** Any link in the share is refused, and links are
  omitted from directory listings. Removing a link through the share is refused too.
  On Windows, a reparse point of any kind (including a cloud-files placeholder) is
  refused. A user who wants a symlink in the share must replace it with a copy.
- **Fixed ownership and modes.** uid, gid and permission bits come from `Config`.
  `Tsetattr` mode/uid/gid are ignored, and `Tlcreate`/`Tmkdir` modes are ignored.
- **No locks.** Advisory locks are always granted and never enforced.
- **Fixed statfs.** Free space is not real. It is a constant 128 GiB free out of 256 GiB.
- **Offsets capped.** Writes and truncates above 64 GiB are refused (`EFBIG`). This
  stops a client forcing huge sparse or zero-filled allocations on the host.
- **O_APPEND is not special.** The server writes at the offset the client gives. The
  Linux client sends offsets for appends, but this has not been checked against a real
  client.
- **Serial requests per session.** One request at a time per connection, so
  `Tflush` has nothing to cancel.
- **Qid path changes on rename.** A renamed file or directory gets a new qid path.
  Clients that cache by qid path may see a stale entry until they re-look it up.
- **Names must be UTF-8.** A non-UTF-8 name from the client is `EINVAL`. A host file
  with a non-UTF-8 name is omitted from listings.
- **Limits:** msize `512..=16 MiB` (default 1 MiB); 4 concurrent sessions; 4096 fids
  per session; 16 names per walk; 1 s accept poll. Pre-version frames are at most
  8192 bytes. Sessions that are running when `serve` is stopped keep running until
  their client disconnects.

## Test results

Run on Windows 11 (host), toolchain `cargo 1.99.1`:

- `cargo test -p p9`: 21 unit tests (`errno`, `names`, `wire`, `tree`), 2 fuzz-style
  tests, 22 scenario tests, 1 TCP test. All pass.
- The fuzz test runs 2000 random buffers and every truncated, length-corrupted and
  byte-corrupted variant of 18 valid requests, each through `serve_connection`. No panic.
- The symlink escape test: this account cannot create file symlinks, so it used a
  junction for the directory link (`mklink /J`) and skipped the file-link check with a
  printed note. Walks, opens and listings were refused for the junction, and the
  outside file was not touched. The unprivileged path is what is verified here.
- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo clippy -p p9 --all-targets --target x86_64-unknown-linux-gnu -- -D warnings`:
  clean. This is a compile and lint check for Linux, not a test run.

Full workspace gate results are in the commit message and in the final report.

## Not verified against a real Linux client

These need a Linux guest with `v9fs` and are not done here:

- Mounting with `trans=tcp,port=P,version=9p2000.L,aname=<token>` and the exact
  options the guest kernel uses (`msize`, `cache=`, `access=`, `posixacl`).
- The guest's use of `Tgetattr`, `Treaddir` and `Tlopen` in the sequences `ls`, `cp`,
  `find` and `git` produce. Only the operations as the spec lists them are tested.
- Cache behaviour: how the client uses `qid.version` and the attribute cache, and
  whether stale data appears after host-side changes.
- Real kernel `Tlcreate`/`Tmkdir` mode and gid handling, and `O_APPEND` and
  `O_DIRECT` requests.
- Throughput and latency at the default msize, and behaviour when the guest reads
  large files in parallel.
- Behaviour when the guest unmounts or the TCP connection drops mid-operation.
- Windows file symlinks (not creatable by an unprivileged account here) and cloud
  placeholder reparse points.
- Running the Linux test suite. The Linux code paths are type-checked and linted only.
- macOS (not a target).
