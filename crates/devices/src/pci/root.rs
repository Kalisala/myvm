//! PCI root complex for bus 0: configuration mechanism #1 and the function table.
//!
//! The root is a [`PioDevice`] at 0xCF8..0xD00 (address port, then data port
//! 0xCFC..0xD00), and it serves the functions attached to bus 0 through
//! [`PciRoot::attach`]. Accesses to absent functions read all ones. The
//! enable bit (31) of the address register gates the data port: with it clear,
//! data reads are all ones and writes are dropped.
//!
//! [`PciEcam`](super::PciEcam) serves the same functions through memory-mapped
//! config (ECAM) once the chipset maps it. Both paths go through
//! `PciRoot::config_read` / `config_write`, so they cannot disagree.

use std::ops::Range;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use super::{PciAddress, PciDevice};
use crate::{Bus, BusError, PioDevice};

/// Config address port (mechanism #1).
pub const CONFIG_ADDRESS_PORT: u16 = 0xCF8;
/// Config data port: four bytes at 0xCFC..0xD00.
pub const CONFIG_DATA_PORT: u16 = 0xCFC;
const CONFIG_PORTS_LEN: u16 = 8;

const ENABLE: u32 = 1 << 31;
/// Writable address bits: enable, bus, device, function, register (dword).
/// Bits 30:24 and 1:0 are reserved and read zero.
const ADDRESS_WRITABLE: u32 = 0x80FF_FFFC;

const DEVICES: u8 = 32;
const FUNCTIONS: u8 = 8;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PciError {
    #[error("PCI address {0:?} is not on bus 0 or is out of range")]
    BadAddress(PciAddress),
    #[error("PCI function {0:?} is already attached")]
    Occupied(PciAddress),
}

/// The bus-0 root: up to 32 devices of 8 functions each.
///
/// Functions are attached once, during construction, and never removed. The
/// table is lock-free to read, so config accesses from vCPU threads take no lock.
pub struct PciRoot {
    address: AtomicU32,
    functions: [OnceLock<std::sync::Arc<dyn PciDevice>>; 256],
}

impl PciRoot {
    pub fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            address: AtomicU32::new(0),
            functions: std::array::from_fn(|_| OnceLock::new()),
        })
    }

    /// Attach `device` as function `addr`. The bus must be 0.
    pub fn attach(&self, addr: PciAddress, device: std::sync::Arc<dyn PciDevice>) -> Result<(), PciError> {
        if addr.bus != 0 || addr.device >= DEVICES || addr.function >= FUNCTIONS {
            return Err(PciError::BadAddress(addr));
        }
        self.functions[slot(addr)].set(device).map_err(|_| PciError::Occupied(addr))
    }

    /// Register the config ports (0xCF8..0xD00) on `bus`. Call once.
    pub fn map_config_ports(self: &std::sync::Arc<Self>, bus: &Bus) -> Result<(), BusError> {
        bus.add_pio(CONFIG_ADDRESS_PORT, CONFIG_PORTS_LEN, self.clone())
    }

    /// Like [`PciRoot::map_config_ports`], with the reset control port RST_CNT
    /// (0xCF9) shared in. On the chipset 0xCF9 is both byte 1 of CONFIG_ADDRESS
    /// and the reset register: a one-byte access there is the reset port, while a
    /// 32-bit access at 0xCF8 writes the whole address register. `reset` receives
    /// the one-byte accesses at 0xCF9 (its offset 0).
    pub fn map_config_ports_with_reset(
        self: &std::sync::Arc<Self>,
        bus: &Bus,
        reset: std::sync::Arc<dyn PioDevice>,
    ) -> Result<(), BusError> {
        bus.add_pio(
            CONFIG_ADDRESS_PORT,
            CONFIG_PORTS_LEN,
            std::sync::Arc::new(ConfigPorts { root: self.clone(), reset }),
        )
    }

    fn function(&self, addr: PciAddress) -> Option<&std::sync::Arc<dyn PciDevice>> {
        if addr.bus != 0 || addr.device >= DEVICES || addr.function >= FUNCTIONS {
            return None;
        }
        self.functions[slot(addr)].get()
    }

    /// Config read of `data.len()` bytes at `reg` of function `addr`. Absent
    /// functions read all ones. Accesses are split into naturally aligned
    /// pieces of up to four bytes.
    pub(crate) fn config_read(&self, addr: PciAddress, reg: u16, data: &mut [u8]) {
        match self.function(addr) {
            Some(dev) => for_each_aligned(reg, data.len(), |off, r| dev.config_read(off, &mut data[r])),
            None => data.fill(0xFF),
        }
    }

    /// Config write; writes to absent functions are dropped.
    pub(crate) fn config_write(&self, addr: PciAddress, reg: u16, data: &[u8]) {
        if let Some(dev) = self.function(addr) {
            for_each_aligned(reg, data.len(), |off, r| dev.config_write(off, &data[r]));
        }
    }

    /// Read the data port: `k` is the byte offset within it (0..4).
    fn data_read(&self, k: u16, data: &mut [u8]) {
        let addr = self.address.load(Ordering::SeqCst);
        if addr & ENABLE == 0 {
            data.fill(0xFF);
            return;
        }
        let (func, reg) = decode(addr);
        self.config_read(func, reg + k, data);
    }

    fn data_write(&self, k: u16, data: &[u8]) {
        let addr = self.address.load(Ordering::SeqCst);
        if addr & ENABLE != 0 {
            let (func, reg) = decode(addr);
            self.config_write(func, reg + k, data);
        }
    }
}

/// Offset of 0xCF9 within the config ports.
const RESET_BYTE_OFFSET: u64 = 1;

/// The config ports with the reset byte (0xCF9) routed to `reset`. See
/// [`PciRoot::map_config_ports_with_reset`].
struct ConfigPorts {
    root: std::sync::Arc<PciRoot>,
    reset: std::sync::Arc<dyn PioDevice>,
}

impl ConfigPorts {
    fn is_reset_byte(offset: u64, data: &[u8]) -> bool {
        offset == RESET_BYTE_OFFSET && data.len() == 1
    }
}

impl PioDevice for ConfigPorts {
    fn read(&self, offset: u64, data: &mut [u8]) {
        if Self::is_reset_byte(offset, data) {
            self.reset.read(0, data);
        } else {
            PioDevice::read(&*self.root, offset, data);
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        if Self::is_reset_byte(offset, data) {
            self.reset.write(0, data);
        } else {
            PioDevice::write(&*self.root, offset, data);
        }
    }
}

impl PioDevice for PciRoot {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut pos = 0;
        while pos < data.len() {
            let off = offset as usize + pos;
            if off < 4 {
                let n = (4 - off).min(data.len() - pos);
                let bytes = self.address.load(Ordering::SeqCst).to_le_bytes();
                data[pos..pos + n].copy_from_slice(&bytes[off..off + n]);
                pos += n;
            } else {
                let k = off - 4;
                if k >= 4 {
                    data[pos..].fill(0xFF);
                    break;
                }
                let n = (4 - k).min(data.len() - pos);
                self.data_read(k as u16, &mut data[pos..pos + n]);
                pos += n;
            }
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut pos = 0;
        while pos < data.len() {
            let off = offset as usize + pos;
            if off < 4 {
                let n = (4 - off).min(data.len() - pos);
                let _ = self.address.try_update(Ordering::SeqCst, Ordering::SeqCst, |old| {
                    let mut bytes = old.to_le_bytes();
                    bytes[off..off + n].copy_from_slice(&data[pos..pos + n]);
                    Some(u32::from_le_bytes(bytes) & ADDRESS_WRITABLE)
                });
                pos += n;
            } else {
                let k = off - 4;
                if k >= 4 {
                    break;
                }
                let n = (4 - k).min(data.len() - pos);
                self.data_write(k as u16, &data[pos..pos + n]);
                pos += n;
            }
        }
    }
}

fn slot(addr: PciAddress) -> usize {
    usize::from(addr.device) * usize::from(FUNCTIONS) + usize::from(addr.function)
}

/// The function and dword register an address-register value selects.
fn decode(addr: u32) -> (PciAddress, u16) {
    let func = PciAddress {
        bus: (addr >> 16) as u8,
        device: ((addr >> 11) & 0x1F) as u8,
        function: ((addr >> 8) & 0x7) as u8,
    };
    (func, (addr & 0xFC) as u16)
}

/// Call `f` for each naturally aligned piece of `offset..offset + len`: 4
/// bytes at a multiple of 4, else 2 at a multiple of 2, else 1. `f` gets the
/// piece's offset and its range within the access buffer.
pub(crate) fn for_each_aligned(offset: u16, len: usize, mut f: impl FnMut(u16, Range<usize>)) {
    let mut pos = 0;
    while pos < len {
        let off = usize::from(offset) + pos;
        let rem = len - pos;
        let n = if off % 4 == 0 && rem >= 4 {
            4
        } else if off % 2 == 0 && rem >= 2 {
            2
        } else {
            1
        };
        f(off as u16, pos..pos + n);
        pos += n;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use hv::IoHandler;

    use super::*;

    /// A config-space function with a fixed 256-byte image and a log of accesses.
    struct Image {
        bytes: Mutex<Vec<u8>>,
        log: Mutex<Vec<(&'static str, u16, usize)>>,
    }

    impl Image {
        fn new(fill: impl Fn(usize) -> u8) -> Arc<Self> {
            Arc::new(Self {
                bytes: Mutex::new((0..4096).map(fill).collect()),
                log: Mutex::new(Vec::new()),
            })
        }
    }

    impl PciDevice for Image {
        fn config_read(&self, offset: u16, data: &mut [u8]) {
            self.log.lock().unwrap().push(("read", offset, data.len()));
            let b = self.bytes.lock().unwrap();
            data.copy_from_slice(&b[offset as usize..offset as usize + data.len()]);
        }
        fn config_write(&self, offset: u16, data: &[u8]) {
            self.log.lock().unwrap().push(("write", offset, data.len()));
            let mut b = self.bytes.lock().unwrap();
            b[offset as usize..offset as usize + data.len()].copy_from_slice(data);
        }
    }

    fn setup() -> (Bus, Arc<PciRoot>) {
        let bus = Bus::new();
        let root = PciRoot::new();
        root.map_config_ports(&bus).unwrap();
        (bus, root)
    }

    /// Stands in for RST_CNT: keeps the bytes written to it.
    struct ResetLog(Mutex<Vec<u8>>);

    impl PioDevice for ResetLog {
        fn read(&self, _offset: u64, data: &mut [u8]) {
            data.fill(0x5A);
        }
        fn write(&self, offset: u64, data: &[u8]) {
            assert_eq!(offset, 0, "the reset port has one register");
            self.0.lock().unwrap().extend_from_slice(data);
        }
    }

    /// Regression: 0xCF9 is both byte 1 of CONFIG_ADDRESS and the reset port. The
    /// platform's reset (OVMF and guests write 0x06 there) must reach the reset
    /// port without touching the address register, and a dword write to 0xCF8 must
    /// keep the device bits in byte 1.
    #[test]
    fn cf9_byte_is_reset_and_does_not_touch_the_address_register() {
        let bus = Bus::new();
        let root = PciRoot::new();
        let reset = Arc::new(ResetLog(Mutex::new(Vec::new())));
        root.map_config_ports_with_reset(&bus, reset.clone()).unwrap();

        let addr = cf8(0, 0x1F, 0, 0x40);
        set_addr(&bus, addr);
        bus.pio_write(CONFIG_ADDRESS_PORT + 1, &[0x06]);
        assert_eq!(*reset.0.lock().unwrap(), [0x06]);

        let mut read_back = [0u8; 4];
        bus.pio_read(CONFIG_ADDRESS_PORT, &mut read_back);
        assert_eq!(u32::from_le_bytes(read_back), addr, "address register unchanged");

        // Config data still works through the data port.
        let mut buf = [0u8; 2];
        bus.pio_read(CONFIG_DATA_PORT, &mut buf);
        assert_eq!(buf, [0xFF, 0xFF], "no function at 00:1F.0 in this test: absent reads all ones");
        // The reset byte and the register are separate: a dword write at 0xCF8 reaches the register.
        set_addr(&bus, cf8(0, 0, 0, 0));
        assert_eq!(reset.0.lock().unwrap().len(), 1, "a dword write at 0xCF8 does not reset");
    }

    fn cf8(bus_no: u8, dev: u8, func: u8, reg: u16) -> u32 {
        ENABLE | (u32::from(bus_no) << 16) | (u32::from(dev) << 11) | (u32::from(func) << 8) | (u32::from(reg) & 0xFC)
    }

    fn set_addr(bus: &Bus, addr: u32) {
        bus.pio_write(CONFIG_ADDRESS_PORT, &addr.to_le_bytes());
    }

    fn data_read(bus: &Bus, len: usize, k: u16) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        bus.pio_read(CONFIG_DATA_PORT + k, &mut buf);
        buf
    }

    fn data_write(bus: &Bus, k: u16, data: &[u8]) {
        bus.pio_write(CONFIG_DATA_PORT + k, data);
    }

    fn addr(device: u8, function: u8) -> PciAddress {
        PciAddress { bus: 0, device, function }
    }

    #[test]
    fn dword_read_through_the_data_port() {
        let (bus, root) = setup();
        let img = Image::new(|i| (i & 0xFF) as u8);
        root.attach(addr(3, 0), img).unwrap();
        set_addr(&bus, cf8(0, 3, 0, 0x08));
        assert_eq!(data_read(&bus, 4, 0), vec![0x08, 0x09, 0x0A, 0x0B]);
    }

    #[test]
    fn byte_and_word_data_port_offsets_select_the_right_bytes() {
        let (bus, root) = setup();
        let img = Image::new(|i| i as u8);
        root.attach(addr(3, 0), img).unwrap();
        set_addr(&bus, cf8(0, 3, 0, 0x10));
        assert_eq!(data_read(&bus, 1, 0), vec![0x10]);
        assert_eq!(data_read(&bus, 1, 3), vec![0x13]);
        assert_eq!(data_read(&bus, 2, 2), vec![0x12, 0x13]);
        // Unaligned word: served as two bytes by the aligned splitter.
        assert_eq!(data_read(&bus, 2, 1), vec![0x11, 0x12]);
    }

    #[test]
    fn partial_writes_through_the_data_port() {
        let (bus, root) = setup();
        let img = Image::new(|_| 0);
        root.attach(addr(3, 0), img.clone()).unwrap();
        set_addr(&bus, cf8(0, 3, 0, 0x04));
        data_write(&bus, 2, &[0xAB]);
        data_write(&bus, 0, &[0x01, 0x02]);
        let b = img.bytes.lock().unwrap();
        assert_eq!(&b[4..8], &[0x01, 0x02, 0xAB, 0x00]);
    }

    #[test]
    fn address_port_reads_back_masked_and_partial_writes_merge() {
        let (bus, _root) = setup();
        bus.pio_write(CONFIG_ADDRESS_PORT, &[0x03]); // low byte only
        bus.pio_write(CONFIG_ADDRESS_PORT + 1, &[0xFF]); // bus byte: bits 15..8 in the register
        let mut b = [0u8; 4];
        bus.pio_read(CONFIG_ADDRESS_PORT, &mut b);
        // Bits 1:0 and 30:24 are reserved, so only 0x0000FF00 | 0x00 survives in the low word.
        assert_eq!(u32::from_le_bytes(b), 0x0000_FF00);
    }

    #[test]
    fn disabled_bit_31_reads_all_ones_and_drops_writes() {
        let (bus, root) = setup();
        let img = Image::new(|_| 0x42);
        root.attach(addr(3, 0), img.clone()).unwrap();
        bus.pio_write(CONFIG_ADDRESS_PORT, &(cf8(0, 3, 0, 0) & !ENABLE).to_le_bytes());
        assert_eq!(data_read(&bus, 4, 0), vec![0xFF; 4]);
        data_write(&bus, 0, &[0; 4]);
        assert!(img.log.lock().unwrap().is_empty(), "no config access without the enable bit");
    }

    #[test]
    fn absent_functions_read_all_ones() {
        let (bus, _root) = setup();
        set_addr(&bus, cf8(0, 5, 2, 0));
        assert_eq!(data_read(&bus, 4, 0), vec![0xFF; 4]);
        assert_eq!(data_read(&bus, 2, 0), vec![0xFF; 2]);
        // Other buses are never populated here.
        set_addr(&bus, cf8(1, 0, 0, 0));
        assert_eq!(data_read(&bus, 4, 0), vec![0xFF; 4]);
    }

    #[test]
    fn writes_to_absent_functions_are_dropped() {
        let (bus, _root) = setup();
        set_addr(&bus, cf8(0, 5, 2, 0x3C));
        data_write(&bus, 0, &[1, 2, 3, 4]);
        set_addr(&bus, cf8(0, 5, 2, 0));
        assert_eq!(data_read(&bus, 4, 0), vec![0xFF; 4]);
    }

    #[test]
    fn function_access_is_split_into_aligned_pieces() {
        let (bus, root) = setup();
        let img = Image::new(|i| i as u8);
        root.attach(addr(0, 0), img.clone()).unwrap();
        set_addr(&bus, cf8(0, 0, 0, 0x00));
        // A 3-byte read at 0x01 is a byte, then a word at 0x02.
        let mut buf = [0u8; 3];
        bus.pio_read(CONFIG_DATA_PORT + 1, &mut buf[..3]);
        let log = img.log.lock().unwrap().clone();
        assert!(log.iter().all(|&(_, _, n)| n == 1 || n == 2 || n == 4));
        for (op, off, n) in &log {
            assert_eq!(*op, "read");
            let off = *off as usize;
            assert_eq!(off % n, 0, "aligned {n}-byte access at {off}");
        }
    }

    #[test]
    fn ecam_reads_match_the_data_port_and_absent_buses_read_ones() {
        let (bus, root) = setup();
        root.attach(addr(0, 0), Image::new(|i| (i ^ 0x80) as u8)).unwrap();
        let ecam = crate::pci::PciEcam::new(root.clone());
        let mut via_ecam = [0u8; 4];
        use crate::MmioDevice;
        ecam.read(0x10, &mut via_ecam);
        set_addr(&bus, cf8(0, 0, 0, 0x10));
        assert_eq!(data_read(&bus, 4, 0), via_ecam.to_vec());

        let mut bus1 = [0u8; 4];
        ecam.read(0x0010_0000, &mut bus1); // bus 1, device 0, function 0
        assert_eq!(bus1, [0xFF; 4]);
    }
}
