use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc::{self, RecvTimeoutError}};
use std::time::{Duration, Instant};

use devices::{Bus, HyperV};
use hv::{Hypervisor, IoHandler, MemFlags, Vcpu, VcpuExit, Vm, VmConfig};

use crate::stats::{ExitStats, StatsSnapshot, VcpuCounters};
use crate::{Error, GuestMemory, Result};

/// While waiting for a timed-out vCPU to leave `Vcpu::run`, cancel again at
/// this interval. A cancel that arrives between two runs can be lost, so
/// repeating it guarantees the vCPU eventually sees one.
const CANCEL_RETRY: Duration = Duration::from_millis(10);

/// Shape of a machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MachineConfig {
    /// Guest RAM size, rounded up to a whole page. Mapped at GPA 0.
    pub mem_bytes: u64,
    /// vCPUs the VM is created with. [`Machine::run_until_halt`] runs vCPU 0 only.
    pub vcpus: u32,
}

/// The vCPU type of a hypervisor backend.
pub type VcpuOf<H> = <<H as Hypervisor>::Vm as Vm>::Vcpu;

/// How a [`Machine::run_until_halt`] call ended.
#[derive(Clone, Copy, Debug)]
pub struct RunOutcome {
    /// The exit that stopped the run. `Halt` or `Shutdown` for a normal stop;
    /// `Canceled` after a timeout; otherwise the exit the run loop could not service.
    pub exit: VcpuExit,
    /// `true` if the timeout elapsed and the vCPU was cancelled.
    pub timed_out: bool,
    pub stats: StatsSnapshot,
}

/// A VM with its guest RAM and device bus.
pub struct Machine<H: Hypervisor> {
    // Declared before `memory` so the VM drops first: the hypervisor's mapping
    // of the RAM is gone before the host memory is unmapped.
    vm: H::Vm,
    memory: GuestMemory,
    bus: Bus,
    config: MachineConfig,
}

impl<H: Hypervisor> Machine<H> {
    /// Create the VM, allocate `cfg.mem_bytes` of RAM and map it at GPA 0 with
    /// read, write and execute permission. The bus starts empty.
    pub fn new(hv: &H, cfg: MachineConfig) -> Result<Self> {
        if cfg.vcpus == 0 {
            return Err(Error::InvalidConfig("at least one vCPU is required".into()));
        }
        let vm = hv.create_vm(&VmConfig { vcpu_count: cfg.vcpus, ..Default::default() })?;
        let memory = GuestMemory::new(cfg.mem_bytes)?;
        for (gpa, len, host) in memory.host_regions().collect::<Vec<_>>() {
            // SAFETY: `memory` is owned by the returned Machine, which drops `vm`
            // before `memory` (field order), so the host mapping outlives every
            // guest mapping of it. The allocation's address does not change when
            // the Machine is moved.
            unsafe { vm.map_memory(gpa, host, len, MemFlags::RWX)? };
        }
        Ok(Self { vm, memory, bus: Bus::new(), config: cfg })
    }

    pub fn config(&self) -> MachineConfig {
        self.config
    }

    pub fn memory(&self) -> &GuestMemory {
        &self.memory
    }

    /// Mutable RAM access, for loading images before the machine runs.
    pub fn memory_mut(&mut self) -> &mut GuestMemory {
        &mut self.memory
    }

    /// The device bus. Ranges can be added, removed and moved through `&self`,
    /// including while [`Machine::run_until_halt`] is running on another thread.
    pub fn bus(&self) -> &Bus {
        &self.bus
    }

    pub fn vm(&self) -> &H::Vm {
        &self.vm
    }

    /// Run vCPU 0 on its own thread until the guest halts or shuts down, or
    /// until `timeout` elapses. On timeout the vCPU is cancelled through
    /// [`hv::Vm::cancel_vcpu`] from the calling thread.
    ///
    /// `setup` sets the initial register state and runs before the first
    /// guest instruction. The vCPU is created on each call, so call this once
    /// per machine. A second call fails at vCPU creation.
    ///
    /// Port I/O and MMIO are served by the bus synchronously inside
    /// `Vcpu::run`; CPUID and MSR exits are completed by the backend. Only
    /// unknown (`Other`) exits end the run early and are returned in
    /// [`RunOutcome::exit`]. Interrupt windows and spurious cancels keep the
    /// loop going.
    pub fn run_until_halt(
        &self,
        setup: impl FnOnce(&mut VcpuOf<H>) -> hv::Result<()>,
        timeout: Duration,
    ) -> Result<RunOutcome> {
        let mut vcpu = self.vm.create_vcpu(0)?;
        setup(&mut vcpu)?;

        let stats = ExitStats::new(1);
        let counters = stats.vcpu(0);
        let stop = AtomicBool::new(false);
        let stop_ref = &stop;
        let bus: &Bus = &self.bus;
        let memory: &GuestMemory = &self.memory;

        let (result, timed_out) = std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            scope.spawn(move || {
                let result = run_vcpu(&mut vcpu, bus, memory, counters, stop_ref).map_err(Error::from);
                // The receiver only goes away if the caller panicked; nothing to do then.
                let _ = tx.send(result);
            });

            match rx.recv_timeout(timeout) {
                Ok(result) => (result, false),
                Err(RecvTimeoutError::Timeout) => {
                    // Set `stop` before cancelling so the loop reports the
                    // cancel as the end of the run rather than resuming.
                    stop_ref.store(true, Ordering::Release);
                    loop {
                        if let Err(e) = self.vm.cancel_vcpu(0) {
                            log::warn!("cancel_vcpu(0) failed while enforcing the run timeout: {e}");
                        }
                        match rx.recv_timeout(CANCEL_RETRY) {
                            Ok(result) => break (result, true),
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => {
                                break (Err(Error::VcpuThreadPanicked), true);
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => (Err(Error::VcpuThreadPanicked), false),
            }
        });

        let exit = result?;
        Ok(RunOutcome { exit, timed_out, stats: stats.snapshot() })
    }
}

/// vCPU run loop. Runs until a terminal exit (see [`Machine::run_until_halt`])
/// and records every exit and the time spent in and around `Vcpu::run`.
fn run_vcpu<V: Vcpu>(
    vcpu: &mut V,
    bus: &Bus,
    memory: &GuestMemory,
    counters: &VcpuCounters,
    stop: &AtomicBool,
) -> hv::Result<VcpuExit> {
    let io = Timed { bus, memory, rom: 0..0, hyperv: None, counters };
    let mut prev_end = Instant::now();
    loop {
        let start = Instant::now();
        counters.add_outside(start.saturating_duration_since(prev_end));

        let exit = vcpu.run(&io)?;

        let end = Instant::now();
        counters.add_run(end.saturating_duration_since(start));
        counters.record_exit(&exit);
        prev_end = end;

        match exit {
            VcpuExit::Halt | VcpuExit::Shutdown => return Ok(exit),
            VcpuExit::Canceled if stop.load(Ordering::Acquire) => return Ok(exit),
            // Unknown exits: re-entering would just repeat them, so return
            // them to the caller.
            VcpuExit::Other(_) => return Ok(exit),
            // The backend completes CPUID and MSR accesses itself (and
            // advances RIP) before reporting them, like port I/O and MMIO.
            VcpuExit::PortIo
            | VcpuExit::Mmio
            | VcpuExit::MsrAccess(_)
            | VcpuExit::Cpuid(_)
            | VcpuExit::ApicEoi(_)
            | VcpuExit::InterruptWindow
            | VcpuExit::Canceled => {}
        }
    }
}

/// The bus as seen by a vCPU, timing each device access.
///
/// MMIO exits are not always device accesses. WHPX's instruction emulator also
/// calls back for guest RAM: it fetches instruction bytes through the memory
/// callback whenever the exit context does not carry them. Those GPAs must read
/// and write RAM, not the bus (which has no entry there and would return 0xFF).
pub(crate) struct Timed<'a> {
    pub(crate) bus: &'a Bus,
    pub(crate) memory: &'a GuestMemory,
    /// Read-only part of guest memory (the firmware image). Writes are dropped,
    /// as on flash.
    pub(crate) rom: Range<hv::Gpa>,
    /// Optional Hyper-V CPUID/MSR provider.
    pub(crate) hyperv: Option<&'a Arc<HyperV>>,
    pub(crate) counters: &'a VcpuCounters,
}

impl IoHandler for Timed<'_> {
    fn pio_read(&self, port: u16, data: &mut [u8]) {
        let t = Instant::now();
        self.bus.pio_read(port, data);
        self.counters.add_handler(t.elapsed());
    }

    fn pio_write(&self, port: u16, data: &[u8]) {
        let t = Instant::now();
        self.bus.pio_write(port, data);
        self.counters.add_handler(t.elapsed());
    }

    fn mmio_read(&self, gpa: hv::Gpa, data: &mut [u8]) {
        let t = Instant::now();
        match self.memory.raw_span(gpa, data.len()) {
            // SAFETY: `raw_span` returns a pointer to `data.len()` bytes of live guest
            // RAM; `data` is a distinct host buffer, so the ranges do not overlap.
            Some(src) => unsafe { std::ptr::copy_nonoverlapping(src, data.as_mut_ptr(), data.len()) },
            None => self.bus.mmio_read(gpa, data),
        }
        self.counters.add_handler(t.elapsed());
    }

    fn mmio_write(&self, gpa: hv::Gpa, data: &[u8]) {
        let t = Instant::now();
        let in_rom = gpa < self.rom.end && gpa.saturating_add(data.len() as u64) > self.rom.start;
        if !in_rom {
            match self.memory.raw_span(gpa, data.len()) {
                // SAFETY: as in `mmio_read`, with the copy going the other way.
                Some(dst) => unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len()) },
                None => self.bus.mmio_write(gpa, data),
            }
        }
        self.counters.add_handler(t.elapsed());
    }

    fn cpuid(&self, vcpu: u32, leaf: u32, subleaf: u32, regs: &mut [u32; 4]) {
        if let Some(hv) = self.hyperv {
            let t = Instant::now();
            hv.cpuid(vcpu, leaf, subleaf, regs);
            self.counters.add_handler(t.elapsed());
        }
    }

    fn msr_read(&self, vcpu: u32, msr: u32) -> Option<u64> {
        let hv = self.hyperv?;
        let t = Instant::now();
        let val = hv.msr_read(vcpu, msr);
        self.counters.add_handler(t.elapsed());
        val
    }

    fn msr_write(&self, vcpu: u32, msr: u32, val: u64) -> bool {
        let Some(hv) = self.hyperv else {
            return false;
        };
        let t = Instant::now();
        let handled = hv.msr_write(vcpu, msr, val);
        self.counters.add_handler(t.elapsed());
        handled
    }
}

#[cfg(test)]
mod timed_tests {
    use super::*;

    /// Regression: WHPX's emulator fetches instruction bytes through the MMIO
    /// callback. Reads inside RAM must return RAM contents (not 0xFF from the bus),
    /// writes to RAM must land, writes into the read-only range must be dropped,
    /// and addresses outside RAM must still reach the bus.
    #[test]
    fn ram_is_served_from_memory_and_only_other_addresses_reach_the_bus() {
        let mut memory = GuestMemory::new(0x2000).unwrap();
        memory.load(0x1000, &[1, 2, 3, 4]).unwrap();
        let bus = Bus::new();
        let stats = ExitStats::new(1);
        let io = Timed { bus: &bus, memory: &memory, rom: 0x1000..0x2000, hyperv: None, counters: stats.vcpu(0) };

        let mut buf = [0u8; 4];
        io.mmio_read(0x1000, &mut buf);
        assert_eq!(buf, [1, 2, 3, 4], "instruction-style read of RAM must return RAM bytes");

        io.mmio_write(0x1000, &[9]);
        let mut first = [0u8; 1];
        io.mmio_read(0x1000, &mut first);
        assert_eq!(first, [1], "writes into the read-only range are dropped");

        io.mmio_write(0x0, &[7, 8]);
        let mut low = [0u8; 2];
        io.mmio_read(0x0, &mut low);
        assert_eq!(low, [7, 8], "writes to RAM land in RAM");

        let mut outside = [0u8; 1];
        io.mmio_read(0x10_0000, &mut outside);
        assert_eq!(outside, [0xff], "outside RAM the bus answers, unmapped reads give 0xFF");
    }
}
