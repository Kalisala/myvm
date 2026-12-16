//! End-to-end WHPX tests for selective CPUID interception (`CpuidExitList`),
//! unhandled/synthetic MSR interception (`X64MsrExitBitmap::UnhandledMsrs`),
//! and TSC frequency probing.
//!
//! Skips when WHPX is unavailable.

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
const MAX_EXITS: usize = 64;

static VM_LOCK: Mutex<()> = Mutex::new(());

struct GuestBuf {
    ptr: *mut u8,
    layout: Layout,
}

impl GuestBuf {
    fn new(code: &[u8]) -> Self {
        let layout = Layout::from_size_align(MEM_SIZE, PAGE_SIZE).expect("layout");
        // SAFETY: non-zero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null());
        // SAFETY: code fits in guest memory at CODE_GPA.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), ptr.add(CODE_GPA), code.len()) };
        Self { ptr, layout }
    }
}

impl Drop for GuestBuf {
    fn drop(&mut self) {
        // SAFETY: matches allocation in `new`. Caller drops VM before GuestBuf.
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

#[derive(Default)]
struct HvProbeIo {
    cpuid_leaves: Mutex<Vec<u32>>,
    msr_writes: Mutex<Vec<(u32, u64)>>,
    msr_reads: Mutex<Vec<u32>>,
    ports: Mutex<Vec<(u16, u8)>>,
}

impl IoHandler for HvProbeIo {
    fn pio_read(&self, _port: u16, data: &mut [u8]) {
        data.fill(0);
    }

    fn pio_write(&self, port: u16, data: &[u8]) {
        self.ports.lock().unwrap().push((port, data[0]));
    }

    fn mmio_read(&self, _gpa: Gpa, data: &mut [u8]) {
        data.fill(0xFF);
    }

    fn mmio_write(&self, _gpa: Gpa, _data: &[u8]) {}

    fn cpuid(&self, _vcpu: u32, leaf: u32, _subleaf: u32, regs: &mut [u32; 4]) {
        self.cpuid_leaves.lock().unwrap().push(leaf);
        match leaf {
            0x1 => {
                // Set hypervisor-present bit while preserving host features.
                regs[2] |= 1 << 31;
            }
            0x4000_0000 => {
                regs[0] = 0x4000_0005;
                regs[1] = u32::from_le_bytes(*b"Micr");
                regs[2] = u32::from_le_bytes(*b"osof");
                regs[3] = u32::from_le_bytes(*b"t Hv");
            }
            _ => {}
        }
    }

    fn msr_read(&self, _vcpu: u32, msr: u32) -> Option<u64> {
        self.msr_reads.lock().unwrap().push(msr);
        match msr {
            0x4000_0020 => Some(0xDEAD_BEEF_CAFE_BABE),
            _ => None,
        }
    }

    fn msr_write(&self, _vcpu: u32, msr: u32, val: u64) -> bool {
        self.msr_writes.lock().unwrap().push((msr, val));
        msr == 0x4000_0000
    }
}

fn setup_real_mode_vcpu<V: Vcpu>(vcpu: &mut V) {
    let mut sregs = vcpu.get_sregs().expect("get_sregs");
    sregs.cs = real_mode_segment(0, true);
    sregs.ds = real_mode_segment(0, false);
    sregs.es = real_mode_segment(0, false);
    sregs.ss = real_mode_segment(0, false);
    sregs.cr0 = 0x10;
    vcpu.set_sregs(&sregs).expect("set_sregs");

    let mut regs = vcpu.get_regs().expect("get_regs");
    regs.rip = CODE_GPA as u64;
    regs.rflags = 0x2;
    vcpu.set_regs(&regs).expect("set_regs");
}

#[test]
fn cpuid_exit_list_traps_selected_leaves_only() {
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !<Whpx as Hypervisor>::is_available() {
        println!("skipping: WHPX unavailable");
        return;
    }

    // 16-bit real mode with 0x66 operand-size prefix for 32-bit registers:
    //   xor eax, eax              ; 66 31 C0
    //   cpuid                     ; 0F A2         (leaf 0x0 — must NOT exit!)
    //   mov eax, 1                ; 66 B8 01 00 00 00
    //   cpuid                     ; 0F A2         (leaf 0x1 — exits, ECX[31] set)
    //   mov edi, ecx              ; 66 89 CF      (save leaf 1 ECX in EDI)
    //   mov eax, 0x4000_0000      ; 66 B8 00 00 00 40
    //   cpuid                     ; 0F A2         (leaf 0x4000_0000 — exits, "Microsoft Hv")
    //   hlt                       ; F4
    #[rustfmt::skip]
    let code: &[u8] = &[
        0x66, 0x31, 0xC0,
        0x0F, 0xA2,
        0x66, 0xB8, 0x01, 0x00, 0x00, 0x00,
        0x0F, 0xA2,
        0x66, 0x89, 0xCF,
        0x66, 0xB8, 0x00, 0x00, 0x00, 0x40,
        0x0F, 0xA2,
        0xF4,
    ];

    let buf = GuestBuf::new(code);
    let hv = Whpx::new().expect("Whpx::new");
    let vm = hv
        .create_vm(&VmConfig {
            vcpu_count: 1,
            local_apic: false,
            cpuid_exits: vec![0x1, 0x4000_0000],
            msr_exits: false,
        })
        .expect("create_vm");
    // SAFETY: buf outlives vm.
    unsafe { vm.map_memory(0, buf.ptr, MEM_SIZE as u64, MemFlags::RWX) }.expect("map_memory");

    let mut vcpu = vm.create_vcpu(0).expect("create_vcpu");
    setup_real_mode_vcpu(&mut vcpu);

    let io = HvProbeIo::default();
    let mut exits = Vec::new();
    for _ in 0..MAX_EXITS {
        let ex = vcpu.run(&io).expect("run");
        exits.push(ex);
        if ex == VcpuExit::Halt {
            break;
        }
    }

    let regs = vcpu.get_regs().expect("get_regs");
    assert_eq!(
        exits,
        vec![VcpuExit::Cpuid(0x1), VcpuExit::Cpuid(0x4000_0000), VcpuExit::Halt],
        "leaf 0 must not exit; leaves 1 and 0x4000_0000 must exit"
    );
    assert_eq!(*io.cpuid_leaves.lock().unwrap(), vec![0x1, 0x4000_0000]);
    assert_ne!(regs.rdi & (1 << 31), 0, "leaf 1 ECX[31] hypervisor bit must be set");
    assert_eq!(regs.rax as u32, 0x4000_0005);
    assert_eq!(regs.rbx as u32, u32::from_le_bytes(*b"Micr"));
    assert_eq!(regs.rcx as u32, u32::from_le_bytes(*b"osof"));
    assert_eq!(regs.rdx as u32, u32::from_le_bytes(*b"t Hv"));

    drop(vcpu);
    drop(vm);
}

#[test]
fn msr_exits_trap_synthetic_msrs_without_trapping_architectural_msrs() {
    let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !<Whpx as Hypervisor>::is_available() {
        println!("skipping: WHPX unavailable");
        return;
    }

    // 16-bit real mode with 0x66 prefix:
    //   mov ecx, 0x1B             ; 66 B9 1B 00 00 00 (IA32_APIC_BASE — architectural, must NOT exit!)
    //   rdmsr                     ; 0F 32
    //   mov esi, eax              ; 66 89 C6          (save APIC base low dword in ESI)
    //   mov ecx, 0x4000_0000      ; 66 B9 00 00 00 40
    //   mov eax, 0x5566_7788      ; 66 B8 88 77 66 55
    //   mov edx, 0x1122_3344      ; 66 BA 44 33 22 11
    //   wrmsr                     ; 0F 30             (must exit!)
    //   mov ecx, 0x4000_0020      ; 66 B9 20 00 00 40
    //   rdmsr                     ; 0F 32             (must exit -> 0xDEAD_BEEF_CAFE_BABE)
    //   mov dx, 0x3F8             ; BA F8 03 (wait: don't clobber EDX before checking!)
    //   out 0x80, al              ; E6 80             (signal done without clobbering EDX)
    #[rustfmt::skip]
    let code: &[u8] = &[
        0x66, 0xB9, 0x1B, 0x00, 0x00, 0x00,
        0x0F, 0x32,
        0x66, 0x89, 0xC6,
        0x66, 0xB9, 0x00, 0x00, 0x00, 0x40,
        0x66, 0xB8, 0x88, 0x77, 0x66, 0x55,
        0x66, 0xBA, 0x44, 0x33, 0x22, 0x11,
        0x0F, 0x30,
        0x66, 0xB9, 0x20, 0x00, 0x00, 0x40,
        0x0F, 0x32,
        0xE6, 0x80,
    ];

    let buf = GuestBuf::new(code);
    let hv = Whpx::new().expect("Whpx::new");
    let vm = hv
        .create_vm(&VmConfig {
            vcpu_count: 1,
            local_apic: true,
            cpuid_exits: Vec::new(),
            msr_exits: true,
        })
        .expect("create_vm");
    // SAFETY: buf outlives vm.
    unsafe { vm.map_memory(0, buf.ptr, MEM_SIZE as u64, MemFlags::RWX) }.expect("map_memory");

    let mut vcpu = vm.create_vcpu(0).expect("create_vcpu");
    setup_real_mode_vcpu(&mut vcpu);

    let io = HvProbeIo::default();
    let mut exits = Vec::new();
    for _ in 0..MAX_EXITS {
        let ex = vcpu.run(&io).expect("run");
        exits.push(ex);
        if ex == VcpuExit::PortIo {
            break;
        }
    }

    let regs = vcpu.get_regs().expect("get_regs");
    assert_eq!(
        exits,
        vec![
            VcpuExit::MsrAccess(0x4000_0000),
            VcpuExit::MsrAccess(0x4000_0020),
            VcpuExit::PortIo,
        ],
        "IA32_APIC_BASE (0x1B) must not exit; Hyper-V MSRs must exit"
    );
    assert_eq!(*io.msr_writes.lock().unwrap(), vec![(0x4000_0000, 0x1122_3344_5566_7788)]);
    assert_eq!(*io.msr_reads.lock().unwrap(), vec![0x4000_0020]);
    assert_eq!(regs.rsi & 0xFFFF_F000, 0xFEE0_0000, "architectural IA32_APIC_BASE returned by WHPX");
    assert_eq!(regs.rax as u32, 0xCAFE_BABE);
    assert_eq!(regs.rdx as u32, 0xDEAD_BEEF);

    let tsc_hz = vm.tsc_frequency_hz().expect("WHPX must report TSC frequency");
    assert!(
        (100_000_000..=20_000_000_000).contains(&tsc_hz),
        "implausible TSC frequency: {tsc_hz} Hz"
    );
    println!("WHPX reported TSC frequency: {tsc_hz} Hz ({:.3} GHz)", tsc_hz as f64 / 1e9);

    drop(vcpu);
    drop(vm);
}
