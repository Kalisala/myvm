//! ICH9 LPC bridge: 00:1F.0 (8086:2918), matching QEMU's `hw/isa/lpc_ich9.c`.
//!
//! Behaviour:
//! - PMBASE (0x40) and ACPI_CNTL (0x44, bit 7 = ACPI I/O enable): while the
//!   enable bit is set and PMBASE is non-zero, the ACPI PM block passed to
//!   [`Ich9Lpc::new`] is mapped at PMBASE for 0x80 ports. The mapping follows the
//!   guest's reprogramming (moved atomically) and goes away when disabled.
//! - PIRQ[A-H] routing (0x60..0x63, 0x68..0x6B): stored, reset 0x80 (disabled),
//!   readable through [`Ich9Lpc::pirq_route`].
//! - GEN_PMCON (0xA0..), RCBA (0xF0), GPIO base (0x48) and GC (0x4C): stored
//!   only. RCBA maps nothing in this phase.

use std::sync::{Arc, Mutex, PoisonError};

use super::config::{ConfigSpace, Header};
use super::region::{Region, Span, retarget};
use super::{PciAddress, PciDevice, PciError, PciRoot};
use crate::{Bus, PioDevice};

pub const VENDOR_ID: u16 = 0x8086;
pub const DEVICE_ID: u16 = 0x2918;
/// Class code: ISA bridge.
pub const CLASS_CODE: u32 = 0x06_01_00;
/// Revision 2 (ICH9 A2 stepping), as QEMU reports.
pub const REVISION: u8 = 0x02;
/// The bridge's address on bus 0.
pub const ADDRESS: PciAddress = PciAddress { bus: 0, device: 0x1F, function: 0 };

/// Size of the ACPI PM I/O block, in ports.
pub const PM_IO_LEN: u64 = 0x80;

const PMBASE: usize = 0x40;
const ACPI_CNTL: usize = 0x44;
const ACPI_CNTL_ENABLE: u8 = 0x80;
const GPIO_BASE: usize = 0x48;
const GPIO_CNTL: usize = 0x4C;
const PIRQ_A_ROUT: usize = 0x60;
const PIRQ_E_ROUT: usize = 0x68;
const GEN_PMCON_1: usize = 0xA0;
const GEN_PMCON_2: usize = 0xA2;
const GEN_PMCON_3: usize = 0xA4;
const GEN_PMCON_LOCK: usize = 0xA6;
const RCBA: usize = 0xF0;

/// PMBASE reset is 1 (I/O space). Bit 0 is read-only; the base is bits 15:7.
const PMBASE_RESET: u64 = 0x0000_0001;
const PMBASE_WRITABLE: u64 = 0x0000_FF80;
/// ACPI_CNTL: enable (bit 7) and SCI IRQ select (2:0).
const ACPI_CNTL_WRITABLE: u64 = 0x87;
/// PIRQ route: IRQ enable (bit 7, reset 1 = disabled) and IRQ select (3:0).
const PIRQ_RESET: u64 = 0x80;
const PIRQ_WRITABLE: u64 = 0x8F;
const RCBA_WRITABLE: u64 = 0xFFFF_C001;

pub struct Ich9Lpc {
    bus: Arc<Bus>,
    pm: Region,
    state: Mutex<State>,
}

struct State {
    config: ConfigSpace,
    pm_mapped: Option<Span>,
}

impl Ich9Lpc {
    /// Create the bridge and attach it at 00:1F.0 on `root`. `pm` is the ACPI
    /// PM block; it is mapped on `bus` while PMBASE and ACPI_CNTL enable it.
    pub fn new(bus: Arc<Bus>, root: &Arc<PciRoot>, pm: Arc<dyn PioDevice>) -> Result<Arc<Self>, PciError> {
        let mut config = ConfigSpace::new(&Header {
            vendor_id: VENDOR_ID,
            device_id: DEVICE_ID,
            revision: REVISION,
            class_code: CLASS_CODE,
            subsystem_vendor_id: 0,
            subsystem_id: 0,
            multifunction: true,
        });
        config.define_register(PMBASE, 4, PMBASE_RESET, PMBASE_WRITABLE);
        config.define_register(ACPI_CNTL, 1, 0, ACPI_CNTL_WRITABLE);
        config.define_register(GPIO_BASE, 4, 0, PMBASE_WRITABLE);
        config.define_register(GPIO_CNTL, 1, 0, 0xFF);
        for i in 0..4 {
            config.define_register(PIRQ_A_ROUT + i, 1, PIRQ_RESET, PIRQ_WRITABLE);
            config.define_register(PIRQ_E_ROUT + i, 1, PIRQ_RESET, PIRQ_WRITABLE);
        }
        config.define_register(GEN_PMCON_1, 2, 0, 0xFFFF);
        config.define_register(GEN_PMCON_2, 1, 0, 0xFF);
        config.define_register(GEN_PMCON_3, 2, 0, 0xFFFF);
        config.define_register(GEN_PMCON_LOCK, 1, 0, 0xFF);
        config.define_register(RCBA, 4, 0, RCBA_WRITABLE);

        let bridge = Arc::new(Self {
            bus,
            pm: Region::Pio(pm),
            state: Mutex::new(State { config, pm_mapped: None }),
        });
        root.attach(ADDRESS, bridge.clone())?;
        Ok(bridge)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The routing byte of PIRQ `pirq` (0 = A .. 7 = H): bit 7 disables it,
    /// bits 3:0 select the ISA IRQ. `None` for indices past H.
    pub fn pirq_route(&self, pirq: usize) -> Option<u8> {
        let offset = match pirq {
            0..=3 => PIRQ_A_ROUT + pirq,
            4..=7 => PIRQ_E_ROUT + (pirq - 4),
            _ => return None,
        };
        Some(self.lock().config.register(offset, 1) as u8)
    }

    /// The ACPI PM block's span on the bus, if it is enabled and mapped.
    pub fn pm_span(&self) -> Option<Span> {
        self.lock().pm_mapped
    }
}

/// The PM span PMBASE and ACPI_CNTL ask for: `None` while disabled or zero.
fn pm_want(config: &ConfigSpace) -> Option<Span> {
    if config.register(ACPI_CNTL, 1) as u8 & ACPI_CNTL_ENABLE == 0 {
        return None;
    }
    let base = config.register(PMBASE, 4) & PMBASE_WRITABLE;
    (base != 0).then_some(Span { base, len: PM_IO_LEN })
}

impl PciDevice for Ich9Lpc {
    fn config_read(&self, offset: u16, data: &mut [u8]) {
        self.lock().config.read(offset.into(), data);
    }

    fn config_write(&self, offset: u16, data: &[u8]) {
        let off = usize::from(offset);
        let mut st = self.lock();
        st.config.write(off, data);
        // PMBASE (0x40..0x44) and ACPI_CNTL (0x44) are the registers that move the PM block.
        if off <= ACPI_CNTL && off + data.len() > PMBASE {
            let want = pm_want(&st.config);
            st.pm_mapped = retarget(&self.bus, &self.pm, st.pm_mapped, want);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hv::IoHandler;
    use std::sync::atomic::{AtomicU8, Ordering};

    /// The ACPI PM block stand-in: answers reads with its name's first byte.
    struct Pm(AtomicU8);
    impl PioDevice for Pm {
        fn read(&self, _offset: u64, data: &mut [u8]) {
            data.fill(self.0.load(Ordering::Relaxed));
        }
        fn write(&self, _offset: u64, _data: &[u8]) {}
    }

    fn cf8(reg: u16) -> u32 {
        0x8000_0000 | (0x1F << 11) | (u32::from(reg) & 0xFC)
    }

    fn cfg_read(bus: &Bus, reg: u16) -> u32 {
        bus.pio_write(0xCF8, &cf8(reg).to_le_bytes());
        let mut b = [0u8; 4];
        bus.pio_read(0xCFC, &mut b);
        u32::from_le_bytes(b)
    }

    fn cfg_write(bus: &Bus, reg: u16, v: u32) {
        bus.pio_write(0xCF8, &cf8(reg).to_le_bytes());
        bus.pio_write(0xCFC, &v.to_le_bytes());
    }

    fn cfg_write_byte(bus: &Bus, reg: u16, v: u8) {
        bus.pio_write(0xCF8, &cf8(reg).to_le_bytes());
        bus.pio_write(0xCFC + (reg & 3), &[v]);
    }

    fn cfg_byte(bus: &Bus, reg: u16) -> u8 {
        (cfg_read(bus, reg & !3) >> (8 * (reg & 3))) as u8
    }

    fn port_byte(bus: &Bus, port: u16) -> u8 {
        let mut b = [0u8; 1];
        bus.pio_read(port, &mut b);
        b[0]
    }

    fn setup() -> (Arc<Bus>, Arc<PciRoot>, Arc<Ich9Lpc>, Arc<Pm>) {
        let bus = Arc::new(Bus::new());
        let root = PciRoot::new();
        root.map_config_ports(&bus).unwrap();
        let pm = Arc::new(Pm(AtomicU8::new(0x5A)));
        let lpc = Ich9Lpc::new(bus.clone(), &root, pm.clone()).unwrap();
        (bus, root, lpc, pm)
    }

    #[test]
    fn identity_and_multifunction_bit_match_qemu() {
        let (bus, _root, _lpc, _pm) = setup();
        assert_eq!(cfg_read(&bus, 0x00), 0x2918_8086);
        assert_eq!(cfg_read(&bus, 0x08), 0x0601_0002); // class 06:01:00, rev 2
        assert_eq!(cfg_byte(&bus, 0x0E), 0x80);
    }

    #[test]
    fn pm_block_is_unmapped_until_pmbase_and_enable_are_set() {
        let (bus, _root, lpc, _pm) = setup();
        assert_eq!(cfg_read(&bus, 0x40), 0x0000_0001);
        assert_eq!(lpc.pm_span(), None);
        assert_eq!(port_byte(&bus, 0x600), 0xFF);

        cfg_write(&bus, 0x40, 0x0000_0601); // PMBASE 0x600 with the I/O bit
        assert_eq!(port_byte(&bus, 0x600), 0xFF, "ACPI_CNTL still disabled");

        cfg_write_byte(&bus, 0x44, 0x80);
        assert_eq!(lpc.pm_span(), Some(Span { base: 0x600, len: PM_IO_LEN }));
        assert_eq!(port_byte(&bus, 0x600), 0x5A);
        assert_eq!(port_byte(&bus, 0x67F), 0x5A);
        assert_eq!(port_byte(&bus, 0x680), 0xFF);
    }

    #[test]
    fn reprogramming_pmbase_moves_the_pm_block() {
        let (bus, _root, lpc, _pm) = setup();
        cfg_write(&bus, 0x40, 0x0000_0601);
        cfg_write_byte(&bus, 0x44, 0x80);
        assert_eq!(port_byte(&bus, 0x600), 0x5A);

        cfg_write(&bus, 0x40, 0x0000_0701);
        assert_eq!(lpc.pm_span(), Some(Span { base: 0x700, len: PM_IO_LEN }));
        assert_eq!(port_byte(&bus, 0x600), 0xFF);
        assert_eq!(port_byte(&bus, 0x700), 0x5A);
    }

    #[test]
    fn disabling_acpi_unmaps_the_pm_block() {
        let (bus, _root, lpc, _pm) = setup();
        cfg_write(&bus, 0x40, 0x0000_0601);
        cfg_write_byte(&bus, 0x44, 0x80);
        cfg_write_byte(&bus, 0x44, 0x00);
        assert_eq!(lpc.pm_span(), None);
        assert_eq!(port_byte(&bus, 0x600), 0xFF);
    }

    #[test]
    fn pmbase_writes_keep_bit_0_and_the_low_7_bits_clear() {
        let (bus, _root, _lpc, _pm) = setup();
        cfg_write(&bus, 0x40, 0xFFFF_FFFF);
        // Bit 0 is read-only one, bits 6:1 read-only zero: the writable base is 15:7.
        assert_eq!(cfg_read(&bus, 0x40) & 0xFFFF, 0xFF81);
    }

    #[test]
    fn pirq_routes_reset_disabled_and_store_their_bits() {
        let (bus, _root, lpc, _pm) = setup();
        for i in 0..8 {
            assert_eq!(lpc.pirq_route(i), Some(0x80), "PIRQ index {i} at reset");
        }
        assert_eq!(lpc.pirq_route(8), None);

        // PIRQA at 0x60, PIRQE at 0x68.
        cfg_write_byte(&bus, 0x60, 0x0B);
        cfg_write_byte(&bus, 0x68, 0xFF);
        // Bit 7 is writable: writing 0x0B enables the route (bit 7 clear).
        assert_eq!(lpc.pirq_route(0), Some(0x0B));
        assert_eq!(lpc.pirq_route(4), Some(0x8F));
        assert_eq!(lpc.pirq_route(1), Some(0x80));
    }

    #[test]
    fn store_only_registers_keep_what_the_guest_writes() {
        let (bus, _root, _lpc, _pm) = setup();
        cfg_write(&bus, 0xF0, 0xFED1_C001);
        assert_eq!(cfg_read(&bus, 0xF0), 0xFED1_C001);
        cfg_write(&bus, 0xA0, 0x1234_5678);
        assert_eq!(cfg_read(&bus, 0xA0) & 0xFFFF, 0x5678);
        cfg_write(&bus, 0x48, 0x0000_0401);
        assert_eq!(cfg_read(&bus, 0x48) & 0xFFFF, 0x0400, "GPIO base bit 0 is read-only zero here");
    }

    #[test]
    fn ovmf_init_sequence_sets_pm_and_rcba() {
        // OVMF (Platform.c): PMBASE = 0x600, enable ACPI_CNTL bit 7, RCBA = 0xFED1C000 | EN.
        let (bus, _root, lpc, _pm) = setup();
        cfg_write(&bus, 0x40, 0x0000_0601);
        cfg_write_byte(&bus, 0x44, 0x80);
        cfg_write(&bus, 0xF0, 0xFED1_C001);
        assert_eq!(lpc.pm_span(), Some(Span { base: 0x600, len: PM_IO_LEN }));
        assert_eq!(cfg_read(&bus, 0xF0), 0xFED1_C001);
    }
}
