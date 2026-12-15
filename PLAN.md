# MyVM — Plan

A lightweight, **responsive** virtual machine in Rust that can boot ISOs and install
operating systems, use portable virtual disk files, pass host USB/COM ports through,
and show the guest desktop in a window driven by mouse and keyboard.

## 1. Architecture

**Hardware-assisted virtualization, not CPU emulation.** Guest code runs natively on
the CPU through the host hypervisor API, behind one `hv` trait:

- **Windows host:** Windows Hypervisor Platform (WHPX) — primary target.
- **Linux host (later):** KVM.

We own the VMM: vCPU loop + device models.

**Look like QEMU's PC so stock firmware works.** Emulating QEMU's Q35/i440FX
platform, `fw_cfg` and the Bochs display lets unmodified **OVMF** (UEFI) and later
**SeaBIOS** boot ISOs and installers. **UEFI-first**: framebuffer only, no legacy VGA
text modes initially.

**Inbox-driver devices** (no driver ISO needed):

| Need | Device |
|---|---|
| Hard disk | **NVMe** (few exits, multi-queue; inbox in Windows 10/11 and Linux) |
| ISO / CD-ROM | **AHCI** + ATAPI |
| Display | **Bochs display** (PCI 1234:1111), RAM-backed linear framebuffer |
| Input | **USB tablet** on xHCI (absolute pointer, no capture); PS/2 i8042 for early boot |
| USB | **xHCI** (tablet + host passthrough) |
| Serial | **16550 UART** (debug log, COM passthrough) |
| Network (optional) | **e1000e** + user-mode NAT; virtio-net later |

Platform: RAM layout, CMOS/RTC, PIC, IOAPIC, PIT, HPET, ACPI PM timer, PCI host,
ACPI tables, `fw_cfg`. LAPIC is handled by the hypervisor (WHPX xAPIC/x2APIC,
KVM in-kernel). Reuse rust-vmm crates where they fit (`vm-memory`, `vm-superio`,
`acpi_tables`).

## 2. Responsiveness

### Budgets (acceptance criteria for every phase)

| Metric | Target |
|---|---|
| Host input → updated frame on screen | **< 25 ms** (60 Hz) |
| Display frame pacing | steady 60 fps while the guest draws, no dropped frames |
| Guest desktop under disk/network load | no visible stalls |
| Manager UI | never blocks on a VM, even when a guest hangs |

Built-in **stats overlay** (hotkey): fps, input latency, VM exits/sec by reason.
CI runs latency/throughput benchmarks; regressions fail the build.

### Rules

- **Display:** framebuffer is plain guest RAM (never trapped MMIO). Changed pages come
  from hypervisor dirty-page tracking (`WHvQueryGpaRangeDirtyBitmap` / KVM dirty log);
  only dirty scanlines upload to a wgpu texture. Render thread is separate from vCPU
  threads; low-latency present (mailbox / immediate). Host cursor rendering where
  possible (virtio-gpu cursor plane later). Window resize drives guest resolution
  (EDID); HiDPI aware.
- **Input:** USB tablet from phase 2. Events inject immediately with an interrupt,
  never batched to frames; mouse motion coalesced per guest poll. Low-level keyboard
  hook grabs Win/Alt-Tab while focused; Right-Ctrl releases.
- **CPU and timers:** in-hypervisor APIC; **Hyper-V enlightenments** for Windows guests
  (reference TSC page, synthetic timers, APIC EOI assist); TSC passthrough, HPET;
  large-page-backed, pre-faulted guest RAM.
- **I/O:** vCPU threads never block on I/O. Doorbell writes hand off to dedicated I/O
  threads (IOCP on Windows, io_uring on Linux). qcow2 metadata cached in memory.
- **Process model:** each running VM is its own process; the manager UI talks to it
  over IPC (named pipe / Unix socket); framebuffer shared via shared memory.

## 3. Workspace layout

```
myvm/
  crates/
    hv/         hypervisor trait + backends: whpx (first), kvm (later)
    machine/    memory, vCPU threads, interrupt routing, ACPI, fw_cfg, exit stats
    devices/    I/O + MMIO bus, pic, ioapic, pit, hpet, rtc, uart, i8042, pci,
                bochs-display, ahci, nvme, xhci, e1000e, hda
    storage/    BlockBackend trait: raw, iso, qcow2, vhdx (async I/O threads)
    usb/        USB device model, tablet, host passthrough (rusb/libusb)
    frontend/   window (winit + wgpu), input mapping, egui UI, stats overlay
  apps/
    myvm        GUI app (VM manager + VM display) / CLI
    myvm-img    disk tool: create / convert / resize / info
  firmware/     prebuilt OVMF and SeaBIOS binaries
```

VM definition: a TOML file (CPUs, RAM, disks, CD-ROM, USB filters, ports).

## 4. Phases

| # | Phase | Exit criterion |
|---|---|---|
| 0 | **Foundations**: workspace, `hv` trait, WHPX backend, vCPU run loop, PIO/MMIO bus, exit stats per reason | Test guest prints "hello" via emulated serial; exit stats reported |
| 1 | **Minimal PC**: memory map, CMOS, PIC/IOAPIC, PIT/HPET, PM timer, PCI host, `fw_cfg`, ACPI (MADT/FADT/DSDT/MCFG), in-hypervisor APIC, large-page RAM | OVMF boots to UEFI shell (serial log) |
| 2 | **Display + input**: RAM framebuffer, dirty-page tracking, wgpu render thread, PS/2 + minimal xHCI with USB tablet, keyboard grab, stats overlay | OVMF setup usable in a window; input→photon < 25 ms |
| 3 | **Media + install**: block backend, ISO, AHCI/ATAPI CD-ROM, **NVMe** disk on I/O threads | Linux (Alpine, Ubuntu) installs from ISO and boots from disk |
| 4 | **Windows guests**: SMP, timer/interrupt correctness, Hyper-V enlightenments, TPM 2.0 (CRB + MS reference TPM), Secure Boot vars | Windows 10/11 install; desktop smooth |
| 5 | **Virtual disks**: qcow2, VHDX import/export, hot-swap ISO, `myvm-img` | Disk file moves between VMs and opens in QEMU/Hyper-V |
| 6 | **USB passthrough**: full xHCI, host devices via `rusb`, hot-plug UI | Host USB stick/webcam works in guest |
| 7 | **Other ports**: COM passthrough (`serialport`), network (e1000e + slirp/smoltcp NAT), audio (Intel HDA + `cpal`) | Guest networking, sound, COM device |
| 8 | **Polish**: egui manager + wizard, process-per-VM, save/restore, snapshots, auto-resize, virtio-gpu/virtio drivers, KVM backend | Daily use without editing configs |

Phases 0–3 = core milestone: a working VM installing Linux from an ISO.

## 5. Testing

- Register-level unit tests per device against its spec.
- Headless boot tests in CI asserting on serial / OVMF debug-port (0x402) output.
- Framebuffer screenshot diffs.
- Reference: compare behavior with QEMU+WHPX on the same image.
- Tests needing a hypervisor skip cleanly when it is unavailable.

## 6. Risks

- Device-model correctness is the long pole (especially phase 4).
- USB passthrough on Windows hosts needs WinUSB (Zadig) or UsbDk on the device.
- WHPX requires the "Windows Hypervisor Platform" optional feature (+ reboot).
- Windows 11 requires TPM 2.0 + Secure Boot (registry bypass until phase 4 TPM lands).
- No 3D acceleration; framebuffer graphics only (virtio-gpu 2D later).

## 7. Assumptions

1. Hosts: Windows first, Linux (KVM) later; no macOS.
2. Guests: Linux first, then Windows 10/11.
3. UEFI-only boot initially; SeaBIOS later.
4. Networking in scope (phase 7).
