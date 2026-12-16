//! A type-0 PCI function whose BARs map device regions on the bus.
//!
//! The owner gives a [`Type0Function`] its [`ConfigSpace`] (with BARs defined)
//! and, for each BAR, the device that answers it. The function then does the
//! BAR mapping itself: whenever the command register or a BAR changes it moves
//! or removes the BAR's registration on the bus. A device never needs to watch
//! its own BARs, and a BAR's registration is never left stale.
//!
//! Decode rule: a memory BAR maps only while command bit 1 (memory space) is
//! set; an I/O BAR only while bit 0 (I/O space) is set. A BAR whose base is
//! zero is treated as unmapped, which is how a BAR reads before enumeration.

use std::sync::{Arc, Mutex, PoisonError};

use super::config::{BAR_COUNT, COMMAND_IO, COMMAND_MEMORY, ConfigError, ConfigSpace, MsiConfig};
use super::region::{Region, Span, retarget};
use super::{BarKind, PciDevice};
use crate::Bus;

/// BAR registers occupy config offsets 0x10..0x28. A write below 0x28 may
/// change a BAR or the command register, so the mappings are re-checked.
const BAR_REGION_END: usize = 0x28;

pub struct Type0Function {
    bus: Arc<Bus>,
    state: Mutex<State>,
}

struct State {
    config: ConfigSpace,
    regions: [Option<Region>; BAR_COUNT],
    mapped: [Option<Span>; BAR_COUNT],
}

impl Type0Function {
    /// A function with `config` as its registers and no BARs bound yet.
    pub fn new(bus: Arc<Bus>, config: ConfigSpace) -> Self {
        Self {
            bus,
            state: Mutex::new(State {
                config,
                regions: std::array::from_fn(|_| None),
                mapped: [None; BAR_COUNT],
            }),
        }
    }

    /// Bind the device that answers BAR `index`. The BAR must already be
    /// defined in the config space with a matching kind (I/O for
    /// [`Region::Pio`], memory otherwise) and its size is the region's size.
    /// Call during construction, before the function is attached to a root.
    pub fn bind_bar(&mut self, index: usize, region: Region) -> Result<(), ConfigError> {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        let (spec, _) = state.config.bar(index).ok_or(ConfigError::BadBar(index))?;
        let io_region = matches!(region, Region::Pio(_));
        if io_region != (spec.kind == BarKind::Io) {
            return Err(ConfigError::BadBar(index));
        }
        state.regions[index] = Some(region);
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read the current 64-bit MSI configuration from a previously added MSI
    /// capability at `cap_offset`.
    pub fn msi_config(&self, cap_offset: usize) -> MsiConfig {
        self.lock().config.msi_config(cap_offset)
    }
}

impl PciDevice for Type0Function {
    fn config_read(&self, offset: u16, data: &mut [u8]) {
        self.lock().config.read(offset.into(), data);
    }

    fn config_write(&self, offset: u16, data: &[u8]) {
        let mut st = self.lock();
        let offset = usize::from(offset);
        st.config.write(offset, data);
        if offset < BAR_REGION_END {
            sync(&self.bus, &mut st);
        }
    }
}

/// Bring every bound BAR's bus registration in line with the command register
/// and the BAR's current base.
fn sync(bus: &Bus, st: &mut State) {
    let command = st.config.command();
    for i in 0..BAR_COUNT {
        let Some(region) = st.regions[i].clone() else { continue };
        let want = st.config.bar(i).and_then(|(spec, base)| {
            let decoding = match spec.kind {
                BarKind::Io => command & COMMAND_IO != 0,
                BarKind::Mem32 | BarKind::Mem64 => command & COMMAND_MEMORY != 0,
            };
            (decoding && base != 0).then_some(Span { base, len: spec.size })
        });
        st.mapped[i] = retarget(bus, &region, st.mapped[i], want);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hv::IoHandler;

    use super::*;
    use crate::pci::{BarSpec, Header};
    use crate::{MmioDevice, PioDevice};

    /// Answers every access with `fill`.
    struct Fill(u8);
    impl MmioDevice for Fill {
        fn read(&self, _: u64, data: &mut [u8]) {
            data.fill(self.0);
        }
        fn write(&self, _: u64, _: &[u8]) {}
    }
    impl PioDevice for Fill {
        fn read(&self, _: u64, data: &mut [u8]) {
            data.fill(self.0);
        }
        fn write(&self, _: u64, _: &[u8]) {}
    }

    fn header() -> Header {
        Header {
            vendor_id: 0x1AF4,
            device_id: 0x1000,
            revision: 0,
            class_code: 0x02_00_00,
            subsystem_vendor_id: 0,
            subsystem_id: 0,
            multifunction: false,
        }
    }

    /// A function with BAR0 = 4 KiB memory, BAR1 = 64-byte I/O (both bound).
    fn function(bus: &Arc<Bus>) -> Type0Function {
        let mut config = ConfigSpace::new(&header());
        config
            .define_bar(0, BarSpec { kind: BarKind::Mem32, size: 0x1000, prefetchable: false })
            .unwrap();
        config.define_bar(1, BarSpec { kind: BarKind::Io, size: 0x40, prefetchable: false }).unwrap();
        let mut f = Type0Function::new(bus.clone(), config);
        f.bind_bar(0, Region::Mmio(Arc::new(Fill(0xA1)))).unwrap();
        f.bind_bar(1, Region::Pio(Arc::new(Fill(0xB2)))).unwrap();
        f
    }

    fn write16(f: &Type0Function, offset: u16, v: u16) {
        f.config_write(offset, &v.to_le_bytes());
    }

    fn write32(f: &Type0Function, offset: u16, v: u32) {
        f.config_write(offset, &v.to_le_bytes());
    }

    fn mmio_byte(bus: &Bus, addr: u64) -> u8 {
        let mut b = [0u8; 1];
        bus.mmio_read(addr, &mut b);
        b[0]
    }

    fn pio_byte(bus: &Bus, port: u16) -> u8 {
        let mut b = [0u8; 1];
        bus.pio_read(port, &mut b);
        b[0]
    }

    #[test]
    fn bars_stay_unmapped_until_decode_is_enabled() {
        let bus = Arc::new(Bus::new());
        let f = function(&bus);
        write32(&f, 0x10, 0xE000_0000);
        write32(&f, 0x14, 0xC100);
        assert_eq!(mmio_byte(&bus, 0xE000_0000), 0xFF);
        assert_eq!(pio_byte(&bus, 0xC100), 0xFF);

        write16(&f, 0x04, COMMAND_MEMORY);
        assert_eq!(mmio_byte(&bus, 0xE000_0000), 0xA1);
        assert_eq!(pio_byte(&bus, 0xC100), 0xFF, "I/O decode still off");

        write16(&f, 0x04, COMMAND_MEMORY | COMMAND_IO);
        assert_eq!(pio_byte(&bus, 0xC100), 0xB2);

        write16(&f, 0x04, 0);
        assert_eq!(mmio_byte(&bus, 0xE000_0000), 0xFF);
        assert_eq!(pio_byte(&bus, 0xC100), 0xFF);
    }

    #[test]
    fn moving_a_bar_moves_the_region_atomically() {
        let bus = Arc::new(Bus::new());
        let f = function(&bus);
        write16(&f, 0x04, COMMAND_MEMORY);
        write32(&f, 0x10, 0xE000_0000);
        assert_eq!(mmio_byte(&bus, 0xE000_0000), 0xA1);

        write32(&f, 0x10, 0xE100_0000);
        assert_eq!(mmio_byte(&bus, 0xE000_0000), 0xFF);
        assert_eq!(mmio_byte(&bus, 0xE100_0000), 0xA1);
    }

    #[test]
    fn size_probe_moves_the_mapping_and_drops_the_old_one() {
        let bus = Arc::new(Bus::new());
        let f = function(&bus);
        write16(&f, 0x04, COMMAND_MEMORY);
        write32(&f, 0x10, 0xE000_0000);
        // A size probe writes all ones: the base moves to 0xFFFFF000. The old
        // mapping must go away; the probe value itself is a real range (guests
        // clear the command register before probing, so it is not reached).
        write32(&f, 0x10, 0xFFFF_FFFF);
        assert_eq!(mmio_byte(&bus, 0xE000_0000), 0xFF);
        assert_eq!(mmio_byte(&bus, 0xFFFF_F000), 0xA1);
        write32(&f, 0x10, 0xE000_0000);
        assert_eq!(mmio_byte(&bus, 0xE000_0000), 0xA1);
        assert_eq!(mmio_byte(&bus, 0xFFFF_F000), 0xFF);
    }

    #[test]
    fn conflicting_bar_is_logged_and_left_unmapped() {
        let bus = Arc::new(Bus::new());
        bus.add_mmio(0xE100_0000, 0x1000, Arc::new(Fill(0x55))).unwrap();
        let f = function(&bus);
        write16(&f, 0x04, COMMAND_MEMORY);
        write32(&f, 0x10, 0xE100_0000);
        assert_eq!(mmio_byte(&bus, 0xE100_0000), 0x55, "the other device keeps its range");
    }

    #[test]
    fn bind_rejects_undefined_bars_and_kind_mismatch() {
        let bus = Arc::new(Bus::new());
        let mut f = function(&bus);
        assert_eq!(
            f.bind_bar(2, Region::Mmio(Arc::new(Fill(0)))).unwrap_err(),
            ConfigError::BadBar(2)
        );
        assert_eq!(
            f.bind_bar(0, Region::Pio(Arc::new(Fill(0)))).unwrap_err(),
            ConfigError::BadBar(0)
        );
    }

    #[test]
    fn concurrent_reads_during_bar_moves_see_only_device_or_ff() {
        // Reader threads hammer the old and new BAR addresses while the guest
        // side moves the BAR through config writes. Every read is the device's
        // fill byte or 0xFF; anything else would mean a stale or torn mapping.
        let bus = Arc::new(Bus::new());
        let f = function(&bus);
        write16(&f, 0x04, COMMAND_MEMORY);
        write32(&f, 0x10, 0xE000_0000);
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            for _ in 0..3 {
                let bus = &bus;
                let stop = &stop;
                s.spawn(move || {
                    let mut b = [0u8; 4];
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        for addr in [0xE000_0000u64, 0xE100_0000] {
                            bus.mmio_read(addr, &mut b);
                            assert!(b == [0xA1; 4] || b == [0xFF; 4], "torn read {b:?}");
                        }
                    }
                });
            }
            for i in 0..2_000u32 {
                let base = if i % 2 == 0 { 0xE100_0000 } else { 0xE000_0000 };
                write32(&f, 0x10, base);
            }
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
}
