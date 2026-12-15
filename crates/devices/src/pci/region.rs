//! Keeping a device's bus registration in step with a PCI register.
//!
//! A chipset or BAR register decides where a device answers. [`retarget`]
//! takes the registration the device has now and the one it should have, and
//! changes the bus to match, with a single atomic move when both are set.

use std::sync::Arc;

use crate::BusError;
use crate::{Bus, MmioDevice, PioDevice};

/// The device behind a bus registration.
#[derive(Clone)]
pub enum Region {
    Pio(Arc<dyn PioDevice>),
    Mmio(Arc<dyn MmioDevice>),
}

/// Where a region is registered: `base..base + len` in the region's space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub base: u64,
    pub len: u64,
}

/// Change the bus so the device is registered where `want` says, given that it
/// is registered at `current` now (`None` for not registered). Returns the
/// registration that now holds.
///
/// A move is one atomic bus operation. If the new span cannot be registered
/// (overlap, out of range), the device is unregistered and the error is
/// logged: the guest then sees the device as absent, as if its decode were
/// disabled, until it programs a valid address.
pub fn retarget(bus: &Bus, region: &Region, current: Option<Span>, want: Option<Span>) -> Option<Span> {
    match (current, want) {
        (Some(from), Some(to)) if from == to => Some(from),
        (Some(from), Some(to)) => match move_region(bus, region, from, to) {
            Ok(()) => Some(to),
            Err(e) => {
                log::warn!("PCI device cannot move to {to:x?}: {e}");
                unregister(bus, region, from);
                None
            }
        },
        (Some(from), None) => {
            unregister(bus, region, from);
            None
        }
        (None, Some(to)) => match add_region(bus, region, to) {
            Ok(()) => Some(to),
            Err(e) => {
                log::warn!("PCI device cannot map at {to:x?}: {e}");
                None
            }
        },
        (None, None) => None,
    }
}

fn unregister(bus: &Bus, region: &Region, span: Span) {
    let result = match region {
        Region::Pio(_) => pio_base(span).and_then(|base| bus.remove_pio(base).map(drop)),
        Region::Mmio(_) => bus.remove_mmio(span.base).map(drop),
    };
    if let Err(e) = result {
        log::warn!("PCI device was not registered where expected: {e}");
    }
}

fn add_region(bus: &Bus, region: &Region, span: Span) -> Result<(), BusError> {
    match region {
        Region::Pio(dev) => bus.add_pio(pio_base(span)?, pio_len(span)?, dev.clone()),
        Region::Mmio(dev) => bus.add_mmio(span.base, span.len, dev.clone()),
    }
}

fn move_region(bus: &Bus, region: &Region, from: Span, to: Span) -> Result<(), BusError> {
    match region {
        Region::Pio(_) => bus.move_pio(pio_base(from)?, pio_base(to)?, pio_len(to)?),
        Region::Mmio(_) => bus.move_mmio(from.base, to.base, to.len),
    }
}

/// Port base of a span; anything past the 16-bit port space is out of range.
fn pio_base(span: Span) -> Result<u16, BusError> {
    u16::try_from(span.base).map_err(|_| BusError::OutOfRange { space: "PIO", start: span.base, len: span.len })
}

fn pio_len(span: Span) -> Result<u16, BusError> {
    u16::try_from(span.len).map_err(|_| BusError::OutOfRange { space: "PIO", start: span.base, len: span.len })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Bus;

    struct Dev;
    impl MmioDevice for Dev {
        fn read(&self, _: u64, data: &mut [u8]) {
            data.fill(0x77);
        }
        fn write(&self, _: u64, _: &[u8]) {}
    }

    impl PioDevice for Dev {
        fn read(&self, _: u64, data: &mut [u8]) {
            data.fill(0x77);
        }
        fn write(&self, _: u64, _: &[u8]) {}
    }

    fn mmio() -> Region {
        Region::Mmio(Arc::new(Dev))
    }

    fn read(bus: &Bus, addr: u64) -> u8 {
        use hv::IoHandler;
        let mut b = [0u8; 1];
        bus.mmio_read(addr, &mut b);
        b[0]
    }

    #[test]
    fn add_move_and_remove_follow_the_wanted_span() {
        let bus = Bus::new();
        let r = mmio();
        let a = Span { base: 0x1000, len: 0x100 };
        let b = Span { base: 0x2000, len: 0x100 };

        let cur = retarget(&bus, &r, None, Some(a));
        assert_eq!(cur, Some(a));
        assert_eq!(read(&bus, 0x1000), 0x77);

        let cur = retarget(&bus, &r, cur, Some(b));
        assert_eq!(cur, Some(b));
        assert_eq!(read(&bus, 0x1000), 0xFF);
        assert_eq!(read(&bus, 0x2000), 0x77);

        let cur = retarget(&bus, &r, cur, None);
        assert_eq!(cur, None);
        assert_eq!(read(&bus, 0x2000), 0xFF);
    }

    #[test]
    fn unchanged_span_is_a_no_op() {
        let bus = Bus::new();
        let r = mmio();
        let a = Span { base: 0x1000, len: 0x100 };
        let cur = retarget(&bus, &r, None, Some(a));
        assert_eq!(retarget(&bus, &r, cur, Some(a)), Some(a));
    }

    #[test]
    fn failed_move_leaves_the_device_unmapped() {
        let bus = Bus::new();
        bus.add_mmio(0x3000, 0x100, Arc::new(Dev)).unwrap();
        let r = mmio();
        let a = Span { base: 0x1000, len: 0x100 };
        let cur = retarget(&bus, &r, None, Some(a));
        // Target overlaps the other device: the move fails, the old range is dropped.
        let cur = retarget(&bus, &r, cur, Some(Span { base: 0x3010, len: 0x10 }));
        assert_eq!(cur, None);
        assert_eq!(read(&bus, 0x1000), 0xFF);
        assert_eq!(read(&bus, 0x3010), 0x77); // the other device is untouched
    }

    #[test]
    fn port_spans_beyond_16_bits_are_rejected() {
        let bus = Bus::new();
        let r = Region::Pio(Arc::new(Dev));
        assert_eq!(retarget(&bus, &r, None, Some(Span { base: 0x1_0000, len: 4 })), None);
        assert_eq!(retarget(&bus, &r, None, Some(Span { base: 0xFFF0, len: 0x20 })), None);
        assert_eq!(retarget(&bus, &r, None, Some(Span { base: 0x60, len: 0x80 })), Some(Span { base: 0x60, len: 0x80 }));
    }
}
