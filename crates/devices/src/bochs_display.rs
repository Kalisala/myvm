//! QEMU-compatible `bochs-display` PCI adapter (`1234:1111`, class `03:80:00`).
//!
//! Matches QEMU `hw/display/bochs-display.c` and EDK2 `OvmfPkg/QemuVideoDxe`
//! (`QEMU_VIDEO_BOCHS_MMIO`):
//! - **BAR0** (16 MiB prefetchable 32-bit memory): plain RAM-backed linear
//!   framebuffer mapped directly into the hypervisor with `track_dirty = true`
//!   via [`GuestMemoryMapper`]. Guest pixel writes never trap to MMIO.
//! - **BAR2** (4 KiB MMIO):
//!   - `+0x000..+0x400`: EDID 1.4 blob (128 bytes zero-padded to 1024 bytes).
//!   - `+0x400..+0x420`: VGA register stub.
//!   - `+0x500..+0x520`: Bochs VBE DISPI 16-bit registers (`0x500 + 2 * index`).
//!   - `+0x600..+0x608`: QEMU extended registers (size `8`, endianness).

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use crate::edid::{EDID_LEN, generate_edid};
use crate::pci::{
    BarKind, BarSpec, COMMAND_MEMORY, ConfigSpace, Header, PciAddress, PciDevice, PciError,
    PciRoot, Region, Span, retarget,
};
use crate::{Bus, GuestMemoryMapper, MmioDevice};

pub const VENDOR_ID: u16 = 0x1234;
pub const DEVICE_ID: u16 = 0x1111;
pub const REVISION: u8 = 2;
/// Display Controller — Other (`QEMU_VIDEO_BOCHS_MMIO` in OVMF `QemuVideoDxe`).
pub const CLASS_CODE: u32 = 0x03_80_00;
pub const SUBSYSTEM_VENDOR_ID: u16 = 0x1AF4;
pub const SUBSYSTEM_ID: u16 = 0x1100;
/// Default PCI slot on bus 0 (`00:01.0`).
pub const DEFAULT_ADDRESS: PciAddress = PciAddress { bus: 0, device: 1, function: 0 };

/// Default VRAM size: 16 MiB (fits up to 1920x1080x32 with room to spare).
pub const DEFAULT_VRAM_SIZE: usize = 16 * 1024 * 1024;
/// BAR2 MMIO window size: 4 KiB.
pub const BAR2_SIZE: u64 = 0x1000;

const PAGE_SIZE: usize = 4096;
const BAR0_INDEX: usize = 0;
const BAR2_INDEX: usize = 2;
const BAR_REGION_END: usize = 0x28;

// BAR2 sub-regions.
const EDID_BASE: u64 = 0x000;
const EDID_END: u64 = 0x400;
const DISPI_BASE: u64 = 0x500;
const DISPI_END: u64 = 0x520;
const QEXT_BASE: u64 = 0x600;
const QEXT_END: u64 = 0x608;

// Bochs VBE DISPI register indices.
const VBE_DISPI_INDEX_ID: usize = 0;
const VBE_DISPI_INDEX_XRES: usize = 1;
const VBE_DISPI_INDEX_YRES: usize = 2;
const VBE_DISPI_INDEX_BPP: usize = 3;
const VBE_DISPI_INDEX_ENABLE: usize = 4;
const VBE_DISPI_INDEX_BANK: usize = 5;
const VBE_DISPI_INDEX_VIRT_WIDTH: usize = 6;
const VBE_DISPI_INDEX_VIRT_HEIGHT: usize = 7;
const VBE_DISPI_INDEX_X_OFFSET: usize = 8;
const VBE_DISPI_INDEX_Y_OFFSET: usize = 9;
const VBE_DISPI_INDEX_VIDEO_MEMORY_64K: usize = 10;

const VBE_DISPI_ID5: u16 = 0xB0C5;
const VBE_DISPI_ENABLED: u16 = 0x01;
const VBE_DISPI_GETCAPS: u16 = 0x02;
const VBE_DISPI_NOCLEAR: u16 = 0x80;

const MAX_XRES: u16 = 4096;
const MAX_YRES: u16 = 4096;
const MAX_BPP: u16 = 32;

const QEXT_SIZE: u32 = 8;
const QEXT_ENDIAN_LE: u32 = 0x1E1E_1E1E;
const QEXT_ENDIAN_BE: u32 = 0xBEBE_BEBE;

/// Active framebuffer scanout geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub bpp: u16,
    pub byte_offset: usize,
    pub big_endian: bool,
}

/// Framebuffer update yielded by [`BochsDisplay::poll_frame`].
pub enum DirtyUpdate<'a> {
    Disabled,
    Unchanged,
    Full {
        mode: DisplayMode,
        pixels: &'a [u8],
    },
    DirtyRows {
        mode: DisplayMode,
        rows: &'a [Range<u32>],
        pixels: &'a [u8],
    },
}

/// Page-aligned host allocation backing BAR0 VRAM.
struct VramBuffer {
    ptr: *mut u8,
    layout: Layout,
}

// SAFETY: `VramBuffer` uniquely owns its allocation and is only accessed behind
// `Core`'s mutex (and mapped into the guest by the hypervisor while pinned).
unsafe impl Send for VramBuffer {}
unsafe impl Sync for VramBuffer {}

impl VramBuffer {
    fn new(size: usize) -> Self {
        assert!(size >= PAGE_SIZE && size.is_multiple_of(PAGE_SIZE));
        let layout = Layout::from_size_align(size, PAGE_SIZE).expect("VRAM layout");
        // SAFETY: `size` is non-zero and page-aligned.
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "VRAM allocation of {size} bytes failed");
        Self { ptr, layout }
    }

    fn len(&self) -> usize {
        self.layout.size()
    }

    fn as_ptr(&self) -> *mut u8 {
        self.ptr
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` is valid for `self.len()` bytes for `&self`'s lifetime.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len()) }
    }

    fn zero(&self) {
        // SAFETY: `self.ptr` is valid for `self.len()` bytes; concurrent guest
        // writes to VRAM are benign data races just like hardware VRAM clears.
        unsafe { std::ptr::write_bytes(self.ptr, 0, self.len()) };
    }
}

impl Drop for VramBuffer {
    fn drop(&mut self) {
        // SAFETY: allocated with `self.layout` in `VramBuffer::new`.
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

struct Core {
    vram: Arc<VramBuffer>,
    mapper: Arc<dyn GuestMemoryMapper>,
    bar0_gpa: Option<u64>,
    edid: [u8; EDID_LEN],
    dispi: [u16; 11],
    big_endian: bool,
    full_refresh: bool,
    /// Scratch dirty-page bitmap reused across `poll_frame` calls.
    dirty_bitmap: Vec<u64>,
    /// Scratch merged scanline ranges reused across `poll_frame` calls.
    dirty_rows: Vec<Range<u32>>,
}

impl Core {
    fn new(vram_size: usize, mapper: Arc<dyn GuestMemoryMapper>, pref_w: u16, pref_h: u16) -> Self {
        let mut dispi = [0u16; 11];
        dispi[VBE_DISPI_INDEX_ID] = VBE_DISPI_ID5;
        dispi[VBE_DISPI_INDEX_VIDEO_MEMORY_64K] = (vram_size >> 16) as u16;
        let pages = vram_size / PAGE_SIZE;
        Self {
            vram: Arc::new(VramBuffer::new(vram_size)),
            mapper,
            bar0_gpa: None,
            edid: generate_edid(pref_w, pref_h),
            dispi,
            big_endian: false,
            full_refresh: true,
            dirty_bitmap: vec![0u64; pages.div_ceil(64)],
            dirty_rows: Vec::with_capacity(64),
        }
    }

    fn unmap_bar0(&mut self) {
        if let Some(gpa) = self.bar0_gpa.take()
            && let Err(e) = self.mapper.unmap_ram(gpa, self.vram.len() as u64)
        {
            log::warn!("bochs-display: unmap BAR0 at {gpa:#x} failed: {e}");
        }
    }

    fn retarget_bar0(&mut self, want_gpa: Option<u64>) {
        if self.bar0_gpa == want_gpa {
            return;
        }
        self.unmap_bar0();
        if let Some(gpa) = want_gpa {
            // SAFETY: `self.vram` stays pinned inside `Core` and `Drop for Core`
            // unmaps `bar0_gpa` before `self.vram` is freed.
            match unsafe {
                self.mapper.map_ram(gpa, self.vram.as_ptr(), self.vram.len() as u64, true)
            } {
                Ok(()) => {
                    self.bar0_gpa = Some(gpa);
                    self.full_refresh = true;
                }
                Err(e) => {
                    log::warn!("bochs-display: map BAR0 at {gpa:#x} failed: {e}");
                }
            }
        }
    }

    fn active_mode(&self) -> Option<DisplayMode> {
        if self.dispi[VBE_DISPI_INDEX_ENABLE] & VBE_DISPI_ENABLED == 0 {
            return None;
        }
        let width = u32::from(self.dispi[VBE_DISPI_INDEX_XRES]);
        let height = u32::from(self.dispi[VBE_DISPI_INDEX_YRES]);
        let bpp = self.dispi[VBE_DISPI_INDEX_BPP];
        if width == 0 || height == 0 || bpp != 32 {
            return None;
        }
        let bytes_per_pixel = u32::from(bpp / 8);
        let virt_width = u32::from(self.dispi[VBE_DISPI_INDEX_VIRT_WIDTH]).max(width);
        let stride_bytes = virt_width.checked_mul(bytes_per_pixel)?;
        let x_off = usize::from(self.dispi[VBE_DISPI_INDEX_X_OFFSET]);
        let y_off = usize::from(self.dispi[VBE_DISPI_INDEX_Y_OFFSET]);
        let byte_offset = y_off
            .checked_mul(stride_bytes as usize)?
            .checked_add(x_off.checked_mul(bytes_per_pixel as usize)?)?;
        let active_bytes = (height as usize).checked_mul(stride_bytes as usize)?;
        if byte_offset.checked_add(active_bytes)? > self.vram.len() {
            return None;
        }
        Some(DisplayMode {
            width,
            height,
            stride_bytes,
            bpp,
            byte_offset,
            big_endian: self.big_endian,
        })
    }

    fn read_dispi(&self, index: usize) -> u16 {
        let caps = self.dispi[VBE_DISPI_INDEX_ENABLE] & VBE_DISPI_GETCAPS != 0;
        match index {
            VBE_DISPI_INDEX_ID => VBE_DISPI_ID5,
            VBE_DISPI_INDEX_XRES if caps => MAX_XRES,
            VBE_DISPI_INDEX_YRES if caps => MAX_YRES,
            VBE_DISPI_INDEX_BPP if caps => MAX_BPP,
            VBE_DISPI_INDEX_VIDEO_MEMORY_64K => (self.vram.len() >> 16) as u16,
            i if i < self.dispi.len() => self.dispi[i],
            _ => 0,
        }
    }

    fn write_dispi(&mut self, index: usize, value: u16) {
        match index {
            VBE_DISPI_INDEX_ID => {
                // Accept handshake writes (`0xB0C0..=0xB0C5`), keep ID5 readable.
                let _ = value;
            }
            VBE_DISPI_INDEX_XRES => {
                let clamped = value.min(MAX_XRES);
                if self.dispi[index] != clamped {
                    self.dispi[index] = clamped;
                    self.full_refresh = true;
                }
            }
            VBE_DISPI_INDEX_YRES => {
                let clamped = value.min(MAX_YRES);
                if self.dispi[index] != clamped {
                    self.dispi[index] = clamped;
                    self.full_refresh = true;
                }
            }
            VBE_DISPI_INDEX_BPP => {
                if self.dispi[index] != value {
                    self.dispi[index] = value;
                    self.full_refresh = true;
                }
            }
            VBE_DISPI_INDEX_ENABLE => {
                let was_enabled = self.dispi[index] & VBE_DISPI_ENABLED != 0;
                let now_enabled = value & VBE_DISPI_ENABLED != 0;
                self.dispi[index] = value;
                if !was_enabled && now_enabled {
                    let xres = self.dispi[VBE_DISPI_INDEX_XRES];
                    let yres = self.dispi[VBE_DISPI_INDEX_YRES];
                    if self.dispi[VBE_DISPI_INDEX_VIRT_WIDTH] < xres {
                        self.dispi[VBE_DISPI_INDEX_VIRT_WIDTH] = xres;
                    }
                    if self.dispi[VBE_DISPI_INDEX_VIRT_HEIGHT] < yres {
                        self.dispi[VBE_DISPI_INDEX_VIRT_HEIGHT] = yres;
                    }
                    if value & VBE_DISPI_NOCLEAR == 0 {
                        self.vram.zero();
                    }
                    self.full_refresh = true;
                } else if was_enabled != now_enabled {
                    self.full_refresh = true;
                }
            }
            VBE_DISPI_INDEX_BANK => {
                self.dispi[index] = value;
            }
            VBE_DISPI_INDEX_VIRT_WIDTH
            | VBE_DISPI_INDEX_VIRT_HEIGHT
            | VBE_DISPI_INDEX_X_OFFSET
            | VBE_DISPI_INDEX_Y_OFFSET => {
                // Linux `bochs-drm` rewrites X_OFFSET=0 / Y_OFFSET=0 on every
                // atomic plane update; only trigger a full-frame upload when
                // the geometry or scanout offset actually changes.
                if self.dispi[index] != value {
                    self.dispi[index] = value;
                    self.full_refresh = true;
                }
            }
            VBE_DISPI_INDEX_VIDEO_MEMORY_64K => {}
            _ => {}
        }
    }

    fn read_qext_u32(&self, word_offset: u64) -> u32 {
        match word_offset {
            0 => QEXT_SIZE,
            4 => {
                if self.big_endian {
                    QEXT_ENDIAN_BE
                } else {
                    QEXT_ENDIAN_LE
                }
            }
            _ => 0,
        }
    }

    fn write_qext_u32(&mut self, word_offset: u64, value: u32) {
        if word_offset == 4 {
            match value {
                QEXT_ENDIAN_LE if self.big_endian => {
                    self.big_endian = false;
                    self.full_refresh = true;
                }
                QEXT_ENDIAN_BE if !self.big_endian => {
                    self.big_endian = true;
                    self.full_refresh = true;
                }
                _ => {}
            }
        }
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        // Unmap VRAM from the hypervisor before `self.vram` is deallocated.
        self.unmap_bar0();
    }
}

/// BAR2 MMIO view of [`BochsDisplay`].
struct Bar2Mmio {
    core: Arc<Mutex<Core>>,
}

impl Bar2Mmio {
    fn lock(&self) -> std::sync::MutexGuard<'_, Core> {
        self.core.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl MmioDevice for Bar2Mmio {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let core = self.lock();
        if (EDID_BASE..EDID_END).contains(&offset) {
            for (i, b) in data.iter_mut().enumerate() {
                let idx = (offset - EDID_BASE) as usize + i;
                *b = core.edid.get(idx).copied().unwrap_or(0);
            }
        } else if (DISPI_BASE..DISPI_END).contains(&offset) {
            for (i, b) in data.iter_mut().enumerate() {
                let rel = (offset - DISPI_BASE) as usize + i;
                let reg_val = core.read_dispi(rel >> 1).to_le_bytes();
                *b = reg_val[rel & 1];
            }
        } else if (QEXT_BASE..QEXT_END).contains(&offset) {
            for (i, b) in data.iter_mut().enumerate() {
                let rel = (offset - QEXT_BASE) + i as u64;
                let reg_val = core.read_qext_u32(rel & !3).to_le_bytes();
                *b = reg_val[(rel & 3) as usize];
            }
        } else {
            data.fill(0);
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut core = self.lock();
        if (DISPI_BASE..DISPI_END).contains(&offset) {
            let mut pos = 0usize;
            while pos < data.len() {
                let rel = (offset - DISPI_BASE) as usize + pos;
                let index = rel >> 1;
                if rel.is_multiple_of(2) && pos + 2 <= data.len() {
                    let val = u16::from_le_bytes([data[pos], data[pos + 1]]);
                    core.write_dispi(index, val);
                    pos += 2;
                } else {
                    let mut cur = core.read_dispi(index).to_le_bytes();
                    cur[rel & 1] = data[pos];
                    core.write_dispi(index, u16::from_le_bytes(cur));
                    pos += 1;
                }
            }
        } else if (QEXT_BASE..QEXT_END).contains(&offset) {
            let mut pos = 0usize;
            while pos < data.len() {
                let rel = (offset - QEXT_BASE) + pos as u64;
                let aligned = rel & !3;
                if rel.is_multiple_of(4) && pos + 4 <= data.len() {
                    let val = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
                    core.write_qext_u32(aligned, val);
                    pos += 4;
                } else {
                    let mut cur = core.read_qext_u32(aligned).to_le_bytes();
                    cur[(rel & 3) as usize] = data[pos];
                    core.write_qext_u32(aligned, u32::from_le_bytes(cur));
                    pos += 1;
                }
            }
        }
    }
}

struct PciState {
    config: ConfigSpace,
    bar2_span: Option<Span>,
}

/// Bochs display PCI device (`1234:1111`, class `03:80:00`).
pub struct BochsDisplay {
    bus: Arc<Bus>,
    bar2: Region,
    pci: Mutex<PciState>,
    core: Arc<Mutex<Core>>,
}

impl BochsDisplay {
    /// Create a Bochs display with `vram_size` bytes of RAM-backed VRAM
    /// (typically [`DEFAULT_VRAM_SIZE`]) and attach it to `root` at `addr`.
    pub fn new(
        bus: Arc<Bus>,
        root: &Arc<PciRoot>,
        addr: PciAddress,
        mapper: Arc<dyn GuestMemoryMapper>,
        vram_size: usize,
        preferred_width: u16,
        preferred_height: u16,
    ) -> Result<Arc<Self>, PciError> {
        let mut config = ConfigSpace::new(&Header {
            vendor_id: VENDOR_ID,
            device_id: DEVICE_ID,
            revision: REVISION,
            class_code: CLASS_CODE,
            subsystem_vendor_id: SUBSYSTEM_VENDOR_ID,
            subsystem_id: SUBSYSTEM_ID,
            multifunction: false,
        });
        assert!(
            vram_size.is_power_of_two() && (PAGE_SIZE..=(1 << 30)).contains(&vram_size),
            "bochs VRAM size must be a power of two between 4 KiB and 1 GiB"
        );
        config
            .define_bar(
                BAR0_INDEX,
                BarSpec { kind: BarKind::Mem32, size: vram_size as u64, prefetchable: true },
            )
            .expect("valid BAR0 spec");
        config
            .define_bar(
                BAR2_INDEX,
                BarSpec { kind: BarKind::Mem32, size: BAR2_SIZE, prefetchable: false },
            )
            .expect("valid BAR2 spec");

        let core = Arc::new(Mutex::new(Core::new(vram_size, mapper, preferred_width, preferred_height)));
        let bar2 = Region::Mmio(Arc::new(Bar2Mmio { core: Arc::clone(&core) }));
        let dev = Arc::new(Self {
            bus,
            bar2,
            pci: Mutex::new(PciState { config, bar2_span: None }),
            core,
        });
        root.attach(addr, Arc::clone(&dev) as Arc<dyn PciDevice>)?;
        Ok(dev)
    }

    fn lock_pci(&self) -> std::sync::MutexGuard<'_, PciState> {
        self.pci.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_core(&self) -> std::sync::MutexGuard<'_, Core> {
        self.core.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Current guest physical base of BAR0 VRAM, if mapped.
    pub fn bar0_gpa(&self) -> Option<u64> {
        self.lock_core().bar0_gpa
    }

    /// Current active scanout mode, if DISPI is enabled and valid.
    pub fn mode(&self) -> Option<DisplayMode> {
        self.lock_core().active_mode()
    }

    /// Update the EDID preferred resolution (e.g. on host window resize).
    pub fn set_preferred_size(&self, width: u16, height: u16) {
        self.lock_core().edid = generate_edid(width, height);
    }

    /// Make the next [`BochsDisplay::poll_frame`] report the whole framebuffer, even if the guest
    /// has not written to it since the last poll. Used when a host window is created afresh.
    pub fn request_full_refresh(&self) {
        self.lock_core().full_refresh = true;
    }

    /// Poll for framebuffer changes and invoke `f` with a zero-copy slice of
    /// the guest's active VRAM region.
    ///
    /// Releases the internal device mutex before invoking `f` so GPU texture
    /// uploads never stall guest BAR2 MMIO accesses on vCPU threads.
    pub fn poll_frame(&self, f: impl FnOnce(DirtyUpdate<'_>)) {
        enum Pending {
            Unchanged,
            Full {
                mode: DisplayMode,
                vram: Arc<VramBuffer>,
                pixel_end: usize,
            },
            DirtyRows {
                mode: DisplayMode,
                vram: Arc<VramBuffer>,
                pixel_end: usize,
                rows: Vec<Range<u32>>,
            },
        }

        let pending = {
            let mut core = self.lock_core();
            let Some(mode) = core.active_mode() else {
                drop(core);
                f(DirtyUpdate::Disabled);
                return;
            };
            let active_len = mode.height as usize * mode.stride_bytes as usize;
            let pixel_end = mode.byte_offset + active_len;

            if core.full_refresh {
                core.full_refresh = false;
                // Drain any stale dirty bits so the next poll only reports new writes.
                if let Some(bar0_gpa) = core.bar0_gpa {
                    let (query_gpa, query_len, _) = page_aligned_span(bar0_gpa, mode.byte_offset, active_len);
                    let words = (query_len as usize / PAGE_SIZE).div_ceil(64);
                    let Core { mapper, dirty_bitmap, .. } = &mut *core;
                    let _ = mapper.query_dirty(query_gpa, query_len, &mut dirty_bitmap[..words]);
                }
                Pending::Full { mode, vram: Arc::clone(&core.vram), pixel_end }
            } else if let Some(bar0_gpa) = core.bar0_gpa {
                let (query_gpa, query_len, page_base_offset) =
                    page_aligned_span(bar0_gpa, mode.byte_offset, active_len);
                let page_count = query_len as usize / PAGE_SIZE;
                let words = page_count.div_ceil(64);
                let query_ok = {
                    let Core { mapper, dirty_bitmap, .. } = &mut *core;
                    mapper.query_dirty(query_gpa, query_len, &mut dirty_bitmap[..words])
                };

                if let Err(e) = query_ok {
                    log::warn!("bochs-display: query_dirty failed ({e}); falling back to full upload");
                    Pending::Full { mode, vram: Arc::clone(&core.vram), pixel_end }
                } else {
                    let Core { vram, dirty_bitmap, dirty_rows, .. } = &mut *core;
                    coalesce_dirty_rows(
                        &dirty_bitmap[..words],
                        page_count,
                        page_base_offset,
                        mode.byte_offset,
                        mode.stride_bytes as usize,
                        mode.height,
                        dirty_rows,
                    );
                    if dirty_rows.is_empty() {
                        Pending::Unchanged
                    } else {
                        Pending::DirtyRows {
                            mode,
                            vram: Arc::clone(vram),
                            pixel_end,
                            rows: dirty_rows.clone(),
                        }
                    }
                }
            } else {
                Pending::Unchanged
            }
        };

        match pending {
            Pending::Unchanged => f(DirtyUpdate::Unchanged),
            Pending::Full { mode, vram, pixel_end } => {
                let pixels = &vram.as_slice()[mode.byte_offset..pixel_end];
                f(DirtyUpdate::Full { mode, pixels });
            }
            Pending::DirtyRows { mode, vram, pixel_end, rows } => {
                let pixels = &vram.as_slice()[mode.byte_offset..pixel_end];
                f(DirtyUpdate::DirtyRows { mode, rows: &rows, pixels });
            }
        }
    }
}

impl PciDevice for BochsDisplay {
    fn config_read(&self, offset: u16, data: &mut [u8]) {
        self.lock_pci().config.read(offset.into(), data);
    }

    fn config_write(&self, offset: u16, data: &[u8]) {
        let mut pci = self.lock_pci();
        let off = usize::from(offset);
        pci.config.write(off, data);
        if off < BAR_REGION_END {
            let mem_en = pci.config.command() & COMMAND_MEMORY != 0;
            let want_bar0 = pci
                .config
                .bar(BAR0_INDEX)
                .and_then(|(_, base)| (mem_en && base != 0).then_some(base));
            let want_bar2 = pci
                .config
                .bar(BAR2_INDEX)
                .and_then(|(spec, base)| (mem_en && base != 0).then_some(Span { base, len: spec.size }));

            pci.bar2_span = retarget(&self.bus, &self.bar2, pci.bar2_span, want_bar2);
            self.lock_core().retarget_bar0(want_bar0);
        }
    }
}

/// Compute the 4 KiB-aligned GPA range covering `[byte_offset .. byte_offset + active_len]`
/// inside BAR0, returning `(query_gpa, query_len, aligned_vram_offset)`.
fn page_aligned_span(bar0_gpa: u64, byte_offset: usize, active_len: usize) -> (u64, u64, usize) {
    let start_off = byte_offset & !(PAGE_SIZE - 1);
    let end_off = (byte_offset + active_len).next_multiple_of(PAGE_SIZE);
    let len = (end_off - start_off).max(PAGE_SIZE);
    (bar0_gpa + start_off as u64, len as u64, start_off)
}

/// Convert a dirty-page bitmap into sorted, non-overlapping, merged scanline
/// ranges `start_row..end_row` clamped to `0..height`.
pub fn coalesce_dirty_rows(
    bitmap: &[u64],
    page_count: usize,
    page_base_offset: usize,
    fb_byte_offset: usize,
    stride_bytes: usize,
    height: u32,
    out: &mut Vec<Range<u32>>,
) {
    out.clear();
    if stride_bytes == 0 || height == 0 {
        return;
    }
    let fb_len = height as usize * stride_bytes;
    for (word_idx, &word_val) in bitmap.iter().enumerate() {
        let mut word = word_val;
        while word != 0 {
            let bit = word.trailing_zeros() as usize;
            word &= word - 1;
            let page_idx = word_idx * 64 + bit;
            if page_idx >= page_count {
                break;
            }
            let page_start = page_base_offset + page_idx * PAGE_SIZE;
            let page_end = page_start + PAGE_SIZE;
            if page_end <= fb_byte_offset || page_start >= fb_byte_offset + fb_len {
                continue;
            }
            let rel_start = page_start.saturating_sub(fb_byte_offset);
            let rel_end = (page_end - fb_byte_offset).min(fb_len);
            let r_start = (rel_start / stride_bytes) as u32;
            let r_end = (rel_end.div_ceil(stride_bytes) as u32).min(height);
            if r_start >= r_end {
                continue;
            }
            if let Some(last) = out.last_mut()
                && r_start <= last.end
            {
                last.end = last.end.max(r_end);
            } else {
                out.push(r_start..r_end);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hv::IoHandler;

    #[derive(Default)]
    struct MockMapper {
        mapped: Mutex<Option<(u64, usize, u64, bool)>>,
        dirty_pages: Mutex<Vec<usize>>,
        unmap_count: Mutex<usize>,
    }

    impl MockMapper {
        fn set_dirty_pages(&self, pages: &[usize]) {
            *self.dirty_pages.lock().unwrap() = pages.to_vec();
        }
        fn mapped_host(&self) -> Option<(*mut u8, u64)> {
            self.mapped.lock().unwrap().map(|(gpa, ptr, _, _)| (ptr as *mut u8, gpa))
        }
    }

    impl GuestMemoryMapper for MockMapper {
        unsafe fn map_ram(&self, gpa: u64, host: *mut u8, size: u64, track_dirty: bool) -> Result<(), String> {
            *self.mapped.lock().unwrap() = Some((gpa, host as usize, size, track_dirty));
            Ok(())
        }
        fn unmap_ram(&self, _gpa: u64, _size: u64) -> Result<(), String> {
            *self.mapped.lock().unwrap() = None;
            *self.unmap_count.lock().unwrap() += 1;
            Ok(())
        }
        fn query_dirty(&self, _gpa: u64, _size: u64, bitmap: &mut [u64]) -> Result<(), String> {
            bitmap.fill(0);
            let pages = std::mem::take(&mut *self.dirty_pages.lock().unwrap());
            for p in pages {
                if p / 64 < bitmap.len() {
                    bitmap[p / 64] |= 1u64 << (p % 64);
                }
            }
            Ok(())
        }
    }

    fn setup() -> (Arc<Bus>, Arc<PciRoot>, Arc<MockMapper>, Arc<BochsDisplay>) {
        let bus = Arc::new(Bus::new());
        let root = PciRoot::new();
        root.map_config_ports(&bus).unwrap();
        let mapper = Arc::new(MockMapper::default());
        let disp = BochsDisplay::new(
            Arc::clone(&bus),
            &root,
            DEFAULT_ADDRESS,
            Arc::clone(&mapper) as Arc<dyn GuestMemoryMapper>,
            DEFAULT_VRAM_SIZE,
            1024,
            768,
        )
        .unwrap();
        (bus, root, mapper, disp)
    }

    fn write_cfg32(disp: &BochsDisplay, offset: u16, val: u32) {
        disp.config_write(offset, &val.to_le_bytes());
    }

    fn write_cfg16(disp: &BochsDisplay, offset: u16, val: u16) {
        disp.config_write(offset, &val.to_le_bytes());
    }

    fn read_cfg32(disp: &BochsDisplay, offset: u16) -> u32 {
        let mut b = [0u8; 4];
        disp.config_read(offset, &mut b);
        u32::from_le_bytes(b)
    }

    fn wr16(bus: &Bus, addr: u64, val: u16) {
        bus.mmio_write(addr, &val.to_le_bytes());
    }

    fn rd16(bus: &Bus, addr: u64) -> u16 {
        let mut b = [0u8; 2];
        bus.mmio_read(addr, &mut b);
        u16::from_le_bytes(b)
    }

    fn rd32(bus: &Bus, addr: u64) -> u32 {
        let mut b = [0u8; 4];
        bus.mmio_read(addr, &mut b);
        u32::from_le_bytes(b)
    }

    #[test]
    fn pci_identity_class_and_bar_sizing_match_qemu_bochs_display() {
        let (_bus, _root, _mapper, disp) = setup();
        assert_eq!(read_cfg32(&disp, 0x00), 0x1111_1234);
        assert_eq!(read_cfg32(&disp, 0x08), 0x0380_0002);
        assert_eq!(read_cfg32(&disp, 0x2C), 0x1100_1AF4);

        // Size-probe BAR0 (16 MiB prefetchable) and BAR2 (4 KiB non-prefetchable).
        write_cfg32(&disp, 0x10, 0xFFFF_FFFF);
        assert_eq!(read_cfg32(&disp, 0x10), 0xFF00_0008);
        write_cfg32(&disp, 0x18, 0xFFFF_FFFF);
        assert_eq!(read_cfg32(&disp, 0x18), 0xFFFF_F000);
    }

    #[test]
    fn bar0_maps_into_hypervisor_with_dirty_tracking_and_unmaps_on_drop() {
        let (bus, _root, mapper, disp) = setup();
        write_cfg32(&disp, 0x10, 0x8000_0000);
        write_cfg32(&disp, 0x18, 0x8100_0000);
        assert!(disp.bar0_gpa().is_none(), "not mapped until COMMAND_MEMORY");

        write_cfg16(&disp, 0x04, COMMAND_MEMORY);
        assert_eq!(disp.bar0_gpa(), Some(0x8000_0000));
        let mapped = mapper.mapped.lock().unwrap().unwrap();
        assert_eq!((mapped.0, mapped.2, mapped.3), (0x8000_0000, DEFAULT_VRAM_SIZE as u64, true));

        // Relocate BAR0.
        write_cfg32(&disp, 0x10, 0x9000_0000);
        assert_eq!(disp.bar0_gpa(), Some(0x9000_0000));
        assert_eq!(*mapper.unmap_count.lock().unwrap(), 1);

        // Clear bus and drop display; Core::drop must unmap BAR0 cleanly.
        bus.clear();
        drop(disp);
        drop(_root);
        assert!(mapper.mapped.lock().unwrap().is_none());
        assert_eq!(*mapper.unmap_count.lock().unwrap(), 2);
    }

    #[test]
    fn dispi_edid_qext_and_dirty_scanline_coalescing_work() {
        let (bus, _root, mapper, disp) = setup();
        let bar2 = 0x8100_0000u64;
        write_cfg32(&disp, 0x10, 0x8000_0000);
        write_cfg32(&disp, 0x18, bar2 as u32);
        write_cfg16(&disp, 0x04, COMMAND_MEMORY);

        // Read EDID header and checksum via BAR2 +0x000.
        let mut edid = [0u8; EDID_LEN];
        bus.mmio_read(bar2, &mut edid);
        assert_eq!(&edid[0..8], &[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
        assert_eq!(edid.iter().copied().fold(0u8, u8::wrapping_add), 0);

        // Check DISPI ID, VRAM size in 64K units, GETCAPS, and QEMU ext regs.
        assert_eq!(rd16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_ID as u64), VBE_DISPI_ID5);
        assert_eq!(
            rd16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_VIDEO_MEMORY_64K as u64),
            (DEFAULT_VRAM_SIZE >> 16) as u16
        );
        wr16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_ENABLE as u64, VBE_DISPI_GETCAPS);
        assert_eq!(rd16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_XRES as u64), MAX_XRES);
        assert_eq!(rd16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_BPP as u64), MAX_BPP);
        assert_eq!(rd32(&bus, bar2 + QEXT_BASE), QEXT_SIZE);
        assert_eq!(rd32(&bus, bar2 + QEXT_BASE + 4), QEXT_ENDIAN_LE);

        // Program 640x480x32 (stride = 2560 bytes/row).
        wr16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_ENABLE as u64, 0);
        wr16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_XRES as u64, 640);
        wr16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_YRES as u64, 480);
        wr16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_BPP as u64, 32);
        wr16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_ENABLE as u64, VBE_DISPI_ENABLED | 0x40);

        // First poll returns Full.
        let mut saw_full = false;
        disp.poll_frame(|u| match u {
            DirtyUpdate::Full { mode, pixels } => {
                saw_full = true;
                assert_eq!((mode.width, mode.height, mode.stride_bytes), (640, 480, 2560));
                assert_eq!(pixels.len(), 640 * 480 * 4);
            }
            _ => panic!("expected Full on first poll"),
        });
        assert!(saw_full);

        // Second poll with no dirty pages returns Unchanged.
        disp.poll_frame(|u| assert!(matches!(u, DirtyUpdate::Unchanged)));

        // Simulate guest writing pages 0, 1 (rows 0..4) and page 100 (offset 409600 -> row 160..162).
        let (host_ptr, _) = mapper.mapped_host().unwrap();
        // SAFETY: `host_ptr` is the live 16 MiB VRAM buffer.
        unsafe { *host_ptr = 0xAB };
        mapper.set_dirty_pages(&[0, 1, 100]);
        disp.poll_frame(|u| match u {
            DirtyUpdate::DirtyRows { rows, pixels, .. } => {
                assert_eq!(pixels[0], 0xAB);
                assert_eq!(rows, &[0..4, 160..162]);
            }
            _ => panic!("expected DirtyRows"),
        });

        // Unchanged X_OFFSET / Y_OFFSET writes (as Linux `bochs-drm` emits on
        // every atomic plane flush) must not force a full-frame upload.
        wr16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_X_OFFSET as u64, 0);
        wr16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_Y_OFFSET as u64, 0);
        mapper.set_dirty_pages(&[0]);
        disp.poll_frame(|u| match u {
            DirtyUpdate::DirtyRows { rows, .. } => assert_eq!(rows, std::slice::from_ref(&(0..2))),
            _ => panic!("expected DirtyRows after unchanged offset writes"),
        });

        // NOCLEAR preserves VRAM on re-enable, whereas clearing omits NOCLEAR.
        wr16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_ENABLE as u64, 0);
        wr16(
            &bus,
            bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_ENABLE as u64,
            VBE_DISPI_ENABLED | VBE_DISPI_NOCLEAR,
        );
        disp.poll_frame(|u| match u {
            DirtyUpdate::Full { pixels, .. } => assert_eq!(pixels[0], 0xAB),
            _ => panic!("expected Full"),
        });

        wr16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_ENABLE as u64, 0);
        wr16(&bus, bar2 + DISPI_BASE + 2 * VBE_DISPI_INDEX_ENABLE as u64, VBE_DISPI_ENABLED);
        disp.poll_frame(|u| match u {
            DirtyUpdate::Full { pixels, .. } => assert_eq!(pixels[0], 0),
            _ => panic!("expected Full after clear"),
        });
    }
}
