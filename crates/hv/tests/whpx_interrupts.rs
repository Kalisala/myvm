//! Real-WHPX tests for the interrupt APIs: `Vm::request_interrupt` (fixed and
//! level-triggered), the legacy ExtINT path (`Vcpu::ready_for_extint` /
//! `inject_extint`) with and without the emulated local APIC, interrupt windows, APIC
//! EOI exits, halted vCPUs, application processors (SIPI) and CPUID/MSR behavior.
//!
//! Skips (passes with a message) when the Windows Hypervisor Platform is unavailable.
//!
//! # Guest programs
//!
//! The guests are real-mode code. Each byte array is the output of `nasm -f bin` on the
//! listing in its doc comment (`bits 16`, `org` as given). Port 0x80 carries markers the
//! tests wait for. Marker values: 0x10/0x11 from the main program, 0x5A from the interrupt
//! handler, 0xA0 from the application processor. The CPUID program reports on ports
//! 0x80, 0x81 and 0x82 (0x33 on 0x82 marks its end).
//!
//! # Guest memory (64 KiB, flat, identity-mapped)
//!
//! | GPA      | Contents                                                   |
//! |----------|------------------------------------------------------------|
//! | 0x00C0   | IVT entry for vector 0x30 -> 0000:2000                      |
//! | 0x1000   | main program (CS=0, RIP=0x1000)                            |
//! | 0x2000   | interrupt handler for vector 0x30                          |
//! | 0x7000   | stack top (SS=0, SP=0x7000)                                |
//! | 0x8000   | application processor entry (SIPI vector 0x08)             |
//!
//! # Reaching the local APIC from real mode
//!
//! Real mode limits offsets to 64 KiB, so the APIC page at 0xFEE00000 is unreachable with
//! a plain `mov`. The tests therefore set DS and ES to a flat segment (base 0, limit 4 GiB,
//! 4 KiB granularity; `Segment { attributes: 0x8093 }`) with `set_sregs`, and the guest
//! writes APIC registers with an address-size override: `a32 mov dword [0xFEExxxxx], imm32`
//! encodes as `67 66 C7 05 disp32 imm32`. Real-mode code does not check the limit against
//! the 32-bit offset, because the VMM loads a cached limit of 4 GiB. The VMM sets ES to the
//! same flat segment, so it is not used for any other purpose here.

#![cfg(windows)]

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use hv::whpx::{Whpx, WhpxVcpu, WhpxVm};
use hv::{
    DeliveryMode, Error, Gpa, Hypervisor, InterruptRequest, IoHandler, MemFlags, Result, Segment,
    Vcpu, VcpuExit, Vm, VmConfig, real_mode_segment,
};

const MEM_SIZE: usize = 64 * 1024;
const PAGE_SIZE: usize = 4096;
const IVT_BASE: u64 = 0x0000;
const MAIN_GPA: u64 = 0x1000;
const HANDLER_GPA: u64 = 0x2000;
const STACK_TOP: u64 = 0x7000;
const AP_GPA: u64 = 0x8000;
/// Port written by the guests for markers.
const MARK: u16 = 0x80;
/// Vector of the handler installed at [`HANDLER_GPA`].
const VECTOR: u8 = 0x30;
/// RFLAGS with IF clear and the reserved bit set.
const RFLAGS_IF_CLEAR: u64 = 0x002;
/// RFLAGS with IF set.
const RFLAGS_IF_SET: u64 = 0x202;
/// Upper bound on exits per phase, so a broken run loop fails instead of spinning forever.
const MAX_EXITS: usize = 10_000;
/// A test that stops making progress is cancelled after this long and fails.
const WATCHDOG: Duration = Duration::from_secs(20);

/// IVT entry for vector 0x30: offset 0x2000, segment 0x0000.
const IVT_VECTOR_30: (u64, &[u8]) = (IVT_BASE + 4 * VECTOR as u64, &[0x00, 0x20, 0x00, 0x00]);

/// Main program, local APIC enabled by the guest, then STI and a HLT loop.
/// ```text
/// bits 16 / org 0x1000
/// main:  a32 mov dword [0xFEE000F0], 0x1FF   ; SVR: APIC software enable
///        mov al, 0x11 / out 0x80, al          ; marker: APIC enabled
///        sti
/// .hlt:  hlt / jmp .hlt
/// ```
const LAPIC_FIXED_MAIN: &[u8] = &[
    0x67, 0x66, 0xc7, 0x05, 0xf0, 0x00, 0xe0, 0xfe, 0xff, 0x01, 0x00, 0x00, 0xb0, 0x11, 0xe6, 0x80,
    0xfb, 0xf4, 0xeb, 0xfd,
];

/// Interrupt handler for vector 0x30 that acknowledges the APIC (for fixed interrupts).
/// ```text
/// bits 16 / org 0x2000
/// handler: mov al, 0x5A / out 0x80, al
///          a32 mov dword [0xFEE000B0], 0     ; LAPIC EOI
///          iret
/// ```
const HANDLER_EOI: &[u8] = &[
    0xb0, 0x5a, 0xe6, 0x80, 0x67, 0x66, 0xc7, 0x05, 0xb0, 0x00, 0xe0, 0xfe, 0x00, 0x00, 0x00, 0x00,
    0xcf,
];

/// Interrupt handler for vector 0x30 without APIC access (ExtINT is not EOI'd).
/// ```text
/// bits 16 / org 0x2000
/// handler: mov al, 0x5A / out 0x80, al
///          iret
/// ```
const HANDLER_PLAIN: &[u8] = &[0xb0, 0x5a, 0xe6, 0x80, 0xcf];

/// Main program without the local APIC: marker, STI, NOP, HLT loop. The NOP is needed
/// because the interrupt window opens after the instruction that follows STI; a HLT there
/// would exit as a halt first.
/// ```text
/// bits 16 / org 0x1000
/// main:  mov al, 0x11 / out 0x80, al
///        sti
///        nop
/// .hlt:  hlt / jmp .hlt
/// ```
const EXTINT_PLAIN_MAIN: &[u8] = &[0xb0, 0x11, 0xe6, 0x80, 0xfb, 0x90, 0xf4, 0xeb, 0xfd];

/// Main program with the local APIC enabled and LINT0 set to ExtINT, then STI, NOP, HLT.
/// ```text
/// bits 16 / org 0x1000
/// main:  a32 mov dword [0xFEE000F0], 0x1FF   ; SVR: APIC software enable
///        a32 mov dword [0xFEE00350], 0x700   ; LVT LINT0: ExtINT, unmasked
///        mov al, 0x11 / out 0x80, al          ; marker: LAPIC programmed
///        sti
///        nop
/// .hlt:  hlt / jmp .hlt
/// ```
const EXTINT_APIC_MAIN: &[u8] = &[
    0x67, 0x66, 0xc7, 0x05, 0xf0, 0x00, 0xe0, 0xfe, 0xff, 0x01, 0x00, 0x00, 0x67, 0x66, 0xc7, 0x05,
    0x50, 0x03, 0xe0, 0xfe, 0x00, 0x07, 0x00, 0x00, 0xb0, 0x11, 0xe6, 0x80, 0xfb, 0x90, 0xf4, 0xeb,
    0xfd,
];

/// Main program that checks LINT0 gating. IF is set by the VMM. Marker A is written
/// while the APIC is disabled and LINT0 is masked (reset state); marker B after the guest
/// enables the APIC and sets LINT0 to ExtINT.
/// ```text
/// bits 16 / org 0x1000
/// main:  mov al, 0x10 / out 0x80, al          ; marker A: reset APIC state
///        a32 mov dword [0xFEE000F0], 0x1FF
///        a32 mov dword [0xFEE00350], 0x700
///        mov al, 0x11 / out 0x80, al          ; marker B: LAPIC accepts ExtINT
/// .hlt:  hlt / jmp .hlt
/// ```
const EXTINT_APIC_GATE_MAIN: &[u8] = &[
    0xb0, 0x10, 0xe6, 0x80, 0x67, 0x66, 0xc7, 0x05, 0xf0, 0x00, 0xe0, 0xfe, 0xff, 0x01, 0x00, 0x00,
    0x67, 0x66, 0xc7, 0x05, 0x50, 0x03, 0xe0, 0xfe, 0x00, 0x07, 0x00, 0x00, 0xb0, 0x11, 0xe6, 0x80,
    0xf4, 0xeb, 0xfd,
];

/// Main program that reads CPUID.1 and RDMSR(IA32_APIC_BASE), reporting each result on a
/// separate port.
/// ```text
/// bits 16 / org 0x1000
/// main:  mov eax, 1 / cpuid / shr edx, 9 / and dl, 1 / mov al, dl / out 0x80, al
///        mov eax, 1 / cpuid / shr ecx, 21 / and cl, 1 / mov al, cl / out 0x81, al
///        mov ecx, 0x1B / rdmsr
///        mov al, 0x33 / out 0x82, al          ; marker: finished
/// .hlt:  hlt / jmp .hlt
/// ```
const CPUID_MSR_MAIN: &[u8] = &[
    0x66, 0xb8, 0x01, 0x00, 0x00, 0x00, 0x0f, 0xa2, 0x66, 0xc1, 0xea, 0x09, 0x80, 0xe2, 0x01, 0x88,
    0xd0, 0xe6, 0x80, 0x66, 0xb8, 0x01, 0x00, 0x00, 0x00, 0x0f, 0xa2, 0x66, 0xc1, 0xe9, 0x15, 0x80,
    0xe1, 0x01, 0x88, 0xc8, 0xe6, 0x81, 0x66, 0xb9, 0x1b, 0x00, 0x00, 0x00, 0x0f, 0x32, 0xb0, 0x33,
    0xe6, 0x82, 0xf4, 0xeb, 0xfd,
];

/// BSP: enable the APIC, send INIT then SIPI (startup page 0x08) to APIC ID 1, then mark.
/// ```text
/// bits 16 / org 0x1000
/// main:  a32 mov dword [0xFEE000F0], 0x1FF
///        a32 mov dword [0xFEE00310], 0x01000000   ; ICR high: destination 1
///        a32 mov dword [0xFEE00300], 0x00004500   ; ICR low: INIT, assert
///        a32 mov dword [0xFEE00310], 0x01000000
///        a32 mov dword [0xFEE00300], 0x00004608   ; ICR low: SIPI, vector 0x08
///        mov al, 0x11 / out 0x80, al             ; marker: SIPI sent
/// .hlt:  hlt / jmp .hlt
/// ```
const AP_BSP_MAIN: &[u8] = &[
    0x67, 0x66, 0xc7, 0x05, 0xf0, 0x00, 0xe0, 0xfe, 0xff, 0x01, 0x00, 0x00, 0x67, 0x66, 0xc7, 0x05,
    0x10, 0x03, 0xe0, 0xfe, 0x00, 0x00, 0x00, 0x01, 0x67, 0x66, 0xc7, 0x05, 0x00, 0x03, 0xe0, 0xfe,
    0x00, 0x45, 0x00, 0x00, 0x67, 0x66, 0xc7, 0x05, 0x10, 0x03, 0xe0, 0xfe, 0x00, 0x00, 0x00, 0x01,
    0x67, 0x66, 0xc7, 0x05, 0x00, 0x03, 0xe0, 0xfe, 0x08, 0x46, 0x00, 0x00, 0xb0, 0x11, 0xe6, 0x80,
    0xf4, 0xeb, 0xfd,
];

/// Application processor, entered by the SIPI at CS=0x0800, IP=0 (physical 0x8000).
/// ```text
/// bits 16 / org 0x0000
/// ap:    mov al, 0xA0 / out 0x80, al          ; marker: AP running
/// .hlt:  hlt / jmp .hlt
/// ```
const AP_MAIN: &[u8] = &[0xb0, 0xa0, 0xe6, 0x80, 0xf4, 0xeb, 0xfd];

/// Guest RAM: page-aligned host memory, freed on drop.
struct GuestRam {
    ptr: *mut u8,
    layout: Layout,
}

impl GuestRam {
    fn new() -> GuestRam {
        let layout = Layout::from_size_align(MEM_SIZE, PAGE_SIZE).expect("layout");
        // SAFETY: the layout has a non-zero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "guest memory allocation failed");
        GuestRam { ptr, layout }
    }

    fn load(&mut self, gpa: u64, bytes: &[u8]) {
        let offset = gpa as usize;
        assert!(offset + bytes.len() <= MEM_SIZE, "image at {gpa:#x} does not fit");
        // SAFETY: the copy stays inside the allocation (checked above), and nothing else
        // accesses the memory while the test loads it.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(offset), bytes.len()) };
    }
}

impl Drop for GuestRam {
    fn drop(&mut self) {
        // SAFETY: `ptr` was allocated with `layout` in `new`, and the VM that mapped it is
        // dropped before this (see `Rig`).
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

/// A VM with its guest RAM mapped. `vm` is declared first so it drops first and unmaps
/// the RAM before the memory is freed.
struct Rig {
    vm: WhpxVm,
    _ram: GuestRam,
}

fn rig(hv: &Whpx, local_apic: bool, vcpus: u32, images: &[(u64, &[u8])]) -> Rig {
    let mut ram = GuestRam::new();
    for (gpa, bytes) in images {
        ram.load(*gpa, bytes);
    }
    let vm = hv
        .create_vm(&VmConfig { vcpu_count: vcpus, local_apic, ..Default::default() })
        .expect("create_vm");
    // SAFETY: `ram` is page-aligned, MEM_SIZE bytes long, and is freed only after `vm` is
    // dropped (`Rig` field order).
    unsafe { vm.map_memory(0, ram.ptr, MEM_SIZE as u64, MemFlags::RWX) }.expect("map_memory");
    Rig { vm, _ram: ram }
}

/// Real mode at `CS:rip` with `rflags`, flat DS/ES (see the module docs), stack at
/// [`STACK_TOP`]. Used for the BSP and for any vCPU that starts in real mode.
fn start_real_mode(vcpu: &mut WhpxVcpu, rip: u64, rflags: u64) {
    let flat = Segment { base: 0, limit: 0xffff_ffff, selector: 0, attributes: 0x8093 };
    let mut sregs = vcpu.get_sregs().expect("get_sregs");
    sregs.cs = real_mode_segment(0, true);
    sregs.ss = real_mode_segment(0, false);
    sregs.ds = flat;
    sregs.es = flat;
    sregs.cr0 = 0x10; // ET only: real mode
    vcpu.set_sregs(&sregs).expect("set_sregs");

    let mut regs = vcpu.get_regs().expect("get_regs");
    regs.rip = rip;
    regs.rflags = rflags;
    regs.rsp = STACK_TOP;
    vcpu.set_regs(&regs).expect("set_regs");
}

/// Records port writes and unexpected MMIO. Handlers run inside the backend's callbacks,
/// so they never panic: a poisoned lock is still used.
#[derive(Default)]
struct Probe {
    pio_writes: Mutex<Vec<(u16, u8)>>,
    mmio: Mutex<Vec<Gpa>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Probe {
    fn saw(&self, port: u16, value: u8) -> bool {
        lock(&self.pio_writes).contains(&(port, value))
    }

    fn values_on(&self, port: u16) -> Vec<u8> {
        lock(&self.pio_writes).iter().filter(|(p, _)| *p == port).map(|(_, v)| *v).collect()
    }

    fn mmio_count(&self) -> usize {
        lock(&self.mmio).len()
    }
}

impl IoHandler for Probe {
    fn pio_read(&self, _port: u16, data: &mut [u8]) {
        data.fill(0xff);
    }

    fn pio_write(&self, port: u16, data: &[u8]) {
        lock(&self.pio_writes).push((port, data.first().copied().unwrap_or(0)));
    }

    fn mmio_read(&self, gpa: Gpa, data: &mut [u8]) {
        lock(&self.mmio).push(gpa);
        data.fill(0xff);
    }

    fn mmio_write(&self, gpa: Gpa, _data: &[u8]) {
        lock(&self.mmio).push(gpa);
    }
}

/// Runs `vcpu` until `stop` returns true for an exit, collecting the exits. Returns the
/// run error, if any, instead of panicking, so that the caller can release the watchdog.
///
/// A cancel, a shutdown or an unknown exit always ends the loop (and the caller's
/// assertions fail): re-entering after a cancel would just wait again.
fn drive(
    vcpu: &mut WhpxVcpu,
    io: &Probe,
    mut stop: impl FnMut(&VcpuExit) -> bool,
) -> (Vec<VcpuExit>, Option<Error>) {
    let mut exits = Vec::new();
    for _ in 0..MAX_EXITS {
        match vcpu.run(io) {
            Ok(exit) => {
                exits.push(exit);
                let terminal = matches!(exit, VcpuExit::Canceled | VcpuExit::Shutdown | VcpuExit::Other(_));
                if terminal || stop(&exit) {
                    break;
                }
            }
            Err(e) => return (exits, Some(e)),
        }
    }
    (exits, None)
}

/// Cancels every vCPU of `vm` if `done` is still false after [`WATCHDOG`], so a broken
/// run fails the test instead of hanging it.
fn watchdog<'scope, 'env: 'scope>(
    s: &'scope thread::Scope<'scope, 'env>,
    vm: &'env WhpxVm,
    vcpus: u32,
    done: &'env AtomicBool,
) {
    s.spawn(move || {
        let start = Instant::now();
        while !done.load(Ordering::Acquire) {
            if start.elapsed() > WATCHDOG {
                for index in 0..vcpus {
                    let _ = vm.cancel_vcpu(index);
                }
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
}

/// Sets `done` when dropped, including while a failed assertion unwinds.
struct StopWatchdog<'a>(&'a AtomicBool);

impl Drop for StopWatchdog<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Serializes the tests in this file. Creating and tearing down partitions in parallel makes
/// `WHvMapGpaRange` fail with `STATUS_VID_PARTITION_ALREADY_EXISTS` (0xC0370008).
static WHPX_GATE: Mutex<()> = Mutex::new(());

/// Takes the test lock if WHPX can run here. Returns `None` (after a skip notice) when it
/// cannot. Hold the guard for the whole test.
fn whpx_gate() -> Option<MutexGuard<'static, ()>> {
    let guard = WHPX_GATE.lock().unwrap_or_else(PoisonError::into_inner);
    if <Whpx as Hypervisor>::is_available() {
        return Some(guard);
    }
    println!("skipping whpx_interrupts: Windows Hypervisor Platform is not available");
    None
}

fn fixed_request(level_triggered: bool) -> InterruptRequest {
    InterruptRequest {
        vector: VECTOR,
        delivery: DeliveryMode::Fixed,
        destination: 0,
        logical_destination: false,
        level_triggered,
    }
}

/// Fixed interrupt (edge or level) through `request_interrupt` with the emulated APIC.
/// Returns every exit after the guest enabled its APIC, up to the HLT that follows the
/// handler, plus the result of the request.
fn lapic_interrupt(level_triggered: bool) -> (Vec<VcpuExit>, Probe, Result<()>) {
    let hv = Whpx::new().expect("Whpx::new");
    let rig = rig(
        &hv,
        true,
        1,
        &[(MAIN_GPA, LAPIC_FIXED_MAIN), (HANDLER_GPA, HANDLER_EOI), IVT_VECTOR_30],
    );
    let mut vcpu = rig.vm.create_vcpu(0).expect("create_vcpu");
    start_real_mode(&mut vcpu, MAIN_GPA, RFLAGS_IF_CLEAR);
    let probe = Probe::default();
    let request = fixed_request(level_triggered);

    let done = AtomicBool::new(false);
    thread::scope(|s| {
        watchdog(s, &rig.vm, 1, &done);
        let _stop = StopWatchdog(&done);

        // Wait until the guest has enabled its APIC and is about to STI/HLT.
        let (phase1, err) = drive(&mut vcpu, &probe, |_| probe.saw(MARK, 0x11));
        assert!(err.is_none(), "run failed before the request: {err:?}");
        assert!(probe.saw(MARK, 0x11), "guest did not enable its APIC: {phase1:?}");

        // Deliver from another thread while the guest waits in its STI/HLT loop. With the
        // emulated APIC, HLT does not exit to the VMM: the vCPU stays inside `run` until
        // something happens. The cancel below ends that wait, so the exits recorded
        // before it show everything the interrupt caused (handler, EOI).
        let requester = s.spawn(|| {
            thread::sleep(Duration::from_millis(50));
            rig.vm.request_interrupt(&request)
        });
        let kick = s.spawn(|| {
            thread::sleep(Duration::from_millis(200));
            rig.vm.cancel_vcpu(0)
        });
        let (exits, err) = drive(&mut vcpu, &probe, |_| false);
        assert!(err.is_none(), "run failed during the interrupt: {err:?}");
        let request_result = requester.join().expect("requester thread panicked");
        kick.join().expect("kick thread panicked").expect("cancel_vcpu");
        (exits, probe, request_result)
    })
}

#[test]
fn fixed_interrupt_via_request_interrupt_runs_handler() {
    let Some(_gate) = whpx_gate() else {
        return;
    };
    let (exits, probe, request) = lapic_interrupt(false);
    request.expect("request_interrupt");
    assert!(probe.saw(MARK, 0x5A), "handler did not run; exits {exits:?}");
    assert!(
        !exits.iter().any(|e| matches!(e, VcpuExit::ApicEoi(_))),
        "edge-triggered vector must not cause an APIC EOI exit: {exits:?}"
    );
    assert!(!exits.contains(&VcpuExit::Halt), "HLT must not exit with the emulated APIC: {exits:?}");
    assert_eq!(exits.last(), Some(&VcpuExit::Canceled), "run should end with the kick: {exits:?}");
    assert_eq!(probe.mmio_count(), 0, "LAPIC accesses must not reach the VMM as MMIO");
}

#[test]
fn level_triggered_interrupt_exits_on_apic_eoi() {
    let Some(_gate) = whpx_gate() else {
        return;
    };
    let (exits, probe, request) = lapic_interrupt(true);
    request.expect("request_interrupt");
    assert!(probe.saw(MARK, 0x5A), "handler did not run; exits {exits:?}");
    let eoi = exits.iter().position(|e| *e == VcpuExit::ApicEoi(VECTOR));
    let marker = exits.iter().position(|e| *e == VcpuExit::PortIo);
    assert!(eoi.is_some(), "expected ApicEoi({VECTOR:#x}) after the handler's EOI: {exits:?}");
    assert!(marker < eoi, "EOI exit must come after the handler ran: {exits:?}");
    assert_eq!(exits.last(), Some(&VcpuExit::Canceled), "run should end with the kick: {exits:?}");
    assert_eq!(probe.mmio_count(), 0, "LAPIC accesses must not reach the VMM as MMIO");
}

/// The legacy ExtINT path without an emulated APIC: IF=0 refuses the injection, an
/// interrupt window opens after STI, and the injected vector runs its handler.
fn extint_window_flow(local_apic: bool, main: &[u8]) {
    let Some(_gate) = whpx_gate() else {
        return;
    };
    let hv = Whpx::new().expect("Whpx::new");
    let rig = rig(&hv, local_apic, 1, &[(MAIN_GPA, main), (HANDLER_GPA, HANDLER_PLAIN), IVT_VECTOR_30]);
    let mut vcpu = rig.vm.create_vcpu(0).expect("create_vcpu");
    start_real_mode(&mut vcpu, MAIN_GPA, RFLAGS_IF_CLEAR);
    let probe = Probe::default();

    let done = AtomicBool::new(false);
    thread::scope(|s| {
        watchdog(s, &rig.vm, 1, &done);
        let _stop = StopWatchdog(&done);

        let (_, err) = drive(&mut vcpu, &probe, |_| probe.saw(MARK, 0x11));
        assert!(err.is_none(), "run failed before STI: {err:?}");

        assert!(
            !vcpu.ready_for_extint().expect("ready_for_extint"),
            "IF=0 must refuse ExtINT"
        );
        let window = vcpu.run(&probe).expect("run to window");
        assert_eq!(window, VcpuExit::InterruptWindow, "expected a window exit after STI");
        assert!(vcpu.ready_for_extint().expect("ready_for_extint"), "window open: ExtINT accepted");
        vcpu.inject_extint(VECTOR).expect("inject_extint");

        let (exits, err) = drive(&mut vcpu, &probe, |_| probe.saw(MARK, 0x5A));
        assert!(err.is_none(), "run failed after injection: {err:?}");
        assert!(probe.saw(MARK, 0x5A), "injected ExtINT did not run the handler: {exits:?}");
        assert!(
            !exits.iter().any(|e| matches!(e, VcpuExit::InterruptWindow | VcpuExit::ApicEoi(_))),
            "unexpected exits after injection: {exits:?}"
        );
    });
}

#[test]
fn extint_without_local_apic_waits_for_interrupt_window() {
    extint_window_flow(false, EXTINT_PLAIN_MAIN);
}

#[test]
fn extint_with_local_apic_waits_for_interrupt_window() {
    extint_window_flow(true, EXTINT_APIC_MAIN);
}

#[test]
fn extint_is_refused_until_lint0_is_unmasked_extint() {
    let Some(_gate) = whpx_gate() else {
        return;
    };
    let hv = Whpx::new().expect("Whpx::new");
    // IF is set from the start, so only the local APIC can refuse the ExtINT here.
    let rig = rig(
        &hv,
        true,
        1,
        &[(MAIN_GPA, EXTINT_APIC_GATE_MAIN), (HANDLER_GPA, HANDLER_PLAIN), IVT_VECTOR_30],
    );
    let mut vcpu = rig.vm.create_vcpu(0).expect("create_vcpu");
    start_real_mode(&mut vcpu, MAIN_GPA, RFLAGS_IF_SET);
    let probe = Probe::default();

    let done = AtomicBool::new(false);
    thread::scope(|s| {
        watchdog(s, &rig.vm, 1, &done);
        let _stop = StopWatchdog(&done);

        let (_, err) = drive(&mut vcpu, &probe, |_| probe.saw(MARK, 0x10));
        assert!(err.is_none(), "run failed at marker A: {err:?}");
        assert!(
            !vcpu.ready_for_extint().expect("ready_for_extint"),
            "APIC disabled and LINT0 masked: must refuse ExtINT even with IF=1"
        );

        // No window is armed for a refusal by the APIC, so the next exit is the marker.
        let (exits, err) = drive(&mut vcpu, &probe, |_| probe.saw(MARK, 0x11));
        assert!(err.is_none(), "run failed at marker B: {err:?}");
        assert!(
            exits.iter().all(|e| *e == VcpuExit::PortIo),
            "a refused ExtINT must not arm a window: {exits:?}"
        );

        assert!(
            vcpu.ready_for_extint().expect("ready_for_extint"),
            "APIC enabled, LINT0 = ExtINT, IF=1: must accept"
        );
        vcpu.inject_extint(VECTOR).expect("inject_extint");
        let (exits, err) = drive(&mut vcpu, &probe, |_| probe.saw(MARK, 0x5A));
        assert!(err.is_none(), "run failed after injection: {err:?}");
        assert!(probe.saw(MARK, 0x5A), "injected ExtINT did not run the handler: {exits:?}");
    });
}

/// ExtINT to a halted vCPU. The two configurations differ:
///
/// - Without the emulated APIC, HLT exits to the VMM as `Halt`. Re-entering `run` then
///   returns `Halt` at once (it does not block), so the VMM waits itself. Here that wait
///   is 100 ms, standing in for waiting on a device. The injection is delivered on the
///   next entry.
/// - With the emulated APIC, HLT never exits: `run` blocks inside the hypervisor. Because
///   `inject_extint` needs exclusive access to the vCPU, something has to end that wait
///   first, so a cancel is sent from another thread.
fn halted_vcpu_gets_extint(local_apic: bool) {
    let Some(_gate) = whpx_gate() else {
        return;
    };
    let hv = Whpx::new().expect("Whpx::new");
    let main = if local_apic { EXTINT_APIC_MAIN } else { EXTINT_PLAIN_MAIN };
    let rig = rig(&hv, local_apic, 1, &[(MAIN_GPA, main), (HANDLER_GPA, HANDLER_PLAIN), IVT_VECTOR_30]);
    let mut vcpu = rig.vm.create_vcpu(0).expect("create_vcpu");
    start_real_mode(&mut vcpu, MAIN_GPA, RFLAGS_IF_SET);
    let probe = Probe::default();

    let done = AtomicBool::new(false);
    thread::scope(|s| {
        watchdog(s, &rig.vm, 1, &done);
        let _stop = StopWatchdog(&done);

        let (_, err) = drive(&mut vcpu, &probe, |_| probe.saw(MARK, 0x11));
        assert!(err.is_none(), "run failed before HLT: {err:?}");

        if local_apic {
            let kick = s.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                rig.vm.cancel_vcpu(0)
            });
            let (waiting, err) = drive(&mut vcpu, &probe, |_| false);
            assert!(err.is_none(), "run failed while halted: {err:?}");
            kick.join().expect("kick thread panicked").expect("cancel_vcpu");
            assert_eq!(waiting, vec![VcpuExit::Canceled], "HLT must not exit with the APIC");
        } else {
            let halt = vcpu.run(&probe).expect("run into HLT");
            assert_eq!(halt, VcpuExit::Halt, "HLT exits without the emulated APIC");
            // Re-entry does not block: it returns Halt again immediately.
            let again = vcpu.run(&probe).expect("re-enter halted vCPU");
            assert_eq!(again, VcpuExit::Halt, "re-entering a halted vCPU returns Halt at once");
            // The VMM waits for its own event (here, a delay) before injecting.
            thread::sleep(Duration::from_millis(100));
        }

        assert!(vcpu.ready_for_extint().expect("ready_for_extint"), "halted with IF=1: accept");
        vcpu.inject_extint(VECTOR).expect("inject_extint");
        let (exits, err) = drive(&mut vcpu, &probe, |_| probe.saw(MARK, 0x5A));
        assert!(err.is_none(), "run failed after injection: {err:?}");
        assert!(probe.saw(MARK, 0x5A), "injected ExtINT did not reach the guest: {exits:?}");
    });
}

#[test]
fn halted_vcpu_without_local_apic_gets_extint() {
    halted_vcpu_gets_extint(false);
}

#[test]
fn halted_vcpu_with_local_apic_gets_extint_after_cancel() {
    halted_vcpu_gets_extint(true);
}

#[test]
fn request_interrupt_argument_checks() {
    let Some(_gate) = whpx_gate() else {
        return;
    };
    let hv = Whpx::new().expect("Whpx::new");

    let no_apic = hv.create_vm(&VmConfig { vcpu_count: 1, local_apic: false, ..Default::default() }).expect("create_vm");
    assert!(
        matches!(no_apic.request_interrupt(&fixed_request(false)), Err(Error::Other(_))),
        "request_interrupt without the local APIC must fail"
    );

    let apic = hv.create_vm(&VmConfig { vcpu_count: 1, local_apic: true, ..Default::default() }).expect("create_vm");
    let extint = InterruptRequest { delivery: DeliveryMode::ExtInt, ..fixed_request(false) };
    assert!(
        matches!(apic.request_interrupt(&extint), Err(Error::InvalidArgument(_))),
        "ExtINT is not an APIC message"
    );
    let reserved = InterruptRequest { vector: 0x05, ..fixed_request(false) };
    assert!(
        matches!(apic.request_interrupt(&reserved), Err(Error::InvalidArgument(_))),
        "vectors below 0x10 are reserved"
    );
}

/// Application processors with the emulated APIC: the AP's vCPU thread calls `run` from
/// the start, before anything is sent, and the INIT/SIPI sent by the BSP starts it. The
/// test records the AP's exits so the behavior before SIPI is visible in the output.
#[test]
fn application_processor_starts_on_sipi_inside_run() {
    let Some(_gate) = whpx_gate() else {
        return;
    };
    let hv = Whpx::new().expect("Whpx::new");
    let rig = rig(&hv, true, 2, &[(MAIN_GPA, AP_BSP_MAIN), (AP_GPA, AP_MAIN)]);
    let mut bsp = rig.vm.create_vcpu(0).expect("create_vcpu 0");
    start_real_mode(&mut bsp, MAIN_GPA, 0x2);
    // The AP is not given any state: it starts in the power-on state WHPX creates.
    let mut ap = rig.vm.create_vcpu(1).expect("create_vcpu 1");
    let bsp_io = Probe::default();
    let ap_io = Probe::default();

    let done = AtomicBool::new(false);
    let (bsp_result, ap_result) = thread::scope(|s| {
        watchdog(s, &rig.vm, 2, &done);
        let _stop = StopWatchdog(&done);

        let ap_thread = s.spawn(|| drive(&mut ap, &ap_io, |_| ap_io.saw(MARK, 0xa0)));
        let bsp_result = drive(&mut bsp, &bsp_io, |_| bsp_io.saw(MARK, 0x11));
        let ap_result = ap_thread.join().expect("AP thread panicked");
        (bsp_result, ap_result)
    });

    let (bsp_exits, bsp_err) = bsp_result;
    let (ap_exits, ap_err) = ap_result;
    println!("AP exits (SIPI wait included): {ap_exits:?}");
    println!("BSP exits: {bsp_exits:?}");
    assert!(bsp_err.is_none(), "BSP run failed: {bsp_err:?}");
    assert!(ap_err.is_none(), "AP run failed: {ap_err:?}");
    assert!(ap_io.saw(MARK, 0xa0), "AP did not start after SIPI; AP exits {ap_exits:?}");
}

/// CPUID and RDMSR behavior with the emulated APIC. The results are printed (run with
/// `--nocapture`) and checked for the parts the integrator relies on.
#[test]
fn cpuid_and_apic_base_msr_with_local_apic() {
    let Some(_gate) = whpx_gate() else {
        return;
    };
    let hv = Whpx::new().expect("Whpx::new");
    let rig = rig(&hv, true, 1, &[(MAIN_GPA, CPUID_MSR_MAIN)]);
    let mut vcpu = rig.vm.create_vcpu(0).expect("create_vcpu");
    start_real_mode(&mut vcpu, MAIN_GPA, RFLAGS_IF_CLEAR);
    let probe = Probe::default();

    let done = AtomicBool::new(false);
    let (exits, err) = thread::scope(|s| {
        watchdog(s, &rig.vm, 1, &done);
        let _stop = StopWatchdog(&done);
        drive(&mut vcpu, &probe, |_| probe.saw(0x82, 0x33))
    });
    assert!(err.is_none(), "run failed: {err:?}");
    println!("CPUID/MSR exits: {exits:?}");
    println!(
        "CPUID.1:EDX[9] (APIC on chip) = {:?}, CPUID.1:ECX[21] (x2APIC) = {:?}",
        probe.values_on(MARK),
        probe.values_on(0x81)
    );
    assert!(probe.saw(0x82, 0x33), "guest did not reach the end: {exits:?}");
}
