//! Port-I/O and MMIO dispatch.
//!
//! Ranges are kept in a `Vec` sorted by start address and looked up with a
//! binary search, so dispatch does no allocation and takes no lock. Ranges
//! are registered on the main thread before vCPUs start.

use std::sync::Arc;

use hv::{Gpa, IoHandler};

use crate::{MmioDevice, PioDevice};

/// Size of the x86 port-I/O space.
const PIO_LIMIT: u64 = 0x1_0000;

/// Why a device range could not be registered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BusError {
    #[error("{space} range at {start:#x} has zero length")]
    EmptyRange { space: &'static str, start: u64 },
    #[error("{space} range {start:#x}+{len:#x} does not fit in the address space")]
    OutOfRange { space: &'static str, start: u64, len: u64 },
    #[error("{space} range {start:#x}..{end:#x} overlaps existing range {existing_start:#x}..{existing_end:#x}")]
    Overlap {
        space: &'static str,
        start: u64,
        end: u64,
        existing_start: u64,
        existing_end: u64,
    },
}

/// One registered range, half-open: `start..end`.
struct Entry<D: ?Sized> {
    start: u64,
    end: u64,
    device: Arc<D>,
}

/// Port-I/O and MMIO dispatch table. Register devices with [`Bus::add_pio`]
/// and [`Bus::add_mmio`], then share the bus with the vCPUs as an
/// [`IoHandler`].
///
/// Accesses that touch unmapped bytes are split: mapped bytes go to their
/// device, unmapped reads fill with `0xFF` and unmapped writes are dropped.
#[derive(Default)]
pub struct Bus {
    pio: Vec<Entry<dyn PioDevice>>,
    mmio: Vec<Entry<dyn MmioDevice>>,
}

impl Bus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `device` for ports `base..base + len`. `len` must be non-zero.
    pub fn add_pio<D: PioDevice + 'static>(
        &mut self,
        base: u16,
        len: u16,
        device: Arc<D>,
    ) -> Result<(), BusError> {
        let device: Arc<dyn PioDevice> = device;
        insert(&mut self.pio, "PIO", base.into(), len.into(), PIO_LIMIT, device)
    }

    /// Register `device` for guest physical addresses `base..base + len`.
    /// `len` must be non-zero.
    pub fn add_mmio<D: MmioDevice + 'static>(
        &mut self,
        base: Gpa,
        len: u64,
        device: Arc<D>,
    ) -> Result<(), BusError> {
        let device: Arc<dyn MmioDevice> = device;
        insert(&mut self.mmio, "MMIO", base, len, u64::MAX, device)
    }
}

impl IoHandler for Bus {
    fn pio_read(&self, port: u16, data: &mut [u8]) {
        read_range(&self.pio, "PIO", port.into(), data, |dev, off, buf| dev.read(off, buf));
    }

    fn pio_write(&self, port: u16, data: &[u8]) {
        write_range(&self.pio, "PIO", port.into(), data, |dev, off, buf| dev.write(off, buf));
    }

    fn mmio_read(&self, gpa: Gpa, data: &mut [u8]) {
        read_range(&self.mmio, "MMIO", gpa, data, |dev, off, buf| dev.read(off, buf));
    }

    fn mmio_write(&self, gpa: Gpa, data: &[u8]) {
        write_range(&self.mmio, "MMIO", gpa, data, |dev, off, buf| dev.write(off, buf));
    }
}

/// Insert a range, keeping `entries` sorted and non-overlapping.
fn insert<D: ?Sized>(
    entries: &mut Vec<Entry<D>>,
    space: &'static str,
    start: u64,
    len: u64,
    limit: u64,
    device: Arc<D>,
) -> Result<(), BusError> {
    if len == 0 {
        return Err(BusError::EmptyRange { space, start });
    }
    let end = start
        .checked_add(len)
        .filter(|&end| end <= limit)
        .ok_or(BusError::OutOfRange { space, start, len })?;

    // `at` is the first entry starting at or after `start`. Only its
    // predecessor can extend over `start`, and only `at` can begin before `end`.
    let at = entries.partition_point(|e| e.start < start);
    let clash = at
        .checked_sub(1)
        .map(|i| &entries[i])
        .filter(|prev| prev.end > start)
        .or_else(|| entries.get(at).filter(|next| next.start < end));
    if let Some(existing) = clash {
        return Err(BusError::Overlap {
            space,
            start,
            end,
            existing_start: existing.start,
            existing_end: existing.end,
        });
    }
    entries.insert(at, Entry { start, end, device });
    Ok(())
}

/// For an access starting at `addr` of at most `max` bytes, returns how many
/// bytes are served by the same owner (capped at `max`), and that entry's
/// index, or `None` for an unmapped run. The returned length is never zero
/// when `max` is non-zero.
fn span<D: ?Sized>(entries: &[Entry<D>], addr: u64, max: usize) -> (usize, Option<usize>) {
    let max = max as u64;
    let after = entries.partition_point(|e| e.start <= addr);
    if let Some(i) = after.checked_sub(1) {
        let e = &entries[i];
        if addr < e.end {
            return (((e.end - addr).min(max)) as usize, Some(i));
        }
    }
    // Unmapped: run up to the next registered range, or to the end of the access.
    let run = match entries.get(after) {
        Some(next) => (next.start - addr).min(max),
        None => max,
    };
    (run as usize, None)
}

fn read_range<D: ?Sized>(
    entries: &[Entry<D>],
    space: &'static str,
    mut addr: u64,
    mut data: &mut [u8],
    op: impl Fn(&D, u64, &mut [u8]),
) {
    while !data.is_empty() {
        let (n, hit) = span(entries, addr, data.len());
        let (chunk, rest) = std::mem::take(&mut data).split_at_mut(n);
        match hit {
            Some(i) => {
                let e = &entries[i];
                op(&*e.device, addr - e.start, chunk);
            }
            None => {
                log::trace!("unmapped {space} read at {addr:#x}, {n} bytes -> 0xff");
                chunk.fill(0xFF);
            }
        }
        addr = addr.wrapping_add(n as u64);
        data = rest;
    }
}

fn write_range<D: ?Sized>(
    entries: &[Entry<D>],
    space: &'static str,
    mut addr: u64,
    mut data: &[u8],
    op: impl Fn(&D, u64, &[u8]),
) {
    while !data.is_empty() {
        let (n, hit) = span(entries, addr, data.len());
        match hit {
            Some(i) => {
                let e = &entries[i];
                op(&*e.device, addr - e.start, &data[..n]);
            }
            None => log::trace!("unmapped {space} write at {addr:#x}, {n} bytes ignored"),
        }
        addr = addr.wrapping_add(n as u64);
        data = &data[n..];
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Records every access it receives and answers reads with `fill`.
    struct Recorder {
        fill: u8,
        log: Mutex<Vec<(&'static str, u64, Vec<u8>)>>,
    }

    impl Recorder {
        fn new(fill: u8) -> Arc<Self> {
            Arc::new(Self { fill, log: Mutex::new(Vec::new()) })
        }

        fn events(&self) -> Vec<(&'static str, u64, Vec<u8>)> {
            self.log.lock().unwrap().clone()
        }

        fn read_impl(&self, offset: u64, data: &mut [u8]) {
            self.log.lock().unwrap().push(("read", offset, vec![0; data.len()]));
            data.fill(self.fill);
        }

        fn write_impl(&self, offset: u64, data: &[u8]) {
            self.log.lock().unwrap().push(("write", offset, data.to_vec()));
        }
    }

    impl PioDevice for Recorder {
        fn read(&self, offset: u64, data: &mut [u8]) {
            self.read_impl(offset, data);
        }
        fn write(&self, offset: u64, data: &[u8]) {
            self.write_impl(offset, data);
        }
    }

    impl MmioDevice for Recorder {
        fn read(&self, offset: u64, data: &mut [u8]) {
            self.read_impl(offset, data);
        }
        fn write(&self, offset: u64, data: &[u8]) {
            self.write_impl(offset, data);
        }
    }

    fn assert_sync<T: Sync + Send>() {}

    #[test]
    fn bus_is_shareable_with_vcpu_threads() {
        assert_sync::<Bus>();
    }

    #[test]
    fn pio_dispatch_uses_offsets_relative_to_base() {
        let mut bus = Bus::new();
        let a = Recorder::new(0);
        let b = Recorder::new(0);
        bus.add_pio(0x100, 4, a.clone()).unwrap();
        bus.add_pio(0x200, 16, b.clone()).unwrap();

        bus.pio_write(0x101, &[0x42]);
        let mut buf = [0u8; 1];
        bus.pio_read(0x20F, &mut buf);

        assert_eq!(a.events(), vec![("write", 1, vec![0x42])]);
        assert_eq!(b.events(), vec![("read", 15, vec![0])]);
    }

    #[test]
    fn registration_order_does_not_matter() {
        let mut bus = Bus::new();
        let high = Recorder::new(0);
        let low = Recorder::new(0);
        bus.add_pio(0x3F8, 8, high.clone()).unwrap();
        bus.add_pio(0x60, 1, low.clone()).unwrap();

        bus.pio_write(0x60, &[1]);
        bus.pio_write(0x3FF, &[2]);

        assert_eq!(low.events(), vec![("write", 0, vec![1])]);
        assert_eq!(high.events(), vec![("write", 7, vec![2])]);
    }

    #[test]
    fn mmio_dispatch_uses_offsets_relative_to_base() {
        let mut bus = Bus::new();
        let dev = Recorder::new(0x5A);
        bus.add_mmio(0xE000_0000, 0x100, dev.clone()).unwrap();

        bus.mmio_write(0xE000_0010, &[1, 2, 3, 4]);
        let mut buf = [0u8; 2];
        bus.mmio_read(0xE000_00FE, &mut buf);

        assert_eq!(
            dev.events(),
            vec![
                ("write", 0x10, vec![1, 2, 3, 4]),
                ("read", 0xFE, vec![0, 0]),
            ]
        );
        assert_eq!(buf, [0x5A, 0x5A]);
    }

    #[test]
    fn pio_and_mmio_spaces_are_independent() {
        let mut bus = Bus::new();
        let pio = Recorder::new(0);
        let mmio = Recorder::new(0);
        // Same numeric range in both spaces must not clash.
        bus.add_pio(0x1000, 0x10, pio.clone()).unwrap();
        bus.add_mmio(0x1000, 0x10, mmio.clone()).unwrap();

        bus.pio_write(0x1000, &[9]);
        assert!(mmio.events().is_empty());
        bus.mmio_write(0x1000, &[7]);
        assert_eq!(mmio.events(), vec![("write", 0, vec![7])]);
    }

    #[test]
    fn overlapping_pio_ranges_are_rejected() {
        let mut bus = Bus::new();
        bus.add_pio(0x100, 0x10, Recorder::new(0)).unwrap();

        // Same start, inside, straddling the start, straddling the end.
        for (base, len) in [(0x100, 1), (0x104, 4), (0x0F8, 9), (0x10F, 2), (0x0F0, 0x40)] {
            let err = bus.add_pio(base, len, Recorder::new(0)).unwrap_err();
            assert_eq!(
                err,
                BusError::Overlap {
                    space: "PIO",
                    start: base as u64,
                    end: base as u64 + len as u64,
                    existing_start: 0x100,
                    existing_end: 0x110,
                },
                "range {base:#x}+{len:#x}"
            );
        }
    }

    #[test]
    fn adjacent_ranges_are_accepted_on_both_sides() {
        let mut bus = Bus::new();
        bus.add_pio(0x100, 0x10, Recorder::new(0)).unwrap();
        bus.add_pio(0x110, 0x10, Recorder::new(0)).unwrap();
        bus.add_pio(0x0F0, 0x10, Recorder::new(0)).unwrap();
    }

    #[test]
    fn overlapping_mmio_ranges_are_rejected() {
        let mut bus = Bus::new();
        bus.add_mmio(0x2000, 0x1000, Recorder::new(0)).unwrap();
        assert!(matches!(
            bus.add_mmio(0x2800, 0x10, Recorder::new(0)),
            Err(BusError::Overlap { space: "MMIO", .. })
        ));
        assert!(matches!(
            bus.add_mmio(0x1FF0, 0x20, Recorder::new(0)),
            Err(BusError::Overlap { space: "MMIO", .. })
        ));
    }

    #[test]
    fn invalid_ranges_are_rejected() {
        let mut bus = Bus::new();
        assert_eq!(
            bus.add_pio(0x10, 0, Recorder::new(0)).unwrap_err(),
            BusError::EmptyRange { space: "PIO", start: 0x10 }
        );
        assert_eq!(
            bus.add_mmio(0x10, 0, Recorder::new(0)).unwrap_err(),
            BusError::EmptyRange { space: "MMIO", start: 0x10 }
        );
        // Past the 16-bit port space.
        assert!(matches!(
            bus.add_pio(0xFFF0, 0x20, Recorder::new(0)),
            Err(BusError::OutOfRange { space: "PIO", .. })
        ));
        // Wraps the 64-bit address space.
        assert!(matches!(
            bus.add_mmio(u64::MAX - 1, 4, Recorder::new(0)),
            Err(BusError::OutOfRange { space: "MMIO", .. })
        ));
        // The last port is still valid.
        bus.add_pio(0xFFFF, 1, Recorder::new(0)).unwrap();
    }

    #[test]
    fn unmapped_reads_return_ff_and_writes_are_dropped() {
        let mut bus = Bus::new();
        let dev = Recorder::new(0);
        bus.add_pio(0x100, 1, dev.clone()).unwrap();

        let mut buf = [0u8; 4];
        bus.pio_read(0x50, &mut buf);
        assert_eq!(buf, [0xFF; 4]);

        bus.pio_write(0x50, &[1, 2, 3]);
        assert!(dev.events().is_empty());

        let mut mbuf = [0u8; 8];
        bus.mmio_read(0xDEAD_0000, &mut mbuf);
        assert_eq!(mbuf, [0xFF; 8]);
        bus.mmio_write(0xDEAD_0000, &[1]);
    }

    #[test]
    fn multi_byte_access_is_split_across_ranges_and_gaps() {
        let mut bus = Bus::new();
        let a = Recorder::new(0x11);
        let b = Recorder::new(0x22);
        bus.add_pio(0x100, 2, a.clone()).unwrap();
        bus.add_pio(0x102, 2, b.clone()).unwrap();

        // 6-byte read: 2 bytes from A, 2 from B, 2 unmapped.
        let mut buf = [0u8; 6];
        bus.pio_read(0x100, &mut buf);
        assert_eq!(buf, [0x11, 0x11, 0x22, 0x22, 0xFF, 0xFF]);
        assert_eq!(a.events(), vec![("read", 0, vec![0, 0])]);
        assert_eq!(b.events(), vec![("read", 0, vec![0, 0])]);
    }

    #[test]
    fn multi_byte_write_is_split_with_correct_offsets() {
        let mut bus = Bus::new();
        let a = Recorder::new(0);
        let b = Recorder::new(0);
        bus.add_pio(0x100, 2, a.clone()).unwrap();
        bus.add_pio(0x102, 2, b.clone()).unwrap();

        // 4-byte write starting at 0x101: 0x101 -> A[1]; 0x102, 0x103 -> B[0..2];
        // 0x104 is unmapped and dropped.
        bus.pio_write(0x101, &[0xA1, 0xB2, 0xC3, 0xD4]);

        assert_eq!(a.events(), vec![("write", 1, vec![0xA1])]);
        assert_eq!(b.events(), vec![("write", 0, vec![0xB2, 0xC3])]);
    }

    #[test]
    fn access_within_one_range_is_a_single_call() {
        let mut bus = Bus::new();
        let dev = Recorder::new(0x7F);
        bus.add_mmio(0x4000, 0x100, dev.clone()).unwrap();

        let mut buf = [0u8; 8];
        bus.mmio_read(0x4010, &mut buf);
        assert_eq!(dev.events(), vec![("read", 0x10, vec![0; 8])]);
        assert_eq!(buf, [0x7F; 8]);
    }

    #[test]
    fn access_at_top_of_address_space_does_not_overflow() {
        let bus = Bus::new();
        let mut buf = [0u8; 8];
        bus.mmio_read(u64::MAX - 3, &mut buf);
        assert_eq!(buf, [0xFF; 8]);
    }
}
