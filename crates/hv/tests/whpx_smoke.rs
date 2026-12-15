//! End-to-end WHPX smoke test: a real-mode guest does port I/O and halts.
//!
//! Skips (passes with a message) when the Windows Hypervisor Platform is unavailable.

#![cfg(windows)]

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::sync::Mutex;

use hv::whpx::Whpx;
use hv::{
    Gpa, Hypervisor, IoHandler, MemFlags, Vcpu, VcpuExit, Vm, VmConfig, real_mode_segment,
};

const MEM_SIZE: usize = 64 * 1024;
const PAGE_SIZE: usize = 4096;
const CODE_GPA: usize = 0x1000;
const MAX_EXITS: usize = 100;

/// `mov dx,0x3F8` / `mov al,'A'` / `out dx,al` / `in al,dx` / `hlt`
const PROGRAM: [u8; 8] = [0xBA, 0xF8, 0x03, 0xB0, 0x41, 0xEE, 0xEC, 0xF4];

/// Records device accesses and answers every IN with 0x5A.
#[derive(Default)]
struct RecordingIo {
    writes: Mutex<Vec<(u16, Vec<u8>)>>,
    reads: Mutex<Vec<u16>>,
    unexpected_mmio: Mutex<Vec<Gpa>>,
}

impl IoHandler for RecordingIo {
    fn pio_read(&self, port: u16, data: &mut [u8]) {
        self.reads.lock().unwrap().push(port);
        data.fill(0x5A);
    }

    fn pio_write(&self, port: u16, data: &[u8]) {
        self.writes.lock().unwrap().push((port, data.to_vec()));
    }

    fn mmio_read(&self, gpa: Gpa, data: &mut [u8]) {
        self.unexpected_mmio.lock().unwrap().push(gpa);
        data.fill(0xff);
    }

    fn mmio_write(&self, gpa: Gpa, _data: &[u8]) {
        self.unexpected_mmio.lock().unwrap().push(gpa);
    }
}

#[test]
fn real_mode_port_io_then_halt() {
    if !<Whpx as Hypervisor>::is_available() {
        println!("skipping whpx_smoke: Windows Hypervisor Platform is not available");
        return;
    }

    let layout = Layout::from_size_align(MEM_SIZE, PAGE_SIZE).expect("layout");
    // SAFETY: the layout has a non-zero size.
    let mem = unsafe { alloc_zeroed(layout) };
    assert!(!mem.is_null(), "guest memory allocation failed");

    let hv = Whpx::new().expect("Whpx::new");
    let vm = hv.create_vm(&VmConfig { vcpu_count: 1, ..Default::default() }).expect("create_vm");
    // SAFETY: `mem` is page-aligned and MEM_SIZE bytes long. It is freed only after `vm`
    // is dropped, below.
    unsafe { vm.map_memory(0, mem, MEM_SIZE as u64, MemFlags::RWX) }.expect("map_memory");
    // SAFETY: `mem` is valid for MEM_SIZE bytes, and the program fits at CODE_GPA.
    unsafe {
        std::ptr::copy_nonoverlapping(PROGRAM.as_ptr(), mem.add(CODE_GPA), PROGRAM.len());
    }

    let mut vcpu = vm.create_vcpu(0).expect("create_vcpu");

    let mut sregs = vcpu.get_sregs().expect("get_sregs");
    sregs.cs = real_mode_segment(0, true);
    sregs.ds = real_mode_segment(0, false);
    sregs.es = real_mode_segment(0, false);
    sregs.ss = real_mode_segment(0, false);
    sregs.cr0 = 0x10; // ET only: real mode
    vcpu.set_sregs(&sregs).expect("set_sregs");

    let mut regs = vcpu.get_regs().expect("get_regs");
    regs.rip = CODE_GPA as u64;
    regs.rflags = 0x2;
    vcpu.set_regs(&regs).expect("set_regs");

    let io = RecordingIo::default();
    let mut exits = 0;
    loop {
        assert!(exits < MAX_EXITS, "guest did not halt within {MAX_EXITS} exits");
        exits += 1;
        match vcpu.run(&io).expect("run") {
            VcpuExit::PortIo => {}
            VcpuExit::Halt => break,
            other => panic!("unexpected exit {other:?} after {exits} exits"),
        }
    }

    let writes = io.writes.lock().unwrap().clone();
    let reads = io.reads.lock().unwrap().clone();
    let unexpected = io.unexpected_mmio.lock().unwrap().clone();
    let final_regs = vcpu.get_regs().expect("get_regs after halt");

    assert_eq!(writes, vec![(0x3F8, vec![0x41])], "port writes");
    assert_eq!(reads, vec![0x3F8], "port reads");
    assert!(unexpected.is_empty(), "unexpected MMIO at {unexpected:x?}");
    assert_eq!(final_regs.rax & 0xff, 0x5A, "AL after IN");

    // Drop the vCPU and VM before the memory they reference is freed.
    drop(vcpu);
    drop(vm);
    // SAFETY: `mem` was allocated above with this layout and is no longer mapped.
    unsafe { dealloc(mem, layout) };
}
