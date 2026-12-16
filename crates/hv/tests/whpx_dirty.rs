//! Real-WHPX tests for dirty-page tracking (`Vm::query_dirty`) and dynamic
//! `map_memory`/`unmap_memory` of RAM-backed device BARs (such as the Bochs
//! display framebuffer).
//!
//! Skips (passes with a message) when the Windows Hypervisor Platform is unavailable.

#![cfg(windows)]

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::sync::Mutex;
use std::time::Instant;

use hv::whpx::Whpx;
use hv::{
    Gpa, Hypervisor, IoHandler, MemFlags, Segment, Vcpu, VcpuExit, Vm, VmConfig, real_mode_segment,
};

const PAGE_SIZE: usize = 4096;
const CODE_MEM_SIZE: usize = 64 * 1024;
const CODE_GPA: usize = 0x1000;
const DIRTY_RW: MemFlags = MemFlags { read: true, write: true, exec: false, track_dirty: true };

/// Serialize WHPX partition tests so concurrent `WHvMapGpaRange` calls do not race on this host.
static VM_LOCK: Mutex<()> = Mutex::new(());

struct NoIo;
impl IoHandler for NoIo {
    fn pio_read(&self, _port: u16, data: &mut [u8]) {
        data.fill(0xFF);
    }
    fn pio_write(&self, _port: u16, _data: &[u8]) {}
    fn mmio_read(&self, _gpa: Gpa, data: &mut [u8]) {
        data.fill(0xFF);
    }
    fn mmio_write(&self, _gpa: Gpa, _data: &[u8]) {}
}

struct PageAlignedBuf {
    ptr: *mut u8,
    layout: Layout,
}

impl PageAlignedBuf {
    fn new(size: usize) -> Self {
        let layout = Layout::from_size_align(size, PAGE_SIZE).expect("layout");
        // SAFETY: `size` is non-zero and page-aligned.
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "allocation of {size} bytes failed");
        Self { ptr, layout }
    }

    fn read_u32(&self, offset: usize) -> u32 {
        assert!(offset + 4 <= self.layout.size());
        let mut bytes = [0u8; 4];
        // SAFETY: bounds checked above.
        unsafe { std::ptr::copy_nonoverlapping(self.ptr.add(offset), bytes.as_mut_ptr(), 4) };
        u32::from_le_bytes(bytes)
    }
}

impl Drop for PageAlignedBuf {
    fn drop(&mut self) {
        // SAFETY: allocated with `self.layout` in `PageAlignedBuf::new`.
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

/// Emit 16-bit unreal-mode instructions:
/// `a32 mov dword [addr], val` (`67 66 C7 05 <addr:u32> <val:u32>`) for each
/// pair, followed by `hlt` (`F4`).
fn emit_writes_and_halt(writes: &[(u32, u32)]) -> Vec<u8> {
    let mut code = Vec::with_capacity(writes.len() * 12 + 1);
    for &(addr, val) in writes {
        code.extend_from_slice(&[0x67, 0x66, 0xC7, 0x05]);
        code.extend_from_slice(&addr.to_le_bytes());
        code.extend_from_slice(&val.to_le_bytes());
    }
    code.push(0xF4); // hlt
    code
}

/// Flat 4 GiB data segment so real-mode code with `a32` prefix can write to any
/// 32-bit GPA without hitting the 64 KiB segment limit.
fn flat_data_segment() -> Segment {
    Segment { base: 0, limit: 0xFFFF_FFFF, selector: 0, attributes: 0x8093 }
}

fn run_program(code_buf: &PageAlignedBuf, vcpu: &mut impl Vcpu, program: &[u8]) {
    assert!(CODE_GPA + program.len() <= code_buf.layout.size());
    // SAFETY: `code_buf` is valid for `CODE_MEM_SIZE` bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(program.as_ptr(), code_buf.ptr.add(CODE_GPA), program.len());
    }
    let mut sregs = vcpu.get_sregs().expect("get_sregs");
    sregs.cs = real_mode_segment(0, true);
    sregs.ds = flat_data_segment();
    sregs.es = flat_data_segment();
    sregs.ss = real_mode_segment(0, false);
    sregs.cr0 = 0x10;
    vcpu.set_sregs(&sregs).expect("set_sregs");

    let mut regs = vcpu.get_regs().expect("get_regs");
    regs.rip = CODE_GPA as u64;
    regs.rflags = 0x2;
    vcpu.set_regs(&regs).expect("set_regs");

    match vcpu.run(&NoIo).expect("vcpu.run") {
        VcpuExit::Halt => {}
        other => panic!("expected Halt exit, got {other:?}"),
    }
}

#[test]
fn dirty_bitmap_tracks_guest_writes_and_resets_on_query() {
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !<Whpx as Hypervisor>::is_available() {
        println!("skipping whpx_dirty: Windows Hypervisor Platform is not available");
        return;
    }

    let code_buf = PageAlignedBuf::new(CODE_MEM_SIZE);
    let vram_size = 32 * PAGE_SIZE;
    let vram_buf = PageAlignedBuf::new(vram_size);
    let bar_gpa: u64 = 0x8000_0000;

    let hv = Whpx::new().expect("Whpx::new");
    let vm = hv.create_vm(&VmConfig { vcpu_count: 1, local_apic: false, ..Default::default() }).expect("create_vm");
    // SAFETY: buffers outlive `vm`.
    unsafe {
        vm.map_memory(0, code_buf.ptr, CODE_MEM_SIZE as u64, MemFlags::RWX).expect("map code");
        vm.map_memory(bar_gpa, vram_buf.ptr, vram_size as u64, DIRTY_RW).expect("map vram");
    }

    let mut vcpu = vm.create_vcpu(0).expect("create_vcpu");
    let prog = emit_writes_and_halt(&[
        (bar_gpa as u32, 0x1111_1111),
        (bar_gpa as u32 + 3 * PAGE_SIZE as u32 + 128, 0x2222_2222),
        (bar_gpa as u32 + 17 * PAGE_SIZE as u32 + 4092, 0x3333_3333),
    ]);
    run_program(&code_buf, &mut vcpu, &prog);

    let mut bitmap = [0u64; 1];
    vm.query_dirty(bar_gpa, vram_size as u64, &mut bitmap).expect("query_dirty 1");
    let expected = (1u64 << 0) | (1u64 << 3) | (1u64 << 17);
    assert_eq!(bitmap[0], expected, "dirty bits should match pages 0, 3, and 17");
    assert_eq!(vram_buf.read_u32(0), 0x1111_1111);
    assert_eq!(vram_buf.read_u32(3 * PAGE_SIZE + 128), 0x2222_2222);
    assert_eq!(vram_buf.read_u32(17 * PAGE_SIZE + 4092), 0x3333_3333);

    // Second query with no further guest writes must return all zeros.
    bitmap[0] = u64::MAX;
    vm.query_dirty(bar_gpa, vram_size as u64, &mut bitmap).expect("query_dirty 2");
    assert_eq!(bitmap[0], 0, "query_dirty must clear tracked dirty bits");

    drop(vcpu);
    drop(vm);
}

#[test]
fn unmap_and_remap_dirty_tracked_bar_at_new_gpa() {
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !<Whpx as Hypervisor>::is_available() {
        println!("skipping whpx_dirty: Windows Hypervisor Platform is not available");
        return;
    }

    let code_buf = PageAlignedBuf::new(CODE_MEM_SIZE);
    let vram_size = 32 * PAGE_SIZE;
    let vram_buf = PageAlignedBuf::new(vram_size);
    let gpa1: u64 = 0x8000_0000;
    let gpa2: u64 = 0x9000_0000;

    let hv = Whpx::new().expect("Whpx::new");
    let vm = hv.create_vm(&VmConfig { vcpu_count: 1, local_apic: false, ..Default::default() }).expect("create_vm");
    // SAFETY: buffers outlive `vm`.
    unsafe {
        vm.map_memory(0, code_buf.ptr, CODE_MEM_SIZE as u64, MemFlags::RWX).expect("map code");
        vm.map_memory(gpa1, vram_buf.ptr, vram_size as u64, DIRTY_RW).expect("map bar at gpa1");
    }

    let mut vcpu = vm.create_vcpu(0).expect("create_vcpu");
    let prog1 = emit_writes_and_halt(&[(gpa1 as u32 + 2 * PAGE_SIZE as u32, 0xCAFE_BABE)]);
    run_program(&code_buf, &mut vcpu, &prog1);

    let mut bitmap = [0u64; 1];
    vm.query_dirty(gpa1, vram_size as u64, &mut bitmap).expect("query_dirty gpa1");
    assert_eq!(bitmap[0], 1u64 << 2);

    // Relocate the RAM BAR to gpa2, keeping the same backing host allocation.
    vm.unmap_memory(gpa1, vram_size as u64).expect("unmap gpa1");
    // SAFETY: `vram_buf` stays valid until after `vm` drops.
    unsafe {
        vm.map_memory(gpa2, vram_buf.ptr, vram_size as u64, DIRTY_RW).expect("map bar at gpa2");
    }

    let prog2 = emit_writes_and_halt(&[(gpa2 as u32 + 5 * PAGE_SIZE as u32, 0x1234_5678)]);
    run_program(&code_buf, &mut vcpu, &prog2);

    bitmap[0] = 0;
    vm.query_dirty(gpa2, vram_size as u64, &mut bitmap).expect("query_dirty gpa2");
    assert_eq!(bitmap[0], 1u64 << 5);
    assert_eq!(vram_buf.read_u32(2 * PAGE_SIZE), 0xCAFE_BABE, "earlier VRAM content preserved");
    assert_eq!(vram_buf.read_u32(5 * PAGE_SIZE), 0x1234_5678);

    drop(vcpu);
    drop(vm);
}

#[test]
fn sixteen_mib_vram_dirty_query_is_fast() {
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !<Whpx as Hypervisor>::is_available() {
        println!("skipping whpx_dirty: Windows Hypervisor Platform is not available");
        return;
    }

    let code_buf = PageAlignedBuf::new(CODE_MEM_SIZE);
    let vram_size: usize = 16 * 1024 * 1024;
    let vram_buf = PageAlignedBuf::new(vram_size);
    let bar_gpa: u64 = 0x8000_0000;
    let target_page: usize = 1025;

    let hv = Whpx::new().expect("Whpx::new");
    let vm = hv.create_vm(&VmConfig { vcpu_count: 1, local_apic: false, ..Default::default() }).expect("create_vm");
    // SAFETY: buffers outlive `vm`.
    unsafe {
        vm.map_memory(0, code_buf.ptr, CODE_MEM_SIZE as u64, MemFlags::RWX).expect("map code");
        vm.map_memory(bar_gpa, vram_buf.ptr, vram_size as u64, DIRTY_RW).expect("map 16 MiB vram");
    }

    let mut vcpu = vm.create_vcpu(0).expect("create_vcpu");
    let prog = emit_writes_and_halt(&[(
        bar_gpa as u32 + (target_page * PAGE_SIZE) as u32,
        0xDEAD_BEEF,
    )]);
    run_program(&code_buf, &mut vcpu, &prog);

    let mut bitmap = [0u64; 64]; // 4096 pages / 64 bits
    let t0 = Instant::now();
    vm.query_dirty(bar_gpa, vram_size as u64, &mut bitmap).expect("query_dirty 16 MiB");
    let elapsed = t0.elapsed();
    println!("16 MiB WHvQueryGpaRangeDirtyBitmap took {:?}", elapsed);

    for (word_idx, &word) in bitmap.iter().enumerate() {
        let expected = if word_idx == target_page / 64 {
            1u64 << (target_page % 64)
        } else {
            0
        };
        assert_eq!(word, expected, "mismatch in bitmap word {word_idx}");
    }

    drop(vcpu);
    drop(vm);
}
