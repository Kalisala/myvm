# Phase 7 — Other Ports (COM Passthrough, e1000e NAT Networking, Intel HDA Audio)

Phase 7 rounds out the PC platform with the three remaining host-projected ports
from `PLAN.md`:

1. **COM2 serial passthrough (`0x2F8..=0x2FF`, IRQ 3)** — host COM port bridge via
   `serialport` (plus `loopback` and TCP backends for headless testing),
   declared in ACPI DSDT (`\_SB_.PCI0.LPC_.COM2`, `PNP0501`, `_UID = 2`) when
   attached.
2. **Intel 82574L Gigabit Ethernet (`e1000e`, PCI `00:04.0`, `8086:10D3`) +
   pure-Rust user-mode NAT (`smoltcp` + host UDP/TCP proxy)** — inbox driver in
   both Linux (`e1000e`) and Windows 10/11 (`e1i`/`e1d`), zero elevation, zero
   TAP/Npcap drivers required.
3. **Intel ICH9 High Definition Audio (`hda`, PCI `00:05.0`, `8086:293E`) +
   `cpal` audio sink** — inbox driver in both Linux (`snd_hda_intel`) and Windows
   10/11 (`hdaudbus.sys` + `hdaudio.sys`), running BDL DMA and audio output on a
   dedicated non-blocking thread.

## PCI & ISA Allocation

| Resource | Device | Interrupt |
|---|---|---|
| I/O `0x3F8..=0x3FF` | COM1 16550 UART (console) | ISA IRQ 4 |
| I/O `0x2F8..=0x2FF` | COM2 16550 UART (passthrough, optional) | ISA IRQ 3 |
| PCI `00:04.0` | Intel 82574L `e1000e` (`8086:10D3`, BAR0 128 KiB MMIO) | INTA → GSI 20 + 64-bit MSI |
| PCI `00:05.0` | Intel ICH9 HDA (`8086:293E`, BAR0 16 KiB MMIO) | INTA → GSI 21 + 64-bit MSI |

## Responsiveness Guarantees (`PLAN.md` §2)

- **COM2 passthrough:** UART THR writes enqueue onto an async channel consumed by
  a dedicated host TX worker thread; a dedicated RX worker thread polls the host
  serial port with a short read timeout and calls `Serial16550::push_rx`. vCPU
  threads never block on serial port I/O or `SetCommState`.
- **e1000e + user-mode NAT:** Guest TX doorbell (`TDT`) copies Ethernet frames
  into an async channel to the dedicated `UserNet` worker thread. The worker runs
  ARP, DHCPv4 (`10.0.2.15/24`, gw `10.0.2.2`, DNS `10.0.2.3`), ICMP echo,
  non-blocking host UDP forwarding, and `smoltcp` (`any_ip`) ↔ non-blocking host
  `TcpStream` proxying. Inbound frames are pushed into `E1000e::receive_frame`
  and raise MSI/INTx without stalling vCPUs.
- **Intel HDA + `cpal`:** Stream DMA runs on a dedicated audio pacing thread
  (10 ms periods) that reads PCM from guest BDL buffers, updates `LPIB` and the
  DMA Position Buffer, asserts `BCIS` interrupts, and feeds a ring buffer
  consumed by the `cpal` output callback (falling back silently to a null sink on
  headless hosts without an audio output device).

## CLI Surface

- `myvm serial list` — list available host COM / serial ports.
- `myvm boot ...`:
  - `--com2 <COMn[:baud]|loopback|tcp:host:port>` — attach COM2 serial passthrough.
  - `--net` / `--no-net` — enable (default on) or disable the `e1000e` NAT NIC.
  - `--audio` / `--no-audio` — enable (default on) or disable Intel HDA audio.
