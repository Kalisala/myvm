use hv::Gpa;
use memmap2::MmapMut;

use crate::{Error, Result};

/// Guest pages are 4 KiB.
pub const PAGE_SIZE: u64 = 4096;

/// Guest RAM: one page-aligned anonymous host mapping, mapped into the VM at
/// GPA 0 by [`crate::Machine::new`].
///
/// Reads and writes are bounds-checked and return errors instead of panicking.
/// Guest RAM is also written by the vCPUs while they run, so host-side reads
/// are only meaningful while no vCPU is running. [`crate::Machine::run_until_halt`]
/// takes `&self`, so `memory_mut` (and thus `write` and `load`) cannot be
/// called while a run is in progress.
pub struct GuestMemory {
    map: MmapMut,
    /// Start of `map`, kept so that DMA can copy through a shared reference
    /// (see `guest_ram_impl.rs`). Valid while `map` is alive: the mapping never moves.
    base: *mut u8,
}

impl GuestMemory {
    /// Allocate `size` bytes of zeroed RAM, rounded up to a whole number of pages.
    pub fn new(size: u64) -> Result<Self> {
        if size == 0 {
            return Err(Error::InvalidConfig("guest memory size must be non-zero".into()));
        }
        let size = size
            .checked_next_multiple_of(PAGE_SIZE)
            .ok_or_else(|| Error::InvalidConfig(format!("guest memory size {size:#x} is too large")))?;
        let len = usize::try_from(size)
            .map_err(|_| Error::InvalidConfig(format!("guest memory size {size:#x} is too large")))?;
        let mut map = MmapMut::map_anon(len)?;
        let base = map.as_mut_ptr();
        Ok(Self { map, base })
    }

    /// Start of the RAM mapping, for the `&self` DMA path. Valid while `self` lives.
    pub(crate) fn base_ptr(&self) -> *mut u8 {
        self.base
    }

    /// RAM size in bytes (a multiple of [`PAGE_SIZE`]).
    pub fn len(&self) -> u64 {
        self.map.len() as u64
    }

    /// Always `false`: a `GuestMemory` is never empty.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Base of the host mapping, for registering with the hypervisor.
    pub(crate) fn host_ptr(&mut self) -> *mut u8 {
        self.map.as_mut_ptr()
    }

    /// Byte range for `len` bytes at `gpa`, or an error if it is not entirely in RAM.
    pub(crate) fn span(&self, gpa: Gpa, len: usize) -> Result<std::ops::Range<usize>> {
        let len64 = len as u64;
        let end = gpa
            .checked_add(len64)
            .filter(|&end| end <= self.len())
            .ok_or(Error::OutOfRange { gpa, len: len64, ram: self.len() })?;
        // `end <= self.len()` and `self.len()` came from a usize, so both casts are lossless.
        Ok(gpa as usize..end as usize)
    }

    /// Copy `buf.len()` bytes of guest RAM at `gpa` into `buf`.
    pub fn read(&self, gpa: Gpa, buf: &mut [u8]) -> Result<()> {
        let range = self.span(gpa, buf.len())?;
        buf.copy_from_slice(&self.map[range]);
        Ok(())
    }

    /// Copy `data` into guest RAM at `gpa`.
    pub fn write(&mut self, gpa: Gpa, data: &[u8]) -> Result<()> {
        let range = self.span(gpa, data.len())?;
        self.map[range].copy_from_slice(data);
        Ok(())
    }

    /// Copy a boot image or program into RAM. Same as [`GuestMemory::write`],
    /// named for the common before-boot use.
    pub fn load(&mut self, gpa: Gpa, image: &[u8]) -> Result<()> {
        self.write(gpa, image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_is_rounded_up_to_whole_pages() {
        assert_eq!(GuestMemory::new(1).unwrap().len(), PAGE_SIZE);
        assert_eq!(GuestMemory::new(PAGE_SIZE).unwrap().len(), PAGE_SIZE);
        assert_eq!(GuestMemory::new(PAGE_SIZE + 1).unwrap().len(), 2 * PAGE_SIZE);
    }

    #[test]
    fn zero_size_is_rejected() {
        assert!(matches!(GuestMemory::new(0), Err(Error::InvalidConfig(_))));
    }

    #[test]
    fn mapping_is_page_aligned() {
        let mut mem = GuestMemory::new(PAGE_SIZE).unwrap();
        assert_eq!(mem.host_ptr() as usize % PAGE_SIZE as usize, 0);
    }

    #[test]
    fn write_then_read_round_trips() {
        let mut mem = GuestMemory::new(1 << 20).unwrap();
        mem.load(0x1000, b"hello").unwrap();
        mem.write(0x1005, &[1, 2]).unwrap();

        let mut buf = [0u8; 7];
        mem.read(0x1000, &mut buf).unwrap();
        assert_eq!(&buf, b"hello\x01\x02");

        // RAM starts zeroed.
        let mut zero = [0xAAu8; 4];
        mem.read(0, &mut zero).unwrap();
        assert_eq!(zero, [0; 4]);
    }

    #[test]
    fn access_is_bounds_checked_at_the_end_of_ram() {
        let mut mem = GuestMemory::new(PAGE_SIZE).unwrap();
        let last = PAGE_SIZE - 4;

        // Exactly fits.
        mem.write(last, &[1, 2, 3, 4]).unwrap();
        let mut buf = [0u8; 4];
        mem.read(last, &mut buf).unwrap();
        assert_eq!(buf, [1, 2, 3, 4]);

        // One byte over, and a read starting past the end.
        assert!(matches!(mem.write(last, &[0; 5]), Err(Error::OutOfRange { .. })));
        assert!(matches!(mem.read(PAGE_SIZE, &mut [0u8; 1]), Err(Error::OutOfRange { .. })));
        assert!(matches!(mem.read(PAGE_SIZE - 1, &mut [0u8; 2]), Err(Error::OutOfRange { .. })));
    }

    #[test]
    fn access_near_u64_max_does_not_overflow() {
        let mut mem = GuestMemory::new(PAGE_SIZE).unwrap();
        assert!(matches!(mem.write(u64::MAX - 1, &[0; 8]), Err(Error::OutOfRange { .. })));
        assert!(matches!(mem.read(u64::MAX, &mut [0u8; 1]), Err(Error::OutOfRange { .. })));
    }

    #[test]
    fn empty_access_at_end_is_ok() {
        let mem = GuestMemory::new(PAGE_SIZE).unwrap();
        mem.read(PAGE_SIZE, &mut []).unwrap();
    }
}
