//! Tests for the ACPI blobs. There is no `iasl` here, so instead of a
//! disassembler these tests (1) run the loader script against an in-memory
//! "guest" with OVMF's semantics, (2) check the loaded tables field by field
//! against `docs/platform.md`, and (3) walk the AML structure.

use std::collections::BTreeMap;
use std::sync::Arc;

use devices::{FwCfgBuilder, GuestRam, PioDevice};

use super::loader::ENTRY_LEN;
use super::*;

const CODE_LEN: u64 = 2 << 20;
const VARS_LEN: u64 = 128 << 10;

fn build(vcpus: u32, ram: u64) -> (AcpiConfig, AcpiTables) {
    build_with_tpm(vcpus, ram, true)
}

fn build_with_tpm(vcpus: u32, ram: u64, tpm: bool) -> (AcpiConfig, AcpiTables) {
    let layout = MemoryLayout::new(ram, vcpus, CODE_LEN, VARS_LEN).unwrap();
    let config = AcpiConfig { vcpus, layout, tpm, com2: false };
    let tables = AcpiTables::build(&config).unwrap();
    (config, tables)
}

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64le(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}
fn cstr(field: &[u8]) -> &str {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).unwrap()
}
fn sum8(b: &[u8]) -> u8 {
    b.iter().fold(0u8, |acc, &x| acc.wrapping_add(x))
}

/// Address and contents of one fw_cfg file after loading.
#[derive(Clone)]
struct Blob {
    base: u64,
    data: Vec<u8>,
}

/// The guest after the loader has run: each allocated file at its address,
/// with pointers relocated and checksums filled.
struct Loaded {
    blobs: BTreeMap<String, Blob>,
}

/// Run the loader script the way OVMF's first pass does. Files are allocated
/// bottom-up from a fixed base, so runs are deterministic.
fn load(t: &AcpiTables) -> Loaded {
    let inputs: BTreeMap<&str, Vec<u8>> =
        [(TABLES_FILE, t.tables.clone()), (RSDP_FILE, t.rsdp.clone())].into_iter().collect();
    let mut blobs: BTreeMap<String, Blob> = BTreeMap::new();
    let mut next = 0x0010_0000u64;

    for entry in t.loader.as_chunks::<ENTRY_LEN>().0.iter() {
        match u32le(entry, 0) {
            1 => {
                let file = cstr(&entry[4..60]);
                let alignment = u64::from(u32le(entry, 60));
                assert!(matches!(entry[64], 1 | 2), "allocation zone");
                assert!(alignment.is_power_of_two() && alignment <= 4096, "alignment {alignment}");
                let data = inputs.get(file).unwrap_or_else(|| panic!("no input for {file}")).clone();
                let base = next.next_multiple_of(alignment);
                next = base + data.len() as u64;
                blobs.insert(file.to_owned(), Blob { base, data });
            }
            2 => {
                let pointer_file = cstr(&entry[4..60]).to_owned();
                let pointee_file = cstr(&entry[60..116]).to_owned();
                let offset = u32le(entry, 116) as usize;
                let size = entry[120] as usize;
                assert!(matches!(size, 1 | 2 | 4 | 8), "pointer size {size}");
                let (target_base, target_len) = {
                    let target = &blobs[&pointee_file];
                    (target.base, target.data.len())
                };
                let pointer = blobs.get_mut(&pointer_file).unwrap();
                assert!(offset + size <= pointer.data.len(), "pointer field past end of {pointer_file}");
                // The stored value is an offset into the pointee; OVMF rejects one past its end.
                let mut field = [0u8; 8];
                field[..size].copy_from_slice(&pointer.data[offset..offset + size]);
                let value = u64::from_le_bytes(field);
                assert!((value as usize) < target_len, "pointer {value:#x} outside {pointee_file}");
                let relocated = value + target_base;
                if size < 8 {
                    assert_eq!(relocated >> (8 * size), 0, "relocated pointer does not fit {size} bytes");
                }
                pointer.data[offset..offset + size].copy_from_slice(&relocated.to_le_bytes()[..size]);
            }
            3 => {
                let file = cstr(&entry[4..60]).to_owned();
                let result = u32le(entry, 60) as usize;
                let start = u32le(entry, 64) as usize;
                let length = u32le(entry, 68) as usize;
                let blob = blobs.get_mut(&file).unwrap();
                assert!(result < blob.data.len() && start + length <= blob.data.len(), "checksum range");
                // OVMF sums the range with the result byte, so that byte must start at zero.
                assert_eq!(blob.data[result], 0, "checksum byte must be zero before the loader runs");
                let sum = sum8(&blob.data[start..start + length]);
                blob.data[result] = 0u8.wrapping_sub(sum);
            }
            other => panic!("unknown loader command {other}"),
        }
    }
    Loaded { blobs }
}

impl Loaded {
    fn tables(&self) -> &Blob {
        &self.blobs[TABLES_FILE]
    }

    fn rsdp(&self) -> &[u8] {
        &self.blobs[RSDP_FILE].data
    }

    /// The table at absolute address `addr`, sized by its header.
    fn table_at(&self, addr: u64) -> &[u8] {
        let blob = self.tables();
        let off = (addr - blob.base) as usize;
        let len = u32le(&blob.data, off + 4) as usize;
        &blob.data[off..off + len]
    }

    fn fadt_addr(&self) -> u64 {
        self.rsdp_xsdt_entries()[0]
    }

    /// Absolute addresses listed in the XSDT, read from the relocated RSDP.
    fn rsdp_xsdt_entries(&self) -> Vec<u64> {
        let xsdt_addr = u64le(self.rsdp(), 24);
        let xsdt = self.table_at(xsdt_addr);
        xsdt[36..].as_chunks::<8>().0.iter().map(|c| u64::from_le_bytes(*c)).collect()
    }

    /// The table at `entry`, in the XSDT, with the given signature.
    fn xsdt_table(&self, sig: &str) -> &[u8] {
        let addr = self
            .rsdp_xsdt_entries()
            .into_iter()
            .find(|&a| &self.table_at(a)[0..4] == sig.as_bytes())
            .unwrap_or_else(|| panic!("no {sig} in XSDT"));
        self.table_at(addr)
    }

    fn dsdt_addr(&self) -> u64 {
        u64le(self.table_at(self.fadt_addr()), 140)
    }
}

fn sig(bytes: &[u8]) -> &str {
    std::str::from_utf8(&bytes[0..4]).unwrap()
}

#[test]
fn loader_script_has_the_expected_shape() {
    let (_, t) = build(2, 1 << 30);
    assert_eq!(t.loader.len() % ENTRY_LEN, 0);
    let types: Vec<u32> = t.loader.as_chunks::<ENTRY_LEN>().0.iter().map(|e| u32le(e, 0)).collect();

    // With TPM2: two allocations, 16 pointers (4 FADT, 5 RSDT, 5 XSDT, 2 RSDP), 10 checksums.
    let mut expected: Vec<u32> = vec![1, 1];
    expected.extend([2; 16]);
    expected.extend([3; 10]);
    assert_eq!(types, expected);

    // The first allocation is the tables blob, the second the RSDP.
    let first_alloc = &t.loader[0..ENTRY_LEN];
    assert_eq!(cstr(&first_alloc[4..60]), TABLES_FILE);
    assert_eq!(cstr(&t.loader[ENTRY_LEN + 4..ENTRY_LEN + 60]), RSDP_FILE);
}

#[test]
fn every_checksum_is_valid_after_loading() {
    let (_, t) = build(4, 1 << 30);
    let loaded = load(&t);

    let rsdp = loaded.rsdp();
    assert_eq!(sum8(&rsdp[0..20]), 0, "RSDP checksum");
    assert_eq!(sum8(&rsdp[0..36]), 0, "RSDP extended checksum");

    for name in ["FACP", "APIC", "MCFG", "HPET", "TPM2"] {
        assert_eq!(sum8(loaded.xsdt_table(name)), 0, "{name} checksum");
    }
    let xsdt = loaded.table_at(u64le(rsdp, 24));
    assert_eq!(sig(xsdt), "XSDT");
    assert_eq!(sum8(xsdt), 0, "XSDT checksum");

    let rsdt = loaded.table_at(u64::from(u32le(rsdp, 16)));
    assert_eq!(sig(rsdt), "RSDT");
    assert_eq!(sum8(rsdt), 0, "RSDT checksum");

    let dsdt = loaded.table_at(loaded.dsdt_addr());
    assert_eq!(sig(dsdt), "DSDT");
    assert_eq!(sum8(dsdt), 0, "DSDT checksum");
}

#[test]
fn pointers_resolve_to_the_matching_tables() {
    let (_, t) = build(2, 1 << 30);
    let loaded = load(&t);
    let fadt = loaded.table_at(loaded.fadt_addr());
    assert_eq!(sig(fadt), "FACP");

    let facs = u64::from(u32le(fadt, 36));
    assert_eq!(&loaded.table_at(facs)[0..4], b"FACS", "FIRMWARE_CTRL");
    assert_eq!(u64le(fadt, 132), facs, "X_FIRMWARE_CTRL");
    let dsdt = u64::from(u32le(fadt, 40));
    assert_eq!(&loaded.table_at(dsdt)[0..4], b"DSDT", "DSDT");
    assert_eq!(u64le(fadt, 140), dsdt, "X_DSDT");

    let xsdt_sigs: Vec<String> = loaded
        .rsdp_xsdt_entries()
        .into_iter()
        .map(|a| sig(loaded.table_at(a)).to_owned())
        .collect();
    assert_eq!(xsdt_sigs, ["FACP", "APIC", "MCFG", "HPET", "TPM2"]);

    let rsdp = loaded.rsdp();
    assert_eq!(sig(loaded.table_at(u64::from(u32le(rsdp, 16)))), "RSDT");
    assert_eq!(sig(loaded.table_at(u64le(rsdp, 24))), "XSDT");
    assert_eq!(rsdp[15], 2, "RSDP revision");
    assert_eq!(&rsdp[0..8], b"RSD PTR ");

    let rsdt = loaded.table_at(u64::from(u32le(rsdp, 16)));
    let rsdt_addrs: Vec<u64> =
        rsdt[36..].as_chunks::<4>().0.iter().map(|c| u64::from(u32::from_le_bytes(*c))).collect();
    assert_eq!(rsdt_addrs, loaded.rsdp_xsdt_entries());
}

/// The tables OVMF's second pass installs: every ADD_POINTER target inside
/// the tables blob that has a valid table header (FACS is recognised by
/// signature, the others by a correct checksum). RSDT and XSDT are skipped.
#[test]
fn ovmf_discovers_the_expected_tables_in_order() {
    let (_, t) = build(3, 1 << 30);
    let loaded = load(&t);
    let blob = loaded.tables();
    let mut installed: Vec<String> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    for entry in t.loader.as_chunks::<ENTRY_LEN>().0.iter() {
        if u32le(entry, 0) != 2 || cstr(&entry[60..116]) != TABLES_FILE {
            continue;
        }
        let off = u32le(entry, 116) as usize;
        let size = entry[120] as usize;
        let value = {
            let mut field = [0u8; 8];
            // The pointer's value after relocation is the absolute address.
            let pointer_file = &loaded.blobs[cstr(&entry[4..60])];
            field[..size].copy_from_slice(&pointer_file.data[off..off + size]);
            u64::from_le_bytes(field)
        };
        if !seen.insert(value) {
            continue;
        }
        let at = (value - blob.base) as usize;
        if blob.data[at..].starts_with(b"FACS") {
            installed.push("FACS".into());
            continue;
        }
        let len = u32le(&blob.data, at + 4) as usize;
        let table = &blob.data[at..at + len];
        if matches!(sig(table), "RSDT" | "XSDT") {
            continue;
        }
        assert_eq!(sum8(table), 0, "{} would be rejected: bad checksum", sig(table));
        installed.push(sig(table).to_owned());
    }
    assert_eq!(installed, ["FACS", "DSDT", "FACP", "APIC", "MCFG", "HPET", "TPM2"]);
}

#[test]
fn fadt_matches_the_platform_map() {
    let (_, t) = build(1, 1 << 30);
    let loaded = load(&t);
    let f = loaded.table_at(loaded.fadt_addr());

    assert_eq!(u32le(f, 4), 276, "length");
    assert_eq!(f[8], 6, "revision");
    assert_eq!(u16le(f, 46), 9, "SCI_INT");
    assert_eq!(u32le(f, 48), 0, "no SMI_CMD: no SMM");
    assert_eq!(u32le(f, 56), 0x600, "PM1a_EVT_BLK");
    assert_eq!(u32le(f, 64), 0x604, "PM1a_CNT_BLK");
    assert_eq!(u32le(f, 76), 0x608, "PM_TMR_BLK");
    assert_eq!(u32le(f, 80), 0x620, "GPE0_BLK");
    assert_eq!((f[88], f[89], f[91], f[92]), (4, 2, 4, 16), "block lengths");
    assert_eq!(u16le(f, 109), 0x0003, "IAPC_BOOT_ARCH: legacy devices and 8042");

    let flags = u32le(f, 112);
    for bit in [0, 2, 5, 10] {
        assert_ne!(flags & (1 << bit), 0, "flag bit {bit}");
    }
    assert_eq!(flags & (1 << 4), 0, "power button is fixed");
    assert_eq!(flags & (1 << 8), 0, "24-bit PM timer");
    assert_eq!(flags & (1 << 20), 0, "not hardware-reduced");

    // RESET_REG: system I/O, 8 bits, byte access, port 0xCF9; the value is 0x06.
    assert_eq!(&f[116..128], &[1, 8, 0, 1, 0xF9, 0x0C, 0, 0, 0, 0, 0, 0]);
    assert_eq!(f[128], 0x06, "RESET_VALUE");

    // X_ fields: the same ports, with access sizes and widths.
    assert_eq!((f[148], f[149], f[151]), (1, 32, 3), "X_PM1a_EVT_BLK space, width, access");
    assert_eq!(u64le(f, 148 + 4), 0x600);
    assert_eq!(u64le(f, 172 + 4), 0x604);
    assert_eq!(u64le(f, 208 + 4), 0x608);
    assert_eq!(u64le(f, 220 + 4), 0x620);
    assert_eq!(f[221], 128, "GPE0 bit width");
}

#[test]
fn madt_has_one_lapic_per_vcpu_and_the_platform_overrides() {
    for vcpus in [1u32, 3, 255] {
        let (_, t) = build(vcpus, 1 << 30);
        let loaded = load(&t);
        let m = loaded.xsdt_table("APIC");
        assert_eq!(u32le(m, 36), 0xFEE0_0000, "local APIC address");
        assert_eq!(u32le(m, 40) & 1, 1, "PCAT_COMPAT");

        let mut lapics = Vec::new();
        let mut ioapics = Vec::new();
        let mut overrides = Vec::new();
        let mut nmis = Vec::new();
        let mut p = 44;
        while p < m.len() {
            let (kind, len) = (m[p], m[p + 1] as usize);
            assert!(len >= 2 && p + len <= m.len(), "MADT entry length");
            let e = &m[p..p + len];
            match kind {
                0 => lapics.push((e[2], e[3], u32le(e, 4))),
                1 => ioapics.push((e[2], u32le(e, 4), u32le(e, 8))),
                2 => overrides.push((e[3], u32le(e, 4), u16le(e, 8))),
                4 => nmis.push((e[2], u16le(e, 3), e[5])),
                other => panic!("unexpected MADT type {other}"),
            }
            p += len;
        }
        assert_eq!(lapics.len(), vcpus as usize);
        for (i, &(uid, apic_id, flags)) in lapics.iter().enumerate() {
            assert_eq!((uid as usize, apic_id as usize, flags), (i, i, 1), "LAPIC {i}");
        }
        assert_eq!(ioapics, [(vcpus as u8, 0xFEC0_0000, 0)], "IOAPIC: ID is the vCPU count");
        assert_eq!(overrides, [(0, 2, 0), (9, 9, 0x000D)], "IRQ0 to GSI 2, IRQ9 to GSI 9 level active-high");
        assert_eq!(nmis, [(0xFF, 0, 1)], "LINT1 NMI on all processors");
    }
}

#[test]
fn mcfg_and_hpet_describe_the_platform() {
    let (_, t) = build(2, 1 << 30);
    let loaded = load(&t);

    let mcfg = loaded.xsdt_table("MCFG");
    assert_eq!(mcfg.len(), 60);
    assert_eq!(u64le(mcfg, 44), 0xE000_0000, "ECAM base");
    assert_eq!((u16le(mcfg, 52), mcfg[54], mcfg[55]), (0, 0, 255), "segment 0, buses 0 to 255");

    let hpet = loaded.xsdt_table("HPET");
    assert_eq!(hpet.len(), 56);
    assert_eq!(u32le(hpet, 36), 0x8086_A201, "event timer block ID");
    assert_eq!(hpet[40], 0, "GAS: system memory");
    assert_eq!(u64le(hpet, 44), 0xFED0_0000, "GAS address");
    assert_eq!(hpet[52], 0, "HPET number");
    assert_eq!(u16le(hpet, 53), 100, "minimum clock tick");

    let tpm2 = loaded.xsdt_table("TPM2");
    assert_eq!(tpm2.len(), 52);
    assert_eq!(tpm2[8], 4, "TPM2 revision 4");
    assert_eq!(u16le(tpm2, 36), 0, "client platform class");
    assert_eq!(u64le(tpm2, 40), 0xFED4_0040, "CRB control area");
    assert_eq!(u32le(tpm2, 48), 7, "StartMethod = 7 (CRB)");
}

#[test]
fn tpm_can_be_disabled_in_acpi_config() {
    let (_, t) = build_with_tpm(1, 1 << 30, false);
    let loaded = load(&t);
    let xsdt_sigs: Vec<String> = loaded
        .rsdp_xsdt_entries()
        .into_iter()
        .map(|a| sig(loaded.table_at(a)).to_owned())
        .collect();
    assert_eq!(xsdt_sigs, ["FACP", "APIC", "MCFG", "HPET"]);
    let body = &loaded.table_at(loaded.dsdt_addr())[36..];
    aml::check_block(body).unwrap();
    assert!(!contains(body, b"MSFT0101"));
}

#[test]
fn dsdt_is_structurally_valid_aml_with_the_expected_devices() {
    let (_, t) = build(2, 1 << 30);
    let loaded = load(&t);
    let dsdt = loaded.table_at(loaded.dsdt_addr());
    let body = &dsdt[36..];

    aml::check_block(body).unwrap_or_else(|e| panic!("AML is malformed: {e}"));

    // PNP IDs as DWord EISA IDs: 0x0C prefix, then manufacturer 41 D0 and the product bytes.
    // The product bytes are the last two of each ID: PNP0A08 -> 0A 08, and so on.
    for product in [
        [0x0A, 0x08],
        [0x0A, 0x03],
        [0x0C, 0x02],
        [0x0B, 0x00],
        [0x05, 0x01],
        [0x01, 0x03],
        [0x03, 0x03],
        [0x0F, 0x03],
    ] {
        let needle = [0x0C, 0x41, 0xD0, product[0], product[1]];
        assert!(contains(body, &needle), "EISA ID {needle:02x?}");
    }
    let names: [&[u8]; 14] = [
        b"_SB_", b"PCI0", b"RES0", b"TPM_", b"LPC_", b"RTC_", b"COM1", b"HPET", b"KBD_", b"MOU_", b"_CRS", b"_PRT",
        b"_UID", b"_HID",
    ];
    for name in names {
        assert!(contains(body, name), "name {}", String::from_utf8_lossy(name));
    }
    // TPM_ _HID = "MSFT0101" (StringPrefix 0x0D + ASCII + NUL) and CRB Memory32Fixed.
    assert!(contains(body, b"\x0DMSFT0101\x00"), "TPM_ _HID MSFT0101");
    let mut tpm_mem = vec![0x86, 0x09, 0x00, 0x01];
    tpm_mem.extend_from_slice(&0xFED4_0000u32.to_le_bytes());
    tpm_mem.extend_from_slice(&0x5000u32.to_le_bytes());
    assert!(contains(body, &tpm_mem), "TPM_._CRS Memory32Fixed");
    // LPC_ _ADR = 0x001F0000 as a DWord.
    assert!(contains(body, &[0x08, b'_', b'A', b'D', b'R', 0x0C, 0x00, 0x00, 0x1F, 0x00]));
    // \_S5_: Package { 0, 0 }.
    assert!(contains(body, &[0x08, b'_', b'S', b'5', b'_', 0x12, 0x04, 0x02, 0x00, 0x00]));

    // RES0._CRS: Memory32Fixed(ReadWrite, 0xE000_0000, 0x1000_0000) (tag 0x86, len 9, RW=1).
    let mut res0_mem = vec![0x86, 0x09, 0x00, 0x01];
    res0_mem.extend_from_slice(&0xE000_0000u32.to_le_bytes());
    res0_mem.extend_from_slice(&0x1000_0000u32.to_le_bytes());
    assert!(contains(body, &res0_mem), "RES0._CRS ECAM Memory32Fixed");

    // PCI0._CRS: DWordMemory(0x8000_0000..=0xDFFF_FFFF, len 0x6000_0000), disjoint from ECAM.
    let mut pci_mmio = Vec::new();
    pci_mmio.extend_from_slice(&0x8000_0000u32.to_le_bytes());
    pci_mmio.extend_from_slice(&0xDFFF_FFFFu32.to_le_bytes());
    pci_mmio.extend_from_slice(&0u32.to_le_bytes()); // translation offset
    pci_mmio.extend_from_slice(&0x6000_0000u32.to_le_bytes());
    assert!(contains(body, &pci_mmio), "PCI0._CRS 32-bit MMIO range");
}

#[test]
fn prt_has_128_entries_one_per_slot_and_pin() {
    let (_, t) = build(2, 1 << 30);
    let loaded = load(&t);
    let body = &loaded.table_at(loaded.dsdt_addr())[36..];
    let at = body.windows(4).position(|w| w == b"_PRT").expect("_PRT");
    // Name, then PackageOp, then its PkgLength, then the element count.
    let (_, n) = aml::pkg_length(body, at + 5).unwrap();
    assert_eq!(body[at + 5 + n], 128, "32 slots x 4 pins");
}

#[test]
fn the_pci_root_routes_each_pin_to_its_gsi() {
    // Spot-check one _PRT entry: slot 1, pin B (1), source 0, GSI 16 + (1 + 1) % 8 = 18.
    // Encoded as Package { DWord 0x0001FFFF, Byte 1 (ONE op), Zero, Byte 18 }.
    let (_, t) = build(1, 1 << 30);
    let loaded = load(&t);
    let body = &loaded.table_at(loaded.dsdt_addr())[36..];
    let needle: [u8; 9] = [0x0C, 0xFF, 0xFF, 0x01, 0x00, 0x01, 0x00, 0x0A, 18];
    assert!(contains(body, &needle), "slot 1 pin B to GSI 18");
}

#[test]
fn rsdp_is_acpi_2_and_points_at_the_tables() {
    let (_, t) = build(1, 1 << 30);
    assert_eq!(t.rsdp.len(), 36);
    assert_eq!(&t.rsdp[0..8], b"RSD PTR ");
    assert_eq!(t.rsdp[15], 2);
    assert_eq!(u32le(&t.rsdp, 20), 36);
    // Before loading: offsets into the tables blob, not addresses.
    assert!(u64le(&t.rsdp, 24) < t.tables.len() as u64);
}

#[test]
fn bad_configurations_are_rejected() {
    let layout = MemoryLayout::new(1 << 30, 2, CODE_LEN, VARS_LEN).unwrap();
    assert_eq!(
        AcpiTables::build(&AcpiConfig { vcpus: 3, layout, tpm: true, com2: false }),
        Err(AcpiError::VcpuMismatch { config: 3, layout: 2 })
    );
    assert_eq!(
        AcpiTables::build(&AcpiConfig { vcpus: 0, layout, tpm: true, com2: false }),
        Err(AcpiError::BadVcpuCount(0))
    );
}

#[test]
fn add_to_fw_cfg_registers_the_three_files() {
    struct NoRam;
    impl GuestRam for NoRam {
        fn read(&self, _: u64, _: &mut [u8]) -> bool {
            false
        }
        fn write(&self, _: u64, _: &[u8]) -> bool {
            false
        }
    }
    let (_, t) = build(1, 1 << 30);
    let mut fw = FwCfgBuilder::new();
    t.add_to_fw_cfg(&mut fw).unwrap();
    let dev = fw.build(Arc::new(NoRam));
    // The directory holds the count as a big-endian u32.
    let mut count = [0u8; 4];
    dev.write(0, &0x0019u16.to_le_bytes());
    dev.read(1, &mut count);
    assert_eq!(u32::from_be_bytes(count), 3, "tables, rsdp and table-loader");
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// A small AML structural checker for the subset the DSDT uses: Scope,
/// Device, Name with integers, packages and buffers, and resource templates.
mod aml {
    /// PkgLength at `p`: the total length, counted from `p`, and the bytes it used.
    pub fn pkg_length(b: &[u8], p: usize) -> Result<(usize, usize), String> {
        let lead = *b.get(p).ok_or("PkgLength past end")?;
        let extra = (lead >> 6) as usize;
        if extra == 0 {
            return Ok(((lead & 0x3F) as usize, 1));
        }
        let mut len = (lead & 0x0F) as usize;
        for i in 0..extra {
            let byte = *b.get(p + 1 + i).ok_or("PkgLength past end")?;
            len |= (byte as usize) << (4 + 8 * i);
        }
        Ok((len, 1 + extra))
    }

    /// Check a whole block of top-level objects.
    pub fn check_block(b: &[u8]) -> Result<(), String> {
        let mut p = 0;
        while p < b.len() {
            p = object(b, p, b.len())?;
        }
        Ok(())
    }

    fn object(b: &[u8], p: usize, end: usize) -> Result<usize, String> {
        let op = *b.get(p).ok_or("object past end")?;
        let next = match op {
            // ScopeOp
            0x10 => block(b, p, end, 1)?,
            // ExtOpPrefix DeviceOp
            0x5B if b.get(p + 1) == Some(&0x82) => block(b, p, end, 2)?,
            // NameOp
            0x08 => {
                let q = name(b, p + 1, end)?;
                data(b, q, end)?
            }
            _ => return Err(format!("unexpected opcode {op:#04x} at {p:#x}")),
        };
        if next > end {
            return Err(format!("object at {p:#x} runs past its parent"));
        }
        Ok(next)
    }

    /// Scope or Device: opcode bytes, PkgLength, name, then children up to the end of the PkgLength.
    fn block(b: &[u8], p: usize, end: usize, op_len: usize) -> Result<usize, String> {
        let (len, n) = pkg_length(b, p + op_len)?;
        let obj_end = p + op_len + len;
        if obj_end > end {
            return Err(format!("PkgLength at {p:#x} exceeds parent"));
        }
        let mut q = name(b, p + op_len + n, obj_end)?;
        while q < obj_end {
            q = object(b, q, obj_end)?;
        }
        if q != obj_end {
            return Err(format!("children of {p:#x} overrun their PkgLength"));
        }
        Ok(obj_end)
    }

    /// NameString: optional root or parent prefixes, then a name path.
    fn name(b: &[u8], p: usize, end: usize) -> Result<usize, String> {
        let mut q = p;
        while matches!(b.get(q), Some(b'\\') | Some(b'^')) {
            q += 1;
        }
        let next = match b.get(q).copied() {
            Some(0x2E) => q + 1 + 8,
            Some(0x2F) => q + 2 + 4 * *b.get(q + 1).ok_or("name past end")? as usize,
            Some(0x00) => q + 1,
            Some(c) if c == b'_' || c.is_ascii_uppercase() => {
                let seg = b.get(q..q + 4).ok_or("name past end")?;
                if !seg.iter().all(|&c| c == b'_' || c.is_ascii_uppercase() || c.is_ascii_digit()) {
                    return Err(format!("bad name at {q:#x}"));
                }
                q + 4
            }
            _ => return Err(format!("bad name start at {q:#x}")),
        };
        if next > end {
            return Err(format!("name at {p:#x} runs past its parent"));
        }
        Ok(next)
    }

    /// Integer constant at `p`: its value and the next position.
    fn integer(b: &[u8], p: usize) -> Result<(u64, usize), String> {
        let op = *b.get(p).ok_or("integer past end")?;
        let le = |n: usize| -> Result<u64, String> {
            let bytes = b.get(p + 1..p + 1 + n).ok_or("integer past end")?;
            Ok(bytes.iter().rev().fold(0u64, |acc, &x| (acc << 8) | u64::from(x)))
        };
        match op {
            0x00 => Ok((0, p + 1)),
            0x01 => Ok((1, p + 1)),
            0xFF => Ok((u64::MAX, p + 1)),
            0x0A => Ok((le(1)?, p + 2)),
            0x0B => Ok((le(2)?, p + 3)),
            0x0C => Ok((le(4)?, p + 5)),
            0x0E => Ok((le(8)?, p + 9)),
            _ => Err(format!("not an integer at {p:#x}")),
        }
    }

    /// Data object at `p` (after a NameOp).
    fn data(b: &[u8], p: usize, end: usize) -> Result<usize, String> {
        let next = match *b.get(p).ok_or("data past end")? {
            0x0D => string(b, p + 1, end)?,
            0x12 => package(b, p, end)?,
            0x11 => buffer(b, p, end)?,
            _ => integer(b, p)?.1,
        };
        if next > end {
            return Err(format!("data at {p:#x} runs past its parent"));
        }
        Ok(next)
    }

    fn string(b: &[u8], p: usize, end: usize) -> Result<usize, String> {
        let mut q = p;
        while q < end {
            let c = b[q];
            q += 1;
            if c == 0 {
                return Ok(q);
            }
            if !(0x01..=0x7F).contains(&c) {
                return Err(format!("non-ASCII byte {c:#x} in string at {p:#x}"));
            }
        }
        Err(format!("unterminated string at {p:#x}"))
    }

    fn package(b: &[u8], p: usize, end: usize) -> Result<usize, String> {
        let (len, n) = pkg_length(b, p + 1)?;
        let obj_end = p + 1 + len;
        if obj_end > end {
            return Err(format!("package at {p:#x} exceeds parent"));
        }
        let count = *b.get(p + 1 + n).ok_or("package past end")? as usize;
        let mut q = p + 2 + n;
        for _ in 0..count {
            q = data(b, q, obj_end)?;
        }
        if q != obj_end {
            return Err(format!("package at {p:#x} element count does not match its length"));
        }
        Ok(obj_end)
    }

    fn buffer(b: &[u8], p: usize, end: usize) -> Result<usize, String> {
        let (len, n) = pkg_length(b, p + 1)?;
        let obj_end = p + 1 + len;
        if obj_end > end {
            return Err(format!("buffer at {p:#x} exceeds parent"));
        }
        let (size, q) = integer(b, p + 1 + n)?;
        let bytes = &b[q..obj_end];
        if size as usize != bytes.len() {
            return Err(format!("buffer at {p:#x} declares {size} bytes, has {}", bytes.len()));
        }
        resource_template(bytes).map_err(|e| format!("resource template at {p:#x}: {e}"))?;
        Ok(obj_end)
    }

    /// Resource descriptors up to the end tag, which must be last and be followed by its checksum byte.
    fn resource_template(bytes: &[u8]) -> Result<(), String> {
        let mut i = 0;
        loop {
            let tag = *bytes.get(i).ok_or("no end tag")?;
            if tag & 0x80 != 0 {
                let len = bytes.get(i + 1..i + 3).ok_or("large descriptor header")?;
                i += 3 + u16::from_le_bytes([len[0], len[1]]) as usize;
            } else if tag == 0x79 {
                if i + 2 != bytes.len() {
                    return Err(format!("end tag at {i} is not last"));
                }
                return Ok(());
            } else {
                i += 1 + (tag & 0x07) as usize;
            }
            if i >= bytes.len() {
                return Err("descriptor runs past the buffer".into());
            }
        }
    }
}
