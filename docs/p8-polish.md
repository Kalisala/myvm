# Phase 8 — Polish (TOML VM Library, Snapshots, Process-per-VM IPC, egui Manager, KVM Backend)

Phase 8 turns MyVM into a daily-driver desktop VM application without hand-editing flags:

1. **TOML VM definitions & VM library (`crates/machine/src/vm_config.rs`)**:
   - Portable `vm.toml` schema storing CPUs, RAM, firmware/NVRAM, virtual disk,
     ISO, USB disk images, host USB filters (`VID:PID`), COM2 target, network,
     audio, Hyper-V, TPM, large pages, and HUD preferences.
   - Default library at `%USERPROFILE%\.myvm\vms\<name>\vm.toml` (`$HOME/.myvm/vms/<name>/vm.toml`
     on Linux; overridable via `MYVM_HOME`).
   - CLI: `myvm vm list | create | delete`, `myvm run <name|vm.toml>`.

2. **VM Snapshots (`crates/storage/src/snapshot.rs`)**:
   - Captures a consistent copy of the VM's virtual disk (`.raw`/`.qcow2`/`.vhdx`)
     and UEFI NVRAM (`vars.fd`) into `<vm-dir>/snapshots/<snap>/` with
     `snapshot.toml` metadata (`name`, `description`, `created_unix_secs`,
     `disk_filename`, `disk_bytes`, `has_vars`).
   - Atomic rollback on restore (`create`, `list`, `restore`, `delete`).
   - CLI: `myvm snapshot create | list | restore | delete`.

3. **Process-per-VM isolation & live IPC (`apps/myvm/src/ipc.rs`)**:
   - Each running VM runs in its own isolated `myvm boot ... --ipc-state <file>`
     child process so the manager UI never blocks even if a guest hangs (`PLAN.md` §2).
   - Lightweight JSON-lines control channel on `127.0.0.1:<ephemeral-port>` with
     a `.run.json` runtime state descriptor (`pid`, `ipc_port`, `started_unix_secs`).
   - Live runtime commands: `Status`, `SwapIso`, `AttachUsb`, `DetachUsb`, `Reset`, `Stop`.
   - CLI: `myvm ctl <vm> status | swap-iso <path> | eject-iso | usb-attach <VID:PID> | usb-detach <port> | reset | stop`.

4. **Desktop GUI Manager & New-VM Wizard (`apps/myvm/src/manager.rs`)**:
   - Native `eframe`/`egui` desktop UI (`myvm` with no args or `myvm manager`).
   - Sidebar VM list with live Running/Stopped indicators polled asynchronously over IPC.
   - One-click **New VM Wizard** (Linux / Windows 11 / Custom presets, auto disk & NVRAM creation).
   - Live VM settings editor (vCPUs, RAM, ISO, live host COM port picker, live host USB device picker, Net/Audio/TPM/Hyper-V toggles).
   - Live runtime controls (Start GUI, Stop, Swap/Eject ISO, Hot-Plug/Unplug USB) and Snapshots manager.

5. **Linux KVM hypervisor backend (`crates/hv/src/kvm.rs`)**:
   - Implements `hv::{Hypervisor, Vm, Vcpu}` over `/dev/kvm` `ioctl`s on Linux
     (`KVM_CREATE_VM`, `KVM_CREATE_IRQCHIP`, `KVM_SET_USER_MEMORY_REGION`,
     `KVM_GET_DIRTY_LOG`, `KVM_CREATE_VCPU`, `KVM_RUN`, `KVM_GET/SET_REGS`,
     `KVM_GET/SET_SREGS`, `KVM_SIGNAL_MSI`, `KVM_INTERRUPT`), with cross-platform
     ABI/ioctl layout tests compiled on all hosts.
