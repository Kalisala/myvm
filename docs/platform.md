# MyVM platform (P1): QEMU-Q35-compatible PC

Goal: stock OVMF (firmware/ovmf/code.fd, edk2-stable202611 RELEASE, OvmfPkgX64,
no SMM) boots to the UEFI shell on our machine, unmodified. Where in doubt,
behave like QEMU's `q35` machine type; QEMU source (hw/i386/pc_q35.c,
hw/pci-host/q35.c, hw/isa/lpc_ich9.c, hw/nvram/fw_cfg.c, hw/acpi/*) and the
OVMF source (OvmfPkg/Library/PlatformInitLib, OvmfPkg/PlatformPei,
OvmfPkg/Library/QemuFwCfgLib) are the references.

## Guest physical memory map

| Range | What |
|---|---|
| 0 .. low_ram_end | RAM. `low_ram_end = min(ram, 0x8000_0000)` |
| 0xB000_0000 .. 0xC000_0000 | PCIe ECAM (MMCONFIG), 256 buses; OVMF programs PCIEXBAR to this |
| 0xC000_0000 .. 0xFEC0_0000 | 32-bit PCI MMIO window (BARs) |
| 0xFEC0_0000 | IOAPIC (4 KiB), 24 pins, APIC ID 0 → choose ID = vcpu_count |
| 0xFED0_0000 | HPET (1 KiB) |
| 0xFEE0_0000 | Local APIC — emulated by the hypervisor, never on our bus |
| 4 GiB − code_size − vars_size | `vars.fd`, writable RAM mapping (no pflash in P1 → OVMF uses emulated variables) |
| 4 GiB − code_size .. 4 GiB | `code.fd`, read+execute mapping (writes are ignored MMIO) |
| 0x1_0000_0000 .. | RAM above 4 GiB (`ram - low_ram_end`) |

## I/O ports and IRQs

| Ports | Device | ISA IRQ → GSI |
|---|---|---|
| 0x20–0x21, 0xA0–0xA1 | 8259 master/slave | — (output → vCPU0 ExtINT) |
| 0x4D0–0x4D1 | 8259 ELCR (edge/level per IRQ) | |
| 0x40–0x43 | 8254 PIT | IRQ0 → **GSI 2** |
| 0x61 | NMI status/control, PIT ch2 gate + speaker | |
| 0x70–0x71 | MC146818 RTC/CMOS (bit 7 of 0x70 = NMI mask) | IRQ8 → GSI 8 |
| 0x92 | Fast A20 / INIT (bit 0 = reset) | |
| 0x3F8–0x3FF | COM1 16550 | IRQ4 → GSI 4 |
| 0x402 | QEMU debugcon (OVMF debug log in DEBUG builds) | |
| 0x510 (u16), 0x511, 0x514–0x51B | fw_cfg selector, data, DMA address (big endian) | |
| 0x600 (OVMF sets PMBASE) | ACPI PM: PM1a_EVT 0x600 (4), PM1a_CNT 0x604 (2), PM_TMR 0x608 (4, 3.579545 MHz, 24-bit), GPE0 0x620 (16) | SCI IRQ9 → GSI 9, level, active high |
| 0xCF8 / 0xCFC–0xCFF | PCI config mechanism #1 | |
| 0xCF9 | Reset control (write 0x06/0x0E → reset) | |

ISA IRQ n (n ≠ 0) goes to PIC pin n **and** IOAPIC pin n; IRQ0 goes to PIC
pin 0 and IOAPIC pin 2. PCI INTx: device `d`, pin `p` (0=A) → IOAPIC GSI
`16 + ((d + p) % 8)`, level-triggered, active low (declared in the DSDT `_PRT`).

## PCI (bus 0)

| BDF | Device | IDs |
|---|---|---|
| 00:00.0 | Q35 MCH host bridge | 8086:29C0, PCIEXBAR at cfg 0x60 (64-bit) |
| 00:1F.0 | ICH9 LPC/ISA bridge | 8086:2918, PMBASE cfg 0x40, ACPI_CNTL cfg 0x44 (bit 7 = PM I/O enable), PIRQ[A-D]_ROUT 0x60–0x63, PIRQ[E-H]_ROUT 0x68–0x6B, RCBA 0xF0 |

## CMOS (RTC NVRAM) contents written at boot

| Offset | Value |
|---|---|
| 0x15/0x16 | base memory KiB (640) |
| 0x17/0x18, 0x30/0x31 | extended memory KiB above 1 MiB, capped at 0xFFFF |
| 0x34/0x35 | (low_ram_end − 16 MiB) / 64 KiB, capped at 0xFFFF |
| 0x5B/0x5C/0x5D | (RAM above 4 GiB) / 64 KiB, 24-bit |
| 0x5F | vcpu_count − 1 |

## fw_cfg

Keys: 0x0000 signature "QEMU", 0x0001 ID (bit0 traditional, bit1 DMA),
0x0005 NB_CPUS (u16), 0x000F MAX_CPUS (u16), 0x0019 FILE_DIR. Files:
`etc/e820` (RAM above and below 4 GiB, reserved for ECAM), `etc/acpi/tables`,
`etc/acpi/rsdp`, `etc/table-loader` (QEMU BIOS linker/loader commands),
`bootorder` (empty), `etc/boot-fail-wait` (u32).

## Timing

All timer devices use `devices::time::{Clock, TimerQueue}`; no device spawns
threads or reads the host clock directly.
