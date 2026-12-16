//! The fixed-format ACPI tables: FACS, FADT, MADT, MCFG, HPET, RSDT, XSDT and
//! RSDP. Hand-written, because they need exact field offsets and the loader's
//! pointer and checksum fill-in, which the `acpi_tables` crate does not expose
//! (its MADT hides the flags field, and it has no HPET or RSDT).
//!
//! Every table is built with a zero checksum byte and with pointer fields
//! holding offsets into the tables blob. The loader turns offsets into
//! addresses and then fills checksums.

use crate::layout::{HPET_BASE, IOAPIC_BASE, LAPIC_BASE, MemoryLayout, TPM_BASE};

/// OEM ID and OEM table ID written into every table header.
const OEM_ID: [u8; 6] = *b"MYVM  ";
const OEM_TABLE_ID: [u8; 8] = *b"MYVMPC  ";
const OEM_REVISION: u32 = 1;
const CREATOR_ID: [u8; 4] = *b"MYVM";
const CREATOR_REVISION: u32 = 1;

/// Length of the standard table header.
pub const HEADER_LEN: usize = 36;
/// Length of the FADT: the ACPI 6.0 layout, including sleep control and hypervisor vendor fields.
pub const FADT_LEN: usize = 276;
pub const FACS_LEN: usize = 64;
pub const HPET_TABLE_LEN: usize = 56;
pub const MCFG_LEN: usize = 60;
pub const TPM2_TABLE_LEN: usize = 52;

/// Offsets of pointer fields inside the FADT, which the loader patches.
pub const FADT_FIRMWARE_CTRL: usize = 36;
pub const FADT_DSDT: usize = 40;
pub const FADT_X_FIRMWARE_CTRL: usize = 132;
pub const FADT_X_DSDT: usize = 140;
/// Offset of the checksum byte in every table with one.
pub const CHECKSUM_OFFSET: usize = 9;

/// ACPI PM register block, at the bases `docs/platform.md` assigns.
const PM1A_EVT: u16 = 0x600;
const PM1A_CNT: u16 = 0x604;
const PM_TMR: u16 = 0x608;
const GPE0: u16 = 0x620;
const RESET_PORT: u16 = 0xCF9;
const RESET_VALUE: u8 = 0x06;
const SCI_IRQ: u16 = 9;

/// Generic Address Structure address spaces and access sizes.
const GAS_SYSTEM_MEMORY: u8 = 0x00;
const GAS_SYSTEM_IO: u8 = 0x01;
const ACCESS_BYTE: u8 = 1;
const ACCESS_WORD: u8 = 2;
const ACCESS_DWORD: u8 = 3;

/// MADT interrupt-source-override flags: active high, level triggered.
const ISO_FLAGS_LEVEL_HIGH: u16 = 0b1101;

/// Standard 36-byte table header with checksum 0.
fn header(signature: &[u8; 4], length: usize, revision: u8) -> Vec<u8> {
    let mut h = Vec::with_capacity(length);
    h.extend_from_slice(signature);
    h.extend_from_slice(&(length as u32).to_le_bytes());
    h.push(revision);
    h.push(0);
    h.extend_from_slice(&OEM_ID);
    h.extend_from_slice(&OEM_TABLE_ID);
    h.extend_from_slice(&OEM_REVISION.to_le_bytes());
    h.extend_from_slice(&CREATOR_ID);
    h.extend_from_slice(&CREATOR_REVISION.to_le_bytes());
    h
}

/// A table with the standard header followed by `body`.
pub fn with_header(signature: &[u8; 4], revision: u8, body: &[u8]) -> Vec<u8> {
    let mut t = header(signature, HEADER_LEN + body.len(), revision);
    t.extend_from_slice(body);
    t
}

/// A 12-byte Generic Address Structure.
fn gas(space: u8, bit_width: u8, access: u8, address: u64) -> [u8; 12] {
    let mut g = [0u8; 12];
    g[0] = space;
    g[1] = bit_width;
    // g[2] (bit offset) is zero.
    g[3] = access;
    g[4..12].copy_from_slice(&address.to_le_bytes());
    g
}

const ZERO_GAS: [u8; 12] = [0; 12];

/// Firmware ACPI control structure. Not checksummed.
pub fn facs() -> Vec<u8> {
    let mut t = Vec::with_capacity(FACS_LEN);
    t.extend_from_slice(b"FACS");
    t.extend_from_slice(&(FACS_LEN as u32).to_le_bytes());
    // Hardware signature, waking vectors, global lock and flags: all zero.
    t.resize(32, 0);
    t.push(2); // version
    t.resize(FACS_LEN, 0);
    t
}

/// Fixed ACPI Description Table, ACPI 6.0 layout, with no SMM and no HW-reduced mode.
/// `facs` and `dsdt` are offsets into the tables blob, which the loader patches.
pub fn fadt(facs: u32, dsdt: u32) -> Vec<u8> {
    let mut t = header(b"FACP", FADT_LEN, 6);
    t.extend_from_slice(&facs.to_le_bytes()); // 36 FIRMWARE_CTRL
    t.extend_from_slice(&dsdt.to_le_bytes()); // 40 DSDT
    t.push(0); // 44 reserved (INT_MODEL)
    t.push(0); // 45 preferred PM profile: unspecified
    t.extend_from_slice(&SCI_IRQ.to_le_bytes()); // 46 SCI_INT
    t.extend_from_slice(&0u32.to_le_bytes()); // 48 SMI_CMD: no SMM, ACPI is already enabled
    t.extend_from_slice(&[0, 0, 0, 0]); // 52 ACPI_ENABLE, ACPI_DISABLE, S4BIOS_REQ, PSTATE_CNT
    t.extend_from_slice(&u32::from(PM1A_EVT).to_le_bytes()); // 56 PM1a_EVT_BLK
    t.extend_from_slice(&0u32.to_le_bytes()); // 60 PM1b_EVT_BLK
    t.extend_from_slice(&u32::from(PM1A_CNT).to_le_bytes()); // 64 PM1a_CNT_BLK
    t.extend_from_slice(&0u32.to_le_bytes()); // 68 PM1b_CNT_BLK
    t.extend_from_slice(&0u32.to_le_bytes()); // 72 PM2_CNT_BLK
    t.extend_from_slice(&u32::from(PM_TMR).to_le_bytes()); // 76 PM_TMR_BLK
    t.extend_from_slice(&u32::from(GPE0).to_le_bytes()); // 80 GPE0_BLK
    t.extend_from_slice(&0u32.to_le_bytes()); // 84 GPE1_BLK
    t.push(4); // 88 PM1_EVT_LEN
    t.push(2); // 89 PM1_CNT_LEN
    t.push(0); // 90 PM2_CNT_LEN
    t.push(4); // 91 PM_TMR_LEN
    t.push(16); // 92 GPE0_BLK_LEN
    t.push(0); // 93 GPE1_BLK_LEN
    t.push(0); // 94 GPE1_BASE
    t.push(0); // 95 CST_CNT
    t.extend_from_slice(&0x0FFFu16.to_le_bytes()); // 96 P_LVL2_LAT: C2 unsupported
    t.extend_from_slice(&0x0FFFu16.to_le_bytes()); // 98 P_LVL3_LAT: C3 unsupported
    t.extend_from_slice(&0u16.to_le_bytes()); // 100 FLUSH_SIZE
    t.extend_from_slice(&0u16.to_le_bytes()); // 102 FLUSH_STRIDE
    t.extend_from_slice(&[0, 0, 0, 0, 0]); // 104 DUTY_OFFSET, DUTY_WIDTH, DAY_ALRM, MON_ALRM, CENTURY
    // 109 IAPC_BOOT_ARCH: LEGACY_DEVICES (bit 0) and 8042 (bit 1), as QEMU q35 sets them.
    t.extend_from_slice(&0x0003u16.to_le_bytes());
    t.push(0); // 111 reserved
    // 112 FLAGS: WBINVD, PROC_C1, SLP_BUTTON (no fixed sleep button), RESET_REG_SUP.
    // TMR_VAL_EXT stays 0 (24-bit timer). The power button is fixed (bit 4 clear).
    let flags: u32 = (1 << 0) | (1 << 2) | (1 << 5) | (1 << 10);
    t.extend_from_slice(&flags.to_le_bytes());
    t.extend_from_slice(&gas(GAS_SYSTEM_IO, 8, ACCESS_BYTE, u64::from(RESET_PORT))); // 116 RESET_REG
    t.push(RESET_VALUE); // 128 RESET_VALUE
    t.extend_from_slice(&0u16.to_le_bytes()); // 129 ARM_BOOT_ARCH
    t.push(0); // 131 FADT minor version
    t.extend_from_slice(&u64::from(facs).to_le_bytes()); // 132 X_FIRMWARE_CTRL
    t.extend_from_slice(&u64::from(dsdt).to_le_bytes()); // 140 X_DSDT
    t.extend_from_slice(&gas(GAS_SYSTEM_IO, 32, ACCESS_DWORD, u64::from(PM1A_EVT))); // 148 X_PM1a_EVT_BLK
    t.extend_from_slice(&ZERO_GAS); // 160 X_PM1b_EVT_BLK
    t.extend_from_slice(&gas(GAS_SYSTEM_IO, 16, ACCESS_WORD, u64::from(PM1A_CNT))); // 172 X_PM1a_CNT_BLK
    t.extend_from_slice(&ZERO_GAS); // 184 X_PM1b_CNT_BLK
    t.extend_from_slice(&ZERO_GAS); // 196 X_PM2_CNT_BLK
    t.extend_from_slice(&gas(GAS_SYSTEM_IO, 32, ACCESS_DWORD, u64::from(PM_TMR))); // 208 X_PM_TMR_BLK
    t.extend_from_slice(&gas(GAS_SYSTEM_IO, 128, ACCESS_BYTE, u64::from(GPE0))); // 220 X_GPE0_BLK
    t.extend_from_slice(&ZERO_GAS); // 232 X_GPE1_BLK
    t.extend_from_slice(&ZERO_GAS); // 244 SLEEP_CONTROL_REG (HW-reduced only)
    t.extend_from_slice(&ZERO_GAS); // 256 SLEEP_STATUS_REG (HW-reduced only)
    t.extend_from_slice(&0u64.to_le_bytes()); // 268 Hypervisor Vendor Identity
    debug_assert_eq!(t.len(), FADT_LEN);
    t
}

/// Multiple APIC Description Table: one Processor Local APIC per vCPU (ACPI ID
/// and APIC ID are the vCPU index), one IOAPIC, source overrides for IRQ0 and
/// IRQ9, and the local APIC NMI on LINT1 for all processors.
pub fn madt(vcpus: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&(LAPIC_BASE as u32).to_le_bytes()); // local APIC address
    body.extend_from_slice(&1u32.to_le_bytes()); // flags: PCAT_COMPAT (dual 8259)

    for cpu in 0..vcpus {
        // Lossless: `vcpus` is at most 255, checked by the caller.
        let id = cpu as u8;
        body.extend_from_slice(&[0, 8, id, id]); // type 0, length 8, ACPI UID, APIC ID
        body.extend_from_slice(&1u32.to_le_bytes()); // enabled
    }

    // IOAPIC: ID is the vCPU count, as `docs/platform.md` assigns.
    body.extend_from_slice(&[1, 12, vcpus as u8, 0]);
    body.extend_from_slice(&(IOAPIC_BASE as u32).to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes()); // GSI base

    // IRQ0 (PIT) is wired to GSI 2. Conforming polarity and trigger.
    body.extend_from_slice(&[2, 10, 0, 0]);
    body.extend_from_slice(&2u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());

    // IRQ9 (SCI) is GSI 9, level triggered, active high.
    body.extend_from_slice(&[2, 10, 0, 9]);
    body.extend_from_slice(&9u32.to_le_bytes());
    body.extend_from_slice(&ISO_FLAGS_LEVEL_HIGH.to_le_bytes());

    // Local APIC NMI: all processors, LINT1, conforming polarity and trigger.
    body.extend_from_slice(&[4, 6, 0xFF]);
    body.extend_from_slice(&0u16.to_le_bytes());
    body.push(1);

    with_header(b"APIC", 3, &body)
}

/// PCI Express memory-mapped configuration space: one segment, buses 0 to `end_bus`.
pub fn mcfg(layout: &MemoryLayout) -> Vec<u8> {
    let buses = layout.ecam.len >> 20;
    debug_assert!((1..=256).contains(&buses));
    let end_bus = (buses - 1) as u8;
    let mut body = Vec::new();
    body.extend_from_slice(&[0u8; 8]); // reserved
    body.extend_from_slice(&layout.ecam.base.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes()); // PCI segment group
    body.push(0); // start bus
    body.push(end_bus); // end bus
    body.extend_from_slice(&[0u8; 4]); // reserved
    let t = with_header(b"MCFG", 1, &body);
    debug_assert_eq!(t.len(), MCFG_LEN);
    t
}

/// High Precision Event Timer description: event timer block 0x8086A201
/// (Intel vendor, 64-bit counter, legacy-replacement capable, 3 comparators),
/// at the HPET base, minimum tick 100.
pub fn hpet() -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&0x8086_A201u32.to_le_bytes());
    body.extend_from_slice(&gas(GAS_SYSTEM_MEMORY, 0, 0, HPET_BASE));
    body.push(0); // HPET number
    body.extend_from_slice(&100u16.to_le_bytes()); // minimum clock tick
    body.push(0); // page protection: none
    let t = with_header(b"HPET", 1, &body);
    debug_assert_eq!(t.len(), HPET_TABLE_LEN);
    t
}

/// TCG TPM 2.0 ACPI table (revision 4): client platform class (0),
/// CRB control area at `0xFED4_0040`, start method 7 (Command Response Buffer).
pub fn tpm2() -> Vec<u8> {
    let mut body = Vec::with_capacity(16);
    body.extend_from_slice(&0u16.to_le_bytes()); // platform class: client
    body.extend_from_slice(&0u16.to_le_bytes()); // reserved
    body.extend_from_slice(&(TPM_BASE + 0x40).to_le_bytes()); // control area address
    body.extend_from_slice(&7u32.to_le_bytes()); // start method: 7 = CRB
    let t = with_header(b"TPM2", 4, &body);
    debug_assert_eq!(t.len(), TPM2_TABLE_LEN);
    t
}

/// Root System Description Table: 32-bit pointers to the tables.
pub fn rsdt(entries: &[u32]) -> Vec<u8> {
    let mut body = Vec::with_capacity(entries.len() * 4);
    for entry in entries {
        body.extend_from_slice(&entry.to_le_bytes());
    }
    with_header(b"RSDT", 1, &body)
}

/// Extended System Description Table: 64-bit pointers to the tables.
pub fn xsdt(entries: &[u64]) -> Vec<u8> {
    let mut body = Vec::with_capacity(entries.len() * 8);
    for entry in entries {
        body.extend_from_slice(&entry.to_le_bytes());
    }
    with_header(b"XSDT", 1, &body)
}

/// ACPI 2.0+ root pointer: 36 bytes, with the RSDT and XSDT addresses set to
/// offsets into the tables blob. The loader patches them, and fills both checksums.
pub fn rsdp(rsdt_offset: u32, xsdt_offset: u64) -> Vec<u8> {
    let mut r = Vec::with_capacity(36);
    r.extend_from_slice(b"RSD PTR ");
    r.push(0); // checksum over the first 20 bytes
    r.extend_from_slice(&OEM_ID);
    r.push(2); // revision
    r.extend_from_slice(&rsdt_offset.to_le_bytes());
    r.extend_from_slice(&36u32.to_le_bytes()); // length
    r.extend_from_slice(&xsdt_offset.to_le_bytes());
    r.push(0); // extended checksum over all 36 bytes
    r.extend_from_slice(&[0; 3]);
    r
}
