//! High Precision Event Timer (HPET), per the IA-PC HPET spec 1.0a and modelled
//! on QEMU's `hw/timer/hpet.c`.
//!
//! One 1 KiB MMIO window at [`HPET_BASE`]: general capabilities, general
//! configuration, general interrupt status, the 64-bit main counter (100 MHz,
//! 10 ns period) and three comparators.
//!
//! Choices the spec leaves open:
//! - `Tn_INT_ROUTE_CAP` advertises IOAPIC pins [`INT_ROUTE_PINS`] (20??3) for
//!   every timer. Other `Tn_INT_ROUTE_CNF` values are rejected: the write to
//!   that field is ignored. The reset route is 0, which is not in the set, so
//!   an unprogrammed comparator asserts nothing.
//! - Level-triggered: a match sets the timer's status bit. The line is asserted
//!   while the status bit and `Tn_INT_ENB_CNF` are both set. W1C on the status
//!   bit deasserts it. The status bit is set on a match even when
//!   `Tn_INT_ENB_CNF` is clear; only the line is gated by it.
//! - Edge-triggered: a match pulses the line when `Tn_INT_ENB_CNF` is set. The
//!   status bit is not used and reads 0.
//! - Timer 0 and timer 1 are routed to the legacy lines when `LEG_RT_CNF` is set
//!   (regardless of their route field).
//! - A write to the main counter while ENABLE_CNF is set is ignored.
//! - FSB interrupt delivery is not supported: `Tn_FSB_EN_CNF` reads 0 and the
//!   FSB route registers read 0 and ignore writes.
//! - A 32-bit mode (`Tn_32MODE_CNF`) compares only the low 32 bits of the counter
//!   and comparator, so matches wrap at 2^32.
//!
//! Locking and timers follow the same rules as [`crate::acpi_pm`]: `TimerQueue`
//! calls and IRQ lines are made with the device lock held, so a `TimerQueue`
//! must not run callbacks inline from `schedule`, nor block in `cancel`.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::MmioDevice;
use crate::irq::IrqLine;
use crate::time::{Clock, TimerId, TimerQueue};

/// Guest-physical base of the HPET register window.
pub const HPET_BASE: u64 = 0xFED0_0000;
/// Size of the HPET register window.
pub const HPET_LEN: u64 = 0x400;
/// Number of comparators (timers).
pub const HPET_NUM_TIMERS: usize = 3;
/// IOAPIC pins a timer may route to through `Tn_INT_ROUTE_CNF`.
pub const INT_ROUTE_PINS: [u32; 4] = [20, 21, 22, 23];

const HPET_VENDOR_ID: u64 = 0x8086;
const HPET_REVISION: u64 = 1;
/// Counter period in femtoseconds: 10 ns, i.e. 100 MHz.
const HPET_PERIOD_FS: u64 = 10_000_000;
/// Nanoseconds per counter tick.
const TICK_NS: u128 = 10;

// Register offsets.
const REG_CAP: u64 = 0x000;
const REG_CONFIG: u64 = 0x010;
const REG_ISR: u64 = 0x020;
const REG_COUNTER: u64 = 0x0F0;
const TIMERS_OFFSET: u64 = 0x100;
const TIMER_STRIDE: u64 = 0x20;
// Per-timer register offsets (within a timer's stride).
const TN_CONFIG: u64 = 0x00;
const TN_COMPARATOR: u64 = 0x08;

// General configuration bits.
const CFG_ENABLE: u64 = 1 << 0;
const CFG_LEG_RT: u64 = 1 << 1;
const CFG_WRITABLE: u64 = CFG_ENABLE | CFG_LEG_RT;

// Timer configuration bits.
const TN_INT_TYPE_LEVEL: u64 = 1 << 1;
const TN_INT_ENB: u64 = 1 << 2;
const TN_TYPE_PERIODIC: u64 = 1 << 3;
const TN_PER_INT_CAP: u64 = 1 << 4;
const TN_SIZE_CAP: u64 = 1 << 5;
/// Write-only, self-clearing: the next comparator write sets the accumulator
/// without changing the periodic increment. Reads 0.
const TN_VAL_SET: u64 = 1 << 6;
const TN_32MODE: u64 = 1 << 8;
const TN_ROUTE_SHIFT: u32 = 9;
const TN_ROUTE_MASK: u64 = 0x1F << TN_ROUTE_SHIFT;
const TN_CONFIG_WRITABLE: u64 =
    TN_INT_TYPE_LEVEL | TN_INT_ENB | TN_TYPE_PERIODIC | TN_32MODE | TN_ROUTE_MASK;

/// Bits 32..=63 of `Tn_CONFIG`: the set of IOAPIC pins this timer may route to.
const fn route_cap() -> u64 {
    let mut caps: u64 = 0;
    let mut i = 0;
    while i < INT_ROUTE_PINS.len() {
        caps |= 1u64 << (32 + INT_ROUTE_PINS[i]);
        i += 1;
    }
    caps
}
const TN_INT_ROUTE_CAP: u64 = route_cap();

/// General capabilities and ID (REG_CAP).
const CAP_VALUE: u64 = HPET_REVISION
    | (((HPET_NUM_TIMERS as u64) - 1) << 8)
    | (1 << 13) // 64-bit counter
    | (1 << 15) // legacy replacement capable
    | (HPET_VENDOR_ID << 16)
    | (HPET_PERIOD_FS << 32);

/// The IRQ lines the HPET drives.
pub struct HpetIrqs {
    /// Timer 0 in legacy replacement mode: ISA IRQ0 (GSI 2 on Q35).
    pub legacy_timer0: Arc<dyn IrqLine>,
    /// Timer 1 in legacy replacement mode: ISA IRQ8 (GSI 8 on Q35).
    pub legacy_timer1: Arc<dyn IrqLine>,
    /// IOAPIC input lines reachable through `Tn_INT_ROUTE_CNF`, as
    /// `(IOAPIC pin, line)`. A timer routed to a pin not listed here asserts
    /// nothing. Only pins in [`INT_ROUTE_PINS`] are ever selected.
    pub routed: Vec<(u32, Arc<dyn IrqLine>)>,
}

/// The HPET as an MMIO device.
pub struct Hpet {
    shared: Arc<Shared>,
}

struct Shared {
    clock: Arc<dyn Clock>,
    queue: Arc<dyn TimerQueue>,
    irqs: HpetIrqs,
    state: Mutex<State>,
}

struct State {
    /// ENABLE_CNF. The counter runs and comparators are armed only while set.
    enabled: bool,
    /// LEG_RT_CNF.
    legacy: bool,
    /// Counter value at `base_time`, in ticks. Unbounded: reads truncate to 64 bits.
    counter_base: u128,
    /// Guest time at which `counter_base` applied (while enabled).
    base_time: Duration,
    /// General interrupt status: bit n for timer n (level-triggered only).
    isr: u64,
    comparators: [Comparator; HPET_NUM_TIMERS],
    /// The line each timer currently holds high (level mode).
    driven: [Option<Arc<dyn IrqLine>>; HPET_NUM_TIMERS],
}

#[derive(Default)]
struct Comparator {
    /// Writable `Tn_CONFIG` bits.
    config: u64,
    /// `Tn_COMPARATOR` register: the next value to match.
    value: u64,
    /// Periodic increment. Set by comparator writes in periodic mode.
    period: u64,
    /// `TN_VAL_SET` was written; the next comparator write sets only `value`.
    val_set: bool,
    /// A `TN_VAL_SET` write just programmed `value`; the immediately following
    /// comparator write in periodic mode updates only `period` without clobbering
    /// `value` (Intel HPET spec §2.3.9.2.2; used by Linux `hpet_set_periodic`).
    period_follows: bool,
    /// Bumped on every (re)arm or cancel, so stale callbacks do nothing.
    generation: u64,
    timer: Option<TimerId>,
    /// Absolute counter tick (unbounded) of the pending match.
    target: u128,
}

impl Hpet {
    /// An HPET with the counter halted and all registers at reset values.
    pub fn new(clock: Arc<dyn Clock>, queue: Arc<dyn TimerQueue>, irqs: HpetIrqs) -> Self {
        Self {
            shared: Arc::new(Shared {
                clock,
                queue,
                irqs,
                state: Mutex::new(State::new()),
            }),
        }
    }
}

impl MmioDevice for Hpet {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let now = self.shared.clock.now();
        let st = self.shared.lock();
        let mut reg = u64::MAX;
        let mut value = 0;
        for (i, byte) in data.iter_mut().enumerate() {
            let addr = offset + i as u64;
            let r = addr & !7;
            if r != reg {
                reg = r;
                value = self.shared.read_reg(&st, now, r);
            }
            *byte = (value >> ((addr & 7) * 8)) as u8;
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let now = self.shared.clock.now();
        let mut st = self.shared.lock();
        let mut i = 0;
        while i < data.len() {
            let reg = (offset + i as u64) & !7;
            let mut value = 0u64;
            let mut mask = 0u64;
            while i < data.len() && ((offset + i as u64) & !7) == reg {
                let shift = ((offset + i as u64) & 7) * 8;
                value |= u64::from(data[i]) << shift;
                mask |= 0xFF << shift;
                i += 1;
            }
            self.shared.write_reg(&mut st, now, reg, value, mask);
        }
    }
}

impl State {
    fn new() -> Self {
        Self {
            enabled: false,
            legacy: false,
            counter_base: 0,
            base_time: Duration::ZERO,
            isr: 0,
            comparators: Default::default(),
            driven: std::array::from_fn(|_| None),
        }
    }

    /// Main counter at guest time `now`, in ticks (unbounded).
    fn counter(&self, now: Duration) -> u128 {
        if self.enabled {
            let elapsed = now.saturating_sub(self.base_time).as_nanos();
            self.counter_base + elapsed / TICK_NS
        } else {
            self.counter_base
        }
    }

    /// Comparison modulus for timer `n`: 2^32 in 32-bit mode, else 2^64.
    fn modulus(&self, n: usize) -> u128 {
        if self.comparators[n].config & TN_32MODE != 0 {
            1 << 32
        } else {
            1 << 64
        }
    }

    /// Guest time at which the counter reaches tick `tick`, or `None` if that
    /// is beyond the range of `Duration`.
    fn time_of(&self, tick: u128) -> Option<Duration> {
        let delta = tick.checked_sub(self.counter_base)?;
        let ns = self.base_time.as_nanos() + delta * TICK_NS;
        Some(Duration::from_nanos(u64::try_from(ns).ok()?))
    }
}

/// `(timer index, field offset)` for a register inside a timer's block.
fn timer_field(reg: u64) -> Option<(usize, u64)> {
    let rel = reg.checked_sub(TIMERS_OFFSET)?;
    let n = (rel / TIMER_STRIDE) as usize;
    if n < HPET_NUM_TIMERS {
        Some((n, rel % TIMER_STRIDE))
    } else {
        None
    }
}

fn general_config(st: &State) -> u64 {
    let mut v = 0;
    if st.enabled {
        v |= CFG_ENABLE;
    }
    if st.legacy {
        v |= CFG_LEG_RT;
    }
    v
}

/// Replace the old line in `slot` with `want`, deasserting the old line and
/// asserting the new one as needed.
fn set_driven(slot: &mut Option<Arc<dyn IrqLine>>, want: Option<Arc<dyn IrqLine>>) {
    let same = match (&*slot, &want) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    };
    if same {
        return;
    }
    if let Some(old) = slot.take() {
        old.set_level(false);
    }
    if let Some(new) = &want {
        new.set_level(true);
    }
    *slot = want;
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The line timer `n` asserts, from its route (or legacy replacement).
    fn route_line(&self, st: &State, n: usize) -> Option<Arc<dyn IrqLine>> {
        if st.legacy && n < 2 {
            let line = if n == 0 {
                &self.irqs.legacy_timer0
            } else {
                &self.irqs.legacy_timer1
            };
            return Some(Arc::clone(line));
        }
        let pin = ((st.comparators[n].config & TN_ROUTE_MASK) >> TN_ROUTE_SHIFT) as u32;
        self.irqs
            .routed
            .iter()
            .find(|(p, _)| *p == pin)
            .map(|(_, line)| Arc::clone(line))
    }

    /// Bring every timer's line in line with its status, enable and type.
    fn sync_lines(&self, st: &mut State) {
        for n in 0..HPET_NUM_TIMERS {
            let config = st.comparators[n].config;
            let asserted = config & TN_INT_TYPE_LEVEL != 0
                && st.isr & (1u64 << n) != 0
                && config & TN_INT_ENB != 0;
            let want = if asserted { self.route_line(st, n) } else { None };
            set_driven(&mut st.driven[n], want);
        }
    }

    /// Cancel timer `n`'s pending match, if any.
    fn disarm(&self, st: &mut State, n: usize) {
        let c = &mut st.comparators[n];
        c.generation += 1;
        if let Some(id) = c.timer.take() {
            self.queue.cancel(id);
        }
    }

    /// Schedule timer `n` to match at absolute counter tick `target`.
    fn arm(self: &Arc<Self>, st: &mut State, n: usize, target: u128) {
        self.disarm(st, n);
        if !st.enabled {
            return;
        }
        // An edge-triggered timer whose interrupt is off does nothing a guest can see when it matches: no status bit, no
        // pulse. Linux shuts its HPET clock event down this way once the local APIC timer takes over, but leaves the
        // periodic bit set, and a 1 kHz match that nobody wants cost about 2.5 % of a host core. Writing the timer's
        // configuration arms it again (`write_timer_config`).
        let config = st.comparators[n].config;
        if config & TN_INT_TYPE_LEVEL == 0 && config & TN_INT_ENB == 0 {
            return;
        }
        let Some(deadline) = st.time_of(target) else {
            return;
        };
        let generation = st.comparators[n].generation;
        let me = Arc::clone(self);
        let id = self
            .queue
            .schedule(deadline, Box::new(move || me.on_match(n, generation)));
        let c = &mut st.comparators[n];
        c.timer = Some(id);
        c.target = target;
    }

    /// Schedule timer `n` for the first match of its comparator after the
    /// current counter value (modular, so a comparator behind the counter
    /// matches after wrapping).
    fn arm_from_counter(self: &Arc<Self>, st: &mut State, n: usize, now: Duration) {
        let modulus = st.modulus(n);
        let counter = st.counter(now);
        let value = u128::from(st.comparators[n].value) % modulus;
        let ahead = (value + modulus - counter % modulus) % modulus;
        // Equal to the counter counts as a full wrap ahead.
        let ahead = if ahead == 0 { modulus } else { ahead };
        self.arm(st, n, counter + ahead);
    }

    /// Timer callback, run on the timer thread.
    fn on_match(self: &Arc<Self>, n: usize, generation: u64) {
        let mut st = self.lock();
        if !st.enabled || st.comparators[n].generation != generation {
            return;
        }
        let modulus = st.modulus(n);
        let c = &mut st.comparators[n];
        c.timer = None;
        let target = c.target;
        let config = c.config;
        let period = c.period;
        if config & TN_TYPE_PERIODIC != 0 && period != 0 {
            c.value = ((u128::from(c.value) + u128::from(period)) % modulus) as u64;
            self.arm(&mut st, n, target + u128::from(period));
        }

        if config & TN_INT_TYPE_LEVEL != 0 {
            st.isr |= 1u64 << n;
            self.sync_lines(&mut st);
        } else if config & TN_INT_ENB != 0
            && let Some(line) = self.route_line(&st, n)
        {
            line.pulse();
        }
    }

    fn read_reg(&self, st: &State, now: Duration, reg: u64) -> u64 {
        match reg {
            REG_CAP => CAP_VALUE,
            REG_CONFIG => general_config(st),
            REG_ISR => st.isr,
            REG_COUNTER => st.counter(now) as u64,
            _ => match timer_field(reg) {
                Some((n, TN_CONFIG)) => {
                    st.comparators[n].config
                        | TN_PER_INT_CAP
                        | TN_SIZE_CAP
                        | TN_INT_ROUTE_CAP
                }
                Some((n, TN_COMPARATOR)) => st.comparators[n].value,
                _ => 0,
            },
        }
    }

    /// Write `value` masked by `mask` to the 8-byte register at `reg`.
    fn write_reg(self: &Arc<Self>, st: &mut State, now: Duration, reg: u64, value: u64, mask: u64) {
        match reg {
            REG_CONFIG => self.write_general_config(st, now, value, mask),
            REG_ISR => {
                // Write-1-to-clear; only the three timer bits exist.
                st.isr &= !(value & mask & 0x7);
                self.sync_lines(st);
            }
            REG_COUNTER => {
                // Only writable while halted.
                if !st.enabled {
                    let cur = st.counter(now) as u64;
                    st.counter_base = u128::from((cur & !mask) | (value & mask));
                }
            }
            _ => {
                if let Some((n, field)) = timer_field(reg) {
                    match field {
                        TN_CONFIG => self.write_timer_config(st, now, n, value, mask),
                        TN_COMPARATOR => self.write_comparator(st, now, n, value, mask),
                        _ => {}
                    }
                }
            }
        }
    }

    fn write_general_config(self: &Arc<Self>, st: &mut State, now: Duration, value: u64, mask: u64) {
        let old = general_config(st);
        let new = ((old & !mask) | (value & mask)) & CFG_WRITABLE;
        let running = new & CFG_ENABLE != 0;
        if st.enabled && !running {
            // Freeze the counter and stop every comparator.
            st.counter_base = st.counter(now);
            st.enabled = false;
            for n in 0..HPET_NUM_TIMERS {
                self.disarm(st, n);
            }
        } else if !st.enabled && running {
            st.base_time = now;
            st.enabled = true;
            for n in 0..HPET_NUM_TIMERS {
                self.arm_from_counter(st, n, now);
            }
        }
        st.legacy = new & CFG_LEG_RT != 0;
        self.sync_lines(st);
    }

    fn write_timer_config(
        self: &Arc<Self>,
        st: &mut State,
        now: Duration,
        n: usize,
        value: u64,
        mask: u64,
    ) {
        let old = st.comparators[n].config;
        let mut config = ((old & !mask) | (value & mask)) & TN_CONFIG_WRITABLE;
        let route = ((config & TN_ROUTE_MASK) >> TN_ROUTE_SHIFT) as u32;
        if !INT_ROUTE_PINS.contains(&route) {
            if route != ((old & TN_ROUTE_MASK) >> TN_ROUTE_SHIFT) as u32 {
                log::warn!("HPET: timer {n} route {route} not in INT_ROUTE_CAP; ignored");
            }
            config = (config & !TN_ROUTE_MASK) | (old & TN_ROUTE_MASK);
        }
        if mask & TN_VAL_SET != 0 && value & TN_VAL_SET != 0 {
            st.comparators[n].val_set = true;
            st.comparators[n].period_follows = false;
        }
        st.comparators[n].config = config;
        if config & TN_TYPE_PERIODIC == 0 {
            st.comparators[n].period_follows = false;
        }
        if config & TN_INT_TYPE_LEVEL == 0 {
            // Edge mode has no status bit.
            st.isr &= !(1u64 << n);
        }
        self.arm_from_counter(st, n, now);
        self.sync_lines(st);
    }

    fn write_comparator(
        self: &Arc<Self>,
        st: &mut State,
        now: Duration,
        n: usize,
        value: u64,
        mask: u64,
    ) {
        let c = &mut st.comparators[n];
        let periodic = c.config & TN_TYPE_PERIODIC != 0;
        let mode32 = c.config & TN_32MODE != 0;

        if periodic && c.val_set {
            // First write after TN_VAL_SET: set comparator value directly; next write sets period.
            c.value = (c.value & !mask) | (value & mask);
            c.val_set = false;
            c.period_follows = true;
            self.arm_from_counter(st, n, now);
            return;
        }

        if periodic && c.period_follows {
            // Second write in Linux's periodic sequence: update period only without clobbering `value`.
            let mut period = (c.period & !mask) | (value & mask);
            if mode32 {
                period &= u64::from(u32::MAX);
            }
            c.period = period;
            c.period_follows = false;
            return;
        }

        let new = (c.value & !mask) | (value & mask);
        if periodic {
            c.period = if mode32 { new & u64::from(u32::MAX) } else { new };
        }
        c.value = new;
        c.val_set = false;
        self.arm_from_counter(st, n, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    #[derive(Default)]
    struct TestClock(Mutex<Duration>);

    impl TestClock {
        fn set(&self, t: Duration) {
            *self.0.lock().unwrap() = t;
        }
    }

    impl Clock for TestClock {
        fn now(&self) -> Duration {
            *self.0.lock().unwrap()
        }
    }

    struct Pending {
        id: TimerId,
        deadline: Duration,
        callback: Box<dyn FnOnce() + Send>,
    }

    /// Manual timer queue: callbacks run only when the test advances time.
    struct TestTimers {
        clock: Arc<TestClock>,
        next_id: AtomicU64,
        pending: Mutex<Vec<Pending>>,
    }

    impl TestTimers {
        fn pending_count(&self) -> usize {
            self.pending.lock().unwrap().len()
        }

        /// Runs due callbacks in deadline order (with the clock set to each
        /// deadline), then leaves the clock at `t`.
        fn advance_to(&self, t: Duration) {
            loop {
                let due = {
                    let mut pending = self.pending.lock().unwrap();
                    let idx = pending
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| p.deadline <= t)
                        .min_by_key(|(_, p)| p.deadline)
                        .map(|(i, _)| i);
                    idx.map(|i| pending.remove(i))
                };
                let Some(p) = due else { break };
                if p.deadline > self.clock.now() {
                    self.clock.set(p.deadline);
                }
                (p.callback)();
            }
            self.clock.set(t);
        }
    }

    impl TimerQueue for TestTimers {
        fn schedule(&self, deadline: Duration, callback: Box<dyn FnOnce() + Send>) -> TimerId {
            let id = TimerId(self.next_id.fetch_add(1, Ordering::SeqCst));
            self.pending.lock().unwrap().push(Pending { id, deadline, callback });
            id
        }

        fn cancel(&self, id: TimerId) {
            self.pending.lock().unwrap().retain(|p| p.id != id);
        }
    }

    #[derive(Default)]
    struct TestLine {
        level: AtomicBool,
        rising: AtomicUsize,
    }

    impl TestLine {
        fn level(&self) -> bool {
            self.level.load(Ordering::SeqCst)
        }

        fn rising(&self) -> usize {
            self.rising.load(Ordering::SeqCst)
        }
    }

    impl IrqLine for TestLine {
        fn set_level(&self, asserted: bool) {
            let was = self.level.swap(asserted, Ordering::SeqCst);
            if asserted && !was {
                self.rising.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    struct World {
        clock: Arc<TestClock>,
        timers: Arc<TestTimers>,
        legacy0: Arc<TestLine>,
        legacy1: Arc<TestLine>,
        pin20: Arc<TestLine>,
        hpet: Hpet,
    }

    fn world() -> World {
        let clock = Arc::new(TestClock::default());
        let timers = Arc::new(TestTimers {
            clock: Arc::clone(&clock),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(Vec::new()),
        });
        let legacy0 = Arc::new(TestLine::default());
        let legacy1 = Arc::new(TestLine::default());
        let pin20 = Arc::new(TestLine::default());
        let pin20_line: Arc<dyn IrqLine> = pin20.clone();
        let irqs = HpetIrqs {
            legacy_timer0: legacy0.clone(),
            legacy_timer1: legacy1.clone(),
            routed: vec![(20, pin20_line)],
        };
        let hpet = Hpet::new(clock.clone(), timers.clone(), irqs);
        World { clock, timers, legacy0, legacy1, pin20, hpet }
    }

    fn rd64(h: &Hpet, off: u64) -> u64 {
        let mut b = [0u8; 8];
        h.read(off, &mut b);
        u64::from_le_bytes(b)
    }

    fn wr64(h: &Hpet, off: u64, value: u64) {
        h.write(off, &value.to_le_bytes());
    }

    fn tcfg(n: u64) -> u64 {
        TIMERS_OFFSET + n * TIMER_STRIDE + TN_CONFIG
    }

    fn tcmp(n: u64) -> u64 {
        TIMERS_OFFSET + n * TIMER_STRIDE + TN_COMPARATOR
    }

    fn route(pin: u64) -> u64 {
        pin << TN_ROUTE_SHIFT
    }

    #[test]
    fn capabilities_identify_a_three_timer_64bit_hpet() {
        let w = world();
        let cap = rd64(&w.hpet, REG_CAP);
        assert_eq!(cap & 0xFF, 1, "revision");
        assert_eq!((cap >> 8) & 0x1F, 2, "last timer index");
        assert_ne!(cap & (1 << 13), 0, "64-bit counter");
        assert_ne!(cap & (1 << 15), 0, "legacy replacement");
        assert_eq!((cap >> 16) & 0xFFFF, 0x8086, "vendor");
        assert_eq!(cap >> 32, 10_000_000, "10 ns period");
    }

    #[test]
    fn timer_capabilities_advertise_periodic_64bit_and_pins_20_to_23() {
        let w = world();
        for n in 0..3 {
            let cfg = rd64(&w.hpet, tcfg(n));
            assert_ne!(cfg & TN_PER_INT_CAP, 0);
            assert_ne!(cfg & TN_SIZE_CAP, 0);
            assert_eq!(cfg & TN_FSB_EN_BIT, 0, "FSB unsupported");
            assert_eq!(cfg >> 32, 0x00F0_0000, "route cap: pins 20..=23");
        }
    }

    const TN_FSB_EN_BIT: u64 = 1 << 14;

    #[test]
    fn counter_progresses_halts_and_is_writable_only_while_halted() {
        let w = world();
        wr64(&w.hpet, REG_CONFIG, CFG_ENABLE);
        w.clock.set(Duration::from_millis(1));
        assert_eq!(rd64(&w.hpet, REG_COUNTER), 100_000);

        wr64(&w.hpet, REG_CONFIG, 0);
        w.clock.set(Duration::from_millis(5));
        assert_eq!(rd64(&w.hpet, REG_COUNTER), 100_000, "halted counter is frozen");

        wr64(&w.hpet, REG_COUNTER, 42);
        assert_eq!(rd64(&w.hpet, REG_COUNTER), 42);

        wr64(&w.hpet, REG_CONFIG, CFG_ENABLE);
        w.clock.set(Duration::from_micros(5010));
        assert_eq!(rd64(&w.hpet, REG_COUNTER), 42 + 1000);

        // Ignored while running.
        wr64(&w.hpet, REG_COUNTER, 7);
        assert_eq!(rd64(&w.hpet, REG_COUNTER), 42 + 1000);
    }

    #[test]
    fn one_shot_64bit_comparator_fires_once_on_level_line() {
        let w = world();
        wr64(&w.hpet, tcfg(0), TN_INT_TYPE_LEVEL | TN_INT_ENB | route(20));
        wr64(&w.hpet, REG_CONFIG, CFG_ENABLE);
        wr64(&w.hpet, tcmp(0), 1000); // 10 繕s

        w.timers.advance_to(Duration::from_micros(9));
        assert_eq!(w.pin20.rising(), 0);

        w.timers.advance_to(Duration::from_micros(10));
        assert_eq!(w.pin20.rising(), 1);
        assert!(w.pin20.level());
        assert_eq!(rd64(&w.hpet, REG_ISR), 1);

        w.timers.advance_to(Duration::from_millis(1));
        assert_eq!(w.pin20.rising(), 1, "one-shot does not repeat");
        assert_eq!(w.timers.pending_count(), 0);
        assert_eq!(rd64(&w.hpet, tcmp(0)), 1000, "one-shot comparator unchanged");
    }

    #[test]
    fn periodic_edge_comparator_pulses_once_per_period() {
        let w = world();
        // Edge, periodic, enabled, pin 20.
        wr64(&w.hpet, tcfg(0), TN_INT_ENB | TN_TYPE_PERIODIC | route(20));
        wr64(&w.hpet, REG_CONFIG, CFG_ENABLE);
        wr64(&w.hpet, tcmp(0), 100); // period 1 µs; first match at 1 µs

        w.timers.advance_to(Duration::from_nanos(5_500));
        assert_eq!(w.pin20.rising(), 5);
        assert_eq!(rd64(&w.hpet, tcmp(0)), 600, "accumulator advanced 5 periods");
        assert_eq!(rd64(&w.hpet, REG_ISR), 0, "edge mode has no status bit");
    }

    #[test]
    fn a_periodic_edge_timer_with_its_interrupt_off_schedules_nothing_until_it_is_enabled_again() {
        let w = world();
        // What Linux leaves behind when the local APIC timer takes over: periodic, interrupt enable cleared.
        wr64(&w.hpet, REG_CONFIG, CFG_ENABLE);
        wr64(&w.hpet, tcfg(0), TN_TYPE_PERIODIC | route(20));
        wr64(&w.hpet, tcmp(0), 100);
        assert_eq!(w.timers.pending.lock().unwrap().len(), 0, "nothing to wake the timer thread for");
        w.timers.advance_to(Duration::from_micros(10));
        assert_eq!(w.pin20.rising(), 0);

        // Linux then programs the comparator again, from the counter (1000 ticks at 10 µs).
        wr64(&w.hpet, tcfg(0), TN_INT_ENB | TN_TYPE_PERIODIC | route(20));
        wr64(&w.hpet, tcmp(0), 1_100);
        assert_eq!(w.timers.pending.lock().unwrap().len(), 1, "armed again");
        w.timers.advance_to(Duration::from_micros(12));
        assert!(w.pin20.rising() >= 1);
    }

    #[test]
    fn linux_val_set_periodic_sequence_preserves_initial_comparator() {
        let w = world();
        wr64(&w.hpet, REG_CONFIG, CFG_ENABLE | CFG_LEG_RT);
        // Advance main counter past the period value (e.g. counter = 500_000, period = 100_000).
        w.timers.advance_to(Duration::from_millis(5));
        assert_eq!(rd64(&w.hpet, REG_COUNTER), 500_000);

        // Linux hpet_set_periodic: write TN_VAL_SET | PERIODIC | 32MODE | INT_ENB,
        // then write (cnt + period) to comparator, then write (period) to comparator.
        wr64(&w.hpet, tcfg(0), TN_VAL_SET | TN_TYPE_PERIODIC | TN_32MODE | TN_INT_ENB);
        w.hpet.write(tcmp(0), &600_000u32.to_le_bytes()); // initial match at 6 ms
        w.hpet.write(tcmp(0), &100_000u32.to_le_bytes()); // period = 1 ms (must NOT clobber 600_000!)

        assert_eq!(rd64(&w.hpet, tcmp(0)), 600_000);
        w.timers.advance_to(Duration::from_millis(10) + Duration::from_micros(500));
        assert_eq!(w.legacy0.rising(), 5, "should fire at 6, 7, 8, 9, 10 ms");
    }

    #[test]
    fn comparator_32bit_mode_wraps_at_2_pow_32() {
        let w = world();
        wr64(&w.hpet, REG_COUNTER, 0xFFFF_FFF0); // halted, so writable
        wr64(
            &w.hpet,
            tcfg(0),
            TN_32MODE | TN_INT_TYPE_LEVEL | TN_INT_ENB | route(20),
        );
        wr64(&w.hpet, tcmp(0), 0x10);
        wr64(&w.hpet, REG_CONFIG, CFG_ENABLE);

        // 0x10 is 0x20 ticks ahead of 0xFFFF_FFF0 once the low 32 bits wrap.
        w.timers.advance_to(Duration::from_nanos(319));
        assert_eq!(w.pin20.rising(), 0);
        w.timers.advance_to(Duration::from_nanos(320));
        assert_eq!(w.pin20.rising(), 1);
    }

    #[test]
    fn comparator_64bit_mode_does_not_match_after_a_32bit_wrap() {
        let w = world();
        wr64(&w.hpet, REG_COUNTER, 0xFFFF_FFF0);
        wr64(&w.hpet, tcfg(0), TN_INT_TYPE_LEVEL | TN_INT_ENB | route(20));
        wr64(&w.hpet, tcmp(0), 0x10);
        wr64(&w.hpet, REG_CONFIG, CFG_ENABLE);

        w.timers.advance_to(Duration::from_millis(1));
        assert_eq!(w.pin20.rising(), 0);
        assert_eq!(w.timers.pending_count(), 0);
    }

    #[test]
    fn level_without_enable_sets_status_but_holds_line_low_until_enabled() {
        let w = world();
        wr64(&w.hpet, tcfg(0), TN_INT_TYPE_LEVEL | route(20));
        wr64(&w.hpet, REG_CONFIG, CFG_ENABLE);
        wr64(&w.hpet, tcmp(0), 100);
        w.timers.advance_to(Duration::from_micros(1));
        assert_eq!(rd64(&w.hpet, REG_ISR), 1);
        assert!(!w.pin20.level());

        // Enabling the interrupt asserts the still-pending level.
        wr64(&w.hpet, tcfg(0), TN_INT_TYPE_LEVEL | TN_INT_ENB | route(20));
        assert!(w.pin20.level());
        assert_eq!(w.pin20.rising(), 1);
    }

    #[test]
    fn isr_is_write_one_to_clear_and_deasserts_level_line() {
        let w = world();
        wr64(&w.hpet, tcfg(0), TN_INT_TYPE_LEVEL | TN_INT_ENB | route(20));
        wr64(&w.hpet, REG_CONFIG, CFG_ENABLE);
        wr64(&w.hpet, tcmp(0), 100);
        w.timers.advance_to(Duration::from_micros(1));
        assert!(w.pin20.level());

        // Writing 0 changes nothing.
        w.hpet.write(REG_ISR, &0u32.to_le_bytes());
        assert_eq!(rd64(&w.hpet, REG_ISR), 1);

        w.hpet.write(REG_ISR, &1u32.to_le_bytes());
        assert_eq!(rd64(&w.hpet, REG_ISR), 0);
        assert!(!w.pin20.level());
    }

    #[test]
    fn legacy_replacement_routes_timers_0_and_1_to_isa_lines() {
        let w = world();
        wr64(&w.hpet, REG_CONFIG, CFG_ENABLE | CFG_LEG_RT);
        // Route fields are set to pin 20 but legacy mode ignores them.
        wr64(&w.hpet, tcfg(0), TN_INT_TYPE_LEVEL | TN_INT_ENB | route(20));
        wr64(&w.hpet, tcfg(1), TN_INT_TYPE_LEVEL | TN_INT_ENB | route(20));
        wr64(&w.hpet, tcmp(0), 1000); // 10 繕s ??IRQ0
        wr64(&w.hpet, tcmp(1), 2000); // 20 繕s ??IRQ8

        w.timers.advance_to(Duration::from_micros(10));
        assert_eq!(w.legacy0.rising(), 1);
        assert_eq!(w.legacy1.rising(), 0);
        assert_eq!(w.pin20.rising(), 0);

        w.timers.advance_to(Duration::from_micros(20));
        assert_eq!(w.legacy1.rising(), 1);
        assert_eq!(w.pin20.rising(), 0);
    }

    #[test]
    fn route_outside_int_route_cap_is_rejected() {
        let w = world();
        wr64(&w.hpet, tcfg(0), TN_INT_TYPE_LEVEL | TN_INT_ENB | route(5));
        let cfg = rd64(&w.hpet, tcfg(0));
        assert_eq!((cfg & TN_ROUTE_MASK) >> TN_ROUTE_SHIFT, 0, "route kept at reset value");

        wr64(&w.hpet, REG_CONFIG, CFG_ENABLE);
        wr64(&w.hpet, tcmp(0), 100);
        w.timers.advance_to(Duration::from_micros(1));
        // Status is still set; no line is reachable.
        assert_eq!(rd64(&w.hpet, REG_ISR), 1);
        assert_eq!(w.pin20.rising(), 0);
        assert_eq!(w.legacy0.rising(), 0);
    }

    #[test]
    fn comparator_accepts_8_32_and_64_bit_accesses() {
        let w = world();
        w.hpet.write(tcmp(0), &0x0000_0002u32.to_le_bytes());
        w.hpet.write(tcmp(0) + 4, &0x0000_0001u32.to_le_bytes());
        assert_eq!(rd64(&w.hpet, tcmp(0)), 0x1_0000_0002);

        let mut b = [0u8; 1];
        w.hpet.read(tcmp(0) + 1, &mut b);
        assert_eq!(b[0], 0);
        w.hpet.read(tcmp(0), &mut b);
        assert_eq!(b[0], 0x02);

        // The high dword alone is writable as a 4-byte access.
        w.hpet.write(tcmp(0) + 4, &0x0000_0003u32.to_le_bytes());
        assert_eq!(rd64(&w.hpet, tcmp(0)), 0x3_0000_0002);
    }
}
