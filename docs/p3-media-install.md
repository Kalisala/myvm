# MyVM Phase 3 (P3): Media, Storage, and OS Install

Goal: Mount ISO files as an AHCI/ATAPI CD-ROM, attach virtual hard disks via
multi-queue NVMe running on dedicated I/O threads (vCPU threads never block on
disk I/O), and boot & install a real Linux guest (Alpine) from ISO to NVMe disk.

## PCI Bus 0 Layout (Q35)

| BDF | Device | IDs / Class / IRQ | BARs & Behavior |
|---|---|---|---|
| `00:00.0` | Q35 MCH host bridge | `8086:29C0`, class `06:00:00` | P1 (`PCIEXBAR` -> `0xE000_0000`) |
| `00:01.0` | Bochs display | `1234:1111`, class `03:80:00` | P2 (BAR0 16 MiB RAM-mapped VRAM, BAR2 4 KiB MMIO) |
| `00:02.0` | xHCI controller | `1B36:000D`, class `0C:03:30`, INTA -> GSI `18` | P2 (BAR0 16 KiB MMIO, Port 1 USB HID Tablet) |
| `00:03.0` | **NVMe controller** | `1B36:0010`, class `01:08:02`, rev `2`, INTA -> GSI `19`, 64-bit MSI cap | **BAR0**: 16 KiB 64-bit MMIO (NVMe 1.4 regs + doorbells); up to 16 I/O SQ/CQ pairs; Namespace 1 (`512` B LBA); async I/O on dedicated `IoWorker` |
| `00:1F.0` | ICH9 LPC/ISA bridge | `8086:2918`, class `06:01:00`, multifunction | P1 (`PMBASE` -> `0x600`) |
| `00:1F.2` | **ICH9 AHCI SATA** | `8086:2922`, class `01:06:01`, rev `2`, INTA -> GSI `23`, 64-bit MSI cap | **BAR5** (ABAR): 4 KiB MMIO (AHCI 1.3); Port 0 ATAPI CD-ROM (`EB140101`, 2048 B sectors, SCSI MMC-3 packet commands) on dedicated `IoWorker` |

## Serial Console Interrupts

- **COM1 (`0x3F8`, ISA IRQ 4)**: wired to PIC/IOAPIC IRQ 4 with standard 16550
  `IER` (`RDI`, `THRI`), `IIR`, `FCR`, and `MCR.OUT2` gating so Linux `8250`
  serial consoles (`console=ttyS0`) work interactively without polling stalls.

## Storage Crate (`crates/storage`)

- `BlockBackend`: lock-free positional `read_at`/`write_at`/`flush` trait (`Send + Sync`).
- `RawDisk`: raw disk image backed by `std::fs::File` (`FileExt::seek_read`/`seek_write`).
- `IsoImage`: read-only 2048-byte-sector ISO image.
- `MemDisk`: in-memory block backend for unit tests and synthetic UEFI/bootable images.
- `IoWorker`: dedicated ordered worker thread per controller so vCPU doorbell
  writes return immediately without blocking on host file I/O.

## CLI Additions (`apps/myvm`)

- `myvm disk create <path> <size>` — create a raw virtual disk image (e.g. `4G`).
- `myvm boot --iso <path> --disk <path> [--vars <path>] ...` — attach ISO to
  AHCI ATAPI CD-ROM, raw disk to NVMe Namespace 1, and optionally persist OVMF
  UEFI NVRAM variables across reboots.
