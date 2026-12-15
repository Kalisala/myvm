//! Port-I/O and MMIO dispatch.
//!
//! Each space keeps its ranges in an immutable `Vec` sorted by start address,
//! published through an [`ArcSwap`]. Dispatch takes a snapshot with a lock-free
//! load, binary-searches it and calls the device: no allocation, no mutex on
//! the hot path.
//!
//! Changes (add, remove, move) are copy-on-write: the writer copies the table,
//! edits the copy and publishes it with one store. An access therefore sees
//! the table from before a change or the table from after it, never a partial
//! one. Writers are serialized by a mutex. Changes are rare (BAR and chipset
//! base registers), so the copy costs nothing that matters.
//!
//! Devices are `Arc`s shared by every vCPU thread. A range that is removed or
//! moved away from is dropped from the table; accesses already in flight keep
//! their snapshot, and so keep the device alive, until they return.

use std::sync::{Arc, Mutex, PoisonError};

use arc_swap::ArcSwap;
use hv::{Gpa, IoHandler};

use crate::{MmioDevice, PioDevice};

/// Size of the x86 port-I/O space.
const PIO_LIMIT: u64 = 0x1_0000;

/// Why a device range could not be registered, moved or removed.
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
    #[error("no {space} range starts at {start:#x}")]
    NotMapped { space: &'static str, start: u64 },
}

/// One registered range, half-open: `start..end`.
struct Entry<D: ?Sized> {
    start: u64,
    end: u64,
    device: Arc<D>,
}

// Manual impl: `#[derive(Clone)]` would require `D: Clone`.
impl<D: ?Sized> Clone for Entry<D> {
    fn clone(&self) -> Self {
        Self { start: self.start, end: self.end, device: Arc::clone(&self.device) }
    }
}

/// Port-I/O and MMIO dispatch table. Register devices with [`Bus::add_pio`]
/// and [`Bus::add_mmio`], then share the bus with the vCPUs as an
/// [`IoHandler`].
///
/// All methods take `&self`, so ranges can be added, removed and moved while
/// vCPUs are running. Share the bus with an `Arc<Bus>` for that.
///
/// Accesses that touch unmapped bytes are split: mapped bytes go to their
/// device, unmapped reads fill with `0xFF` and unmapped writes are dropped.
pub struct Bus {
    pio: ArcSwap<Vec<Entry<dyn PioDevice>>>,
    mmio: ArcSwap<Vec<Entry<dyn MmioDevice>>>,
    /// Serializes writers. Readers never take it.
    writers: Mutex<()>,
}

impl Default for Bus {
    fn default() -> Self {
        Self::new()
    }
}

impl Bus {
    pub fn new() -> Self {
        Self {
            pio: ArcSwap::from_pointee(Vec::new()),
            mmio: ArcSwap::from_pointee(Vec::new()),
            writers: Mutex::new(()),
        }
    }

    /// Register `device` for ports `base..base + len`. `len` must be non-zero.
    pub fn add_pio(&self, base: u16, len: u16, device: Arc<dyn PioDevice>) -> Result<(), BusError> {
        update(&self.pio, &self.writers, |t| insert(t, "PIO", base.into(), len.into(), PIO_LIMIT, device))
    }

    /// Register `device` for guest physical addresses `base..base + len`.
    /// `len` must be non-zero.
    pub fn add_mmio(&self, base: Gpa, len: u64, device: Arc<dyn MmioDevice>) -> Result<(), BusError> {
        update(&self.mmio, &self.writers, |t| insert(t, "MMIO", base, len, u64::MAX, device))
    }

    /// Unregister the port range that starts at `base` and return its device.
    pub fn remove_pio(&self, base: u16) -> Result<Arc<dyn PioDevice>, BusError> {
        update(&self.pio, &self.writers, |t| remove(t, "PIO", base.into()))
    }

    /// Unregister the MMIO range that starts at `base` and return its device.
    pub fn remove_mmio(&self, base: Gpa) -> Result<Arc<dyn MmioDevice>, BusError> {
        update(&self.mmio, &self.writers, |t| remove(t, "MMIO", base))
    }

    /// Unregister every port and MMIO range. Accesses already in flight keep
    /// their snapshot. Used when a machine is torn down: the devices hold an
    /// `Arc<Bus>` of their own, so the table would otherwise keep them alive.
    pub fn clear(&self) {
        update(&self.pio, &self.writers, |t| {
            t.clear();
            Ok(())
        })
        .ok();
        update(&self.mmio, &self.writers, |t| {
            t.clear();
            Ok(())
        })
        .ok();
    }

    /// Atomically move the port range at `from` to `to`, with length `len`
    /// (normally the length it already had). The device stays the same.
    ///
    /// Either the whole move happens or none of it does: if the new range
    /// overlaps another range, the old range stays where it was.
    pub fn move_pio(&self, from: u16, to: u16, len: u16) -> Result<(), BusError> {
        update(&self.pio, &self.writers, |t| {
            relocate(t, "PIO", from.into(), to.into(), len.into(), PIO_LIMIT)
        })
    }

    /// Atomically move the MMIO range at `from` to `to`, with length `len`.
    /// Same rules as [`Bus::move_pio`]. A changed `len` lets the range grow or
    /// shrink, as PCIEXBAR does when the guest changes the ECAM size.
    pub fn move_mmio(&self, from: Gpa, to: Gpa, len: u64) -> Result<(), BusError> {
        update(&self.mmio, &self.writers, |t| relocate(t, "MMIO", from, to, len, u64::MAX))
    }
}

impl IoHandler for Bus {
    fn pio_read(&self, port: u16, data: &mut [u8]) {
        let table = self.pio.load();
        let entries: &[Entry<dyn PioDevice>] = &table;
        read_range(entries, "PIO", port.into(), data, |dev, off, buf| dev.read(off, buf));
    }

    fn pio_write(&self, port: u16, data: &[u8]) {
        let table = self.pio.load();
        let entries: &[Entry<dyn PioDevice>] = &table;
        write_range(entries, "PIO", port.into(), data, |dev, off, buf| dev.write(off, buf));
    }

    fn mmio_read(&self, gpa: Gpa, data: &mut [u8]) {
        let table = self.mmio.load();
        let entries: &[Entry<dyn MmioDevice>] = &table;
        read_range(entries, "MMIO", gpa, data, |dev, off, buf| dev.read(off, buf));
    }

    fn mmio_write(&self, gpa: Gpa, data: &[u8]) {
        let table = self.mmio.load();
        let entries: &[Entry<dyn MmioDevice>] = &table;
        write_range(entries, "MMIO", gpa, data, |dev, off, buf| dev.write(off, buf));
    }
}

/// Copy `table`, apply `op` to the copy and publish the copy if `op` succeeds.
/// On error the published table is untouched.
fn update<D: ?Sized, T>(
    table: &ArcSwap<Vec<Entry<D>>>,
    writers: &Mutex<()>,
    op: impl FnOnce(&mut Vec<Entry<D>>) -> Result<T, BusError>,
) -> Result<T, BusError> {
    // The lock guards no data of its own, so a panic in an earlier writer
    // leaves nothing half-done: the published table is only ever replaced whole.
    let _writer = writers.lock().unwrap_or_else(PoisonError::into_inner);
    let mut next = table.load().to_vec();
    let out = op(&mut next)?;
    table.store(Arc::new(next));
    Ok(out)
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

/// Index of the entry that starts exactly at `start`.
fn position<D: ?Sized>(entries: &[Entry<D>], space: &'static str, start: u64) -> Result<usize, BusError> {
    entries
        .binary_search_by_key(&start, |e| e.start)
        .map_err(|_| BusError::NotMapped { space, start })
}

fn remove<D: ?Sized>(
    entries: &mut Vec<Entry<D>>,
    space: &'static str,
    start: u64,
) -> Result<Arc<D>, BusError> {
    let i = position(entries, space, start)?;
    Ok(entries.remove(i).device)
}

/// Remove the range at `from` and insert its device at `to`. The caller
/// discards `entries` when this fails, which is what makes the move atomic.
fn relocate<D: ?Sized>(
    entries: &mut Vec<Entry<D>>,
    space: &'static str,
    from: u64,
    to: u64,
    len: u64,
    limit: u64,
) -> Result<(), BusError> {
    let device = remove(entries, space, from)?;
    insert(entries, space, to, len, limit, device)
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
    use std::sync::atomic::{AtomicBool, Ordering};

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

    #[test]
    fn clear_unmaps_everything_and_releases_the_devices() {
        let bus = Bus::new();
        let pio = Recorder::new(0x11);
        let mmio = Recorder::new(0x22);
        bus.add_pio(0x100, 4, pio.clone()).unwrap();
        bus.add_mmio(0x1000, 8, mmio.clone()).unwrap();
        assert_eq!(Arc::strong_count(&pio), 2);

        bus.clear();

        assert_eq!(Arc::strong_count(&pio), 1, "the bus no longer holds the device");
        assert_eq!(Arc::strong_count(&mmio), 1);
        let mut buf = [0u8; 2];
        bus.pio_read(0x100, &mut buf);
        assert_eq!(buf, [0xFF, 0xFF], "unmapped after clear");
        bus.mmio_read(0x1000, &mut buf);
        assert_eq!(buf, [0xFF, 0xFF]);
        assert!(pio.events().is_empty());
        // The ranges can be registered again afterwards.
        bus.add_pio(0x100, 4, pio.clone()).unwrap();
    }

    /// Answers every read with `fill` and keeps no log, so it can be hammered
    /// from many threads without growing memory.
    struct Fill(u8);

    impl MmioDevice for Fill {
        fn read(&self, _offset: u64, data: &mut [u8]) {
            data.fill(self.0);
        }
        fn write(&self, _offset: u64, _data: &[u8]) {}
    }

    fn assert_sync<T: Sync + Send>() {}

    #[test]
    fn bus_is_shareable_with_vcpu_threads() {
        assert_sync::<Bus>();
    }

    #[test]
    fn pio_dispatch_uses_offsets_relative_to_base() {
        let bus = Bus::new();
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
        let bus = Bus::new();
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
        let bus = Bus::new();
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
        let bus = Bus::new();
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
        let bus = Bus::new();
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
        let bus = Bus::new();
        bus.add_pio(0x100, 0x10, Recorder::new(0)).unwrap();
        bus.add_pio(0x110, 0x10, Recorder::new(0)).unwrap();
        bus.add_pio(0x0F0, 0x10, Recorder::new(0)).unwrap();
    }

    #[test]
    fn overlapping_mmio_ranges_are_rejected() {
        let bus = Bus::new();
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
        let bus = Bus::new();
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
        let bus = Bus::new();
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
        let bus = Bus::new();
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
        let bus = Bus::new();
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
        let bus = Bus::new();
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

    #[test]
    fn removed_range_is_unmapped_and_its_device_is_returned() {
        let bus = Bus::new();
        let dev = Recorder::new(0x33);
        bus.add_mmio(0x8000, 0x10, dev.clone()).unwrap();

        let back = bus.remove_mmio(0x8000).unwrap();
        // The returned Arc is the device we registered.
        assert!(std::ptr::addr_eq(Arc::as_ptr(&back), Arc::as_ptr(&(dev.clone() as Arc<dyn MmioDevice>))));

        let mut buf = [0u8; 2];
        bus.mmio_read(0x8000, &mut buf);
        assert_eq!(buf, [0xFF; 2]);
        // The range is free again.
        bus.add_mmio(0x8000, 0x10, Recorder::new(0)).unwrap();
    }

    #[test]
    fn remove_of_unregistered_start_is_an_error() {
        let bus = Bus::new();
        bus.add_pio(0x100, 0x10, Recorder::new(0)).unwrap();
        // Inside a range, not its start.
        assert_eq!(
            bus.remove_pio(0x104).err().unwrap(),
            BusError::NotMapped { space: "PIO", start: 0x104 }
        );
        assert!(bus.remove_pio(0x100).is_ok());
        assert_eq!(
            bus.remove_pio(0x100).err().unwrap(),
            BusError::NotMapped { space: "PIO", start: 0x100 }
        );
    }

    #[test]
    fn move_relocates_the_device_and_frees_the_old_range() {
        let bus = Bus::new();
        let dev = Recorder::new(0x6C);
        bus.add_pio(0x600, 0x80, dev.clone()).unwrap();

        bus.move_pio(0x600, 0x700, 0x80).unwrap();

        let mut buf = [0u8; 1];
        bus.pio_read(0x604, &mut buf);
        assert_eq!(buf, [0xFF]); // old location is gone
        bus.pio_read(0x704, &mut buf);
        assert_eq!(buf, [0x6C]);
        assert_eq!(dev.events(), vec![("read", 4, vec![0])]);
    }

    #[test]
    fn move_can_change_the_length() {
        let bus = Bus::new();
        bus.add_mmio(0x1000, 0x1000, Arc::new(Fill(0x11))).unwrap();
        bus.move_mmio(0x1000, 0x1000, 0x100).unwrap();

        let mut buf = [0u8; 1];
        bus.mmio_read(0x10FF, &mut buf);
        assert_eq!(buf, [0x11]);
        bus.mmio_read(0x1100, &mut buf);
        assert_eq!(buf, [0xFF]);
    }

    #[test]
    fn move_onto_an_occupied_range_fails_and_changes_nothing() {
        let bus = Bus::new();
        bus.add_mmio(0x1000, 0x100, Arc::new(Fill(0xAA))).unwrap();
        bus.add_mmio(0x2000, 0x100, Arc::new(Fill(0xBB))).unwrap();

        let err = bus.move_mmio(0x1000, 0x2080, 0x100).unwrap_err();
        assert!(matches!(err, BusError::Overlap { space: "MMIO", .. }));

        // The first range is still where it was, and still served.
        let mut buf = [0u8; 1];
        bus.mmio_read(0x1000, &mut buf);
        assert_eq!(buf, [0xAA]);
        bus.mmio_read(0x2000, &mut buf);
        assert_eq!(buf, [0xBB]);
    }

    #[test]
    fn move_of_unregistered_start_is_an_error() {
        let bus = Bus::new();
        assert_eq!(
            bus.move_pio(0x100, 0x200, 4).unwrap_err(),
            BusError::NotMapped { space: "PIO", start: 0x100 }
        );
    }

    #[test]
    fn move_to_the_same_place_is_a_no_op() {
        let bus = Bus::new();
        bus.add_mmio(0x3000, 0x10, Arc::new(Fill(0x5E))).unwrap();
        bus.move_mmio(0x3000, 0x3000, 0x10).unwrap();
        let mut buf = [0u8; 1];
        bus.mmio_read(0x3000, &mut buf);
        assert_eq!(buf, [0x5E]);
    }

    #[test]
    fn dispatch_sees_a_range_as_soon_as_add_returns() {
        let bus = Bus::new();
        let mut buf = [0u8; 1];
        bus.pio_read(0x80, &mut buf);
        assert_eq!(buf, [0xFF]);
        bus.add_pio(0x80, 1, Arc::new(Recorder { fill: 0x42, log: Mutex::new(Vec::new()) })).unwrap();
        bus.pio_read(0x80, &mut buf);
        assert_eq!(buf, [0x42]);
    }

    #[test]
    fn concurrent_dispatch_while_moving_a_range_is_consistent() {
        // A device is moved back and forth between two addresses while reader
        // threads hammer both. Every access must be served by the device (0x5A)
        // or be unmapped (0xFF); anything else means torn or stale state.
        const A: Gpa = 0x1000;
        const B: Gpa = 0x9000;
        const LEN: u64 = 0x100;
        const ROUNDS: usize = 20_000;

        let bus = Bus::new();
        bus.add_mmio(A, LEN, Arc::new(Fill(0x5A))).unwrap();
        let stop = AtomicBool::new(false);

        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    let mut buf = [0u8; 4];
                    while !stop.load(Ordering::Relaxed) {
                        for addr in [A + 0x10, B + 0x10] {
                            bus.mmio_read(addr, &mut buf);
                            assert!(buf == [0x5A; 4] || buf == [0xFF; 4], "torn read {buf:?}");
                        }
                    }
                });
            }
            s.spawn(|| {
                for i in 0..ROUNDS {
                    let (from, to) = if i % 2 == 0 { (A, B) } else { (B, A) };
                    bus.move_mmio(from, to, LEN).unwrap();
                }
                stop.store(true, Ordering::Relaxed);
            });
        });

        // An even number of moves leaves the device back at A.
        assert_eq!(ROUNDS % 2, 0);
        let mut buf = [0u8; 1];
        bus.mmio_read(A, &mut buf);
        assert_eq!(buf, [0x5A]);
        bus.mmio_read(B, &mut buf);
        assert_eq!(buf, [0xFF]);
    }

    #[test]
    fn concurrent_writers_do_not_lose_updates() {
        // Each thread owns a disjoint slice of the port space and adds and
        // removes ranges there while another thread dispatches. Writers are
        // serialized, so every registration must be visible at the end.
        let bus = Bus::new();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut buf = [0u8; 1];
                while !stop.load(Ordering::Relaxed) {
                    bus.pio_read(0x10, &mut buf);
                }
            });
            for t in 0..4u16 {
                let bus = &bus;
                s.spawn(move || {
                    let base = 0x1000 + t * 0x100;
                    for _ in 0..500 {
                        bus.add_pio(base, 0x10, Recorder::new(0)).unwrap();
                        bus.remove_pio(base).unwrap();
                    }
                    bus.add_pio(base, 0x10, Recorder::new(t as u8)).unwrap();
                });
            }
            // Let the writers finish, then stop the reader.
            std::thread::sleep(std::time::Duration::from_millis(200));
            stop.store(true, Ordering::Relaxed);
        });

        let mut buf = [0u8; 1];
        for t in 0..4u16 {
            bus.pio_read(0x1000 + t * 0x100, &mut buf);
            assert_eq!(buf, [t as u8]);
        }
    }
}
