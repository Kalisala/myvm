use hv::Gpa;
#[cfg(not(windows))]
use memmap2::MmapMut;

use crate::{Error, Result};

/// Guest pages are 4 KiB.
pub const PAGE_SIZE: u64 = 4096;

/// Options for [`GuestMemory::allocate`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocOptions {
    /// Try 2 MiB (large) pages for regions whose size is a multiple of the
    /// platform's large-page size. Falls back to normal pages silently when
    /// the platform refuses (no `SeLockMemoryPrivilege`, fragmented memory, ...).
    pub large_pages: bool,
}

/// One guest RAM region as allocated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionInfo {
    pub gpa: Gpa,
    /// Length in bytes, a multiple of [`PAGE_SIZE`].
    pub len: u64,
    /// Whether the host memory is backed by large pages.
    pub large_pages: bool,
}

/// Guest RAM: one or more page-aligned host allocations, each mapped into the
/// VM at its own GPA by [`crate::Machine::new`] or the PC assembly.
///
/// Reads and writes are bounds-checked and return errors instead of panicking.
/// An access must lie entirely inside one region. Guest RAM is also written by
/// the vCPUs while they run, so host-side reads are only meaningful while no
/// vCPU is running. [`crate::Machine::run_until_halt`] takes `&self`, so
/// `memory_mut` (and thus `write` and `load`) cannot be called while a run is in
/// progress.
pub struct GuestMemory {
    /// Sorted by GPA, non-overlapping.
    regions: Vec<Region>,
}

struct Region {
    gpa: Gpa,
    block: HostBlock,
}

impl GuestMemory {
    /// Allocate `size` bytes of zeroed RAM at GPA 0, rounded up to a whole page.
    pub fn new(size: u64) -> Result<Self> {
        Self::allocate(&[(0, size)], AllocOptions::default())
    }

    /// Allocate zeroed, pre-faulted RAM for each `(gpa, len)` region. Lengths are
    /// rounded up to whole pages. Regions must not overlap.
    pub fn allocate(regions: &[(Gpa, u64)], opts: AllocOptions) -> Result<Self> {
        if regions.is_empty() {
            return Err(Error::InvalidConfig("guest memory needs at least one region".into()));
        }
        let mut sorted = Vec::with_capacity(regions.len());
        for &(gpa, size) in regions {
            if size == 0 {
                return Err(Error::InvalidConfig("guest memory size must be non-zero".into()));
            }
            if !gpa.is_multiple_of(PAGE_SIZE) {
                return Err(Error::InvalidConfig(format!("guest memory at {gpa:#x} is not page-aligned")));
            }
            let len = size
                .checked_next_multiple_of(PAGE_SIZE)
                .ok_or_else(|| Error::InvalidConfig(format!("guest memory size {size:#x} is too large")))?;
            let len = usize::try_from(len)
                .map_err(|_| Error::InvalidConfig(format!("guest memory size {size:#x} is too large")))?;
            sorted.push((gpa, len));
        }
        sorted.sort_by_key(|&(gpa, _)| gpa);
        for pair in sorted.windows(2) {
            let (base, len) = pair[0];
            if base + len as u64 > pair[1].0 {
                return Err(Error::InvalidConfig(format!(
                    "guest memory region at {:#x} overlaps the one at {:#x}",
                    base, pair[1].0
                )));
            }
        }

        let mut out = Vec::with_capacity(sorted.len());
        for (gpa, len) in sorted {
            let block = HostBlock::alloc(len, opts.large_pages)?;
            out.push(Region { gpa, block });
        }
        Ok(Self { regions: out })
    }

    /// The allocated regions, in GPA order.
    pub fn regions(&self) -> impl Iterator<Item = RegionInfo> + '_ {
        self.regions.iter().map(|r| RegionInfo {
            gpa: r.gpa,
            len: r.block.len as u64,
            large_pages: r.block.large_pages,
        })
    }

    /// Total RAM size in bytes across all regions.
    pub fn len(&self) -> u64 {
        self.regions.iter().map(|r| r.block.len as u64).sum()
    }

    /// Always `false`: a `GuestMemory` is never empty.
    pub fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }

    /// Host base address of every region as `(gpa, len, host pointer)`, for
    /// registering with the hypervisor. Valid while `self` lives.
    pub(crate) fn host_regions(&self) -> impl Iterator<Item = (Gpa, u64, *mut u8)> + '_ {
        self.regions.iter().map(|r| (r.gpa, r.block.len as u64, r.block.ptr))
    }

    /// The region holding `len` bytes at `gpa`, and the byte offset of `gpa` in it.
    /// `None` if the range is not entirely inside one region. A zero-length range
    /// at the end of a region is inside it.
    fn locate(&self, gpa: Gpa, len: usize) -> Option<(&HostBlock, usize)> {
        let region = self.regions.iter().rev().find(|r| r.gpa <= gpa)?;
        let offset = gpa - region.gpa;
        let end = offset.checked_add(len as u64)?;
        if end > region.block.len as u64 {
            return None;
        }
        // `offset < block.len`, which is a usize, or the range would have failed above.
        Some((&region.block, usize::try_from(offset).ok()?))
    }

    fn check(&self, gpa: Gpa, len: usize) -> Result<(&HostBlock, usize)> {
        self.locate(gpa, len)
            .ok_or(Error::OutOfRange { gpa, len: len as u64, ram: self.len() })
    }

    /// Copy `buf.len()` bytes of guest RAM at `gpa` into `buf`.
    pub fn read(&self, gpa: Gpa, buf: &mut [u8]) -> Result<()> {
        let (block, off) = self.check(gpa, buf.len())?;
        buf.copy_from_slice(&block.bytes()[off..off + buf.len()]);
        Ok(())
    }

    /// Copy `data` into guest RAM at `gpa`.
    pub fn write(&mut self, gpa: Gpa, data: &[u8]) -> Result<()> {
        let (block, off) = self.check(gpa, data.len())?;
        let ptr = block.ptr;
        // SAFETY: `locate` checked that `off..off + data.len()` lies inside the block,
        // and `&mut self` means no vCPU or other borrow of the RAM exists.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.add(off), data.len()) };
        Ok(())
    }

    /// Copy a boot image or program into RAM. Same as [`GuestMemory::write`],
    /// named for the common before-boot use.
    pub fn load(&mut self, gpa: Gpa, image: &[u8]) -> Result<()> {
        self.write(gpa, image)
    }

    /// Bounds-checked raw pointer for the DMA path (`&self`, see `guest_ram_impl.rs`).
    pub(crate) fn raw_span(&self, gpa: Gpa, len: usize) -> Option<*mut u8> {
        let (block, off) = self.locate(gpa, len)?;
        // SAFETY: `off` is inside the block (checked by `locate`), so the add stays in the allocation.
        Some(unsafe { block.ptr.add(off) })
    }
}

/// One host allocation backing a region. The pointer stays valid until the block
/// is dropped; the allocation never moves.
struct HostBlock {
    ptr: *mut u8,
    len: usize,
    large_pages: bool,
    _backing: Backing,
}

enum Backing {
    /// Kept only to own the mapping; dropping it unmaps.
    #[cfg(not(windows))]
    Mmap(MmapMut),
    /// Released with `VirtualFree` on drop.
    #[cfg(windows)]
    Virtual,
}

impl HostBlock {
    /// Allocate `len` bytes (a multiple of the page size), zeroed and touched so
    /// every page is resident before the guest or the hypervisor uses it.
    fn alloc(len: usize, large_pages: bool) -> Result<Self> {
        let block = os::alloc(len, large_pages)?;
        prefault(block.ptr, block.len);
        Ok(block)
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: `ptr` is valid for `len` bytes for as long as `self` lives, and the
        // caller follows the `GuestMemory` rules about host reads during guest runs.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

/// Write one byte per page. The memory is already zero, so the contents do not
/// change; the writes make the OS back every page now, not on first guest access.
fn prefault(ptr: *mut u8, len: usize) {
    for off in (0..len).step_by(PAGE_SIZE as usize) {
        // SAFETY: `off < len`, and `ptr..ptr+len` is the freshly allocated block.
        unsafe { ptr.add(off).write_volatile(0) };
    }
}

#[cfg(not(windows))]
mod os {
    use super::{Backing, HostBlock, Result};
    use memmap2::MmapMut;

    pub(super) fn alloc(len: usize, _large_pages: bool) -> Result<HostBlock> {
        let mut map = MmapMut::map_anon(len)?;
        let ptr = map.as_mut_ptr();
        Ok(HostBlock { ptr, len, large_pages: false, _backing: Backing::Mmap(map) })
    }
}

#[cfg(windows)]
mod os {
    use std::ffi::c_void;
    use std::io;
    use std::sync::OnceLock;

    use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Memory::{
        GetLargePageMinimum, MEM_COMMIT, MEM_LARGE_PAGES, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
        VirtualAlloc, VirtualFree,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::w;

    use super::{Backing, HostBlock, Result};

    /// Allocate with large pages when the platform allows it, else normal pages.
    pub(super) fn alloc(len: usize, large_pages: bool) -> Result<HostBlock> {
        if large_pages {
            if let Some(block) = try_large(len) {
                return Ok(block);
            }
            log::debug!("large pages unavailable for {len:#x} bytes; using normal pages");
        }
        // SAFETY: a null address asks the system to pick the placement; the size is checked by it.
        let ptr = unsafe { VirtualAlloc(None, len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        if ptr.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        Ok(HostBlock {
            ptr: ptr.cast(),
            len,
            large_pages: false,
            _backing: Backing::Virtual,
        })
    }

    /// A large-page block of `len` bytes, or `None` if it cannot be had (the length is
    /// not a multiple of the large-page size, the privilege is missing, or the
    /// allocation fails).
    fn try_large(len: usize) -> Option<HostBlock> {
        // SAFETY: plain query with no arguments.
        let min = unsafe { GetLargePageMinimum() };
        if min == 0 || !len.is_multiple_of(min) || !lock_memory_privilege() {
            return None;
        }
        // SAFETY: as for the normal path. MEM_LARGE_PAGES requires MEM_RESERVE | MEM_COMMIT
        // and a multiple of the large-page size, both checked above.
        let ptr = unsafe {
            VirtualAlloc(None, len, MEM_RESERVE | MEM_COMMIT | MEM_LARGE_PAGES, PAGE_READWRITE)
        };
        if ptr.is_null() {
            return None;
        }
        Some(HostBlock {
            ptr: ptr.cast(),
            len,
            large_pages: true,
            _backing: Backing::Virtual,
        })
    }

    /// Enables `SeLockMemoryPrivilege` in this process's token, once. It is granted to
    /// the account only by policy ("Lock pages in memory"); without it, large-page
    /// allocation fails and the caller falls back.
    fn lock_memory_privilege() -> bool {
        static ENABLED: OnceLock<bool> = OnceLock::new();
        *ENABLED.get_or_init(enable_lock_memory_privilege)
    }

    fn enable_lock_memory_privilege() -> bool {
        // SAFETY: each call takes a valid out-pointer; the token handle is closed below.
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token)
                .is_err()
            {
                return false;
            }
            let enabled = adjust_privilege(token);
            let _ = CloseHandle(token);
            enabled
        }
    }

    /// # Safety
    /// `token` must be an open token handle with `TOKEN_ADJUST_PRIVILEGES`.
    unsafe fn adjust_privilege(token: HANDLE) -> bool {
        let mut luid = LUID::default();
        // SAFETY: `luid` is a valid out-pointer; a null system name means the local machine.
        if unsafe { LookupPrivilegeValueW(None, w!("SeLockMemoryPrivilege"), &mut luid) }.is_err() {
            return false;
        }
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
        };
        // SAFETY: `privileges` lives for the call and its size is implied by the type.
        if unsafe { AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None) }.is_err() {
            return false;
        }
        // AdjustTokenPrivileges succeeds even when the account lacks the privilege; then
        // it reports ERROR_NOT_ALL_ASSIGNED (1300) as the last error.
        io::Error::last_os_error().raw_os_error() == Some(0)
    }

    impl Drop for HostBlock {
        fn drop(&mut self) {
            // SAFETY: on Windows every block comes from VirtualAlloc (`Backing::Virtual`),
            // and it is released exactly once, here. A failed free leaks the block, which
            // cannot make memory unsafe.
            unsafe {
                let _ = VirtualFree(self.ptr as *mut c_void, 0, MEM_RELEASE);
            }
        }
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
        let mem = GuestMemory::new(PAGE_SIZE).unwrap();
        let (_, _, ptr) = mem.host_regions().next().unwrap();
        assert_eq!(ptr as usize % PAGE_SIZE as usize, 0);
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

    #[test]
    fn regions_are_separate_and_accesses_stay_inside_one() {
        let mut mem = GuestMemory::allocate(
            &[(0x1_0000_0000, PAGE_SIZE), (0, PAGE_SIZE * 2)],
            AllocOptions::default(),
        )
        .unwrap();
        assert_eq!(mem.len(), 3 * PAGE_SIZE);
        let gpas: Vec<Gpa> = mem.regions().map(|r| r.gpa).collect();
        assert_eq!(gpas, [0, 0x1_0000_0000], "regions are sorted by GPA");

        mem.load(PAGE_SIZE + 8, b"low").unwrap();
        mem.load(0x1_0000_0010, b"high").unwrap();
        let mut buf = [0u8; 4];
        mem.read(0x1_0000_0010, &mut buf).unwrap();
        assert_eq!(&buf, b"high");

        // The hole between the regions is not RAM, and no access may straddle the end of one.
        assert!(matches!(mem.read(PAGE_SIZE * 2 + 1, &mut [0u8; 1]), Err(Error::OutOfRange { .. })));
        assert!(matches!(mem.write(PAGE_SIZE * 2 - 2, &[0; 4]), Err(Error::OutOfRange { .. })));
        assert!(matches!(mem.write(0x1_0000_0000 - 2, &[0; 4]), Err(Error::OutOfRange { .. })));
        mem.read(0x1_0000_0000, &mut []).unwrap();
    }

    #[test]
    fn overlapping_or_unaligned_regions_are_rejected() {
        let opts = AllocOptions::default();
        assert!(matches!(
            GuestMemory::allocate(&[(0, PAGE_SIZE * 2), (PAGE_SIZE, PAGE_SIZE)], opts),
            Err(Error::InvalidConfig(_))
        ));
        assert!(matches!(GuestMemory::allocate(&[(0x10, PAGE_SIZE)], opts), Err(Error::InvalidConfig(_))));
        assert!(matches!(GuestMemory::allocate(&[], opts), Err(Error::InvalidConfig(_))));
    }

    #[test]
    fn large_page_request_always_yields_usable_memory() {
        // Whether the platform grants large pages depends on the account's privileges; either way
        // the block must be zeroed and usable.
        let mut mem =
            GuestMemory::allocate(&[(0, 4 << 20)], AllocOptions { large_pages: true }).unwrap();
        let mut buf = [0xAAu8; 8];
        mem.read((4 << 20) - 8, &mut buf).unwrap();
        assert_eq!(buf, [0; 8]);
        mem.write(0x1000, &[7]).unwrap();
    }
}
