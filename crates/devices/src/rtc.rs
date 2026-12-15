//! MC146818 real-time clock with 128 bytes of CMOS RAM, on ports 0x70-0x71.
//!
//! Time registers are not ticked. The RTC stores a base (wall-clock seconds
//! at a clock instant) and derives every time register from [`Clock`]. Timer
//! events do the rest:
//!
//! * one callback per second sets the update-ended flag (UF) and checks the
//!   alarm (AF);
//! * while periodic interrupts are enabled, one callback per period sets PF.
//!
//! IRQ8 is a level: it is asserted while an enabled flag is pending and
//! deasserted by reading register C. Behaviour follows QEMU's
//! `hw/rtc/mc146818rtc.c`.
//!
//! Registration: [`Rtc`] at [`RTC_BASE`] with length [`RTC_LEN`] (0x70-0x71).

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::PioDevice;
use crate::irq::IrqLine;
use crate::time::{Clock, TimerId, TimerQueue};
use crate::timer_agenda::lock;

/// Index port (bit 7 is the NMI mask). The data port is `RTC_BASE + 1`.
pub const RTC_BASE: u16 = 0x70;
/// Number of RTC ports (0x70-0x71).
pub const RTC_LEN: u16 = 2;
/// ISA interrupt line of the RTC. The machine routes it to GSI 8.
pub const RTC_IRQ: u8 = 8;

const CMOS_LEN: usize = 128;

const REG_SEC: usize = 0x00;
const REG_SEC_ALARM: usize = 0x01;
const REG_MIN: usize = 0x02;
const REG_MIN_ALARM: usize = 0x03;
const REG_HOUR: usize = 0x04;
const REG_HOUR_ALARM: usize = 0x05;
const REG_DOW: usize = 0x06;
const REG_DAY: usize = 0x07;
const REG_MONTH: usize = 0x08;
const REG_YEAR: usize = 0x09;
const REG_A: usize = 0x0A;
const REG_B: usize = 0x0B;
const REG_C: usize = 0x0C;
const REG_D: usize = 0x0D;
const REG_CENTURY: usize = 0x32;

const TIME_REGS: [usize; 8] = [
    REG_SEC,
    REG_MIN,
    REG_HOUR,
    REG_DOW,
    REG_DAY,
    REG_MONTH,
    REG_YEAR,
    REG_CENTURY,
];

// Register B.
const B_SET: u8 = 0x80;
const B_PIE: u8 = 0x40;
const B_AIE: u8 = 0x20;
const B_UIE: u8 = 0x10;
const B_BINARY: u8 = 0x04;
const B_24H: u8 = 0x02;
/// Enables in register B, in the bit positions of the flags they gate.
const IRQ_ENABLES: u8 = B_PIE | B_AIE | B_UIE;

// Register C flags, in the same bit positions as their enables.
const C_PF: u8 = 0x40;
const C_AF: u8 = 0x20;
const C_UF: u8 = 0x10;
const C_IRQF: u8 = 0x80;

/// The update-in-progress flag is set for this long before each second.
const UIP_WINDOW_NS: u32 = 244_000;
const NANOS_PER_SEC: u128 = 1_000_000_000;
/// Periodic-interrupt clock: 32.768 kHz.
const TICK_HZ: u128 = 32_768;

/// Time zone of the wall-clock time the RTC starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RtcZone {
    /// Coordinated universal time. Linux guests normally expect this.
    Utc,
    /// The host's local time. Windows guests expect this.
    Local,
}

/// The MC146818 RTC and its CMOS RAM.
pub struct Rtc {
    inner: Arc<Inner>,
}

struct Inner {
    clock: Arc<dyn Clock>,
    timers: Arc<dyn TimerQueue>,
    irq: Arc<dyn IrqLine>,
    state: Mutex<State>,
}

struct State {
    cmos: [u8; CMOS_LEN],
    /// Last value written to the index port (bit 7 = NMI mask, has no effect).
    index_port: u8,
    /// Wall-clock seconds (in the chosen zone) at `base_clock`.
    base_secs: i64,
    /// Clock time at which the seconds count from `base_secs`.
    base_clock: Duration,
    /// Pending flags, bits PF/AF/UF (0x40/0x20/0x10).
    flags: u8,
    /// Level currently driven on IRQ8.
    line: bool,
    second: Option<TimerId>,
    second_gen: u64,
    periodic: Option<TimerId>,
    periodic_gen: u64,
    /// Periodic ticks are at `periodic_anchor + k * period`, so they do not drift.
    periodic_anchor: Duration,
    periodic_index: u64,
}

impl Rtc {
    /// An RTC that starts at the host's current time, shown in `zone`.
    pub fn new(
        clock: Arc<dyn Clock>,
        timers: Arc<dyn TimerQueue>,
        irq: Arc<dyn IrqLine>,
        zone: RtcZone,
    ) -> Self {
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        Self::with_start(clock, timers, irq, zone, unix)
    }

    /// An RTC that starts at `unix_seconds` (UTC), shown in `zone`. Use this
    /// for reproducible setups and tests.
    pub fn with_start(
        clock: Arc<dyn Clock>,
        timers: Arc<dyn TimerQueue>,
        irq: Arc<dyn IrqLine>,
        zone: RtcZone,
        unix_seconds: i64,
    ) -> Self {
        let offset = match zone {
            RtcZone::Utc => 0,
            RtcZone::Local => local_offset_secs(unix_seconds),
        };
        let now = clock.now();
        let mut state = State {
            cmos: [0; CMOS_LEN],
            index_port: 0,
            base_secs: unix_seconds + offset,
            base_clock: now,
            flags: 0,
            line: false,
            second: None,
            second_gen: 0,
            periodic: None,
            periodic_gen: 0,
            periodic_anchor: now,
            periodic_index: 0,
        };
        // Power-on values: 32.768 kHz divider, 24-hour mode, BCD, valid RAM.
        state.cmos[REG_A] = 0x26;
        state.cmos[REG_B] = B_24H;
        state.cmos[REG_D] = 0x80;
        sync_time_regs(&mut state, now);

        let inner = Arc::new(Inner { clock, timers, irq, state: Mutex::new(state) });
        {
            let mut st = lock(&inner.state);
            inner.schedule_second(&mut st, now);
        }
        Self { inner }
    }

    /// Store `value` at CMOS `index` (low 7 bits), for example the memory-size
    /// bytes OVMF reads. This bypasses all register side effects. Do not use it
    /// on the time registers: those are derived from the clock.
    pub fn set_cmos_byte(&self, index: u8, value: u8) {
        lock(&self.inner.state).cmos[usize::from(index & 0x7F)] = value;
    }
}

impl PioDevice for Rtc {
    fn read(&self, offset: u64, data: &mut [u8]) {
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = self.inner.read_port(offset + i as u64);
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        for (i, &byte) in data.iter().enumerate() {
            self.inner.write_port(offset + i as u64, byte);
        }
    }
}

impl Inner {
    fn read_port(self: &Arc<Self>, offset: u64) -> u8 {
        match offset {
            0 => lock(&self.state).index_port,
            1 => {
                let (value, level) = {
                    let mut st = lock(&self.state);
                    let now = self.clock.now();
                    let index = usize::from(st.index_port & 0x7F);
                    let value = read_reg(&mut st, index, now);
                    (value, sync_irq(&mut st))
                };
                if let Some(level) = level {
                    self.irq.set_level(level);
                }
                value
            }
            _ => 0xFF,
        }
    }

    fn write_port(self: &Arc<Self>, offset: u64, value: u8) {
        match offset {
            0 => lock(&self.state).index_port = value,
            1 => {
                let level = {
                    let mut st = lock(&self.state);
                    let now = self.clock.now();
                    let index = usize::from(st.index_port & 0x7F);
                    self.write_reg(&mut st, index, value, now);
                    sync_irq(&mut st)
                };
                if let Some(level) = level {
                    self.irq.set_level(level);
                }
            }
            _ => {}
        }
    }

    fn write_reg(self: &Arc<Self>, st: &mut State, index: usize, value: u8, now: Duration) {
        match index {
            REG_A => {
                // Bit 7 (UIP) is read-only.
                st.cmos[REG_A] = value & 0x7F;
                self.restart_periodic(st, now);
            }
            REG_B => {
                let old = st.cmos[REG_B];
                st.cmos[REG_B] = value;
                let was_set = old & B_SET != 0;
                let is_set = value & B_SET != 0;
                if !was_set && is_set {
                    // Freeze: the time registers now hold what the guest writes.
                    self.cancel_second(st);
                    sync_time_regs(st, now);
                } else if was_set && !is_set {
                    // Thaw: the time registers, as written, become the new time.
                    self.rebase(st, now);
                }
                if (old ^ value) & B_PIE != 0 {
                    self.restart_periodic(st, now);
                }
            }
            // Register C and D are read-only.
            REG_C | REG_D => {}
            _ if TIME_REGS.contains(&index) => {
                let frozen = st.cmos[REG_B] & B_SET != 0;
                if frozen {
                    st.cmos[index] = value;
                } else {
                    // Fill in the other time registers from the clock, apply the write, and
                    // rebase on the result: a partial write keeps the rest of the time.
                    sync_time_regs(st, now);
                    st.cmos[index] = value;
                    self.rebase(st, now);
                }
            }
            _ => st.cmos[index] = value,
        }
    }

    fn rebase(self: &Arc<Self>, st: &mut State, now: Duration) {
        st.base_secs = wall_from_cmos(&st.cmos);
        st.base_clock = now;
        self.schedule_second(st, now);
    }

    fn cancel_second(&self, st: &mut State) {
        if let Some(id) = st.second.take() {
            self.timers.cancel(id);
        }
        st.second_gen += 1;
    }

    /// Schedule the next second boundary, the update-ended tick.
    fn schedule_second(self: &Arc<Self>, st: &mut State, now: Duration) {
        self.cancel_second(st);
        let whole_seconds = now.saturating_sub(st.base_clock).as_secs();
        let deadline = st.base_clock + Duration::from_secs(whole_seconds + 1);
        let generation = st.second_gen;
        let worker = Arc::clone(self);
        st.second = Some(
            self.timers
                .schedule(deadline, Box::new(move || worker.on_second(generation))),
        );
    }

    fn on_second(self: &Arc<Self>, generation: u64) {
        let level = {
            let mut st = lock(&self.state);
            if st.second_gen != generation {
                return;
            }
            st.second = None;
            let now = self.clock.now();
            let wall = wall_secs(&st, now);
            st.flags |= C_UF;
            if alarm_matches(&st.cmos, wall) {
                st.flags |= C_AF;
            }
            self.schedule_second(&mut st, now);
            sync_irq(&mut st)
        };
        if let Some(level) = level {
            self.irq.set_level(level);
        }
    }

    /// Restart the periodic interrupt from `now` with the current rate. It runs
    /// only while PIE is set and the rate is non-zero.
    fn restart_periodic(self: &Arc<Self>, st: &mut State, now: Duration) {
        if let Some(id) = st.periodic.take() {
            self.timers.cancel(id);
        }
        st.periodic_gen += 1;
        st.periodic_anchor = now;
        st.periodic_index = 1;
        let enabled = st.cmos[REG_B] & B_PIE != 0 && period_ticks(st.cmos[REG_A] & 0x0F).is_some();
        if enabled {
            self.schedule_periodic(st);
        }
    }

    fn schedule_periodic(self: &Arc<Self>, st: &mut State) {
        let Some(ticks) = period_ticks(st.cmos[REG_A] & 0x0F) else {
            return;
        };
        let deadline = st.periodic_anchor + ticks_to_duration(st.periodic_index * ticks);
        let generation = st.periodic_gen;
        let worker = Arc::clone(self);
        st.periodic = Some(
            self.timers
                .schedule(deadline, Box::new(move || worker.on_periodic(generation))),
        );
    }

    fn on_periodic(self: &Arc<Self>, generation: u64) {
        let level = {
            let mut st = lock(&self.state);
            if st.periodic_gen != generation {
                return;
            }
            st.periodic = None;
            st.flags |= C_PF;
            st.periodic_index += 1;
            self.schedule_periodic(&mut st);
            sync_irq(&mut st)
        };
        if let Some(level) = level {
            self.irq.set_level(level);
        }
    }
}

/// Register read with side effects (register C clears its flags). The caller
/// must call [`sync_irq`] afterwards.
fn read_reg(st: &mut State, index: usize, now: Duration) -> u8 {
    match index {
        REG_A => {
            let uip_bit = if uip(st, now) { 0x80 } else { 0 };
            (st.cmos[REG_A] & 0x7F) | uip_bit
        }
        REG_C => {
            let irqf = if irq_level(st) { C_IRQF } else { 0 };
            let value = st.flags | irqf;
            st.flags = 0;
            value
        }
        REG_D => st.cmos[REG_D],
        _ if TIME_REGS.contains(&index) && st.cmos[REG_B] & B_SET == 0 => {
            time_reg(index, &fields(wall_secs(st, now)), st.cmos[REG_B])
        }
        _ => st.cmos[index],
    }
}

fn wall_secs(st: &State, now: Duration) -> i64 {
    st.base_secs + now.saturating_sub(st.base_clock).as_secs() as i64
}

/// Update-in-progress: the last [`UIP_WINDOW_NS`] before a second boundary,
/// while updates are not inhibited.
fn uip(st: &State, now: Duration) -> bool {
    st.cmos[REG_B] & B_SET == 0
        && now.saturating_sub(st.base_clock).subsec_nanos() >= 1_000_000_000 - UIP_WINDOW_NS
}

fn irq_level(st: &State) -> bool {
    st.flags & st.cmos[REG_B] & IRQ_ENABLES != 0
}

/// Drive IRQ8 to match the pending, enabled flags. Returns the new level if it changed.
fn sync_irq(st: &mut State) -> Option<bool> {
    let level = irq_level(st);
    if level == st.line {
        None
    } else {
        st.line = level;
        Some(level)
    }
}

/// Rate-select `rs` to the period in 32.768 kHz ticks, or `None` if disabled.
/// Rates 1 and 2 alias to 8 and 9, as in QEMU.
fn period_ticks(rs: u8) -> Option<u64> {
    match rs {
        0 => None,
        1 | 2 => Some(1u64 << (rs + 6)),
        _ => Some(1u64 << (rs - 1)),
    }
}

fn ticks_to_duration(ticks: u64) -> Duration {
    let nanos = u128::from(ticks) * NANOS_PER_SEC / TICK_HZ;
    Duration::from_nanos(nanos as u64)
}

/// Copy the current time into the time registers in CMOS.
fn sync_time_regs(st: &mut State, now: Duration) {
    let f = fields(wall_secs(st, now));
    let b = st.cmos[REG_B];
    for index in TIME_REGS {
        st.cmos[index] = time_reg(index, &f, b);
    }
}

/// Current time, after the base is set from `cmos`.
fn wall_from_cmos(cmos: &[u8; CMOS_LEN]) -> i64 {
    let b = cmos[REG_B];
    let binary = b & B_BINARY != 0;
    let sec = i64::from(decode(cmos[REG_SEC] & 0x7F, binary) % 60);
    let min = i64::from(decode(cmos[REG_MIN] & 0x7F, binary) % 60);
    let raw_hour = cmos[REG_HOUR];
    let hour = if b & B_24H != 0 {
        decode(raw_hour & 0x3F, binary) % 24
    } else {
        let pm = if raw_hour & 0x80 != 0 { 12 } else { 0 };
        decode(raw_hour & 0x7F, binary) % 12 + pm
    };
    let day = i64::from(decode(cmos[REG_DAY] & 0x3F, binary).clamp(1, 31));
    let month = i64::from(decode(cmos[REG_MONTH] & 0x1F, binary).clamp(1, 12));
    let yy = i64::from(decode(cmos[REG_YEAR], binary) % 100);
    let century = match decode(cmos[REG_CENTURY], binary) {
        0 => 20,
        c => i64::from(c),
    };
    let year = century * 100 + yy;
    days_from_civil(year, month, day) * 86_400
        + i64::from(hour) * 3_600
        + min * 60
        + sec
}

fn alarm_matches(cmos: &[u8; CMOS_LEN], wall: i64) -> bool {
    let f = fields(wall);
    let b = cmos[REG_B];
    // An alarm byte with bits 7 and 6 set is "don't care".
    let matches = |alarm: usize, value: u8| {
        let a = cmos[alarm];
        (a & 0xC0) == 0xC0 || a == value
    };
    matches(REG_SEC_ALARM, time_reg(REG_SEC, &f, b))
        && matches(REG_MIN_ALARM, time_reg(REG_MIN, &f, b))
        && matches(REG_HOUR_ALARM, time_reg(REG_HOUR, &f, b))
}

/// Calendar fields of a wall-clock time.
#[derive(Clone, Copy)]
struct Fields {
    sec: u8,
    min: u8,
    /// 0-23.
    hour: u8,
    /// 1 (Sunday) to 7 (Saturday).
    dow: u8,
    day: u8,
    month: u8,
    year: i64,
}

fn fields(secs: i64) -> Fields {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    Fields {
        sec: (rem % 60) as u8,
        min: ((rem / 60) % 60) as u8,
        hour: (rem / 3_600) as u8,
        // 1970-01-01 was a Thursday (5).
        dow: ((days + 4).rem_euclid(7) + 1) as u8,
        day,
        month,
        year,
    }
}

/// Register value of a time register, in the format selected by register B.
fn time_reg(index: usize, f: &Fields, b: u8) -> u8 {
    let binary = b & B_BINARY != 0;
    match index {
        REG_SEC => encode(f.sec, binary),
        REG_MIN => encode(f.min, binary),
        REG_HOUR if b & B_24H != 0 => encode(f.hour, binary),
        REG_HOUR => {
            let h12 = if f.hour.is_multiple_of(12) { 12 } else { f.hour % 12 };
            let pm = if f.hour >= 12 { 0x80 } else { 0 };
            encode(h12, binary) | pm
        }
        REG_DOW => f.dow,
        REG_DAY => encode(f.day, binary),
        REG_MONTH => encode(f.month, binary),
        REG_YEAR => encode((f.year % 100) as u8, binary),
        REG_CENTURY => encode((f.year / 100) as u8, binary),
        _ => 0,
    }
}

fn encode(value: u8, binary: bool) -> u8 {
    if binary { value } else { ((value / 10) << 4) | (value % 10) }
}

fn decode(value: u8, binary: bool) -> u8 {
    if binary { value } else { ((value >> 4) * 10) + (value & 0x0F) }
}

/// Civil date of `days` since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month as u8, day as u8)
}

/// Days since 1970-01-01 of a civil date (inverse of [`civil_from_days`]).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (month + 9) % 12; // March = 0
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(windows)]
fn local_offset_secs(_unix_seconds: i64) -> i64 {
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};

    const TIME_ZONE_ID_DAYLIGHT: u32 = 2;
    let mut tzi = TIME_ZONE_INFORMATION::default();
    // SAFETY: the out-parameter is a correctly sized, zeroed TIME_ZONE_INFORMATION.
    let id = unsafe { GetTimeZoneInformation(&mut tzi) };
    let extra = if id == TIME_ZONE_ID_DAYLIGHT { tzi.DaylightBias } else { tzi.StandardBias };
    // `Bias` is the number of minutes to add to local time to get UTC.
    -(i64::from(tzi.Bias) + i64::from(extra)) * 60
}

#[cfg(not(windows))]
fn local_offset_secs(_unix_seconds: i64) -> i64 {
    // The host time zone is not queried off Windows yet; UTC is used.
    0
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::manual_time::{ManualClock, ManualTimers};

    /// 2000-02-29 00:00:00 UTC, a Tuesday.
    const LEAP_DAY_2000: i64 = 951_782_400;

    /// Counts rising edges on IRQ8.
    #[derive(Default)]
    struct EdgeCounter {
        rises: AtomicUsize,
    }

    impl EdgeCounter {
        fn rises(&self) -> usize {
            self.rises.load(Ordering::SeqCst)
        }
    }

    impl IrqLine for EdgeCounter {
        fn set_level(&self, asserted: bool) {
            if asserted {
                self.rises.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    struct Rig {
        timers: Arc<ManualTimers>,
        irq: Arc<EdgeCounter>,
        rtc: Rtc,
    }

    fn rig_at(unix: i64) -> Rig {
        let clock = Arc::new(ManualClock::new());
        let timers = Arc::new(ManualTimers::new(Arc::clone(&clock)));
        let irq = Arc::new(EdgeCounter::default());
        let rtc = Rtc::with_start(
            clock as Arc<dyn Clock>,
            Arc::clone(&timers) as Arc<dyn TimerQueue>,
            Arc::clone(&irq) as Arc<dyn IrqLine>,
            RtcZone::Utc,
            unix,
        );
        Rig { timers, irq, rtc }
    }

    /// CMOS register read through the index and data ports.
    fn rd(rtc: &Rtc, reg: u8) -> u8 {
        rtc.write(0, &[reg]);
        let mut byte = [0];
        rtc.read(1, &mut byte);
        byte[0]
    }

    fn wr(rtc: &Rtc, reg: u8, value: u8) {
        rtc.write(0, &[reg]);
        rtc.write(1, &[value]);
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn default_registers_and_bcd_calendar() {
        let r = rig_at(LEAP_DAY_2000);
        assert_eq!(rd(&r.rtc, 0x0A), 0x26, "divider 32.768 kHz, rate 6");
        assert_eq!(rd(&r.rtc, 0x0B), 0x02, "24-hour, BCD");
        assert_eq!(rd(&r.rtc, 0x0D), 0x80, "VRT");
        assert_eq!(rd(&r.rtc, 0x00), 0x00);
        assert_eq!(rd(&r.rtc, 0x06), 0x03, "Tuesday");
        assert_eq!(rd(&r.rtc, 0x07), 0x29);
        assert_eq!(rd(&r.rtc, 0x08), 0x02);
        assert_eq!(rd(&r.rtc, 0x09), 0x00);
        assert_eq!(rd(&r.rtc, 0x32), 0x20, "century");
    }

    #[test]
    fn binary_mode_and_24_hour_clock() {
        let r = rig_at(LEAP_DAY_2000 + 13 * 3_600 + 5 * 60);
        wr(&r.rtc, 0x0B, 0x06); // binary, 24-hour
        assert_eq!(rd(&r.rtc, 0x04), 13);
        assert_eq!(rd(&r.rtc, 0x02), 5);
        assert_eq!(rd(&r.rtc, 0x07), 29);
    }

    #[test]
    fn twelve_hour_mode_sets_pm_bit() {
        let r = rig_at(LEAP_DAY_2000 + 13 * 3_600 + 5 * 60);
        wr(&r.rtc, 0x0B, 0x00); // BCD, 12-hour
        assert_eq!(rd(&r.rtc, 0x04), 0x81, "1 PM");

        let midnight = rig_at(LEAP_DAY_2000 + 30 * 60);
        wr(&midnight.rtc, 0x0B, 0x00);
        assert_eq!(rd(&midnight.rtc, 0x04), 0x12, "12 AM");
    }

    #[test]
    fn set_time_is_applied_when_set_clears_and_the_clock_stays_put_meanwhile() {
        let r = rig_at(LEAP_DAY_2000);
        wr(&r.rtc, 0x0B, 0x82); // SET, 24-hour, BCD
        r.timers.advance(secs(5));
        assert_eq!(rd(&r.rtc, 0x00), 0x00, "frozen while SET");

        wr(&r.rtc, 0x00, 0x30);
        wr(&r.rtc, 0x02, 0x15);
        wr(&r.rtc, 0x04, 0x10);
        wr(&r.rtc, 0x06, 0x01);
        wr(&r.rtc, 0x07, 0x01);
        wr(&r.rtc, 0x08, 0x03);
        wr(&r.rtc, 0x09, 0x27);
        wr(&r.rtc, 0x32, 0x20);
        wr(&r.rtc, 0x0B, 0x02); // clear SET

        assert_eq!(rd(&r.rtc, 0x00), 0x30);
        assert_eq!(rd(&r.rtc, 0x02), 0x15);
        assert_eq!(rd(&r.rtc, 0x04), 0x10);
        assert_eq!(rd(&r.rtc, 0x07), 0x01);
        assert_eq!(rd(&r.rtc, 0x08), 0x03);
        assert_eq!(rd(&r.rtc, 0x09), 0x27);

        r.timers.advance(secs(10));
        assert_eq!(rd(&r.rtc, 0x00), 0x40, "running again from the written time");
    }

    #[test]
    fn periodic_interrupt_rate_with_reg_c_clearing_the_line() {
        let r = rig_at(LEAP_DAY_2000);
        wr(&r.rtc, 0x0A, 0x28); // rate select 8: 256 Hz, every 3.90625 ms
        wr(&r.rtc, 0x0B, 0x42); // PIE, BCD, 24-hour
        for _ in 0..256 {
            r.timers.advance(Duration::from_nanos(3_906_250));
            let c = rd(&r.rtc, 0x0C); // read clears the flags and deasserts IRQ8
            assert_eq!(c & 0xC0, 0xC0, "PF and IRQF");
        }
        assert_eq!(r.irq.rises(), 256);
        assert_eq!(rd(&r.rtc, 0x0C), 0x00, "nothing pending after the last read");
    }

    #[test]
    fn periodic_interrupt_at_two_hertz() {
        let r = rig_at(LEAP_DAY_2000);
        wr(&r.rtc, 0x0A, 0x2F); // rate select 15: 2 Hz
        wr(&r.rtc, 0x0B, 0x42);
        for _ in 0..2 {
            r.timers.advance(Duration::from_millis(500));
            assert_eq!(rd(&r.rtc, 0x0C) & 0xC0, 0xC0);
        }
        assert_eq!(r.irq.rises(), 2);
    }

    #[test]
    fn update_ended_interrupt_once_per_second_and_reg_c_clears() {
        let r = rig_at(LEAP_DAY_2000);
        wr(&r.rtc, 0x0B, 0x12); // UIE, BCD, 24-hour
        r.timers.advance(secs(1));
        assert_eq!(rd(&r.rtc, 0x0C), 0x90, "IRQF and UF");
        assert_eq!(rd(&r.rtc, 0x0C), 0x00, "cleared by the read");
        r.timers.advance(secs(1));
        assert_eq!(rd(&r.rtc, 0x0C), 0x90);
        assert_eq!(r.irq.rises(), 2);
    }

    #[test]
    fn update_flag_without_enable_sets_uf_but_not_irq() {
        let r = rig_at(LEAP_DAY_2000);
        r.timers.advance(secs(1));
        assert_eq!(rd(&r.rtc, 0x0C), 0x10, "UF pending, IRQF clear");
        assert_eq!(r.irq.rises(), 0);
    }

    #[test]
    fn alarm_fires_on_the_matching_second() {
        let r = rig_at(LEAP_DAY_2000);
        wr(&r.rtc, 0x01, 0x05); // seconds alarm 05
        wr(&r.rtc, 0x03, 0xC0); // minutes: don't care
        wr(&r.rtc, 0x05, 0xC0); // hours: don't care
        wr(&r.rtc, 0x0B, 0x22); // AIE, BCD, 24-hour

        r.timers.advance(Duration::from_millis(4_500));
        // UF is set every second even without UIE, so mask it out.
        assert_eq!(rd(&r.rtc, 0x0C) & 0xE0, 0, "no AF, PF or IRQF yet");
        assert_eq!(r.irq.rises(), 0);
        r.timers.advance(Duration::from_millis(500));
        assert_eq!(rd(&r.rtc, 0x0C) & 0xA0, 0xA0, "AF and IRQF at 00:00:05");
        assert_eq!(r.irq.rises(), 1);
    }

    #[test]
    fn update_in_progress_flag_precedes_each_second() {
        let r = rig_at(LEAP_DAY_2000);
        assert_eq!(rd(&r.rtc, 0x0A) & 0x80, 0, "not at 0 s");
        r.timers.advance(Duration::from_micros(500_000));
        assert_eq!(rd(&r.rtc, 0x0A) & 0x80, 0, "not at 0.5 s");
        r.timers.advance(Duration::from_micros(499_800));
        assert_eq!(rd(&r.rtc, 0x0A) & 0x80, 0x80, "UIP in the last 244 µs");
        r.timers.advance(Duration::from_micros(200));
        assert_eq!(rd(&r.rtc, 0x0A) & 0x80, 0, "UIP clears on the boundary");
    }

    #[test]
    fn cmos_storage_and_index_nmi_bit() {
        let r = rig_at(LEAP_DAY_2000);
        r.rtc.set_cmos_byte(0x30, 0x80);
        r.rtc.set_cmos_byte(0x31, 0x1C);
        assert_eq!(rd(&r.rtc, 0x30), 0x80);
        // Bit 7 of the index port is the NMI mask: it selects the same register.
        r.rtc.write(0, &[0x80 | 0x31]);
        let mut byte = [0];
        r.rtc.read(1, &mut byte);
        assert_eq!(byte[0], 0x1C);

        wr(&r.rtc, 0x7F, 0x55);
        assert_eq!(rd(&r.rtc, 0x7F), 0x55);
    }

    #[test]
    fn civil_date_round_trip_and_known_anchors() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 2, 29), 11_016);
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        for days in (-200_000..200_000).step_by(997) {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, i64::from(m), i64::from(d)), days);
        }
    }

    #[test]
    fn periodic_rates_map_to_the_datasheet_table() {
        assert_eq!(period_ticks(0), None);
        assert_eq!(period_ticks(1), Some(128), "3.90625 ms, alias of rate 8");
        assert_eq!(period_ticks(3), Some(4), "8192 Hz");
        assert_eq!(period_ticks(15), Some(16_384), "2 Hz");
    }
}
