# Phase 5: Virtual Disks (`qcow2`, `vhdx`, `myvm-img`, Hot-Swap ISO)

This document defines the P5 virtual-disk formats, metadata caching rules, CLI tool, and ATAPI hot-swap protocol.

## 1. Storage Formats & Interop Targets

All disk formats implement `storage::BlockBackend` (`Send + Sync`, positional I/O, run on the controller's `IoWorker` so vCPU threads never block):

| Format | Magic | Interop Target | Sparse / Grow-on-write |
|---|---|---|---|
| **Raw** (`RawDisk`) | (fallback) | QEMU `raw`, Linux `losetup`, dd | Fixed / OS-sparse |
| **QCOW2 v3** (`Qcow2Disk`) | `"QFI\xfb"` at `0x00` | QEMU (`qemu-img`, `qemu-system-x86_64`) | Yes (64 KiB clusters, L1/L2 + refcounts) |
| **VHDX 1.0** (`VhdxDisk`) | `"vhdxfile"` at `0x00` | Windows `virtdisk.dll`, Hyper-V (`Get-VHD` / `Mount-VHD`), QEMU | Yes (dynamic 2 MiB blocks; fixed also readable) |

Format detection (`storage::detect_format`) inspects the first 8 bytes of the file (`"QFI\xfb"` → `Qcow2`, `"vhdxfile"` → `Vhdx`, otherwise `Raw`). `storage::open_disk(path, read_only)` opens any of the three transparently for `myvm boot --disk` and `myvm-img`.

## 2. QCOW2 v3 Design (`crates/storage/src/qcow2.rs`)

Strictly follows the QEMU QCOW2 v3 specification (`docs/interop/qcow2.txt`):
- **Header (104 bytes, big-endian):**
  - `magic = 0x5146_49FB`, `version = 3` (also reads v2 headers cleanly)
  - `cluster_bits = 16` (64 KiB clusters; supports reading any valid `cluster_bits` in `9..=21`)
  - `size` (virtual size in bytes, multiple of 512)
  - `crypt_method = 0`, `l1_size`, `l1_table_offset`, `refcount_table_offset`, `refcount_table_clusters`, `refcount_order = 4` (16-bit refcounts), `header_length = 104`
- **Two-level L1/L2 translation:**
  - `l2_entries = cluster_size / 8` (8192 entries per L2 table for 64 KiB clusters, covering 512 MiB per L1 entry)
  - L1 entry: bit 63 (`COPIED`) | L2 table offset (bits 55:9)
  - L2 entry: bit 63 (`COPIED`) | data cluster offset (bits 55:9), or bit 0 (`ZERO` flag for zero clusters)
  - Unallocated L1/L2 entries read as zeroes without allocating host disk space.
  - All-zero cluster writes to unallocated clusters skip allocation (keeping converted images compact!).
- **Refcount table + refcount blocks:**
  - Every allocated cluster (header, L1 table, refcount table, refcount blocks, L2 tables, data clusters) has refcount `1` stored in the refcount block so `qemu-img check` reports **0 errors / 0 leaks**.
- **In-memory metadata cache (PLAN.md §2):**
  - The full L1 table, refcount table, all touched L2 tables, and all touched refcount blocks are cached in memory under one lock, avoiding metadata read amplification during guest NVMe I/O.
- **Online-safe offline resize (`Qcow2Disk::resize`):**
  - Grows virtual size, allocating a larger L1 table when `new_l1_size > old_l1_size` and updating header `size`, `l1_size`, and `l1_table_offset`.

## 3. VHDX 1.0 Design (`crates/storage/src/vhdx.rs`)

Strictly follows Microsoft's **[MS-VHDX] 1.0** specification so Windows `virtdisk.dll` / Hyper-V (`Get-VHD` / `Mount-VHD`) opens our images cleanly:
- **Header section (first 1 MiB):**
  - `0x00000`: File Type Identifier (`"vhdxfile"` + UTF-16LE creator `"MyVM"`)
  - `0x10000` & `0x20000`: Dual 4 KiB Headers (`"head"`, Castagnoli CRC-32C checksum at offset 4, `SequenceNumber`, `FileWriteGuid`, `DataWriteGuid`, `LogGuid = 0`, `LogVersion = 0`, `Version = 1`, `LogLength = 1 MiB`, `LogOffset = 1 MiB`)
  - `0x30000` & `0x40000`: Dual 64 KiB Region Tables (`"regi"`, Castagnoli CRC-32C checksum at offset 4, 2 entries: BAT region at `3 MiB`, Metadata region at `2 MiB`)
- **Log region (`1 MiB..2 MiB`):** Clean empty 1 MiB log (`LogGuid = 0`), valid per MS-VHDX §2.3.
- **Metadata region (`2 MiB..3 MiB`):**
  - `"metadata"` table header + 5 required items:
    1. `File Parameters` (`CAA16737-FA36-4D43-B3B6-33F0AA44E76B`): `BlockSize = 2 MiB` (`0x20_0000`), `LeaveBlocksAllocated = 0` (Dynamic) or `1` (Fixed)
    2. `Virtual Disk Size` (`2FA54224-CD1B-4876-B211-5DBED83BF4B8`): 64-bit virtual size
    3. `Page 83 Data` (`BECA12AB-B2E6-4523-93EF-C309E000C746`): random 16-byte disk GUID
    4. `Logical Sector Size` (`8141BF1D-A96F-4709-BA47-F233A8FAAB5F`): `512`
    5. `Physical Sector Size` (`CDA348C7-445D-4471-9CC9-E9885251C556`): `4096`
- **BAT region (`3 MiB..`, MiB-aligned):**
  - Interleaved payload block entries and sector-bitmap block entries per `ChunkRatio = (1 << 23) * logical_sector_size / block_size` (2048 for 2 MiB blocks / 512 B sectors).
  - Payload entry state `6` (`PAYLOAD_BLOCK_FULLY_PRESENT`) with `FileOffsetMB` in bits 63:20.
  - Cached entirely in memory on open; dynamic blocks allocated at the next 1 MiB file boundary on first non-zero write.

## 4. `myvm-img` Tool (`apps/myvm-img`)

Standalone workspace CLI binary (`cargo run --bin myvm-img -- <subcommand>`):
- `myvm-img create [-f raw|qcow2|vhdx] <path> <size>`
- `myvm-img info <path>` — prints format, virtual size, host file size, cluster/block size, allocated ratio
- `myvm-img convert [-O raw|qcow2|vhdx] <src> <dst>` — sparse-aware streaming conversion (skips all-zero chunks so output `.qcow2`/`.vhdx` stays compact!)
- `myvm-img resize <path> <new-size>` — grows raw, qcow2, or vhdx disks cleanly

## 5. ATAPI CD-ROM Hot-Swap (`crates/devices/src/ahci.rs`, `crates/machine/src/pc.rs`)

- `Ahci::swap_cdrom(port_0_media: Option<Arc<dyn BlockBackend>>)`:
  - Drains in-flight ATAPI I/O on `IoWorker` cleanly, replaces the medium (`None` = tray empty/ejected, `Some(iso)` = new disc inserted).
  - Sets `media_changed = true` and queues SCSI `UNIT ATTENTION` (`0x06 / 0x28 / 0x00` — *Not ready to ready change, medium may have changed*) on the next non-INQUIRY/REQUEST-SENSE command, or `NOT READY` (`0x02 / 0x3A / 0x00` — *Medium not present*) when empty.
  - Supports MMC-3 `GET EVENT STATUS NOTIFICATION` (`0x4A`, Media class 4: `NewMedia` / `MediaRemoval` events) so Linux `sr` and Windows `cdrom.sys` detect disc swaps automatically without rebooting!
  - `PcMachine::swap_iso(&self, cdrom: Option<Arc<dyn BlockBackend>>)` exposes hot-swap to the frontend/CLI.
