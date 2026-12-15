//! Built-in self test: boots a tiny real-mode guest that prints a greeting to
//! COM1 and halts. Exercises the bus, the UART, the run loop and exit stats
//! end to end on a real hypervisor.

mod hello_program;

use std::sync::Arc;
use std::time::Duration;

use devices::{COM1_BASE, COM1_LEN, SharedBuffer, Serial16550};
use hv::{Hypervisor, StandardRegs, Vcpu, VcpuExit, real_mode_segment};

use crate::{Machine, MachineConfig, Result, StatsSnapshot};

pub use hello_program::{LOAD_ADDR, MESSAGE, MESSAGE_ADDR, PROGRAM};

/// Guest RAM for the self test: 1 MiB, enough for the real-mode address space.
const HELLO_MEM_BYTES: u64 = 1 << 20;

/// Upper bound on the self test. It normally finishes in well under a millisecond.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// What the self test observed.
#[derive(Debug)]
pub struct SelftestReport {
    /// Bytes the guest wrote to COM1.
    pub serial_output: Vec<u8>,
    /// The exit that stopped the guest. A passing run ends in `Halt`.
    pub exit: VcpuExit,
    pub timed_out: bool,
    pub stats: StatsSnapshot,
}

/// Build a 1 vCPU, 1 MiB machine with COM1 capturing into a buffer, run the
/// hello program until it halts, and return what it printed and the exit stats.
///
/// Errors cover setup and hypervisor failures. A guest that never halts
/// returns `Ok` with `timed_out: true` after [`HELLO_TIMEOUT`].
pub fn hello<H: Hypervisor>(hv: &H) -> Result<SelftestReport> {
    let mut machine = Machine::new(hv, MachineConfig { mem_bytes: HELLO_MEM_BYTES, vcpus: 1 })?;
    machine.memory_mut().load(LOAD_ADDR, PROGRAM)?;

    let serial_out = SharedBuffer::new();
    let uart = Arc::new(Serial16550::new(Box::new(serial_out.clone())));
    machine.bus_mut().add_pio(COM1_BASE, COM1_LEN, uart)?;

    let run = machine.run_until_halt(real_mode_start, HELLO_TIMEOUT)?;
    Ok(SelftestReport {
        serial_output: serial_out.contents(),
        exit: run.exit,
        timed_out: run.timed_out,
        stats: run.stats,
    })
}

/// Reset state for 16-bit real mode: CS=0 with IP=0x1000, DS/ES/SS=0,
/// SP=0x8000, CR0=ET only (PE clear), IF clear.
fn real_mode_start<V: Vcpu>(vcpu: &mut V) -> hv::Result<()> {
    let mut sregs = vcpu.get_sregs()?;
    sregs.cs = real_mode_segment(0, true);
    sregs.ds = real_mode_segment(0, false);
    sregs.es = real_mode_segment(0, false);
    sregs.ss = real_mode_segment(0, false);
    sregs.cr0 = 0x10;
    vcpu.set_sregs(&sregs)?;

    let regs = StandardRegs {
        rip: LOAD_ADDR,
        rsp: 0x8000,
        rflags: 0x2,
        ..StandardRegs::default()
    };
    vcpu.set_regs(&regs)
}
