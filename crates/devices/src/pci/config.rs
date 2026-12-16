//! Configuration-space register file for type-0 headers.
//!
//! [`ConfigSpace`] is plain state: identification registers, the command and
//! status registers, interrupt line/pin, the capability list and BAR emulation.
//! Every byte has a write mask (bits the guest may change) and a
//! write-one-to-clear mask, so a device states its register behaviour once and
//! the write path applies it. It knows nothing about the bus: see
//! [`super::Type0Function`] for the BAR-to-bus mapping.

/// Size of the conventional (type-0 / PCI 2.x) configuration header and
/// capability area. Extended (PCIe) config beyond this reads as 0.
pub const CONFIG_SPACE_LEN: usize = 256;

/// Number of BARs in a type-0 header.
pub const BAR_COUNT: usize = 6;

/// Command register bit: respond to I/O space accesses.
pub const COMMAND_IO: u16 = 0x0001;
/// Command register bit: respond to memory space accesses.
pub const COMMAND_MEMORY: u16 = 0x0002;

const REG_COMMAND: usize = 0x04;
const REG_STATUS: usize = 0x06;
const REG_CACHE_LINE: usize = 0x0C;
const REG_BAR0: usize = 0x10;
const REG_INTERRUPT_LINE: usize = 0x3C;
const REG_CAP_POINTER: usize = 0x34;
const FIRST_CAP: usize = 0x40;

/// Command bits a guest may set: I/O, memory, bus master, parity error
/// response, SERR#, interrupt disable. Matches QEMU's `pci_init_wmask`.
const COMMAND_WRITABLE: u64 = 0x0547;
/// Status bits cleared by writing 1: detected parity error, signalled and
/// received target/master abort, signalled SERR#, detected parity. Matches
/// QEMU's `pci_init_w1cmask`.
const STATUS_W1C: u64 = 0xF900;
/// Status bit 4: the capability list is present. Set by [`ConfigSpace::add_capability`].
const STATUS_CAP_LIST: u8 = 0x10;

/// The identification registers of a type-0 function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub vendor_id: u16,
    pub device_id: u16,
    pub revision: u8,
    /// Class code: base class `<< 16 | subclass << 8 | programming interface`.
    pub class_code: u32,
    pub subsystem_vendor_id: u16,
    pub subsystem_id: u16,
    /// Sets header-type bit 7, which tells the enumerator that functions 1..8
    /// of this device are present.
    pub multifunction: bool,
}

/// What a BAR decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarKind {
    /// 32-bit memory BAR.
    Mem32,
    /// 64-bit memory BAR. Occupies two consecutive registers.
    Mem64,
    /// I/O BAR. Only 16-bit port addresses are mapped.
    Io,
}

/// A BAR's type and size. `size` is the decoded window in bytes and must be a
/// power of two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarSpec {
    pub kind: BarKind,
    pub size: u64,
    pub prefetchable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("BAR {0} is out of range, already defined, or does not fit a 64-bit pair")]
    BadBar(usize),
    #[error("BAR size {size:#x} is not a power of two in the range {min:#x}..={max:#x}")]
    BadSize { size: u64, min: u64, max: u64 },
    #[error("no room for a {0}-byte capability in config space")]
    NoSpace(usize),
}

#[derive(Clone, Copy, Debug, Default)]
enum Bar {
    #[default]
    Unused,
    /// The upper half of a 64-bit BAR.
    Upper,
    Single(BarSpec),
}

/// Decoded 64-bit PCI MSI capability configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsiConfig {
    pub enabled: bool,
    pub address: u64,
    pub data: u16,
}

impl MsiConfig {
    /// Decode x86 MSI address/data (Intel SDM Vol. 3 §10.11.1) into a hypervisor
    /// [`hv::InterruptRequest`], if enabled and targeting the LAPIC MSI range
    /// (`0xFEE0_0000..0xFEF0_0000`).
    pub fn to_interrupt_request(self) -> Option<hv::InterruptRequest> {
        if !self.enabled {
            return None;
        }
        // Standard x86 MSI address prefix: bits 31:20 == 0xFEE.
        if (self.address >> 20) != 0xFEE {
            return None;
        }
        let destination = ((self.address >> 12) & 0xFF) as u32;
        let logical_destination = (self.address & (1 << 2)) != 0;
        let vector = (self.data & 0xFF) as u8;
        let delivery = match (self.data >> 8) & 0x7 {
            0 => hv::DeliveryMode::Fixed,
            1 => hv::DeliveryMode::LowestPriority,
            2 => hv::DeliveryMode::Smi,
            4 => hv::DeliveryMode::Nmi,
            5 => hv::DeliveryMode::Init,
            7 => hv::DeliveryMode::ExtInt,
            _ => hv::DeliveryMode::Fixed,
        };
        let level_triggered = (self.data & (1 << 15)) != 0;
        Some(hv::InterruptRequest {
            vector,
            delivery,
            destination,
            logical_destination,
            level_triggered,
        })
    }
}

/// A type-0 configuration header with per-byte write masks and BAR emulation.
pub struct ConfigSpace {
    bytes: [u8; CONFIG_SPACE_LEN],
    writable: [u8; CONFIG_SPACE_LEN],
    write_one_clears: [u8; CONFIG_SPACE_LEN],
    bars: [Bar; BAR_COUNT],
    /// Next free offset for a capability.
    cap_end: usize,
    /// Offset of the last capability, whose `next` pointer is patched on append.
    last_cap: Option<usize>,
}

impl ConfigSpace {
    /// A header with the identification registers set from `header`, the
    /// command and status registers writable as QEMU does, cache line and
    /// latency timer writable, and no BARs or capabilities.
    pub fn new(header: &Header) -> Self {
        let mut c = Self {
            bytes: [0; CONFIG_SPACE_LEN],
            writable: [0; CONFIG_SPACE_LEN],
            write_one_clears: [0; CONFIG_SPACE_LEN],
            bars: [Bar::Unused; BAR_COUNT],
            cap_end: FIRST_CAP,
            last_cap: None,
        };
        c.set_register(0x00, 2, header.vendor_id.into());
        c.set_register(0x02, 2, header.device_id.into());
        c.set_register(0x08, 1, header.revision.into());
        // Class code is three bytes: prog-if at 0x09, subclass 0x0A, base 0x0B.
        c.set_register(0x09, 3, u64::from(header.class_code & 0x00FF_FFFF));
        c.set_register(0x0E, 1, if header.multifunction { 0x80 } else { 0 });
        c.set_register(0x2C, 2, header.subsystem_vendor_id.into());
        c.set_register(0x2E, 2, header.subsystem_id.into());
        c.define_register(REG_COMMAND, 2, 0, COMMAND_WRITABLE);
        c.set_write_one_to_clear(REG_STATUS, 2, STATUS_W1C);
        c.set_writable(REG_CACHE_LINE, 2, 0xFFFF);
        c.set_writable(REG_INTERRUPT_LINE, 1, 0xFF);
        c
    }

    /// Set a register's reset value and which of its bits the guest may write.
    /// `size` is 1..=8 bytes at `offset`, little-endian. Bytes outside the
    /// header are ignored.
    pub fn define_register(&mut self, offset: usize, size: usize, reset: u64, writable: u64) {
        self.set_register(offset, size, reset);
        self.set_writable(offset, size, writable);
    }

    /// Change which bits of a register the guest may write. Chipset devices
    /// use this for lock bits, which narrow the mask at run time.
    pub fn set_writable(&mut self, offset: usize, size: usize, mask: u64) {
        for i in 0..size {
            if let Some(w) = self.writable.get_mut(offset + i) {
                *w = (mask >> (8 * i)) as u8;
            }
        }
    }

    /// Mark bits that are cleared, not set, by a guest write of 1.
    pub fn set_write_one_to_clear(&mut self, offset: usize, size: usize, mask: u64) {
        for i in 0..size {
            if let Some(c) = self.write_one_clears.get_mut(offset + i) {
                *c = (mask >> (8 * i)) as u8;
            }
        }
    }

    /// Set a register's value from the device side, bypassing the write masks.
    pub fn set_register(&mut self, offset: usize, size: usize, value: u64) {
        for i in 0..size {
            if let Some(b) = self.bytes.get_mut(offset + i) {
                *b = (value >> (8 * i)) as u8;
            }
        }
    }

    /// The current value of a register, little-endian. Bytes outside the header read 0.
    pub fn register(&self, offset: usize, size: usize) -> u64 {
        (0..size).fold(0, |acc, i| {
            let b = self.bytes.get(offset + i).copied().unwrap_or(0);
            acc | (u64::from(b) << (8 * i))
        })
    }

    /// The command register.
    pub fn command(&self) -> u16 {
        self.register(REG_COMMAND, 2) as u16
    }

    /// Set the interrupt pin: 0 for none, 1..=4 for INTA#..INTD#. Read-only to the guest.
    pub fn set_interrupt_pin(&mut self, pin: u8) {
        self.set_register(0x3D, 1, pin.into());
    }

    /// Define BAR `index` as `spec`. A 64-bit BAR also takes register `index + 1`.
    ///
    /// The BAR's type and prefetch bits are read-only; the address bits the
    /// size makes irrelevant are read-only zero, so a guest's all-ones write
    /// reads back the size mask as real hardware does.
    pub fn define_bar(&mut self, index: usize, spec: BarSpec) -> Result<(), ConfigError> {
        let width = if spec.kind == BarKind::Mem64 { 2 } else { 1 };
        if index + width > BAR_COUNT
            || (0..width).any(|i| !matches!(self.bars[index + i], Bar::Unused))
        {
            return Err(ConfigError::BadBar(index));
        }
        let (min, max) = match spec.kind {
            BarKind::Io => (4, 1 << 16),
            BarKind::Mem32 => (16, 1 << 32),
            BarKind::Mem64 => (16, 1 << 63),
        };
        if !spec.size.is_power_of_two() || spec.size < min || spec.size > max {
            return Err(ConfigError::BadSize { size: spec.size, min, max });
        }

        let offset = REG_BAR0 + 4 * index;
        let size_mask = !(spec.size - 1);
        let (flags, low_mask): (u64, u64) = match spec.kind {
            BarKind::Io => (0x1, 0xFFFF_FFFC),
            BarKind::Mem32 => (u64::from(spec.prefetchable) << 3, 0xFFFF_FFF0),
            BarKind::Mem64 => ((u64::from(spec.prefetchable) << 3) | 0x4, 0xFFFF_FFF0),
        };
        self.define_register(offset, 4, flags, size_mask & low_mask);
        if spec.kind == BarKind::Mem64 {
            self.define_register(offset + 4, 4, 0, size_mask >> 32);
            self.bars[index + 1] = Bar::Upper;
        }
        self.bars[index] = Bar::Single(spec);
        Ok(())
    }

    /// The definition and current base address of BAR `index`. `None` if the
    /// index is not a BAR, or is the upper half of a 64-bit BAR.
    pub fn bar(&self, index: usize) -> Option<(BarSpec, u64)> {
        let Some(Bar::Single(spec)) = self.bars.get(index) else {
            return None;
        };
        let offset = REG_BAR0 + 4 * index;
        let low = self.register(offset, 4);
        let base = match spec.kind {
            BarKind::Mem64 => (low | (self.register(offset + 4, 4) << 32)) & !0xF,
            BarKind::Mem32 => low & !0xF,
            BarKind::Io => low & !0x3,
        };
        Some((*spec, base))
    }

    /// Append a capability with `id` and `body` (the bytes after the id and
    /// next pointer). Returns its offset. Capability bytes are read-only.
    pub fn add_capability(&mut self, id: u8, body: &[u8]) -> Result<usize, ConfigError> {
        let len = 2 + body.len();
        let start = self.cap_end.next_multiple_of(4);
        if start + len > CONFIG_SPACE_LEN {
            return Err(ConfigError::NoSpace(len));
        }
        match self.last_cap {
            None => self.set_register(REG_CAP_POINTER, 1, start as u64),
            Some(prev) => self.set_register(prev + 1, 1, start as u64),
        }
        self.set_register(start, 1, id.into());
        self.set_register(start + 1, 1, 0);
        for (i, b) in body.iter().enumerate() {
            self.set_register(start + 2 + i, 1, (*b).into());
        }
        self.set_register(REG_STATUS, 1, self.register(REG_STATUS, 1) | u64::from(STATUS_CAP_LIST));
        self.cap_end = start + len;
        self.last_cap = Some(start);
        Ok(start)
    }

    /// Append a standard 1-vector 64-bit PCI MSI capability (Cap ID `0x05`,
    /// 16 bytes) and return its config-space offset.
    pub fn add_msi_capability(&mut self) -> Result<usize, ConfigError> {
        // Body (14 bytes after ID + Next):
        //   +2..+4:  Message Control (bit 7 = 64-bit capable -> 0x0080)
        //   +4..+8:  Message Address Low
        //   +8..+12: Message Address High
        //   +12..+14: Message Data
        //   +14..+16: Reserved
        let mut body = [0u8; 14];
        body[0] = 0x80; // 64-bit address capable, 1 vector (MMC = 0)
        let off = self.add_capability(0x05, &body)?;
        // Writable: Message Control bit 0 (MSI Enable), Addr Lo[31:2], Addr Hi, Data.
        self.set_writable(off + 2, 2, 0x0001);
        self.set_writable(off + 4, 4, 0xFFFF_FFFC);
        self.set_writable(off + 8, 4, 0xFFFF_FFFF);
        self.set_writable(off + 12, 2, 0xFFFF);
        Ok(off)
    }

    /// Append a minimal PCI Express Endpoint capability (Cap ID `0x10`, 20 bytes)
    /// reporting a Gen1 x1 link, so PCIe drivers like Linux `e1000e` see valid
    /// `DEVCAP`/`DEVCTL`/`LNKCAP`/`LNKSTA` registers.
    pub fn add_pcie_endpoint_capability(&mut self) -> Result<usize, ConfigError> {
        let mut body = [0u8; 18];
        // +2..+4: PCIe Capabilities Register: version = 2, device type = 0 (Endpoint)
        body[0..2].copy_from_slice(&0x0002u16.to_le_bytes());
        // +4..+8: Device Capabilities: max payload 256B (1)
        body[2..6].copy_from_slice(&0x0000_0001u32.to_le_bytes());
        // +8..+10: Device Control (default 0x0000)
        // +10..+12: Device Status (default 0x0000)
        // +12..+16: Link Capabilities: Max Link Speed = 1 (2.5 GT/s), Max Width = 1 (x1)
        body[10..14].copy_from_slice(&0x0000_0011u32.to_le_bytes());
        // +16..+18: Link Control (default 0x0000)
        // +18..+20: Link Status: Current Speed = 1 (2.5 GT/s), Negotiated Width = 1 (x1)
        body[16..18].copy_from_slice(&0x0011u16.to_le_bytes());
        let off = self.add_capability(0x10, &body)?;
        // Device Control (+8..+10) and Link Control (+16..+18) writable.
        self.set_writable(off + 8, 2, 0xFFFF);
        self.set_writable(off + 16, 2, 0xFFFF);
        Ok(off)
    }

    /// Read the current 64-bit MSI configuration from the capability at `cap_offset`.
    pub fn msi_config(&self, cap_offset: usize) -> MsiConfig {
        let ctrl = self.register(cap_offset + 2, 2) as u16;
        let addr_lo = self.register(cap_offset + 4, 4);
        let addr_hi = self.register(cap_offset + 8, 4);
        let data = self.register(cap_offset + 12, 2) as u16;
        MsiConfig {
            enabled: ctrl & 1 != 0,
            address: addr_lo | (addr_hi << 32),
            data,
        }
    }

    /// Read `data.len()` bytes starting at `offset`. Beyond the header: 0.
    pub fn read(&self, offset: usize, data: &mut [u8]) {
        for (i, b) in data.iter_mut().enumerate() {
            *b = self.bytes.get(offset + i).copied().unwrap_or(0);
        }
    }

    /// Apply a guest write at `offset`, honouring the write masks. Writes
    /// beyond the header are dropped.
    pub fn write(&mut self, offset: usize, data: &[u8]) {
        for (i, &d) in data.iter().enumerate() {
            let o = offset + i;
            let Some(&w) = self.writable.get(o) else { break };
            let clear = self.write_one_clears[o];
            let mut v = (self.bytes[o] & !w) | (d & w);
            v &= !(d & clear);
            self.bytes[o] = v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Header {
        Header {
            vendor_id: 0x1234,
            device_id: 0x5678,
            revision: 3,
            class_code: 0x02_00_00,
            subsystem_vendor_id: 0xAAAA,
            subsystem_id: 0xBBBB,
            multifunction: false,
        }
    }

    fn write32(c: &mut ConfigSpace, offset: usize, v: u32) {
        c.write(offset, &v.to_le_bytes());
    }

    fn read32(c: &ConfigSpace, offset: usize) -> u32 {
        let mut b = [0; 4];
        c.read(offset, &mut b);
        u32::from_le_bytes(b)
    }

    #[test]
    fn identification_registers_are_read_only() {
        let mut c = ConfigSpace::new(&header());
        assert_eq!(read32(&c, 0x00), 0x5678_1234);
        assert_eq!(c.register(0x08, 1), 3);
        assert_eq!(c.register(0x09, 3), 0x02_00_00);
        assert_eq!(c.register(0x2C, 4), 0xBBBB_AAAA);

        write32(&mut c, 0x00, 0xFFFF_FFFF);
        assert_eq!(read32(&c, 0x00), 0x5678_1234);
    }

    #[test]
    fn header_type_bit_7_reflects_multifunction() {
        let c = ConfigSpace::new(&header());
        assert_eq!(c.register(0x0E, 1), 0);
        let c = ConfigSpace::new(&Header { multifunction: true, ..header() });
        assert_eq!(c.register(0x0E, 1), 0x80);
    }

    #[test]
    fn command_bits_outside_the_mask_do_not_stick() {
        let mut c = ConfigSpace::new(&header());
        c.write(0x04, &0xFFFFu16.to_le_bytes());
        // 0x0547 is the writable set: IO, MEM, master, parity, SERR, INTx disable.
        assert_eq!(c.command(), 0x0547);
        c.write(0x04, &0x0000u16.to_le_bytes());
        assert_eq!(c.command(), 0);
    }

    #[test]
    fn status_bits_are_cleared_by_writing_one() {
        let mut c = ConfigSpace::new(&header());
        c.set_register(REG_STATUS, 2, 0xF900 | 0x0010);
        // Writing 1 to the parity error bit clears it; the cap-list bit is read-only.
        c.write(REG_STATUS, &0x8000u16.to_le_bytes());
        assert_eq!(c.register(REG_STATUS, 2), 0x7900 | 0x0010);
    }

    #[test]
    fn interrupt_line_is_writable_and_pin_is_not() {
        let mut c = ConfigSpace::new(&header());
        c.set_interrupt_pin(2);
        c.write(0x3C, &[0x0B]);
        c.write(0x3D, &[0x01]);
        assert_eq!(c.register(0x3C, 1), 0x0B);
        assert_eq!(c.register(0x3D, 1), 2);
    }

    #[test]
    fn capabilities_are_linked_and_set_the_status_bit() {
        let mut c = ConfigSpace::new(&header());
        assert_eq!(c.register(0x34, 1), 0);
        let a = c.add_capability(0x01, &[0xAA, 0xBB]).unwrap();
        let b = c.add_capability(0x05, &[0x11]).unwrap();
        assert_eq!(a, 0x40);
        assert_eq!(b, 0x44); // 4 bytes for the first capability, dword aligned
        assert_eq!(c.register(0x34, 1), 0x40);
        assert_eq!(c.register(0x41, 1), 0x44); // first cap's next pointer
        assert_eq!(c.register(0x40, 1), 0x01);
        assert_eq!(c.register(0x42, 2), 0xBBAA);
        assert_eq!(c.register(0x46, 1), 0x11);
        assert_eq!(c.register(0x06, 1) & 0x10, 0x10);
        // Capability bytes are read-only.
        c.write(0x40, &[0xFF, 0xFF]);
        assert_eq!(c.register(0x40, 2), 0x4401);
    }

    #[test]
    fn capability_space_is_bounded() {
        let mut c = ConfigSpace::new(&header());
        assert!(matches!(c.add_capability(9, &[0; 200]), Err(ConfigError::NoSpace(_))));
    }

    #[test]
    fn mem32_bar_sizing_reads_back_the_size_mask() {
        let mut c = ConfigSpace::new(&header());
        c.define_bar(0, BarSpec { kind: BarKind::Mem32, size: 0x1000, prefetchable: false }).unwrap();
        // Reset: type 32-bit, not prefetchable, base zero.
        assert_eq!(read32(&c, 0x10), 0);
        write32(&mut c, 0x10, 0xFFFF_FFFF);
        assert_eq!(read32(&c, 0x10), 0xFFFF_F000);

        write32(&mut c, 0x10, 0xE000_1234);
        // Low bits below the size are read-only zero.
        assert_eq!(c.bar(0), Some((BarSpec { kind: BarKind::Mem32, size: 0x1000, prefetchable: false }, 0xE000_1000)));
    }

    #[test]
    fn prefetchable_bit_is_read_only() {
        let mut c = ConfigSpace::new(&header());
        c.define_bar(0, BarSpec { kind: BarKind::Mem32, size: 0x100, prefetchable: true }).unwrap();
        assert_eq!(read32(&c, 0x10), 0x8);
        write32(&mut c, 0x10, 0x0);
        assert_eq!(read32(&c, 0x10), 0x8);
    }

    #[test]
    fn mem64_bar_sizing_spans_two_registers() {
        let mut c = ConfigSpace::new(&header());
        // 1 GiB, 64-bit: low dword masks bits 29..4, high dword is all writable zero bits.
        c.define_bar(0, BarSpec { kind: BarKind::Mem64, size: 1 << 30, prefetchable: true }).unwrap();
        assert_eq!(read32(&c, 0x10) & 0xF, 0xC, "prefetch | 64-bit type");

        write32(&mut c, 0x10, 0xFFFF_FFFF);
        write32(&mut c, 0x14, 0xFFFF_FFFF);
        assert_eq!(read32(&c, 0x10) & 0xFFFF_FFF0, 0xC000_0000);
        assert_eq!(read32(&c, 0x14), 0xFFFF_FFFF);

        write32(&mut c, 0x10, 0x0000_0000);
        write32(&mut c, 0x14, 0x0000_0002);
        assert_eq!(
            c.bar(0),
            Some((BarSpec { kind: BarKind::Mem64, size: 1 << 30, prefetchable: true }, 0x2_0000_0000))
        );
        // The upper register is not a BAR of its own.
        assert_eq!(c.bar(1), None);
    }

    #[test]
    fn io_bar_sizing_masks_low_two_bits() {
        let mut c = ConfigSpace::new(&header());
        c.define_bar(1, BarSpec { kind: BarKind::Io, size: 0x100, prefetchable: false }).unwrap();
        assert_eq!(read32(&c, 0x14), 0x1);
        write32(&mut c, 0x14, 0xFFFF_FFFF);
        assert_eq!(read32(&c, 0x14), 0xFFFF_FF01);
        write32(&mut c, 0x14, 0x0000_C235);
        assert_eq!(c.bar(1), Some((BarSpec { kind: BarKind::Io, size: 0x100, prefetchable: false }, 0xC200)));
    }

    #[test]
    fn invalid_bars_are_rejected() {
        let mut c = ConfigSpace::new(&header());
        let mem = |size| BarSpec { kind: BarKind::Mem32, size, prefetchable: false };
        assert!(matches!(c.define_bar(0, mem(0x1800)), Err(ConfigError::BadSize { .. })));
        assert!(matches!(c.define_bar(0, mem(8)), Err(ConfigError::BadSize { .. })));
        assert!(matches!(c.define_bar(6, mem(0x1000)), Err(ConfigError::BadBar(6))));
        // A 64-bit BAR at the last index needs a second register that does not exist.
        let m64 = BarSpec { kind: BarKind::Mem64, size: 0x1000, prefetchable: false };
        assert!(matches!(c.define_bar(5, m64), Err(ConfigError::BadBar(5))));
        c.define_bar(0, mem(0x1000)).unwrap();
        assert!(matches!(c.define_bar(0, mem(0x1000)), Err(ConfigError::BadBar(0))));
    }

    #[test]
    fn register_values_beyond_the_header_read_zero_and_drop_writes() {
        let mut c = ConfigSpace::new(&header());
        let mut b = [0xEE; 4];
        c.read(0x100, &mut b);
        assert_eq!(b, [0; 4]);
        c.write(0x0FE, &[1, 2, 3, 4]); // unimplemented registers ignore writes
        assert_eq!(c.register(0x0FE, 2), 0);
    }

    #[test]
    fn msi_64bit_capability_decodes_x86_interrupt_request() {
        let mut c = ConfigSpace::new(&header());
        let off = c.add_msi_capability().unwrap();
        assert_eq!(c.register(off, 1), 0x05);
        assert_eq!(c.register(off + 2, 2), 0x0080); // 64-bit capable, disabled
        assert_eq!(c.msi_config(off).to_interrupt_request(), None);

        // Program destination APIC ID 2, vector 0x45, Fixed edge-triggered, enable MSI.
        write32(&mut c, off + 4, 0xFEE0_2000);
        write32(&mut c, off + 8, 0);
        c.write(off + 12, &0x0045u16.to_le_bytes());
        c.write(off + 2, &0x0001u16.to_le_bytes());
        let req = c.msi_config(off).to_interrupt_request().unwrap();
        assert_eq!(req.destination, 2);
        assert_eq!(req.vector, 0x45);
        assert_eq!(req.delivery, hv::DeliveryMode::Fixed);
        assert!(!req.logical_destination);
        assert!(!req.level_triggered);
    }
}
