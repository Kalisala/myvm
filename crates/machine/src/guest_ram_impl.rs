//! [`devices::GuestRam`] for the machine's guest RAM. This is the DMA path
//! that fw_cfg uses today and the storage and display devices will use later.

use std::ptr;

use devices::GuestRam;

use crate::GuestMemory;

// SAFETY: `GuestMemory` owns its mapping, and `MmapMut` is `Send + Sync`. The
// extra field, `base`, is a pointer into that mapping and does not own it. It
// is dereferenced only while the `GuestMemory` is alive, and the mapping does
// not move. The `&self` methods below copy through `base` and create no Rust
// references into the RAM, so sharing across threads is no less sound than
// sharing the mapping itself.
unsafe impl Send for GuestMemory {}
// SAFETY: as for `Send` above.
unsafe impl Sync for GuestMemory {}

/// Copies go through the raw RAM pointer. The vCPUs write RAM while the guest
/// runs, so a device copy racing a guest write is a data race by design, as it is
/// on real hardware. Only the bounds check is exact.
impl GuestRam for GuestMemory {
    fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
        let Ok(range) = self.span(gpa, buf.len()) else {
            return false;
        };
        // SAFETY: `span` checked that `range` (of length `buf.len()`) lies inside the
        // mapping, which `self` keeps alive. `buf` is an exclusive borrow that
        // Rust code cannot have pointing into the RAM, so the ranges do not overlap.
        unsafe { ptr::copy_nonoverlapping(self.base_ptr().add(range.start), buf.as_mut_ptr(), buf.len()) };
        true
    }

    fn write(&self, gpa: u64, buf: &[u8]) -> bool {
        let Ok(range) = self.span(gpa, buf.len()) else {
            return false;
        };
        // SAFETY: as for `read`. The destination is the RAM range `span` checked, and
        // `buf` is a shared borrow that cannot point into the RAM mapping.
        unsafe { ptr::copy_nonoverlapping(buf.as_ptr(), self.base_ptr().add(range.start), buf.len()) };
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::PAGE_SIZE;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn guest_memory_is_send_and_sync() {
        assert_send_sync::<GuestMemory>();
        assert_send_sync::<Arc<dyn GuestRam>>();
    }

    // `GuestMemory` also has inherent `read`/`write` methods (`Result`-returning,
    // with `&mut self` for write). Tests call the trait methods by their full
    // path so that the bool-returning DMA path is what is exercised.

    #[test]
    fn dma_round_trip_through_the_trait_object() {
        let mem = GuestMemory::new(PAGE_SIZE * 2).unwrap();
        let ram: Arc<dyn GuestRam> = Arc::new(mem);
        assert!(ram.write(0x1000, b"dma!"));
        let mut buf = [0u8; 4];
        assert!(ram.read(0x1000, &mut buf));
        assert_eq!(&buf, b"dma!");
    }

    #[test]
    fn dma_and_machine_accessors_see_the_same_bytes() {
        let mut mem = GuestMemory::new(PAGE_SIZE).unwrap();
        assert!(<GuestMemory as GuestRam>::write(&mem, 0x20, &[1, 2, 3]));
        let mut buf = [0u8; 3];
        GuestMemory::read(&mem, 0x20, &mut buf).unwrap();
        assert_eq!(buf, [1, 2, 3]);
        GuestMemory::write(&mut mem, 0x21, &[9]).unwrap();
        assert!(<GuestMemory as GuestRam>::read(&mem, 0x20, &mut buf));
        assert_eq!(buf, [1, 9, 3]);
    }

    #[test]
    fn out_of_range_access_fails_and_transfers_nothing() {
        let mem = GuestMemory::new(PAGE_SIZE).unwrap();
        let last = PAGE_SIZE - 2;
        assert!(<GuestMemory as GuestRam>::write(&mem, last, &[7, 7]));
        assert!(!<GuestMemory as GuestRam>::write(&mem, last, &[1, 1, 1]), "one byte past the end");
        let mut buf = [0xAAu8; 3];
        assert!(!<GuestMemory as GuestRam>::read(&mem, last, &mut buf));
        assert_eq!(buf, [0xAA; 3], "a failed read leaves the buffer alone");
        let mut tail = [0u8; 2];
        assert!(<GuestMemory as GuestRam>::read(&mem, last, &mut tail));
        assert_eq!(tail, [7, 7], "a failed write does not partially land");
    }

    #[test]
    fn huge_gpa_is_rejected_without_overflow() {
        let mem = GuestMemory::new(PAGE_SIZE).unwrap();
        assert!(!<GuestMemory as GuestRam>::write(&mem, u64::MAX - 1, &[0; 8]));
        assert!(!<GuestMemory as GuestRam>::read(&mem, u64::MAX, &mut [0u8; 1]));
    }

    #[test]
    fn empty_access_at_the_end_succeeds() {
        let mem = GuestMemory::new(PAGE_SIZE).unwrap();
        assert!(<GuestMemory as GuestRam>::write(&mem, PAGE_SIZE, &[]));
        assert!(<GuestMemory as GuestRam>::read(&mem, PAGE_SIZE, &mut []));
    }
}
