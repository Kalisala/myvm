# Phase 6: USB Passthrough & Full xHCI

This document specifies the P6 USB architecture: full xHCI transfer support (control, bulk, interrupt IN/OUT, chained TDs, hot-plug/unplug), pure-Rust host USB enumeration and passthrough via `nusb` (WinUSB on Windows, `usbfs` on Linux), an emulated USB Mass Storage (BOT) device, and CLI commands (`myvm usb list`, `--usb VID:PID`, `--usb-disk <file>`).

## 1. Non-Blocking `usb::UsbDevice` Seam (`crates/usb/src/lib.rs`)

To uphold PLAN.md §2 (**vCPU threads never block on host I/O**):
- `EndpointType`: `Control`, `Isoch`, `Bulk`, `Interrupt`
- `TransferResult`:
  - `Completed(Vec<u8>)` (for IN) / `Ack(usize)` (for OUT: bytes consumed)
  - `Pending` — transfer submitted asynchronously on a background worker thread; `xhci` leaves the TD parked on the endpoint ring and re-polls when the device calls its `notify` callback!
  - `Stall` — halts the endpoint with `CC_STALL_ERROR`.
- `ControlResult`:
  - `Data(Vec<u8>)`, `Ack`, `Stall`, and **`Pending`** (for asynchronous host USB control transfers!).
- `UsbDevice` methods:
  - `speed(&self) -> UsbSpeed`
  - `reset(&self)`
  - `control_transfer(&self, setup: SetupPacket, data_out: &[u8]) -> ControlResult`
  - `transfer_in(&self, endpoint: u8, ep_type: EndpointType, max_len: usize) -> TransferInResult`
  - `transfer_out(&self, endpoint: u8, ep_type: EndpointType, data: &[u8]) -> TransferOutResult`
  - `set_notify(&self, notify: Arc<dyn Fn() + Send + Sync>)`

## 2. Full xHCI 1.1 Controller (`crates/devices/src/xhci.rs`)

- **8 root hub ports:**
  - Ports `1..=4`: USB 2.0 Supported Protocol (`Low` / `Full` / `High` speed). Port 1 holds the built-in `UsbTablet`.
  - Ports `5..=8`: USB 3.0 Supported Protocol (`SuperSpeed`).
- **All endpoint directions & types:**
  - Parses `EP Type` from `Configure Endpoint` (`ep_ctx[1] >> 3 & 0x7`).
  - Handles EP0 (`dci == 1`, including `Pending` async control transfers), Bulk/Interrupt OUT (`dci >= 2`, even), and Bulk/Interrupt IN (`dci >= 3`, odd).
- **Chained scatter-gather Transfer Descriptors (TDs):**
  - Collects consecutive `TRB_NORMAL` TRBs linked by `TRB_CHAIN` (`bit 4`) into one logical USB transfer (`data_out` gathered before `transfer_out`; `data_in` scattered across buffers on `transfer_in`), supporting `TRB_IDT` (Immediate Data, `bit 6`), `TRB_ISP` (Interrupt on Short Packet, `bit 2`), `TRB_IOC` (`bit 5`), and trailing `TRB_EVENT_DATA` (`type 7`).
- **Hot-plug & hot-unplug:**
  - `Xhci::attach_device(port, dev)` / `Xhci::attach_auto(dev) -> Option<u8>` (picks a free USB 2.0 or 3.0 port matching `dev.speed()`).
  - `Xhci::detach_device(port) -> bool` clears `PORTSC_CCS | PORTSC_PED`, sets `PORTSC_CSC`, disables any slot bound to that port, and posts `TRB_EVT_PORT_STATUS_CHANGE` + MSI/INTx.

## 3. Host USB Passthrough (`crates/usb/src/host.rs`)

Uses `nusb` (pure Rust: Windows `SetupAPI` + `WinUSB`, Linux `usbfs` — zero C build dependencies or external DLLs):
- `list_host_devices() -> io::Result<Vec<HostUsbInfo>>` enumerates all host USB devices with `bus_id`, `device_address`, `vendor_id`, `product_id`, `speed`, `class_code`, `manufacturer`, `product`, `serial`, and active driver name (e.g. `WinUSB`).
- `UsbFilter::parse("VID:PID")` matches host devices for `myvm boot --usb <VID:PID>`.
- `HostUsbDevice` runs all USB transfers (`control`, `bulk`, `interrupt`) on a dedicated background I/O thread via `nusb`, returning `Pending` to the vCPU immediately and invoking `notify()` when the host USB transaction completes.
- Automatically claims the target interface on `SET_CONFIGURATION` / `SET_INTERFACE` and gives a clear diagnostic if a Windows device needs a WinUSB driver (via Zadig).

## 4. USB Mass Storage BOT (`crates/usb/src/mass_storage.rs`)

Implements a SuperSpeed USB 3.0 / High-Speed USB 2.0 Mass Storage Bulk-Only Transport (`0x08/0x06/0x50`) device backed by any `storage::BlockBackend` (`raw`, `qcow2`, `vhdx`, `MemDisk`), enabling `--usb-disk <file>` and end-to-end live Linux `usb-storage` verification of xHCI bulk scatter-gather transfers and hot-plug.

## 5. CLI & Machine API

- `myvm usb list` — lists host USB devices with VID:PID, speed, names, and driver status.
- `myvm boot --usb <VID:PID>` (repeatable) — passes host USB devices into xHCI.
- `myvm boot --usb-disk <file>` — attaches a disk image as a USB 3.0 Mass Storage stick on xHCI.
- `PcMachine::attach_usb` / `PcMachine::detach_usb` — runtime hot-plug API.
