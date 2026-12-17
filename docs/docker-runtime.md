# Docker runtime VM (Option A)

MyVM runs Docker the same way Docker Desktop and Podman machine do: a small Linux VM runs
`dockerd`, and the host `docker` CLI talks to it over a forwarded TCP port.

```
Windows host                                   MyVM guest (Alpine 3.25, tiny-cloud)
docker CLI ── tcp://127.0.0.1:2375 ──► NAT port forward ──► dockerd :2375
browser    ── 127.0.0.1:8080       ──► NAT port forward ──► container -p 8080:80
```

## Verified on 2026-12-17

All of this was run by hand on the dev host (WHPX, MyVM 0.1.0 release build).

- **Base image:** the official Alpine cloud image
  `https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/cloud/alpine-3.25.1-x86_64-tiny-r0.qcow2`
  - 101 MiB qcow2 v3 with 64 KiB clusters, 384 MiB virtual size, no compressed clusters.
    MyVM's qcow2 backend reads it as is.
  - sha512 `b5a7672d0198ae33c8681652b58157a0ecb8b6d6731dff01cdda280df0279c96f51a85474b59fecd06d31e680159929d4bb526619eaa90f04aaf74c27cf51849`
  - GPT layout: ESP (118 MiB, limine), BIOS boot, ext4 root. It boots under MyVM's OVMF
    over NVMe and reaches a `ttyS0` login prompt in about 27 s.
- **Configuration:** tiny-cloud's NoCloud datasource reads a vfat or iso9660 volume labelled
  `cidata` or `CIDATA` with `meta-data` and `user-data` files. A 1.44 MB FAT12 image with
  VFAT long names, attached with `--usb-disk`, works: the kernel command line already loads
  `usb-storage`.
- **user-data:** tiny-cloud runs a `#!` script as root in its final phase.
- **Disk size:** the stock 384 MiB disk is too small; `apk add docker` fails with ENOSPC.
  Growing the virtual disk before first boot is enough, because tiny-cloud's `expand_root`
  grows partition 3 and the ext4 filesystem to fill it (6 GiB disk gave a 5.6 GiB root).
- **cgroups:** `dockerd` fails with "Devices cgroup isn't mounted" unless the OpenRC
  `cgroups` service is enabled in the `boot` runlevel.
- **Docker version:** Alpine 3.25 ships Docker 29.10.2. `docker run hello-world` works,
  pulling through the NAT. First-boot provisioning takes about 2 minutes, mostly `apk`
  downloads.

### Working user-data

```sh
#!/bin/sh
exec >/dev/ttyS0 2>&1
echo MYVM-PROVISION-START
apk add --no-cache -q docker >/dev/null
echo 'DOCKER_OPTS="-H unix:///var/run/docker.sock -H tcp://0.0.0.0:2375 --tls=false"' >> /etc/conf.d/docker
rc-update add cgroups boot; rc-service cgroups start
rc-update add docker default
rc-service docker start
for i in $(seq 1 90); do docker info >/dev/null 2>&1 && break; sleep 1; done
docker info >/dev/null 2>&1 && echo MYVM-DOCKER-READY || echo MYVM-DOCKER-FAILED
```

`meta-data`:

```
instance-id: myvm-docker-1
local-hostname: myvm-docker
```

## Plan

1. **Inbound TCP port forwarding** in the NAT (`devices::net_nat`): `--forward`, the vm.toml
   `forwards` list, and runtime add, remove and list over IPC (`myvm ctl <vm> forward ...`).
2. **`storage::seed`**: FAT12 `cidata` image writer.
3. **`myvm docker` command:**
   - `create`: download the pinned image and check its sha512 (cached), convert or copy it
     into the VM dir, grow it to `--disk-size` (default 32 GiB), write the seed, write a
     vm.toml (Linux preset, no audio or TPM, `forwards = ["tcp:127.0.0.1:2375:2375"]`), then
     do a headless first boot until `MYVM-DOCKER-READY`.
   - `start`, `stop`, `status`, and `env` (prints `DOCKER_HOST=tcp://127.0.0.1:2375` and
     how to set up a `docker context`).
4. **Automatic port publishing:** a host-side watcher in the VM process polls the Docker
   API (`GET /containers/json`) through the forwarded port and adds or removes NAT forwards
   for every published TCP port. `docker run -p 8080:80 nginx` is then reachable at
   `http://localhost:8080` on Windows.
5. **Manager UI:** a Docker engine panel with create, start and stop, status, `DOCKER_HOST`,
   and the published ports.

## Security notes

- The daemon port is unauthenticated, so it is forwarded only on `127.0.0.1`. Any local
  process can then drive `dockerd`, which means root in the VM but not on the host. This is
  the same trade-off as Docker Desktop's "expose daemon on tcp://localhost:2375" option.
  A later hardening step is a Windows named pipe (ACL'd to the user) or TLS.

## Status (2026-12-17)

Steps 1–4 are implemented and were verified end to end on the dev host:

- `myvm docker create`: about 85 s, including the image download, checksum check,
  provisioning and a clean power-off.
- `myvm docker start`: about 30 s from start until the Docker API answers.
- The Windows `docker` CLI works through `DOCKER_HOST=tcp://127.0.0.1:2375`.
- `docker run -p 8080:80 nginx:alpine` is reachable at `localhost:8080` about 3 s after the
  container starts, and the forward is removed when the container goes away.
- `myvm docker stop`: an ACPI power-off that shuts the guest down cleanly in about 5 s. The
  provisioning script also installs `acpid`, because the tiny image has no power-button
  handler.

Step 5, the manager UI panel, is implemented in `apps/myvm/src/docker_panel.rs`:

- A pinned **Docker** entry above the VM list in the sidebar, with a status dot. The engine VM
  is not listed as an ordinary VM.
- A set-up card with an Advanced section (disk, memory, CPUs, API port). Setup shows a four-step
  stepper, a progress bar and a details log. A failure shows a banner and **Try again**.
- **Start** and **Stop** run on background threads. Stop is an ACPI power-off that falls back to
  a forced stop after 60 s. The "start automatically when MyVM opens" setting is saved to
  `manager.toml` next to the VM folder.
- While the engine runs: a "Connect from Windows" block with copy buttons, a **Set as default
  for docker** button (creates or repoints the `myvm` docker context), and a containers table
  refreshed every 2 s with port links, Start/Stop and Remove.

The CLI and the panel share one implementation (`create_engine_in`, `start_engine`,
`stop_engine`). The panel's state rules are unit-tested. Its on-screen layout still needs a
visual check.

## Fixed issues

- **Hang when the output of `myvm docker start` is captured.** Rust spawns child processes
  with `bInheritHandles=TRUE`, so the detached VM process inherited the caller's stdout
  pipe and kept it open. The fix clears `HANDLE_FLAG_INHERIT` on MyVM's own standard
  handles before a detached spawn, and starts the VM in a new process group
  (`ipc::spawn_detached`).
- **Intermittent slow boots and "NVMe Disk ... Not Found" in OVMF.** These have the same
  cause.
  - A guest NVMe Flush ran `FlushFileBuffers` on the image file. With a large dirty backlog
    (a freshly copied or converted image, or a disk that was just written heavily) that call
    took up to 11 s.
  - Every NVMe command ran on one serial worker, so OVMF's 5 s command timeout fired. It
    reset the controller, and the late completion was then posted into the new queues.
  - A stress harness (80 boots, 8 in parallel, fresh copies) showed 19 of 80 failures
    before the fix and 160 of 160 good boots after it.
  - The fix has four parts:
    1. Flush and admin commands run on their own workers.
    2. Queue generations drop stale completions.
    3. Each writable disk is synced once before the vCPUs start.
    4. An NVMe background flusher syncs about once a second after writes, so a guest flush
       stays cheap.
