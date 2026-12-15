# MyVM Phase 2 (P2): Screen, keyboard and mouse

Goal: OVMF setup and graphical applications are visible and usable in a host
window with responsive keyboard and mouse input (**input -> photon < 25 ms** at
60 Hz, steady presentation, no framebuffer MMIO traps).

## PCI Bus 0 Layout (Q35)

| BDF | Device | IDs / Class / IRQ | BARs & Behavior |
|---|---|---|---|
| `00:00.0` | Q35 MCH host bridge | `8086:29C0`, class `06:00:00` | P1 (`PCIEXBAR` -> `0xE000_0000`) |
| `00:01.0` | **Bochs display** | `1234:1111`, class `03:80:00` (Other Display), rev `2`, subsys `1AF4:1100` | **BAR0**: 16 MiB prefetchable 32-bit RAM-mapped VRAM (`GuestMemoryMapper`, `track_dirty = true`)<br>**BAR2**: 4 KiB MMIO (`+0x000..0x400` EDID 1.4, `+0x400..0x420` VGA stub, `+0x500..0x520` VBE DISPI, `+0x600..0x608` QEMU ext regs) |
| `00:02.0` | **xHCI controller** | `1B36:000D`, class `0C:03:30`, rev `1`, INTA -> GSI `18` (`16 + ((2 + 0) % 8)`) | **BAR0**: 16 KiB 64-bit MMIO (`0x0000` Capability + ExtCaps, `0x0040` Operational + Ports `0x440..`, `0x1000` Runtime + Interrupter 0 `0x1020`, `0x2000` Doorbells)<br>Port 1: USB 2.0 Full-Speed **HID Tablet** (`0627:0001`, 6-byte report `[buttons, x_lo, x_hi, y_lo, y_hi, wheel]`, `0..=32767` X/Y) |
| `00:1F.0` | ICH9 LPC/ISA bridge | `8086:2918`, class `06:01:00`, rev `2` | P1 (`PMBASE` -> `0x600`) |

## Legacy ISA Input (`0x60`, `0x64`)

- **Intel 8042 PS/2 controller**:
  - Data port `0x60` (1 byte) and status/command port `0x64` (1 byte). Port `0x61` remains mapped to PIT system control.
  - Keyboard IRQ -> ISA IRQ `1` (PIC pin 1 / IOAPIC pin 1).
  - Aux mouse IRQ -> ISA IRQ `12` (PIC slave pin 4 / IOAPIC pin 12).
  - DSDT (`\_SB_.PCI0.LPC_`) declares `PNP0303` (keyboard) and `PNP0F03` (PS/2 mouse) during machine integration.

## Shared Traits & Crates

- `devices::input`: `KeyCode` (US-104 physical keys) and `MouseButtons`.
- `devices::GuestMemoryMapper`: maps device RAM (display BAR0 VRAM) directly into the hypervisor with `track_dirty = true` and queries/resets dirty page bitmaps (`WHvQueryGpaRangeDirtyBitmap`).
- `crates/usb` (`usb`): `UsbSpeed`, `SetupPacket`, `ControlResult`, `UsbDevice`, and `UsbTablet`.
- `crates/frontend` (`frontend`): `DisplaySource`, `InputSink`, `StatsProvider`, `FrameUpdate<'a>`, `winit` + `wgpu` dedicated render thread, keyboard grab (`WH_KEYBOARD_LL`, released by Right-Ctrl), and built-in stats overlay.

## Responsiveness Contract (`PLAN.md` §2)

- **Zero MMIO traps on framebuffer writes**: BAR0 VRAM is plain guest RAM mapped via `GuestMemoryMapper` (`track_dirty = true`); only dirty 4 KiB pages are read and converted into merged scanline ranges for `wgpu::Queue::write_texture`.
- **Dedicated render thread**: `winit` event handling and input injection never wait on GPU rendering or swapchain presentation; `Mailbox` (then `Immediate`, then `Fifo`) presentation keeps input-to-photon latency **< 25 ms**.
- **Immediate input with coalescing**: key and pointer events go straight to `UsbTablet` / `I8042` and trigger an interrupt immediately without waiting for frame ticks; `UsbTablet` coalesces consecutive motion-only updates in place while preserving button transitions.
- **Keyboard grab**: Windows low-level hook captures system keys (`Win`, `Alt-Tab`, `Ctrl-Esc`, `Alt-Esc`) while grabbed and focused; **Right-Ctrl** releases grab immediately.
- **Stats overlay**: hotkey-toggled HUD displaying FPS, frame time, input-to-photon latency, guest resolution, grab state, and VM exits/sec by reason.
