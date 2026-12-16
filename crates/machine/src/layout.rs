//! The guest physical memory map from `docs/platform.md`, and the firmware data
//! derived from it: the QEMU `etc/e820` table and the CMOS bytes written at boot.

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const FOUR_GIB: u64 = 1 << 32;
const PAGE: u64 = 4 * KIB;

/// RAM below this address. Anything above it moves to the range starting at 4 GiB.
pub const LOW_RAM_MAX: u64 = 0x8000_0000;
/// PCIe enhanced configuration space (MMCONFIG) base, 256 buses.
pub const ECAM_BASE: u64 = 0xE000_0000;
/// Size of the PCIe configuration space: 256 buses of 1 MiB.
pub const ECAM_SIZE: u64 = 0x1000_0000;
/// Start of the 32-bit PCI MMIO window.
pub const PCI_MMIO_BASE: u64 = 0x8000_0000;
/// End (exclusive) of the 32-bit PCI MMIO window (strictly below ECAM).
pub const PCI_MMIO_END: u64 = 0xE000_0000;
/// IOAPIC MMIO base (4 KiB).
pub const IOAPIC_BASE: u64 = 0xFEC0_0000;
pub const IOAPIC_SIZE: u64 = 0x1000;
/// HPET MMIO base (1 KiB).
pub const HPET_BASE: u64 = 0xFED0_0000;
pub const HPET_SIZE: u64 = 0x400;
/// TPM 2.0 CRB MMIO base (20 KiB, 5 localities × 4 KiB).
pub const TPM_BASE: u64 = 0xFED4_0000;
pub const TPM_SIZE: u64 = 0x5000;
/// Local APIC base (4 KiB). The hypervisor emulates it; it is never on our bus.
pub const LAPIC_BASE: u64 = 0xFEE0_0000;
pub const LAPIC_SIZE: u64 = 0x1000;
/// Most vCPUs the platform supports: xAPIC IDs are 8 bits, and the IOAPIC takes ID `vcpus`.
pub const MAX_VCPUS: u32 = 255;

/// e820 entry types.
const E820_RAM: u32 = 1;

/// CMOS NVRAM indices.
const CMOS_BASE_MEM: u8 = 0x15;
const CMOS_EXT_MEM_LOW: u8 = 0x17;
const CMOS_EXT_MEM_HIGH_COPY: u8 = 0x30;
const CMOS_ABOVE_16M: u8 = 0x34;
const CMOS_ABOVE_4G: u8 = 0x5B;
const CMOS_CPU_COUNT: u8 = 0x5F;

/// A half-open range of guest physical addresses: `base..base + len`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub base: u64,
    pub len: u64,
}

impl Region {
    /// One past the last address. Only meaningful for validated regions, which never wrap.
    pub const fn end(self) -> u64 {
        self.base + self.len
    }
}

/// Why a [`MemoryLayout`] cannot be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LayoutError {
    #[error("RAM size {0:#x} must be a non-zero multiple of 4 KiB")]
    BadRamSize(u64),
    #[error("RAM size {0:#x} is more than the CMOS can describe (1 TiB above 4 GiB)")]
    RamTooLarge(u64),
    #[error("{0} vCPUs: the platform supports 1 to 255")]
    BadVcpuCount(u32),
    #[error("{name} is {len:#x} bytes; firmware images must be a non-zero multiple of 4 KiB")]
    BadFirmwareSize { name: &'static str, len: u64 },
    #[error("firmware images of {total:#x} bytes do not fit between the local APIC and 4 GiB")]
    FirmwareTooLarge { total: u64 },
}

/// The guest memory map for one VM. Built once, then read by the ACPI, fw_cfg
/// and CMOS code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLayout {
    pub vcpus: u32,
    pub ram_bytes: u64,
    /// RAM from GPA 0. Its length is `min(ram, LOW_RAM_MAX)`.
    pub low_ram: Region,
    /// RAM above 4 GiB. Empty if all RAM fits below `LOW_RAM_MAX`.
    pub high_ram: Region,
    /// PCIe ECAM window.
    pub ecam: Region,
    /// 32-bit PCI MMIO window.
    pub pci_mmio: Region,
    pub ioapic: Region,
    pub hpet: Region,
    pub tpm: Region,
    pub lapic: Region,
    /// `code.fd`: read-only firmware, ending at 4 GiB.
    pub firmware_code: Region,
    /// `vars.fd`: writable firmware variables, directly below the code.
    pub firmware_vars: Region,
}

impl MemoryLayout {
    /// Lay out `ram_bytes` of RAM and `vcpus` vCPUs, with firmware images of
    /// `code_fd_len` and `vars_fd_len` bytes placed at the top of 4 GiB.
    pub fn new(ram_bytes: u64, vcpus: u32, code_fd_len: u64, vars_fd_len: u64) -> Result<Self, LayoutError> {
        if ram_bytes == 0 || !ram_bytes.is_multiple_of(PAGE) {
            return Err(LayoutError::BadRamSize(ram_bytes));
        }
        if !(1..=MAX_VCPUS).contains(&vcpus) {
            return Err(LayoutError::BadVcpuCount(vcpus));
        }
        for (name, len) in [("code.fd", code_fd_len), ("vars.fd", vars_fd_len)] {
            if len == 0 || !len.is_multiple_of(PAGE) {
                return Err(LayoutError::BadFirmwareSize { name, len });
            }
        }

        let low_len = ram_bytes.min(LOW_RAM_MAX);
        let high_len = ram_bytes - low_len;
        // CMOS field 0x5B-0x5D is 24 bits of 64 KiB units.
        if high_len / (64 * KIB) > 0xFF_FFFF {
            return Err(LayoutError::RamTooLarge(ram_bytes));
        }

        let total_fw = code_fd_len.checked_add(vars_fd_len).ok_or(LayoutError::FirmwareTooLarge { total: u64::MAX })?;
        let fw_floor = LAPIC_BASE + LAPIC_SIZE;
        if total_fw > FOUR_GIB - fw_floor {
            return Err(LayoutError::FirmwareTooLarge { total: total_fw });
        }
        let firmware_code = Region { base: FOUR_GIB - code_fd_len, len: code_fd_len };
        let firmware_vars = Region { base: firmware_code.base - vars_fd_len, len: vars_fd_len };

        Ok(Self {
            vcpus,
            ram_bytes,
            low_ram: Region { base: 0, len: low_len },
            high_ram: Region { base: FOUR_GIB, len: high_len },
            ecam: Region { base: ECAM_BASE, len: ECAM_SIZE },
            pci_mmio: Region { base: PCI_MMIO_BASE, len: PCI_MMIO_END - PCI_MMIO_BASE },
            ioapic: Region { base: IOAPIC_BASE, len: IOAPIC_SIZE },
            hpet: Region { base: HPET_BASE, len: HPET_SIZE },
            tpm: Region { base: TPM_BASE, len: TPM_SIZE },
            lapic: Region { base: LAPIC_BASE, len: LAPIC_SIZE },
            firmware_code,
            firmware_vars,
        })
    }

    /// The `etc/e820` fw_cfg file: 20-byte entries of `{address u64, length u64,
    /// type u32}`, all little endian, in address order. RAM is type 1.
    /// MMCONFIG is not listed here: QEMU's `pc_q35` only publishes RAM ranges
    /// in `etc/e820`, and OVMF places `PCIEXBAR` at `0xE000_0000` and uses
    /// `low_ram_end..0xE000_0000` as its 32-bit PCI MMIO aperture.
    pub fn e820(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(2 * 20);
        push_e820(&mut out, self.low_ram, E820_RAM);
        if self.high_ram.len > 0 {
            push_e820(&mut out, self.high_ram, E820_RAM);
        }
        out
    }

    /// The CMOS (RTC NVRAM) bytes the firmware reads at boot, as `(index, value)`
    /// pairs, per the table in `docs/platform.md`.
    pub fn cmos_bytes(&self) -> Vec<(u8, u8)> {
        let mut out = Vec::new();
        // Base memory in KiB (640 KiB).
        push_u16(&mut out, CMOS_BASE_MEM, 640);
        // Extended memory above 1 MiB, in KiB, capped at 0xFFFF.
        let ext_kib = clamp16(self.low_ram.len.saturating_sub(MIB) / KIB);
        push_u16(&mut out, CMOS_EXT_MEM_LOW, ext_kib);
        push_u16(&mut out, CMOS_EXT_MEM_HIGH_COPY, ext_kib);
        // Memory above 16 MiB, in 64 KiB units, capped at 0xFFFF.
        let above_16m = clamp16(self.low_ram.len.saturating_sub(16 * MIB) / (64 * KIB));
        push_u16(&mut out, CMOS_ABOVE_16M, above_16m);
        // RAM above 4 GiB, in 64 KiB units, as 24 bits.
        let above_4g = self.high_ram.len / (64 * KIB);
        for (i, shift) in [0u32, 8, 16].into_iter().enumerate() {
            out.push((CMOS_ABOVE_4G + i as u8, (above_4g >> shift) as u8));
        }
        // Highest vCPU index.
        out.push((CMOS_CPU_COUNT, (self.vcpus - 1) as u8));
        out
    }
}

fn clamp16(value: u64) -> u16 {
    value.min(0xFFFF) as u16
}

fn push_u16(out: &mut Vec<(u8, u8)>, index: u8, value: u16) {
    let [lo, hi] = value.to_le_bytes();
    out.push((index, lo));
    out.push((index + 1, hi));
}

fn push_e820(out: &mut Vec<u8>, region: Region, kind: u32) {
    out.extend_from_slice(&region.base.to_le_bytes());
    out.extend_from_slice(&region.len.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: u64 = 2 * MIB;
    const VARS: u64 = 128 * KIB;

    fn layout(ram: u64) -> MemoryLayout {
        MemoryLayout::new(ram, 2, CODE, VARS).unwrap()
    }

    fn e820_entries(bytes: &[u8]) -> Vec<(u64, u64, u32)> {
        bytes
            .as_chunks::<20>()
            .0
            .iter()
            .map(|e| {
                (
                    u64::from_le_bytes(e[0..8].try_into().unwrap()),
                    u64::from_le_bytes(e[8..16].try_into().unwrap()),
                    u32::from_le_bytes(e[16..20].try_into().unwrap()),
                )
            })
            .collect()
    }

    fn cmos(layout: &MemoryLayout) -> std::collections::BTreeMap<u8, u8> {
        layout.cmos_bytes().into_iter().collect()
    }

    #[test]
    fn small_ram_fits_below_the_pci_hole() {
        let l = layout(1 << 30);
        assert_eq!(l.low_ram, Region { base: 0, len: 1 << 30 });
        assert_eq!(l.high_ram.len, 0);
        assert_eq!(l.ecam, Region { base: 0xE000_0000, len: 0x1000_0000 });
        assert_eq!(l.pci_mmio, Region { base: 0x8000_0000, len: 0x6000_0000 });
    }

    #[test]
    fn all_physical_regions_are_ordered_and_disjoint() {
        for ram in [256 * MIB, 1 << 30, LOW_RAM_MAX, 6 << 30] {
            let l = layout(ram);
            let regions = [
                l.low_ram,
                l.pci_mmio,
                l.ecam,
                l.ioapic,
                l.hpet,
                l.tpm,
                l.lapic,
                l.firmware_vars,
                l.firmware_code,
                l.high_ram,
            ];
            for (i, pair) in regions.windows(2).enumerate() {
                assert!(
                    pair[0].end() <= pair[1].base,
                    "ram={ram:#x}: region {i} ({:?}, end {:#x}) overlaps or follows region {} ({:?})",
                    pair[0],
                    pair[0].end(),
                    i + 1,
                    pair[1]
                );
            }
            for r in &regions[..regions.len() - 1] {
                assert!(r.len > 0, "ram={ram:#x}: region {r:?} must be non-empty");
            }
        }
    }

    #[test]
    fn ram_above_2_gib_moves_above_4_gib() {
        let l = layout(6 << 30);
        assert_eq!(l.low_ram, Region { base: 0, len: LOW_RAM_MAX });
        assert_eq!(l.high_ram, Region { base: 1 << 32, len: (6 << 30) - LOW_RAM_MAX });
    }

    #[test]
    fn exactly_2_gib_has_no_high_ram() {
        let l = layout(LOW_RAM_MAX);
        assert_eq!(l.low_ram.len, LOW_RAM_MAX);
        assert_eq!(l.high_ram.len, 0);
    }

    #[test]
    fn four_mib_secure_boot_ovmf_fits_above_lapic() {
        // Standard 4 MiB Secure Boot OVMF split: 3653632 B code + 540672 B vars = 4 MiB.
        let code = 3_653_632u64;
        let vars = 540_672u64;
        assert_eq!(code + vars, 4 * MIB);
        let l = MemoryLayout::new(4 << 30, 4, code, vars).unwrap();
        assert_eq!(l.firmware_code.end(), FOUR_GIB);
        assert_eq!(l.firmware_vars.end(), l.firmware_code.base);
        assert!(l.lapic.end() < l.firmware_vars.base);
        assert!(l.tpm.end() < l.lapic.base);
    }

    #[test]
    fn firmware_sits_at_the_top_of_4_gib_with_vars_below_code() {
        let l = layout(1 << 30);
        assert_eq!(l.firmware_code, Region { base: FOUR_GIB - CODE, len: CODE });
        assert_eq!(l.firmware_vars, Region { base: FOUR_GIB - CODE - VARS, len: VARS });
        assert_eq!(l.firmware_code.end(), FOUR_GIB);
        assert_eq!(l.firmware_vars.end(), l.firmware_code.base);
    }

    #[test]
    fn e820_small_ram_has_low_ram_only() {
        let entries = e820_entries(&layout(1 << 30).e820());
        assert_eq!(entries, vec![(0, 1 << 30, E820_RAM)]);
    }

    #[test]
    fn e820_large_ram_adds_high_ram_last() {
        let entries = e820_entries(&layout(6 << 30).e820());
        assert_eq!(
            entries,
            vec![
                (0, LOW_RAM_MAX, E820_RAM),
                (1 << 32, (6 << 30) - LOW_RAM_MAX, E820_RAM),
            ]
        );
    }

    #[test]
    fn e820_is_little_endian_packed_20_byte_entries() {
        let bytes = layout(1 << 30).e820();
        assert_eq!(bytes.len(), 20);
        assert_eq!(&bytes[0..8], &0u64.to_le_bytes());
        assert_eq!(&bytes[8..16], &(1u64 << 30).to_le_bytes());
        assert_eq!(&bytes[16..20], &1u32.to_le_bytes());
    }

    #[test]
    fn cmos_values_for_1_gib() {
        let c = cmos(&layout(1 << 30));
        assert_eq!((c[&0x15], c[&0x16]), (0x80, 0x02), "640 KiB base memory");
        assert_eq!((c[&0x17], c[&0x18]), (0xFF, 0xFF), "extended memory is capped");
        assert_eq!((c[&0x30], c[&0x31]), (0xFF, 0xFF));
        // (1 GiB - 16 MiB) / 64 KiB = 16128 = 0x3F00.
        assert_eq!((c[&0x34], c[&0x35]), (0x00, 0x3F));
        assert_eq!((c[&0x5B], c[&0x5C], c[&0x5D]), (0, 0, 0));
        assert_eq!(c[&0x5F], 1);
    }

    #[test]
    fn cmos_reports_ram_above_4_gib_in_24_bit_64_kib_units() {
        let c = cmos(&layout(6 << 30));
        // 6 GiB: 2 GiB stays low, so 4 GiB is above 4 GiB = 0x1_0000_0000 / 64 KiB = 0x1_0000.
        assert_eq!((c[&0x5B], c[&0x5C], c[&0x5D]), (0x00, 0x00, 0x01));
        // Low RAM is 2 GiB: (2 GiB - 16 MiB) / 64 KiB = 0x7F00, below the cap.
        assert_eq!((c[&0x34], c[&0x35]), (0x00, 0x7F));
    }

    #[test]
    fn cmos_above_4_gib_for_small_ram_is_zero_and_three_bytes_wide() {
        let pairs = layout(256 * MIB).cmos_bytes();
        assert!(pairs.iter().any(|&(i, _)| i == 0x5B));
        assert!(pairs.iter().any(|&(i, _)| i == 0x5C));
        assert!(pairs.iter().any(|&(i, _)| i == 0x5D));
        // 256 MiB is below 16 MiB + ..., so the "above 16 MiB" field is (256-16) MiB / 64 KiB = 0x0F00.
        let c: std::collections::BTreeMap<u8, u8> = pairs.into_iter().collect();
        assert_eq!((c[&0x34], c[&0x35]), (0x00, 0x0F));
    }

    #[test]
    fn invalid_ram_size_is_rejected() {
        assert_eq!(MemoryLayout::new(0, 1, CODE, VARS), Err(LayoutError::BadRamSize(0)));
        assert_eq!(MemoryLayout::new(4097, 1, CODE, VARS), Err(LayoutError::BadRamSize(4097)));
    }

    #[test]
    fn invalid_vcpu_count_is_rejected() {
        assert_eq!(MemoryLayout::new(1 << 30, 0, CODE, VARS), Err(LayoutError::BadVcpuCount(0)));
        assert_eq!(MemoryLayout::new(1 << 30, 256, CODE, VARS), Err(LayoutError::BadVcpuCount(256)));
        assert!(MemoryLayout::new(1 << 30, 255, CODE, VARS).is_ok());
    }

    #[test]
    fn firmware_sizes_are_checked() {
        assert!(matches!(
            MemoryLayout::new(1 << 30, 1, 0, VARS),
            Err(LayoutError::BadFirmwareSize { name: "code.fd", len: 0 })
        ));
        assert!(matches!(
            MemoryLayout::new(1 << 30, 1, CODE, 100),
            Err(LayoutError::BadFirmwareSize { name: "vars.fd", len: 100 })
        ));
        // More than the room between the local APIC and 4 GiB.
        assert!(matches!(
            MemoryLayout::new(1 << 30, 1, 32 * MIB, VARS),
            Err(LayoutError::FirmwareTooLarge { .. })
        ));
    }

    #[test]
    fn ram_above_the_cmos_limit_is_rejected() {
        // Above 2 GiB, one unit more than the 24-bit field of 64 KiB units can hold.
        let too_big = LOW_RAM_MAX + 0x100_0000u64 * 64 * KIB;
        assert_eq!(MemoryLayout::new(too_big, 1, CODE, VARS), Err(LayoutError::RamTooLarge(too_big)));
    }
}
