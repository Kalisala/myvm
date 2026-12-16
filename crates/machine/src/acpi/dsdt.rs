//! The DSDT's AML body: the platform's device namespace.
//!
//! The bytecode is built with the `acpi_tables` crate's AML encoder, which is
//! reliable for the object types used here. The table header is ours (see
//! [`super::tables`]).
//!
//! Namespace:
//! - `\_SB_.PCI0`: PCI root bus (PNP0A08, compatible PNP0A03), bus range 0-255,
//!   I/O windows excluding the config ports 0xCF8-0xCFF, and the 32-bit MMIO
//!   window. `_PRT` maps each INTx pin to a GSI in APIC mode.
//! - `\_SB_.PCI0.RES0`: motherboard resource reservation (PNP0C02) covering
//!   the PCIe ECAM window so guests accept `MCFG`.
//! - `\_SB_.PCI0.LPC_`: the ICH9 LPC bridge (`_ADR` 0x001F0000) with RTC, COM1,
//!   HPET, PS/2 keyboard (PNP0303), and PS/2 mouse (PNP0F03).
//! - `\_S5_`: the soft-off sleep type, 0.

use acpi_tables::aml::{
    AddressSpace, AddressSpaceCacheable, Device, EISAName, IO, Interrupt, Memory32Fixed, Name, Package,
    PackageBuilder, Path, ResourceTemplate, Scope, ZERO,
};
use acpi_tables::{Aml, AmlSink};

use crate::layout::MemoryLayout;

/// Slots 0 to 31 on bus 0, pins A to D.
const PCI_SLOTS: u32 = 32;
const PCI_PINS: u32 = 4;
/// First GSI of the PCI INTx range in APIC mode. The range has 8 GSIs (16..24).
const PCI_GSI_BASE: u32 = 16;
const PCI_GSI_SPAN: u32 = 8;
/// ICH9 LPC bridge, device 31 function 0.
const LPC_ADR: u32 = 0x001F_0000;

/// The AML bytecode of the DSDT body (everything after the table header).
pub fn body(layout: &MemoryLayout, tpm: bool, com2: bool) -> Vec<u8> {
    let mut out = Vec::new();
    sb_scope(layout, tpm, com2).to_aml_bytes(&mut out);
    soft_off_state().to_aml_bytes(&mut out);
    out
}

/// AML string constant (`0x0D` StringPrefix, ASCII bytes, NUL terminator).
struct AmlString(&'static str);

impl Aml for AmlString {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        sink.byte(0x0D);
        sink.vec(self.0.as_bytes());
        sink.byte(0x00);
    }
}

/// AML bytes of one object. Lets helpers return finished objects without
/// borrowing the children they were built from.
struct Encoded(Vec<u8>);

impl Aml for Encoded {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        sink.vec(&self.0);
    }
}

fn encode(object: &dyn Aml) -> Encoded {
    let mut bytes = Vec::new();
    object.to_aml_bytes(&mut bytes);
    Encoded(bytes)
}

/// `Scope(\_SB_) { Device(PCI0) { ... } [Device(TPM_) { ... }] }`.
fn sb_scope(layout: &MemoryLayout, tpm: bool, com2: bool) -> Encoded {
    let hid = pnp_name("_HID", "PNP0A08");
    let cid = pnp_name("_CID", "PNP0A03");
    let uid = Name::new(Path::new("_UID"), &0u8);
    let seg = Name::new(Path::new("_SEG"), &0u8);
    let bbn = Name::new(Path::new("_BBN"), &0u8);
    let crs = root_resources(layout);
    let prt = pci_routing();
    let res0 = ecam_reservation(layout);
    let lpc = lpc_bridge(layout, com2);
    let pci0 = Device::new(Path::new("PCI0"), vec![&hid, &cid, &uid, &seg, &bbn, &crs, &prt, &res0, &lpc]);
    if tpm {
        let tpm_dev = tpm_device(layout);
        encode(&Scope::new(Path::new("\\_SB_"), vec![&pci0, &tpm_dev]))
    } else {
        encode(&Scope::new(Path::new("\\_SB_"), vec![&pci0]))
    }
}

/// `Device(TPM_)`: TPM 2.0 CRB device (`_HID = "MSFT0101"`, `_STA = 0x0F`,
/// `_CRS = Memory32Fixed(ReadWrite, 0xFED4_0000, 0x5000)`).
fn tpm_device(layout: &MemoryLayout) -> Encoded {
    let hid = Name::new(Path::new("_HID"), &AmlString("MSFT0101"));
    let sta = Name::new(Path::new("_STA"), &0x0Fu8);
    // Lossless: the TPM CRB window is below 4 GiB.
    let mem = Memory32Fixed::new(true, layout.tpm.base as u32, layout.tpm.len as u32);
    let crs = Name::new(Path::new("_CRS"), &ResourceTemplate::new(vec![&mem]));
    encode(&Device::new(Path::new("TPM_"), vec![&hid, &sta, &crs]))
}

/// `Device(RES0)`: motherboard-resource reservation (`PNP0C02`) for the PCIe ECAM
/// aperture so Linux (`pci_mmcfg_check_reserved`) and Windows accept `MCFG`.
fn ecam_reservation(layout: &MemoryLayout) -> Encoded {
    let hid = pnp_name("_HID", "PNP0C02");
    // Lossless: the ECAM window is below 4 GiB.
    let mem = Memory32Fixed::new(true, layout.ecam.base as u32, layout.ecam.len as u32);
    let crs = Name::new(Path::new("_CRS"), &ResourceTemplate::new(vec![&mem]));
    encode(&Device::new(Path::new("RES0"), vec![&hid, &crs]))
}

/// `_CRS` of PCI0: the bus range and the I/O and MMIO windows the root bridge decodes.
fn root_resources(layout: &MemoryLayout) -> Encoded {
    let bus = AddressSpace::<u16>::new_bus_number(0, 255);
    let io_low = AddressSpace::<u16>::new_io(0x0000, 0x0CF7, None);
    let io_high = AddressSpace::<u16>::new_io(0x0D00, 0xFFFF, None);
    // Lossless: the PCI MMIO window is below 4 GiB.
    let mmio_min = layout.pci_mmio.base as u32;
    let mmio_max = (layout.pci_mmio.end() - 1) as u32;
    let mmio = AddressSpace::<u32>::new_memory(AddressSpaceCacheable::NotCacheable, true, mmio_min, mmio_max, None);
    let children: Vec<&dyn Aml> = vec![&bus, &io_low, &io_high, &mmio];
    encode(&Name::new(Path::new("_CRS"), &ResourceTemplate::new(children)))
}

/// The `_PRT` package. For each slot 0 to 31 and pin A to D (0 to 3), it maps
/// the INTx pin to GSI `16 + ((slot + pin) % 8)`.
fn pci_routing() -> Encoded {
    let mut table = PackageBuilder::new();
    for slot in 0..PCI_SLOTS {
        for pin in 0..PCI_PINS {
            // Address: slot in bits 31:16, function wildcard in 15:0.
            let address: u32 = (slot << 16) | 0xFFFF;
            let pin_byte = pin as u8;
            // Source 0: the SourceIndex is the GSI itself.
            let gsi: u32 = PCI_GSI_BASE + (slot + pin) % PCI_GSI_SPAN;
            let mut entry = PackageBuilder::new();
            entry.add_element(&address);
            entry.add_element(&pin_byte);
            entry.add_element(&ZERO);
            entry.add_element(&gsi);
            table.add_element(&entry);
        }
    }
    encode(&Name::new(Path::new("_PRT"), &table))
}

fn pnp_name(path: &str, id: &str) -> Name {
    Name::new(Path::new(path), &EISAName::new(id))
}

/// `Device(LPC_)` with the ISA devices: RTC, COM1, optional COM2, HPET, PS/2.
fn lpc_bridge(layout: &MemoryLayout, with_com2: bool) -> Encoded {
    let adr = Name::new(Path::new("_ADR"), &LPC_ADR);

    // RTC: ports 0x70-0x71, IRQ 8.
    let rtc_hid = pnp_name("_HID", "PNP0B00");
    let rtc_io = IO::new(0x0070, 0x0070, 0x01, 0x02);
    let rtc_irq = Interrupt::new(true, true, false, false, 8);
    let rtc_crs = Name::new(Path::new("_CRS"), &ResourceTemplate::new(vec![&rtc_io, &rtc_irq]));
    let rtc = Device::new(Path::new("RTC_"), vec![&rtc_hid, &rtc_crs]);

    // COM1: ports 0x3F8-0x3FF, IRQ 4.
    let com_hid = pnp_name("_HID", "PNP0501");
    let com_uid = Name::new(Path::new("_UID"), &1u8);
    let com_io = IO::new(0x03F8, 0x03F8, 0x01, 0x08);
    let com_irq = Interrupt::new(true, true, false, false, 4);
    let com_crs = Name::new(Path::new("_CRS"), &ResourceTemplate::new(vec![&com_io, &com_irq]));
    let com1 = Device::new(Path::new("COM1"), vec![&com_hid, &com_uid, &com_crs]);

    // Optional COM2: ports 0x2F8-0x2FF, IRQ 3.
    let com2_hid = pnp_name("_HID", "PNP0501");
    let com2_uid = Name::new(Path::new("_UID"), &2u8);
    let com2_io = IO::new(0x02F8, 0x02F8, 0x01, 0x08);
    let com2_irq = Interrupt::new(true, true, false, false, 3);
    let com2_crs = Name::new(Path::new("_CRS"), &ResourceTemplate::new(vec![&com2_io, &com2_irq]));
    let com2 = Device::new(Path::new("COM2"), vec![&com2_hid, &com2_uid, &com2_crs]);

    // HPET: one 1 KiB read-only region at the HPET base.
    let hpet_hid = pnp_name("_HID", "PNP0103");
    let hpet_uid = Name::new(Path::new("_UID"), &0u8);
    // Lossless: the HPET base and size are below 4 GiB.
    let hpet_mem = Memory32Fixed::new(false, layout.hpet.base as u32, layout.hpet.len as u32);
    let hpet_crs = Name::new(Path::new("_CRS"), &ResourceTemplate::new(vec![&hpet_mem]));
    let hpet = Device::new(Path::new("HPET"), vec![&hpet_hid, &hpet_uid, &hpet_crs]);

    // PS/2 keyboard (i8042): ports 0x60 and 0x64, IRQ 1.
    let kbd_hid = pnp_name("_HID", "PNP0303");
    let kbd_io0 = IO::new(0x0060, 0x0060, 0x01, 0x01);
    let kbd_io1 = IO::new(0x0064, 0x0064, 0x01, 0x01);
    let kbd_irq = Interrupt::new(true, true, false, false, 1);
    let kbd_crs = Name::new(Path::new("_CRS"), &ResourceTemplate::new(vec![&kbd_io0, &kbd_io1, &kbd_irq]));
    let kbd = Device::new(Path::new("KBD_"), vec![&kbd_hid, &kbd_crs]);

    // PS/2 auxiliary mouse (i8042): IRQ 12.
    let mou_hid = pnp_name("_HID", "PNP0F03");
    let mou_irq = Interrupt::new(true, true, false, false, 12);
    let mou_crs = Name::new(Path::new("_CRS"), &ResourceTemplate::new(vec![&mou_irq]));
    let mou = Device::new(Path::new("MOU_"), vec![&mou_hid, &mou_crs]);

    let mut children: Vec<&dyn Aml> = vec![&adr, &rtc, &com1];
    if with_com2 {
        children.push(&com2);
    }
    children.extend([&hpet as &dyn Aml, &kbd, &mou]);
    encode(&Device::new(Path::new("LPC_"), children))
}

/// `Name(\_S5_, Package { 0, 0 })`: SLP_TYPa and SLP_TYPb for soft-off.
fn soft_off_state() -> Name {
    Name::new(Path::new("_S5_"), &Package::new(vec![&ZERO, &ZERO]))
}
