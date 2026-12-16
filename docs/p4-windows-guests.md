# Phase 4: Windows 10/11 Guest Support

This document specifies the P4 design seams for running Windows 10 and Windows 11 guests smoothly and responsively on MyVM:
1. **Hyper-V Enlightenments** (CPUID `0x1`, `0x4000_0000..=0x4000_0005` and Synthetic MSRs `0x4000_0000..=0x4000_00FF`)
2. **TPM 2.0 CRB Device** (`0xFED4_0000`, 5 localities, built-in pure-Rust TPM 2.0 engine behind `TpmBackend`) + **ACPI `TPM2`** table and **DSDT `\_SB_.TPM_`** (`MSFT0101`)
3. **xHCI 64-bit PCI MSI** + 4 MiB OVMF layout compatibility

## 1. Hypervisor (`crates/hv`) Extensions

To support Hyper-V enlightenments with **zero VM-exit overhead on normal CPUID leaves**:
- `VmConfig` gains:
  - `pub cpuid_exits: Vec<u32>` — CPUID leaves to intercept via WHPX `WHvPartitionPropertyCodeCpuidExitList` + `WHV_EXTENDED_VM_EXITS::X64CpuidExit`. Only `[0x1, 0x4000_0000..=0x4000_0005]` are trapped; every other CPUID leaf executes natively without exiting.
  - `pub msr_exits: bool` — enables `WHV_EXTENDED_VM_EXITS::X64MsrExit` so unhandled/synthetic MSRs (`0x4000_0000..=0x4000_00FF`) route to `IoHandler`.
- `IoHandler` gains default no-op callbacks:
  - `fn cpuid(&self, vcpu: u32, leaf: u32, subleaf: u32, regs: &mut [u32; 4])` — pre-filled with the host/default `[eax, ebx, ecx, edx]` from WHPX so implementations can either patch specific bits (e.g. `0x1:ECX[31]`) or replace the entire leaf.
  - `fn msr_read(&self, vcpu: u32, msr: u32) -> Option<u64>` — returns `Some(val)` when handled; falls back to `0` otherwise.
  - `fn msr_write(&self, vcpu: u32, msr: u32, val: u64) -> bool` — returns `true` when handled; ignored otherwise.
- `Vm::tsc_frequency_hz(&self) -> Option<u64>` queries `WHvPartitionPropertyCodeProcessorClockFrequency` via `WHvGetPartitionProperty` (falling back to host QPC+RDTSC calibration if unavailable).

## 2. Hyper-V Enlightenments (`crates/devices/src/hyperv.rs`)

### CPUID Leaves

| Leaf | Registers | Purpose |
|---|---|---|
| `0x0000_0001` | `ECX \|= 1 << 31` | Advertise hypervisor presence while preserving all host CPU features |
| `0x4000_0000` | `EAX = 0x4000_0005`, `EBX/ECX/EDX = "Microsoft Hv"` | Hypervisor vendor signature |
| `0x4000_0001` | `EAX = "Hv#1"`, `EBX/ECX/EDX = 0` | Hyper-V TLFS interface signature |
| `0x4000_0002` | `EAX = 19041`, `EBX = (10 << 16) \| 0` | Windows 10/11-compatible version identity |
| `0x4000_0003` | `EAX`: TimeRefCount (`1<<1`), SynIC (`1<<2`), SynTimer (`1<<3`), Hypercall (`1<<5`), VPIndex (`1<<6`), ReferenceTSC (`1<<9`), FrequencyMSRs (`1<<11`); `EDX`: FrequencyRegsAvailable (`1<<1`), GuestCrashMsrAvailable (`1<<3`), DirectSyntheticTimers (`1<<19`) | Feature & privilege flags (**APIC Access MSRs intentionally omitted** so WHPX keeps LAPIC EOI/ICR/TPR in-kernel with zero userspace exits!) |
| `0x4000_0004` | `EAX = 1 << 5` (RelaxedTiming), `EBX = 0x0000_0FFF` (spinlock retries) | Implementation recommendations (prevents Windows `CLOCK_WATCHDOG_TIMEOUT` under host preemption) |
| `0x4000_0005` | `EAX = max_vcpus`, `EBX = max_vcpus` | Implementation limits |

### Synthetic MSRs (`0x4000_0000..=0x4000_00FF`)

| MSR | Name | Behavior |
|---|---|---|
| `0x4000_0000` | `HV_X64_MSR_GUEST_OS_ID` | R/W per-VM guest OS identifier |
| `0x4000_0001` | `HV_X64_MSR_HYPERCALL` | When bit 0 (Enable) is set and GPA is non-zero, writes a minimal x86_64 hypercall page stub (`mov eax, 2; ret`, i.e., `HV_STATUS_INVALID_HYPERCALL_CODE`) into `GuestRam` |
| `0x4000_0002` | `HV_X64_MSR_VP_INDEX` | Read-only; returns `u64::from(vcpu)` |
| `0x4000_0020` | `HV_X64_MSR_TIME_REF_COUNT` | Read-only 10 MHz (100 ns tick) monotonic counter derived from the VM clock |
| `0x4000_0021` | `HV_X64_MSR_REFERENCE_TSC` | When bit 0 (Enable) is set, writes the 4 KiB Reference TSC page (`tsc_sequence = 1`, `tsc_scale = ((10_000_000 << 64) / tsc_freq_hz)`, `tsc_offset = ref_time - scaled_tsc`) into `GuestRam` so `QueryPerformanceCounter` and Linux `hyperv_clocksource_tsc_page` run with **zero VM exits** |
| `0x4000_0022` | `HV_X64_MSR_TSC_FREQUENCY` | Read-only TSC frequency in Hz |
| `0x4000_0023` | `HV_X64_MSR_APIC_FREQUENCY` | Read-only LAPIC timer frequency (`1_000_000_000` Hz, matching WHPX `InterruptClockFrequency`) |
| `0x4000_0080..=0x4000_009F` | SynIC (`SCONTROL`, `SVERSION=1`, `SIEFP`, `SIMP`, `EOM`, `SINT0..15`) | Per-vCPU SynIC register state |
| `0x4000_00B0..=0x4000_00B7` | `STIMER0..3` (`CONFIG`, `COUNT`) | Per-vCPU synthetic timers backed by `TimerQueue`; supports one-shot, periodic, SINT-routed, and DirectMode (`DirectMode` bit 19 + `APICVector` bits 15:8) APIC interrupt delivery |
| `0x4000_00E8..=0x4000_00ED` | `CRASH_P0..P4`, `CRASH_CTL` | Stores BSOD / kernel crash parameters and logs them at `error!` when `CRASH_CTL[63]` is written |

## 3. TPM 2.0 CRB Device & ACPI Integration

- **Physical MMIO window:** `0xFED4_0000..0xFED4_5000` (`20 KiB`, 5 localities × `4 KiB`), sitting cleanly between HPET (`0xFED0_0000..0xFED0_0400`) and LAPIC (`0xFEE0_0000..0xFEE0_1000`).
- **Trait seam (`TpmBackend`):** `fn execute(&self, command: &[u8]) -> Vec<u8>` so an external `swtpm` backend can be plugged in later without touching CRB MMIO or ACPI.
- **Built-in `SoftTpm2`:** Pure-Rust TPM 2.0 command engine with real SHA-256 hashing (`TPM2_Startup`, `TPM2_Shutdown`, `TPM2_SelfTest`, `TPM2_GetTestResult`, `TPM2_GetCapability` for `PT_FIXED`/`PT_VAR`/`PCRS`/`ALGS`/`COMMANDS`/`HANDLES`, `TPM2_GetRandom`, `TPM2_PCR_Read`, `TPM2_PCR_Extend`, `TPM2_PCR_Allocate`, `TPM2_NV_DefineSpace`, `TPM2_NV_ReadPublic`, `TPM2_NV_Write`, `TPM2_NV_Read`, `TPM2_NV_UndefineSpace`, `TPM2_ReadClock`, `TPM2_Hash`, `TPM2_Clear`, `TPM2_ClearControl`, `TPM2_HierarchyControl`, `TPM2_FlushContext`).
- **CRB registers per locality:** `LOC_STATE` (`+0x00`), `LOC_CTRL` (`+0x08`), `LOC_STS` (`+0x0C`), `INTF_ID` (`+0x30`, `InterfaceType = 1` CRB, `InterfaceVersion = 1`), `CTRL_EXT` (`+0x38`), `CTRL_REQ` (`+0x40`), `CTRL_STS` (`+0x44`), `CTRL_CANCEL` (`+0x48`), `CTRL_START` (`+0x4C`), `CTRL_INT_ENABLE` (`+0x50`), `CTRL_INT_STS` (`+0x54`), `CTRL_CMD_SIZE` (`+0x58` = 3968), `CTRL_CMD_LADDR`/`HADDR` (`+0x5C`/`+0x60` = `0xFED4_0080`), `CTRL_RSP_SIZE` (`+0x64` = 3968), `CTRL_RSP_ADDR` (`+0x68` = `0xFED4_0080`), and 3968-byte shared command/response data buffer at `+0x80..+0x1000`.
- **ACPI `TPM2` table:** 52 bytes, revision 4, `PlatformClass = 0`, `ControlArea = 0xFED4_0040`, `StartMethod = 7` (Command Response Buffer).
- **DSDT `\_SB_.TPM_`:** `_HID = "MSFT0101"`, `_STR = "TPM 2.0 Device"` (optional) / `_STA = 0x0F`, `_CRS = Memory32Fixed(ReadWrite, 0xFED4_0000, 0x5000)`.

## 4. PCI & Firmware Polish

- **xHCI 64-bit PCI MSI:** Adds a standard 64-bit MSI capability to `Xhci` (`00:02.0`) via `PciInterrupt`, letting Windows `USBXHCI.SYS` and Linux `xhci_hcd` deliver tablet/USB interrupts via edge MSI instead of legacy INTx.
- **4 MiB Secure Boot OVMF compatibility:** `MemoryLayout` places `firmware_code` + `firmware_vars` directly below 4 GiB down to `LAPIC_BASE + LAPIC_SIZE` (`0xFEE0_1000`), leaving ~17.9 MiB — verified explicitly for standard 4 MiB Secure Boot OVMF (`code.fd` = 3653632 B, `vars.fd` = 540672 B).
- **CLI flags:** Hyper-V enlightenments and TPM 2.0 are enabled by default in `PcConfig` and `myvm boot`, with `--no-hyperv` and `--no-tpm` opt-out flags for A/B debugging.
