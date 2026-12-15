//! Run-loop, bus and timeout behaviour against a scripted mock hypervisor.
//! No WHPX (or any other backend) is needed.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use devices::{COM1_BASE, COM1_LEN, MmioDevice, Serial16550, SharedBuffer};
use hv::{Gpa, Hypervisor, IoHandler, MemFlags, SpecialRegs, StandardRegs, Vcpu, VcpuExit, Vm, VmConfig};
use machine::{Error, Machine, MachineConfig};

/// One scripted vCPU step. Each step is one `Vcpu::run` call, i.e. one exit.
#[derive(Clone, Debug)]
enum Step {
    Out { port: u16, data: Vec<u8> },
    In { port: u16, len: usize },
    MmioWrite { gpa: Gpa, data: Vec<u8> },
    MmioRead { gpa: Gpa, len: usize },
    /// Return this exit without touching the bus.
    Exit(VcpuExit),
    /// Stay in the guest until cancelled, then return `Canceled`.
    Spin,
}

type Log<T> = Arc<Mutex<Vec<T>>>;

#[derive(Clone, Default)]
struct MockHv {
    script: Vec<Step>,
    /// Data returned by each `In`/`MmioRead`, in order.
    reads: Log<Vec<u8>>,
    /// `map_memory` calls: (gpa, size, flags).
    mappings: Log<(Gpa, u64, MemFlags)>,
    /// Register state passed to `set_regs`.
    regs_set: Log<StandardRegs>,
}

impl MockHv {
    fn new(script: Vec<Step>) -> Self {
        Self { script, ..Self::default() }
    }
}

impl Hypervisor for MockHv {
    type Vm = MockVm;

    fn is_available() -> bool
    where
        Self: Sized,
    {
        true
    }

    fn create_vm(&self, config: &VmConfig) -> hv::Result<MockVm> {
        Ok(MockVm {
            cancel: (0..config.vcpu_count).map(|_| Arc::new(AtomicBool::new(false))).collect(),
            script: self.script.clone(),
            reads: Arc::clone(&self.reads),
            mappings: Arc::clone(&self.mappings),
            regs_set: Arc::clone(&self.regs_set),
        })
    }
}

struct MockVm {
    cancel: Vec<Arc<AtomicBool>>,
    script: Vec<Step>,
    reads: Log<Vec<u8>>,
    mappings: Log<(Gpa, u64, MemFlags)>,
    regs_set: Log<StandardRegs>,
}

impl Vm for MockVm {
    type Vcpu = MockVcpu;

    unsafe fn map_memory(&self, gpa: Gpa, _host: *mut u8, size: u64, flags: MemFlags) -> hv::Result<()> {
        self.mappings.lock().unwrap().push((gpa, size, flags));
        Ok(())
    }

    fn unmap_memory(&self, _gpa: Gpa, _size: u64) -> hv::Result<()> {
        Ok(())
    }

    fn create_vcpu(&self, index: u32) -> hv::Result<MockVcpu> {
        let cancel = self
            .cancel
            .get(index as usize)
            .cloned()
            .ok_or_else(|| hv::Error::InvalidArgument(format!("no vCPU {index}")))?;
        Ok(MockVcpu {
            index,
            steps: self.script.iter().cloned().collect(),
            cancel,
            reads: Arc::clone(&self.reads),
            regs_set: Arc::clone(&self.regs_set),
            regs: StandardRegs::default(),
            sregs: SpecialRegs::default(),
        })
    }

    fn cancel_vcpu(&self, index: u32) -> hv::Result<()> {
        let flag = self
            .cancel
            .get(index as usize)
            .ok_or_else(|| hv::Error::InvalidArgument(format!("no vCPU {index}")))?;
        flag.store(true, Ordering::Release);
        Ok(())
    }

    fn query_dirty(&self, _gpa: Gpa, _size: u64, bitmap: &mut [u64]) -> hv::Result<()> {
        bitmap.fill(0);
        Ok(())
    }
}

struct MockVcpu {
    index: u32,
    steps: VecDeque<Step>,
    cancel: Arc<AtomicBool>,
    reads: Log<Vec<u8>>,
    regs_set: Log<StandardRegs>,
    regs: StandardRegs,
    sregs: SpecialRegs,
}

impl Vcpu for MockVcpu {
    fn index(&self) -> u32 {
        self.index
    }

    fn run(&mut self, io: &dyn IoHandler) -> hv::Result<VcpuExit> {
        // An empty script ends in a halt, as a guest that hlt's would.
        let Some(step) = self.steps.pop_front() else {
            return Ok(VcpuExit::Halt);
        };
        match step {
            Step::Out { port, data } => {
                io.pio_write(port, &data);
                Ok(VcpuExit::PortIo)
            }
            Step::In { port, len } => {
                let mut buf = vec![0u8; len];
                io.pio_read(port, &mut buf);
                self.reads.lock().unwrap().push(buf);
                Ok(VcpuExit::PortIo)
            }
            Step::MmioWrite { gpa, data } => {
                io.mmio_write(gpa, &data);
                Ok(VcpuExit::Mmio)
            }
            Step::MmioRead { gpa, len } => {
                let mut buf = vec![0u8; len];
                io.mmio_read(gpa, &mut buf);
                self.reads.lock().unwrap().push(buf);
                Ok(VcpuExit::Mmio)
            }
            Step::Exit(exit) => Ok(exit),
            Step::Spin => {
                while !self.cancel.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                self.cancel.store(false, Ordering::Release);
                Ok(VcpuExit::Canceled)
            }
        }
    }

    fn get_regs(&self) -> hv::Result<StandardRegs> {
        Ok(self.regs)
    }

    fn set_regs(&mut self, regs: &StandardRegs) -> hv::Result<()> {
        self.regs = *regs;
        self.regs_set.lock().unwrap().push(*regs);
        Ok(())
    }

    fn get_sregs(&self) -> hv::Result<SpecialRegs> {
        Ok(self.sregs)
    }

    fn set_sregs(&mut self, sregs: &SpecialRegs) -> hv::Result<()> {
        self.sregs = *sregs;
        Ok(())
    }
}

/// Register-file-like MMIO device: a 64-byte RAM.
struct Ram(Mutex<[u8; 64]>);

impl MmioDevice for Ram {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mem = self.0.lock().unwrap();
        let start = offset as usize;
        data.copy_from_slice(&mem[start..start + data.len()]);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut mem = self.0.lock().unwrap();
        let start = offset as usize;
        mem[start..start + data.len()].copy_from_slice(data);
    }
}

fn machine(hv: &MockHv) -> Machine<MockHv> {
    Machine::new(hv, MachineConfig { mem_bytes: 1 << 20, vcpus: 1 }).unwrap()
}

fn serial_on_com1(m: &mut Machine<MockHv>) -> SharedBuffer {
    let out = SharedBuffer::new();
    let uart = Arc::new(Serial16550::new(Box::new(out.clone())));
    m.bus_mut().add_pio(COM1_BASE, COM1_LEN, uart).unwrap();
    out
}

const LONG: Duration = Duration::from_secs(5);

#[test]
fn polling_serial_port_io_prints_text_and_halts() {
    let msg = b"Hi\r\n";
    let mut script = Vec::new();
    for &b in msg {
        script.push(Step::In { port: 0x3FD, len: 1 });
        script.push(Step::Out { port: 0x3F8, data: vec![b] });
    }
    script.push(Step::Exit(VcpuExit::Halt));

    let hv = MockHv::new(script);
    let mut m = machine(&hv);
    let out = serial_on_com1(&mut m);

    let run = m.run_until_halt(|_| Ok(()), LONG).unwrap();

    assert_eq!(run.exit, VcpuExit::Halt);
    assert!(!run.timed_out);
    assert_eq!(out.contents(), msg);
    // LSR reads return THRE|TEMT every time.
    assert_eq!(*hv.reads.lock().unwrap(), vec![vec![0x60]; 4]);

    assert_eq!(run.stats.count("port_io"), 8);
    assert_eq!(run.stats.count("halt"), 1);
    assert_eq!(run.stats.count("canceled"), 0);
    assert_eq!(run.stats.total_exits, 9);
    assert!(run.stats.handler_time <= run.stats.run_time);
    assert!(run.stats.run_time > Duration::ZERO);
}

#[test]
fn unmapped_port_reads_return_ff_and_writes_are_dropped() {
    let hv = MockHv::new(vec![
        Step::In { port: 0x80, len: 2 },
        Step::Out { port: 0x80, data: vec![1, 2] },
        Step::Out { port: 0x3F8, data: vec![b'!'] },
        Step::Exit(VcpuExit::Halt),
    ]);
    let mut m = machine(&hv);
    let out = serial_on_com1(&mut m);

    let run = m.run_until_halt(|_| Ok(()), LONG).unwrap();

    assert_eq!(run.exit, VcpuExit::Halt);
    assert_eq!(*hv.reads.lock().unwrap(), vec![vec![0xFF, 0xFF]]);
    assert_eq!(out.contents(), b"!");
}

#[test]
fn mmio_accesses_are_dispatched_to_registered_devices() {
    let hv = MockHv::new(vec![
        Step::MmioWrite { gpa: 0xE000_0004, data: vec![1, 2, 3, 4] },
        Step::MmioRead { gpa: 0xE000_0004, len: 4 },
        Step::MmioRead { gpa: 0xE000_0000, len: 2 },
        Step::Exit(VcpuExit::Halt),
    ]);
    let mut m = machine(&hv);
    m.bus_mut().add_mmio(0xE000_0000, 64, Arc::new(Ram(Mutex::new([0; 64])))).unwrap();

    let run = m.run_until_halt(|_| Ok(()), LONG).unwrap();

    assert_eq!(run.exit, VcpuExit::Halt);
    assert_eq!(*hv.reads.lock().unwrap(), vec![vec![1, 2, 3, 4], vec![0, 0]]);
    assert_eq!(run.stats.count("mmio"), 3);
    assert_eq!(run.stats.count("halt"), 1);
}

#[test]
fn timeout_cancels_a_spinning_vcpu() {
    let hv = MockHv::new(vec![Step::Out { port: 0x3F8, data: vec![b'x'] }, Step::Spin]);
    let mut m = machine(&hv);
    let out = serial_on_com1(&mut m);

    let started = Instant::now();
    let run = m.run_until_halt(|_| Ok(()), Duration::from_millis(50)).unwrap();
    let waited = started.elapsed();

    assert_eq!(run.exit, VcpuExit::Canceled);
    assert!(run.timed_out);
    assert!(waited >= Duration::from_millis(50), "returned early after {waited:?}");
    assert!(waited < LONG, "timeout not enforced, waited {waited:?}");
    assert_eq!(out.contents(), b"x");
    assert_eq!(run.stats.count("canceled"), 1);
    assert_eq!(run.stats.count("port_io"), 1);
}

#[test]
fn guest_that_halts_before_the_timeout_is_not_reported_as_timed_out() {
    let hv = MockHv::new(vec![Step::Exit(VcpuExit::Shutdown)]);
    let m = machine(&hv);
    let run = m.run_until_halt(|_| Ok(()), LONG).unwrap();
    assert_eq!(run.exit, VcpuExit::Shutdown);
    assert!(!run.timed_out);
}

#[test]
fn serviced_exits_keep_running_until_halt() {
    let hv = MockHv::new(vec![
        Step::Exit(VcpuExit::InterruptWindow),
        Step::Exit(VcpuExit::MsrAccess(0x174)),
        Step::Exit(VcpuExit::Cpuid(0x8000_0008)),
        Step::Exit(VcpuExit::Halt),
    ]);
    let m = machine(&hv);

    let run = m.run_until_halt(|_| Ok(()), LONG).unwrap();

    assert_eq!(run.exit, VcpuExit::Halt);
    assert_eq!(run.stats.count("interrupt_window"), 1);
    assert_eq!(run.stats.count("msr"), 1);
    assert_eq!(run.stats.count("cpuid"), 1);
}

#[test]
fn unknown_exits_are_returned_to_the_caller() {
    let hv = MockHv::new(vec![Step::Exit(VcpuExit::Other(42)), Step::Exit(VcpuExit::Halt)]);
    let m = machine(&hv);
    let run = m.run_until_halt(|_| Ok(()), LONG).unwrap();
    assert_eq!(run.exit, VcpuExit::Other(42));
    assert_eq!(run.stats.count("halt"), 0, "run should have stopped before the halt");
}

#[test]
fn setup_runs_before_the_guest_and_its_errors_are_returned() {
    let hv = MockHv::new(vec![Step::Exit(VcpuExit::Halt)]);
    let m = machine(&hv);
    let regs = StandardRegs { rip: 0x1000, rflags: 0x2, ..StandardRegs::default() };

    let run = m.run_until_halt(|vcpu| vcpu.set_regs(&regs), LONG).unwrap();
    assert_eq!(run.exit, VcpuExit::Halt);
    assert_eq!(*hv.regs_set.lock().unwrap(), vec![regs]);

    let hv = MockHv::new(vec![Step::Exit(VcpuExit::Halt)]);
    let m = machine(&hv);
    let err = m
        .run_until_halt(|_| Err(hv::Error::InvalidArgument("bad start state".into())), LONG)
        .unwrap_err();
    assert!(matches!(err, Error::Hv(hv::Error::InvalidArgument(_))), "{err:?}");
}

#[test]
fn machine_maps_ram_at_gpa_zero_with_rwx() {
    let hv = MockHv::default();
    let _m = machine(&hv);
    assert_eq!(*hv.mappings.lock().unwrap(), vec![(0, 1 << 20, MemFlags::RWX)]);
}

#[test]
fn machine_rejects_zero_vcpus_and_zero_memory() {
    let hv = MockHv::default();
    assert!(matches!(
        Machine::new(&hv, MachineConfig { mem_bytes: 1 << 20, vcpus: 0 }),
        Err(Error::InvalidConfig(_))
    ));
    assert!(matches!(
        Machine::new(&hv, MachineConfig { mem_bytes: 0, vcpus: 1 }),
        Err(Error::InvalidConfig(_))
    ));
}

#[test]
fn stats_snapshot_renders_a_table() {
    let hv = MockHv::new(vec![Step::Out { port: 0x3F8, data: vec![b'a'] }, Step::Exit(VcpuExit::Halt)]);
    let mut m = machine(&hv);
    let _out = serial_on_com1(&mut m);
    let run = m.run_until_halt(|_| Ok(()), LONG).unwrap();

    let table = run.stats.to_string();
    assert!(table.contains("port_io"), "{table}");
    assert!(table.contains("exits/s"), "{table}");
    assert!(run.stats.rate("port_io") >= 0.0);
}
