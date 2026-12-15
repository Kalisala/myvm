//! Lock-free VM exit statistics.
//!
//! Each vCPU owns a cache-line-aligned block of relaxed atomic counters. The
//! hot path adds to one counter per exit and a few timing sums. Readers take
//! a [`StatsSnapshot`], which sums the counters without stopping any vCPU.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use hv::VcpuExit;

/// Number of exit reasons, one per [`VcpuExit`] variant.
pub const REASON_COUNT: usize = 10;

/// Stable names of the exit reasons, indexed like [`reason_index`]. Each entry
/// equals `VcpuExit::name()` for the matching variant; a unit test checks this.
pub const REASON_NAMES: [&str; REASON_COUNT] = [
    "port_io",
    "mmio",
    "halt",
    "shutdown",
    "canceled",
    "interrupt_window",
    "msr",
    "cpuid",
    "apic_eoi",
    "other",
];

fn reason_index(exit: &VcpuExit) -> usize {
    match exit {
        VcpuExit::PortIo => 0,
        VcpuExit::Mmio => 1,
        VcpuExit::Halt => 2,
        VcpuExit::Shutdown => 3,
        VcpuExit::Canceled => 4,
        VcpuExit::InterruptWindow => 5,
        VcpuExit::MsrAccess(_) => 6,
        VcpuExit::Cpuid(_) => 7,
        VcpuExit::ApicEoi(_) => 8,
        VcpuExit::Other(_) => 9,
    }
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Counters for one vCPU. Aligned to a cache line so vCPUs do not share lines.
#[repr(align(64))]
pub(crate) struct VcpuCounters {
    exits: [AtomicU64; REASON_COUNT],
    /// Time inside `Vcpu::run`, including device handlers.
    run_ns: AtomicU64,
    /// Time inside device handlers. A subset of `run_ns`.
    handler_ns: AtomicU64,
    /// Time between `Vcpu::run` calls: the run loop's own bookkeeping.
    outside_ns: AtomicU64,
}

impl VcpuCounters {
    fn new() -> Self {
        Self {
            exits: std::array::from_fn(|_| AtomicU64::new(0)),
            run_ns: AtomicU64::new(0),
            handler_ns: AtomicU64::new(0),
            outside_ns: AtomicU64::new(0),
        }
    }

    #[inline]
    pub(crate) fn record_exit(&self, exit: &VcpuExit) {
        self.exits[reason_index(exit)].fetch_add(1, Relaxed);
    }

    #[inline]
    pub(crate) fn add_run(&self, d: Duration) {
        self.run_ns.fetch_add(nanos(d), Relaxed);
    }

    #[inline]
    pub(crate) fn add_handler(&self, d: Duration) {
        self.handler_ns.fetch_add(nanos(d), Relaxed);
    }

    #[inline]
    pub(crate) fn add_outside(&self, d: Duration) {
        self.outside_ns.fetch_add(nanos(d), Relaxed);
    }
}

/// Per-vCPU exit counters and timing for one machine.
pub struct ExitStats {
    started: Instant,
    vcpus: Box<[VcpuCounters]>,
}

impl ExitStats {
    /// Counters for `vcpus` vCPUs. The rate window starts now.
    pub fn new(vcpus: usize) -> Self {
        Self {
            started: Instant::now(),
            vcpus: (0..vcpus).map(|_| VcpuCounters::new()).collect(),
        }
    }

    pub(crate) fn vcpu(&self, index: usize) -> &VcpuCounters {
        &self.vcpus[index]
    }

    /// Sum all vCPUs' counters. Does not block the vCPUs.
    pub fn snapshot(&self) -> StatsSnapshot {
        snapshot_of(self.started, &self.vcpus)
    }

    /// Counters of vCPU `index` alone, over the same rate window as [`ExitStats::snapshot`].
    pub fn snapshot_vcpu(&self, index: usize) -> StatsSnapshot {
        snapshot_of(self.started, std::slice::from_ref(&self.vcpus[index]))
    }
}

fn snapshot_of(started: Instant, vcpus: &[VcpuCounters]) -> StatsSnapshot {
    let mut snap = StatsSnapshot {
        elapsed: started.elapsed(),
        total_exits: 0,
        exits: [0; REASON_COUNT],
        run_time: Duration::ZERO,
        handler_time: Duration::ZERO,
        outside_run_time: Duration::ZERO,
    };
    let (mut run, mut handler, mut outside) = (0u64, 0u64, 0u64);
    for v in vcpus {
        for (total, counter) in snap.exits.iter_mut().zip(&v.exits) {
            let n = counter.load(Relaxed);
            *total += n;
            snap.total_exits += n;
        }
        run = run.saturating_add(v.run_ns.load(Relaxed));
        handler = handler.saturating_add(v.handler_ns.load(Relaxed));
        outside = outside.saturating_add(v.outside_ns.load(Relaxed));
    }
    snap.run_time = Duration::from_nanos(run);
    snap.handler_time = Duration::from_nanos(handler);
    snap.outside_run_time = Duration::from_nanos(outside);
    snap
}

/// A point-in-time copy of the exit statistics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatsSnapshot {
    /// Time since the [`ExitStats`] was created; the window for rates.
    pub elapsed: Duration,
    pub total_exits: u64,
    /// Exit count per reason, indexed like the stable names
    /// (`port_io`, `mmio`, `halt`, ...). Use [`StatsSnapshot::count`] to look up by name.
    pub exits: [u64; REASON_COUNT],
    /// Time inside `Vcpu::run`, including device handlers.
    pub run_time: Duration,
    /// Time inside device handlers; a subset of `run_time`.
    pub handler_time: Duration,
    /// VMM run-loop time between `Vcpu::run` calls.
    pub outside_run_time: Duration,
}

impl StatsSnapshot {
    /// Exit count for the reason called `reason` (a `VcpuExit::name()`). Zero if unknown.
    pub fn count(&self, reason: &str) -> u64 {
        REASON_NAMES
            .iter()
            .position(|&name| name == reason)
            .map_or(0, |i| self.exits[i])
    }

    /// Exits per second for `reason`, over [`StatsSnapshot::elapsed`].
    pub fn rate(&self, reason: &str) -> f64 {
        per_second(self.count(reason), self.elapsed)
    }

    /// Exits per second for all reasons.
    pub fn total_rate(&self) -> f64 {
        per_second(self.total_exits, self.elapsed)
    }
}

fn per_second(count: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs > 0.0 { count as f64 / secs } else { 0.0 }
}

impl fmt::Display for StatsSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{:<18}{:>12}{:>14}", "exit reason", "count", "exits/s")?;
        for (name, &count) in REASON_NAMES.iter().zip(&self.exits) {
            writeln!(f, "{name:<18}{count:>12}{:>14.1}", per_second(count, self.elapsed))?;
        }
        writeln!(f, "{:<18}{:>12}{:>14.1}", "total", self.total_exits, self.total_rate())?;
        writeln!(
            f,
            "time in Vcpu::run {:>10.3} ms (device handlers {:.3} ms)",
            self.run_time.as_secs_f64() * 1e3,
            self.handler_time.as_secs_f64() * 1e3,
        )?;
        write!(f, "time outside run  {:>10.3} ms", self.outside_run_time.as_secs_f64() * 1e3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_exits() -> [VcpuExit; REASON_COUNT] {
        [
            VcpuExit::PortIo,
            VcpuExit::Mmio,
            VcpuExit::Halt,
            VcpuExit::Shutdown,
            VcpuExit::Canceled,
            VcpuExit::InterruptWindow,
            VcpuExit::MsrAccess(0x10),
            VcpuExit::Cpuid(1),
            VcpuExit::ApicEoi(0x30),
            VcpuExit::Other(7),
        ]
    }

    #[test]
    fn reason_table_matches_exit_names() {
        for exit in all_exits() {
            assert_eq!(REASON_NAMES[reason_index(&exit)], exit.name());
        }
    }

    #[test]
    fn counts_are_keyed_by_exit_name() {
        let stats = ExitStats::new(1);
        let v = stats.vcpu(0);
        v.record_exit(&VcpuExit::PortIo);
        v.record_exit(&VcpuExit::PortIo);
        v.record_exit(&VcpuExit::Halt);
        v.record_exit(&VcpuExit::Cpuid(0));

        let snap = stats.snapshot();
        assert_eq!(snap.count("port_io"), 2);
        assert_eq!(snap.count("halt"), 1);
        assert_eq!(snap.count("cpuid"), 1);
        assert_eq!(snap.count("mmio"), 0);
        assert_eq!(snap.count("no_such_reason"), 0);
        assert_eq!(snap.total_exits, 4);
    }

    #[test]
    fn snapshot_sums_across_vcpus() {
        let stats = ExitStats::new(3);
        for i in 0..3 {
            stats.vcpu(i).record_exit(&VcpuExit::Mmio);
            stats.vcpu(i).add_run(Duration::from_micros(10));
            stats.vcpu(i).add_handler(Duration::from_micros(4));
            stats.vcpu(i).add_outside(Duration::from_micros(1));
        }
        let snap = stats.snapshot();
        assert_eq!(snap.count("mmio"), 3);
        assert_eq!(snap.total_exits, 3);
        assert_eq!(snap.run_time, Duration::from_micros(30));
        assert_eq!(snap.handler_time, Duration::from_micros(12));
        assert_eq!(snap.outside_run_time, Duration::from_micros(3));
    }

    #[test]
    fn per_vcpu_snapshot_counts_only_that_vcpu() {
        let stats = ExitStats::new(2);
        stats.vcpu(0).record_exit(&VcpuExit::Halt);
        stats.vcpu(1).record_exit(&VcpuExit::PortIo);
        stats.vcpu(1).record_exit(&VcpuExit::PortIo);
        assert_eq!(stats.snapshot_vcpu(0).total_exits, 1);
        assert_eq!(stats.snapshot_vcpu(1).count("port_io"), 2);
        assert_eq!(stats.snapshot_vcpu(0).count("port_io"), 0);
        assert_eq!(stats.snapshot().total_exits, 3);
    }

    #[test]
    fn display_lists_every_reason_and_timings() {
        let stats = ExitStats::new(1);
        stats.vcpu(0).record_exit(&VcpuExit::PortIo);
        let text = stats.snapshot().to_string();
        for name in REASON_NAMES {
            assert!(text.contains(name), "missing {name} in:\n{text}");
        }
        assert!(text.contains("total"));
        assert!(text.contains("Vcpu::run"));
        assert!(text.contains("outside run"));
    }
}
