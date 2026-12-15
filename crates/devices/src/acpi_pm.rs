//! ICH9 ACPI power-management block: PM1 status/enable/control, PM timer,
//! GPE0 and SMI registers. Register map follows the ICH9 datasheet and QEMU's
//! `hw/acpi/core.c` and `hw/acpi/ich9.c`.
//!
//! The block is one [`PioDevice`] covering `PMBASE..PMBASE + PM_LEN`. The LPC
//! bridge relocates it when the guest writes PMBASE; this device only sees
//! offsets inside the block.
//!
//! - **SCI** ([`IrqLine`], level, active high): asserted while
//!   `PM1a_STS & PM1a_EN` or `GPE0_STS & GPE0_EN` is non-zero.
//! - **PM timer**: 24-bit, 3.579545 MHz, derived from [`Clock`], read-only.
//!   While `TMR_EN` is set, a [`TimerQueue`] callback fires at every multiple
//!   of 2^23 ticks (bit 23 flips) and sets `TMR_STS`.
//! - **Sleep**: writing `SLP_EN` calls `on_sleep` with the state that `SLP_TYP`
//!   selects (see [`SLP_TYP_TABLE`]). `SLP_EN` always reads as 0. Unknown
//!   `SLP_TYP` values do nothing.
//! - **SMI_EN / SMI_STS**: stored only, since there is no SMM. SMI_STS is W1C.
//!
//! Locking: one mutex guards the registers. The SCI line and the
//! [`TimerQueue`] are called with it held, so a `TimerQueue` must not run
//! callbacks inline from `schedule`, and `cancel` must not block on a running
//! callback. `on_sleep` runs with the lock released.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::PioDevice;
use crate::irq::IrqLine;
use crate::time::{Clock, TimerId, TimerQueue};

/// Size of the PM register block: `PMBASE..PMBASE + PM_LEN`.
pub const PM_LEN: u64 = 0x80;

/// PM1a event block offset (PM1a_STS, then PM1a_EN).
pub const PM1A_EVT_OFFSET: u64 = 0x00;
/// PM1a event block length in bytes, as the FADT reports it.
pub const PM1A_EVT_LEN: u8 = 4;
/// PM1a control block offset (PM1a_CNT).
pub const PM1A_CNT_OFFSET: u64 = 0x04;
/// PM1a control block length in bytes, as the FADT reports it.
pub const PM1A_CNT_LEN: u8 = 2;
/// PM timer offset.
pub const PM_TMR_OFFSET: u64 = 0x08;
/// PM timer length in bytes, as the FADT reports it.
pub const PM_TMR_LEN: u8 = 4;
/// GPE0 block offset (8 status bytes, then 8 enable bytes).
pub const GPE0_OFFSET: u64 = 0x20;
/// GPE0 block length in bytes, as the FADT reports it.
pub const GPE0_LEN: u8 = 16;

/// PM1a_STS (16-bit, W1C), offset.
pub const PM1A_STS_OFFSET: u64 = 0x00;
/// PM1a_EN (16-bit), offset.
pub const PM1A_EN_OFFSET: u64 = 0x02;
/// GPE0_STS (8 bytes, W1C), offset.
pub const GPE0_STS_OFFSET: u64 = 0x20;
/// GPE0_EN (8 bytes), offset.
pub const GPE0_EN_OFFSET: u64 = 0x28;
/// SMI_EN (32-bit, stored), offset.
pub const SMI_EN_OFFSET: u64 = 0x30;
/// SMI_STS (32-bit, W1C), offset.
pub const SMI_STS_OFFSET: u64 = 0x34;

/// Number of GPE0 events (8 status bytes ? 8 bits).
pub const GPE0_EVENTS: u8 = 64;

// PM1a_STS bits.
pub const PM1_TMR_STS: u16 = 1 << 0;
pub const PM1_BM_STS: u16 = 1 << 4;
pub const PM1_GBL_STS: u16 = 1 << 5;
pub const PM1_PWRBTN_STS: u16 = 1 << 8;
pub const PM1_SLPBTN_STS: u16 = 1 << 9;
pub const PM1_RTC_STS: u16 = 1 << 10;
pub const PM1_PCIEXP_WAK_STS: u16 = 1 << 14;
pub const PM1_WAK_STS: u16 = 1 << 15;

// PM1a_EN bits.
pub const PM1_TMR_EN: u16 = 1 << 0;
pub const PM1_GBL_EN: u16 = 1 << 5;
pub const PM1_PWRBTN_EN: u16 = 1 << 8;
pub const PM1_SLPBTN_EN: u16 = 1 << 9;
pub const PM1_RTC_EN: u16 = 1 << 10;
pub const PM1_PCIEXP_EN: u16 = 1 << 14;

// PM1a_CNT bits.
pub const PM1_SCI_EN: u16 = 1 << 0;
pub const PM1_BM_RLD: u16 = 1 << 1;
pub const PM1_GBL_RLS: u16 = 1 << 2;
/// First bit of the 3-bit SLP_TYP field.
pub const PM1_SLP_TYP_SHIFT: u16 = 10;
pub const PM1_SLP_TYP_MASK: u16 = 0x7 << PM1_SLP_TYP_SHIFT;
/// Writing 1 starts the sleep transition selected by SLP_TYP. Reads as 0.
pub const PM1_SLP_EN: u16 = 1 << 13;

/// SLP_TYP value for S5 (soft off) on Q35/ICH9, as QEMU's DSDT uses it.
pub const SLP_TYP_S5: u8 = 0;
/// SLP_TYP value for S3 (suspend to RAM), as QEMU's DSDT uses it.
pub const SLP_TYP_S3: u8 = 1;

/// Sleep states the guest can request through PM1a_CNT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepState {
    /// S3: suspend to RAM.
    S3,
    /// S5: soft off.
    S5,
}

/// SLP_TYP value ??sleep state. Any SLP_TYP not listed here is ignored.
pub const SLP_TYP_TABLE: [(u8, SleepState); 2] = [
    (SLP_TYP_S5, SleepState::S5),
    (SLP_TYP_S3, SleepState::S3),
];

// Byte-level access masks. Bits outside a mask are not stored (or, for
// W1C, have no effect).
const STS_LO_MASK: u8 = (PM1_TMR_STS | PM1_BM_STS | PM1_GBL_STS) as u8;
const STS_HI_MASK: u8 = ((PM1_PWRBTN_STS | PM1_SLPBTN_STS | PM1_RTC_STS | PM1_PCIEXP_WAK_STS | PM1_WAK_STS) >> 8) as u8;
const EN_LO_MASK: u8 = (PM1_TMR_EN | PM1_GBL_EN) as u8;
const EN_HI_MASK: u8 = ((PM1_PWRBTN_EN | PM1_SLPBTN_EN | PM1_RTC_EN | PM1_PCIEXP_EN) >> 8) as u8;
const CNT_LO_MASK: u8 = (PM1_SCI_EN | PM1_BM_RLD | PM1_GBL_RLS) as u8;
/// SLP_TYP bits within PM1a_CNT byte 1 (bits 10..=12 of the register).
const CNT_HI_SLP_TYP_MASK: u8 = (PM1_SLP_TYP_MASK >> 8) as u8;
/// SLP_EN within PM1a_CNT byte 1 (bit 13 of the register).
const CNT_HI_SLP_EN: u8 = (PM1_SLP_EN >> 8) as u8;
const PWRBTN_STS_HI: u8 = (PM1_PWRBTN_STS >> 8) as u8;
const TMR_STS_LO: u8 = PM1_TMR_STS as u8;
const TMR_EN_LO: u8 = PM1_TMR_EN as u8;

/// PM timer frequency in Hz (ACPI: 3.579545 MHz).
pub const PM_TIMER_HZ: u64 = 3_579_545;
const PM_TIMER_MASK: u64 = 0xFF_FFFF;
/// The overflow event happens each time bit 23 flips: every 2^23 ticks.
const OVERFLOW_SHIFT: u32 = 23;

/// Index of the PM byte that holds PM1a_CNT bits 8..=15.
const CNT_HI: usize = 0x05;

/// The ICH9 ACPI PM block as a port-I/O device.
pub struct AcpiPm {
    shared: Arc<Shared>,
}

struct Shared {
    clock: Arc<dyn Clock>,
    timers: Arc<dyn TimerQueue>,
    sci: Arc<dyn IrqLine>,
    on_sleep: Box<dyn Fn(SleepState) + Send + Sync>,
    inner: Mutex<Inner>,
}

struct Inner {
    regs: [u8; PM_LEN as usize],
    sci_asserted: bool,
    /// Bumped whenever the overflow timer is cancelled, so a callback that
    /// already fired but has not yet taken the lock becomes a no-op.
    tmr_generation: u64,
    tmr_timer: Option<TimerId>,
}

impl AcpiPm {
    /// A PM block with all registers at 0. `sci` is the SCI line (ISA IRQ9 /
    /// GSI 9 on Q35). `on_sleep` runs on the thread that wrote PM1a_CNT.
    pub fn new(
        clock: Arc<dyn Clock>,
        timers: Arc<dyn TimerQueue>,
        sci: Arc<dyn IrqLine>,
        on_sleep: Box<dyn Fn(SleepState) + Send + Sync>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                clock,
                timers,
                sci,
                on_sleep,
                inner: Mutex::new(Inner {
                    regs: [0; PM_LEN as usize],
                    sci_asserted: false,
                    tmr_generation: 0,
                    tmr_timer: None,
                }),
            }),
        }
    }

    /// Latch a power-button press: sets PWRBTN_STS and updates the SCI.
    pub fn press_power_button(&self) {
        let mut inner = self.shared.lock();
        inner.regs[PM1A_STS_OFFSET as usize + 1] |= PWRBTN_STS_HI;
        self.shared.update_sci(&mut inner);
    }

    /// Latch a GPE0 event: sets status bit `index` (0..64) and updates the SCI.
    pub fn trigger_gpe(&self, index: u8) {
        if index >= GPE0_EVENTS {
            log::warn!("ACPI PM: GPE0 index {index} out of range");
            return;
        }
        let mut inner = self.shared.lock();
        inner.regs[GPE0_STS_OFFSET as usize + usize::from(index / 8)] |= 1 << (index % 8);
        self.shared.update_sci(&mut inner);
    }
}

impl PioDevice for AcpiPm {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let now = self.shared.clock.now();
        let inner = self.shared.lock();
        for (i, byte) in data.iter_mut().enumerate() {
            let o = offset + i as u64;
            *byte = if o >= PM_LEN {
                0
            } else if (PM_TMR_OFFSET..PM_TMR_OFFSET + 4).contains(&o) {
                pm_timer_value(now).to_le_bytes()[(o - PM_TMR_OFFSET) as usize]
            } else {
                inner.regs[o as usize]
            };
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let now = self.shared.clock.now();
        let sleep = {
            let mut inner = self.shared.lock();
            let mut sleep_requested = false;
            for (i, &value) in data.iter().enumerate() {
                let o = offset + i as u64;
                if o >= PM_LEN {
                    break;
                }
                let o = o as usize;
                match byte_access(o) {
                    Access::W1c(mask) => inner.regs[o] &= !(value & mask),
                    Access::Rw(mask) => inner.regs[o] = (inner.regs[o] & !mask) | (value & mask),
                    Access::Ro => {}
                }
                if o == CNT_HI && value & CNT_HI_SLP_EN != 0 {
                    sleep_requested = true;
                }
            }
            self.shared.sync_tmr(&mut inner, now);
            self.shared.update_sci(&mut inner);
            if sleep_requested {
                sleep_state(inner.regs[CNT_HI])
            } else {
                None
            }
        };
        if let Some(state) = sleep {
            (self.shared.on_sleep)(state);
        }
    }
}

enum Access {
    /// Write-1-to-clear; the mask lists the bits that are W1C.
    W1c(u8),
    /// Stored read/write; the mask lists the stored bits.
    Rw(u8),
    /// Read-only or reserved; reads 0 (or the derived value) and ignores writes.
    Ro,
}

fn byte_access(o: usize) -> Access {
    match o {
        0x00 => Access::W1c(STS_LO_MASK),
        0x01 => Access::W1c(STS_HI_MASK),
        0x02 => Access::Rw(EN_LO_MASK),
        0x03 => Access::Rw(EN_HI_MASK),
        0x04 => Access::Rw(CNT_LO_MASK),
        0x05 => Access::Rw(CNT_HI_SLP_TYP_MASK),
        0x20..=0x27 => Access::W1c(0xFF),
        0x28..=0x2F => Access::Rw(0xFF),
        // SMI_EN: stored. SMI_STS: W1C.
        0x30..=0x33 => Access::Rw(0xFF),
        0x34..=0x37 => Access::W1c(0xFF),
        _ => Access::Ro,
    }
}

/// The sleep state selected by the SLP_TYP bits of PM1a_CNT byte 1.
fn sleep_state(cnt_hi: u8) -> Option<SleepState> {
    let typ = (cnt_hi & CNT_HI_SLP_TYP_MASK) >> 2;
    let state = SLP_TYP_TABLE.iter().find(|(t, _)| *t == typ).map(|(_, s)| *s);
    if state.is_none() {
        log::warn!("ACPI PM: unsupported SLP_TYP {typ}");
    }
    state
}

/// PM timer ticks since the clock started (not masked to 24 bits).
fn ticks_at(now: Duration) -> u64 {
    (now.as_nanos() * u128::from(PM_TIMER_HZ) / 1_000_000_000) as u64
}

/// The 24-bit PM timer value at `now`.
fn pm_timer_value(now: Duration) -> u32 {
    (ticks_at(now) & PM_TIMER_MASK) as u32
}

/// The earliest time at or after `ticks` ticks (rounded up to whole ns).
fn time_of_ticks(ticks: u64) -> Duration {
    let ns = (u128::from(ticks) * 1_000_000_000).div_ceil(u128::from(PM_TIMER_HZ));
    Duration::new((ns / 1_000_000_000) as u64, (ns % 1_000_000_000) as u32)
}

/// The next time after `now` at which bit 23 of the PM timer flips.
fn next_overflow(now: Duration) -> Duration {
    let boundary = ((ticks_at(now) >> OVERFLOW_SHIFT) + 1) << OVERFLOW_SHIFT;
    time_of_ticks(boundary)
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Recompute the SCI level from the status and enable registers.
    fn update_sci(&self, inner: &mut Inner) {
        let r = &inner.regs;
        let pm1_sts = u16::from_le_bytes([r[0], r[1]]);
        let pm1_en = u16::from_le_bytes([r[2], r[3]]);
        let gpe_pending = (0..8).any(|i| {
            r[GPE0_STS_OFFSET as usize + i] & r[GPE0_EN_OFFSET as usize + i] != 0
        });
        let level = (pm1_sts & pm1_en) != 0 || gpe_pending;
        if level != inner.sci_asserted {
            self.sci.set_level(level);
            inner.sci_asserted = level;
        }
    }

    /// Start or stop the overflow timer to match TMR_EN.
    fn sync_tmr(self: &Arc<Self>, inner: &mut Inner, now: Duration) {
        let enabled = inner.regs[PM1A_EN_OFFSET as usize] & TMR_EN_LO != 0;
        if !enabled {
            inner.tmr_generation += 1;
            if let Some(id) = inner.tmr_timer.take() {
                self.timers.cancel(id);
            }
        } else if inner.tmr_timer.is_none() {
            let deadline = next_overflow(now);
            let generation = inner.tmr_generation;
            let me = Arc::clone(self);
            let id = self
                .timers
                .schedule(deadline, Box::new(move || me.on_tmr_overflow(generation)));
            inner.tmr_timer = Some(id);
        }
    }

    fn on_tmr_overflow(self: &Arc<Self>, generation: u64) {
        let now = self.clock.now();
        let mut inner = self.lock();
        if inner.tmr_generation != generation {
            return;
        }
        inner.tmr_timer = None;
        inner.regs[PM1A_STS_OFFSET as usize] |= TMR_STS_LO;
        self.sync_tmr(&mut inner, now);
        self.update_sci(&mut inner);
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

        fn next_deadline(&self) -> Option<Duration> {
            self.pending.lock().unwrap().iter().map(|p| p.deadline).min()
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
        sci: Arc<TestLine>,
        sleeps: Arc<Mutex<Vec<SleepState>>>,
        pm: AcpiPm,
    }

    fn world() -> World {
        let clock = Arc::new(TestClock::default());
        let timers = Arc::new(TestTimers {
            clock: Arc::clone(&clock),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(Vec::new()),
        });
        let sci = Arc::new(TestLine::default());
        let sleeps = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&sleeps);
        let pm = AcpiPm::new(
            clock.clone(),
            timers.clone(),
            sci.clone(),
            Box::new(move |s| sink.lock().unwrap().push(s)),
        );
        World { clock, timers, sci, sleeps, pm }
    }

    fn rd(pm: &AcpiPm, off: u64, len: usize) -> u64 {
        let mut b = [0u8; 8];
        pm.read(off, &mut b[..len]);
        u64::from_le_bytes(b)
    }

    fn wr(pm: &AcpiPm, off: u64, value: u64, len: usize) {
        pm.write(off, &value.to_le_bytes()[..len]);
    }

    #[test]
    fn pm1_status_is_write_one_to_clear_and_drives_sci() {
        let w = world();
        w.pm.press_power_button();
        assert_eq!(rd(&w.pm, PM1A_STS_OFFSET, 2), u64::from(PM1_PWRBTN_STS));
        // Status pending but not enabled: SCI stays low.
        assert!(!w.sci.level());

        wr(&w.pm, PM1A_EN_OFFSET, u64::from(PM1_PWRBTN_EN), 2);
        assert!(w.sci.level());
        assert_eq!(w.sci.rising.load(Ordering::SeqCst), 1);

        // Writing 0 has no effect; unimplemented bits are ignored.
        wr(&w.pm, PM1A_STS_OFFSET, 0x0002, 2);
        assert_eq!(rd(&w.pm, PM1A_STS_OFFSET, 2), u64::from(PM1_PWRBTN_STS));
        assert!(w.sci.level());

        // Writing 1 clears it and deasserts the SCI.
        wr(&w.pm, PM1A_STS_OFFSET, u64::from(PM1_PWRBTN_STS), 2);
        assert_eq!(rd(&w.pm, PM1A_STS_OFFSET, 2), 0);
        assert!(!w.sci.level());
    }

    #[test]
    fn gpe0_status_and_enable_drive_sci() {
        let w = world();
        w.pm.trigger_gpe(3);
        assert_eq!(rd(&w.pm, GPE0_STS_OFFSET, 1), 0x08);
        assert!(!w.sci.level());

        wr(&w.pm, GPE0_EN_OFFSET, 0x08, 1);
        assert!(w.sci.level());

        wr(&w.pm, GPE0_STS_OFFSET, 0x08, 1);
        assert_eq!(rd(&w.pm, GPE0_STS_OFFSET, 1), 0);
        assert!(!w.sci.level());

        // Out-of-range events are ignored.
        w.pm.trigger_gpe(GPE0_EVENTS);
        assert_eq!(rd(&w.pm, GPE0_STS_OFFSET, 8), 0);
    }

    #[test]
    fn pm_timer_runs_at_3_579545_mhz_and_wraps_at_24_bits() {
        let w = world();
        w.clock.set(Duration::from_secs(1));
        assert_eq!(rd(&w.pm, PM_TMR_OFFSET, 4), PM_TIMER_HZ);

        // Just past a 24-bit wrap.
        w.clock.set(time_of_ticks((1 << 24) + 5));
        assert_eq!(rd(&w.pm, PM_TMR_OFFSET, 4), 5);
        assert_eq!(rd(&w.pm, PM_TMR_OFFSET, 1), 5);

        // Read-only: writes do not change it.
        wr(&w.pm, PM_TMR_OFFSET, 0, 4);
        assert_eq!(rd(&w.pm, PM_TMR_OFFSET, 4), 5);
    }

    #[test]
    fn tmr_overflow_is_scheduled_only_while_tmr_en_is_set() {
        let w = world();
        assert_eq!(w.timers.pending_count(), 0);

        wr(&w.pm, PM1A_EN_OFFSET, u64::from(PM1_TMR_EN), 2);
        assert_eq!(w.timers.pending_count(), 1);
        let deadline = w.timers.next_deadline().unwrap();
        assert_eq!(ticks_at(deadline), 1 << 23);

        w.timers.advance_to(deadline);
        assert_eq!(rd(&w.pm, PM1A_STS_OFFSET, 2) & u64::from(PM1_TMR_STS), u64::from(PM1_TMR_STS));
        assert!(w.sci.level());
        // Re-armed for the next flip of bit 23.
        assert_eq!(ticks_at(w.timers.next_deadline().unwrap()), 1 << 24);

        // Disabling cancels the pending callback; TMR_STS stays set until cleared.
        wr(&w.pm, PM1A_EN_OFFSET, 0, 2);
        assert_eq!(w.timers.pending_count(), 0);
        assert!(!w.sci.level());
        w.timers.advance_to(Duration::from_secs(10));
        assert_eq!(rd(&w.pm, PM1A_STS_OFFSET, 2) & u64::from(PM1_TMR_STS), u64::from(PM1_TMR_STS));
    }

    #[test]
    fn sleep_callback_receives_state_from_slp_typ() {
        let w = world();
        // SLP_TYP=S5 (0) with SLP_EN.
        wr(&w.pm, PM1A_CNT_OFFSET, u64::from(PM1_SLP_EN), 2);
        // SLP_TYP=S3 (1) with SLP_EN.
        wr(&w.pm, PM1A_CNT_OFFSET, u64::from(PM1_SLP_EN | (1 << PM1_SLP_TYP_SHIFT)), 2);
        // SLP_TYP=3 is not in the table: no callback.
        wr(&w.pm, PM1A_CNT_OFFSET, u64::from(PM1_SLP_EN | (3 << PM1_SLP_TYP_SHIFT)), 2);
        // SLP_TYP without SLP_EN: no callback, and SLP_EN is never stored.
        wr(&w.pm, PM1A_CNT_OFFSET, u64::from(1u16 << PM1_SLP_TYP_SHIFT), 2);
        assert_eq!(*w.sleeps.lock().unwrap(), vec![SleepState::S5, SleepState::S3]);
        assert_eq!(rd(&w.pm, PM1A_CNT_OFFSET, 2), u64::from(1u16 << PM1_SLP_TYP_SHIFT));
    }

    #[test]
    fn pm1_control_stores_sci_en_and_bm_rld() {
        let w = world();
        wr(&w.pm, PM1A_CNT_OFFSET, u64::from(PM1_SCI_EN | PM1_BM_RLD), 2);
        assert_eq!(rd(&w.pm, PM1A_CNT_OFFSET, 2), u64::from(PM1_SCI_EN | PM1_BM_RLD));
    }

    #[test]
    fn smi_enable_is_stored_without_smm() {
        let w = world();
        wr(&w.pm, SMI_EN_OFFSET, 0xA5A5_0001, 4);
        assert_eq!(rd(&w.pm, SMI_EN_OFFSET, 4), 0xA5A5_0001);
        assert!(!w.sci.level());
    }
}
