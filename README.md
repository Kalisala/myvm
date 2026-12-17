<img src="assets/icon.svg" width="64" height="64" alt="">

# MyVM

MyVM is a lightweight virtual machine manager for Windows, written in Rust. It runs on the
Windows Hypervisor Platform (WHPX), and its own device models are built for low latency
between your input and the guest's display. The same app runs Linux and Windows 11 guests
and gives the Windows `docker` command a Docker engine.

![MyVM Manager: the Docker panel with running containers](assets/screenshots/docker-panel.png)

## Features

- **Desktop manager.**
  - A New VM wizard with Linux and Windows 11 presets.
  - Each VM runs in its own process, so a stuck guest never freezes the manager.
  - Live status, ISO hot-swap, USB attach and detach, snapshots, and a stats overlay (HUD).
- **Docker engine.**
  - One click sets up a small Alpine Linux VM running `dockerd`, and your Windows `docker`
    CLI talks to it.
  - When a container publishes a port (`-p 8080:80`), MyVM forwards it to `localhost`
    automatically.
- **A PC compatible with QEMU's**, so stock firmware works.
  - Firmware: OVMF (UEFI).
  - Storage: NVMe and AHCI, with raw, qcow2 and VHDX disk images.
  - Network: e1000e with built-in user-mode NAT and inbound port forwarding.
  - Other devices: Intel HD Audio, TPM 2.0 and Hyper-V enlightenments.
- **USB and serial.** An xHCI controller with an absolute-pointer tablet, virtual USB mass
  storage, and passthrough of host USB devices and COM ports.
- **Scripting.** The `myvm` CLI covers VM definitions (`vm.toml`), runs, snapshots and
  live control. A separate `myvm-img` tool handles disk images.

## Install

Download `myvm-<version>-x86_64.msi` from
[Releases](https://github.com/Kalisala/myvm/releases) and run it.

- **What it installs:** MyVM with the OVMF firmware, Start Menu and optional Desktop
  shortcuts, and an option to add `myvm` to your `PATH`.
- **Requirements:** Windows 10 or 11 (x64) with the **Windows Hypervisor Platform**
  optional feature turned on.

## Quick start

### A Linux or Windows VM

1. Open **MyVM** from the Start Menu.
2. Click **New VM**, pick a preset, and choose an installer ISO.
3. Click **Start**. The VM opens in its own window.

Each VM lives in `%USERPROFILE%\.myvm\vms\<name>\`, which holds `vm.toml`, the disk, the
NVRAM and `vm.log`.

### Docker

In the manager:

1. Select **Docker** in the sidebar.
2. Click **Set up Docker**. The first time, it downloads Alpine Linux and installs Docker,
   which takes about 2 minutes.
3. When the panel shows **Running**, click **Set as default for docker**, or copy the
   `DOCKER_HOST` line it shows.

From a terminal:

```powershell
myvm docker create          # one-time setup (about 2 minutes)
myvm docker start           # engine ready in about 20 s
$env:DOCKER_HOST = "tcp://127.0.0.1:2375"
docker run -d -p 8080:80 nginx
start http://localhost:8080 # the published port is forwarded automatically
myvm docker stop            # clean shutdown
```

`myvm docker status` shows the engine, its containers and the active port forwards.
`myvm docker env` prints the connection settings.

> **Security note.** The Docker API is unauthenticated and listens only on `127.0.0.1`.
> Any program running on your PC can control the engine. That gives it root inside the
> engine VM, but not on Windows. This is the same trade-off as Docker Desktop's
> "Expose daemon on tcp://localhost:2375" option.

## Command line

```text
myvm [manager]                          open the VM Manager
myvm vm list | create | delete ...      manage VM definitions (vm.toml)
myvm run <name> [--headless] [--detach] boot a managed VM
myvm snapshot list|create|restore|delete <vm> ...
myvm ctl <vm> status|swap-iso|eject-iso|usb-attach|usb-detach|forward|reset|shutdown|stop
myvm docker create|start|stop|status|env
myvm disk create <path> <size>          create a .raw, .qcow2 or .vhdx disk
myvm usb list | serial list             list host USB devices or COM ports
myvm boot --firmware <dir> [options]    low-level boot (see `myvm boot --help`)
```

To forward host ports into any VM, use `--forward [tcp:][ADDR:]HOSTPORT:GUESTPORT` on
`boot`, add a `forwards = ["8080:80"]` line to `vm.toml`, or edit **Hardware & Ports** in
the manager. To change forwards on a running VM, use `myvm ctl <vm> forward add|rm|list`.

## Building from source

This needs the Rust toolchain (edition 2024) on Windows. The release installer also needs
the WiX Toolset.

```powershell
cargo build --release -p myvm -p myvm-img
cargo test --workspace
.\wix\build-msi.ps1 -Build              # produces the MSI
```

The workspace is split into crates:

| Crate | Contents |
|---|---|
| `crates/hv` | Hypervisor backends (WHPX now, KVM planned) |
| `crates/devices` | Device models |
| `crates/machine` | PC assembly and vm.toml handling |
| `crates/storage` | Disk image formats |
| `crates/usb` | USB devices |
| `crates/frontend` | Display window |
| `apps/myvm` | The `myvm` CLI and the manager |

[`PLAN.md`](PLAN.md) covers the design. [`docs/docker-runtime.md`](docs/docker-runtime.md)
covers the Docker engine.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
The bundled OVMF firmware comes from the TianoCore EDK II project (BSD-2-Clause-Patent).

Created in [T3 Code](https://t3.codes).
