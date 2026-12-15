//! Intel 8254 programmable interval timer on ports 0x40-0x43, plus the port
//! 0x61 bits that expose channel 2 (gate, speaker, OUT2).
//!
//! Counters are never ticked. A channel records the clock time at which it
//! resumed counting, and the count, the OUT level and the edge times are all
//! derived from [`Clock`]. Only channel 0 drives an interrupt, so it is the
//! only channel that schedules timer callbacks: one per OUT rising edge (one
//! per period in the periodic modes 2 and 3), each pulsing its [`IrqLine`].
//! Channel 1 (DRAM refresh) and channel 2 (speaker) have no consumers here.
//!
//! Mode semantics follow QEMU's `hw/timer/i8254_common.c`.
//!
//! Registration: [`Pit`] at [`PIT_BASE`] with length [`PIT_LEN`] (0x40-0x43),
//! and [`SystemControlB`] (from [`Pit::system_control`]) at
//! [`SYSTEM_CONTROL_PORT`] with length 1.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::PioDevice;
use crate::irq::IrqLine;
use crate::time::{Clock, TimerId, TimerQueue};
use crate::timer_agenda::lock;

/// First port of the PIT: 0x40 channel 0, 0x41 channel 1, 0x42 channel 2, 0x43 control.
pub const PIT_BASE: u16 = 0x40;
/// Number of PIT ports (0x40-0x43).
pub const PIT_LEN: u16 = 4;
/// System control port B: bit 0 channel 2 gate, bit 1 speaker data enable,
/// bit 4 refresh toggle, bit 5 channel 2 OUT.
pub const SYSTEM_CONTROL_PORT: u16 = 0x61;

/// PIT input clock in Hz.
pub const PIT_HZ: u128 = 1_193_182;
const NANOS_PER_SEC: u128 = 1_000_000_000;
/// Port 0x61 bit 4 toggles every DRAM refresh interval, ~15.085 µs.
const REFRESH_TOGGLE_NS: u128 = 15_085;

/// Clock cycles counted for an elapsed time, rounded down.
fn clocks_in(elapsed: Duration) -> u64 {
    (elapsed.as_nanos() * PIT_HZ / NANOS_PER_SEC) as u64
}

/// Time of a clock cycle, rounded up so a timer set for it never fires before
/// the cycle has elapsed.
fn duration_of_clocks(clocks: u64) -> Duration {
    let nanos = (u128::from(clocks) * NANOS_PER_SEC).div_ceil(PIT_HZ);
    Duration::from_nanos(nanos as u64)
}

/// Clock index (counted from the load or trigger) of the next OUT rising edge
/// strictly after `base`, or `None` if there is none.
///
/// * Modes 0 and 1: OUT rises at terminal count.
/// * Modes 4 and 5: the strobe is low for one cycle at terminal count, so OUT
///   rises one cycle later.
/// * Modes 2 and 3: OUT rises at every multiple of the count.
fn next_edge(mode: u8, count: u64, base: u64) -> Option<u64> {
    match mode {
        0 | 1 => (count > base).then_some(count),
        4 | 5 => (count + 1 > base).then_some(count + 1),
        2 | 3 => Some((base / count + 1) * count),
        _ => None,
    }
}

fn bcd_encode(v: u32) -> u16 {
    let v = v % 10_000;
    (((v / 1000) << 12) | (((v / 100) % 10) << 8) | (((v / 10) % 10) << 4) | (v % 10)) as u16
}

fn bcd_decode(word: u16) -> u32 {
    let w = u32::from(word);
    (w >> 12) * 1000 + ((w >> 8) & 0xF) * 100 + ((w >> 4) & 0xF) * 10 + (w & 0xF)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Latch,
    Lsb,
    Msb,
    LsbMsb,
}

impl Access {
    fn from_bits(bits: u8) -> Self {
        match bits & 3 {
            0 => Self::Latch,
            1 => Self::Lsb,
            2 => Self::Msb,
            _ => Self::LsbMsb,
        }
    }

    fn bits(self) -> u8 {
        match self {
            Self::Latch => 0,
            Self::Lsb => 1,
            Self::Msb => 2,
            Self::LsbMsb => 3,
        }
    }
}

struct Channel {
    /// 0-5, after mapping the 6 and 7 aliases to 2 and 3.
    mode: u8,
    access: Access,
    bcd: bool,
    /// Loaded count in `1..=modulus`. `None` until a full count is written.
    count: Option<u32>,
    /// LSB written, MSB still expected (LsbMsb access).
    write_lsb: Option<u8>,
    /// The next data read returns the MSB half (LsbMsb access).
    read_msb_next: bool,
    /// Latched counter word: from a command latch, or the implicit latch of
    /// an LSB read in LsbMsb mode.
    latched: Option<u16>,
    status_latched: Option<u8>,
    /// Gate input. Channels 0 and 1 have it tied high.
    gate: bool,
    /// Clock time at which counting resumed. `None` while stopped.
    run_start: Option<Duration>,
    /// Clock cycles counted before `run_start`.
    base: u64,
    /// Bumped on every reschedule. An edge callback from an older generation
    /// does nothing.
    generation: u64,
    timer: Option<TimerId>,
    /// Clock index of the next OUT rising edge. Only tracked for channel 0.
    next_edge: Option<u64>,
}

impl Channel {
    fn new(gate: bool) -> Self {
        Self {
            mode: 0,
            access: Access::LsbMsb,
            bcd: false,
            count: None,
            write_lsb: None,
            read_msb_next: false,
            latched: None,
            status_latched: None,
            gate,
            run_start: None,
            base: 0,
            generation: 0,
            timer: None,
            next_edge: None,
        }
    }

    fn modulus(&self) -> u32 {
        if self.bcd { 10_000 } else { 65_536 }
    }

    /// Cycles counted since the last load or trigger.
    fn elapsed(&self, now: Duration) -> u64 {
        match self.run_start {
            Some(start) => self.base + clocks_in(now.saturating_sub(start)),
            None => self.base,
        }
    }

    /// OUT pin level at `now`.
    fn out(&self, now: Duration) -> bool {
        let Some(count) = self.count else {
            // Mode 0 starts low after the control word; the others start high.
            return self.mode != 0;
        };
        let d = self.elapsed(now);
        let n = u64::from(count);
        if self.run_start.is_none() {
            // Stopped: gated off, or waiting for a trigger. Mode 0 stays low
            // until terminal count; the other modes sit high.
            return self.mode != 0 || d >= n;
        }
        match self.mode {
            0 | 1 => d >= n,
            2 => d % n != n - 1,
            3 => d % n < n.div_ceil(2),
            _ => d != n,
        }
    }

    /// Current counter value, in the channel's radix (decimal when BCD).
    fn counter(&self, now: Duration) -> u32 {
        let Some(count) = self.count else { return 0 };
        let n = u64::from(count);
        let m = u64::from(self.modulus());
        let d = self.elapsed(now);
        let value = match self.mode {
            0 | 1 | 4 | 5 => (n + m - d % m) % m,
            2 => n - d % n,
            _ => n - (2 * d) % n,
        };
        value as u32
    }

    /// Counter as the 16-bit word a read returns (BCD-encoded when BCD).
    fn word(&self, now: Duration) -> u16 {
        let value = self.counter(now);
        if self.bcd { bcd_encode(value) } else { value as u16 }
    }

    /// Read-back status byte.
    fn status(&self, now: Duration) -> u8 {
        let out = u8::from(self.out(now));
        let null_count = u8::from(self.count.is_none());
        (out << 7) | (null_count << 6) | (self.access.bits() << 4) | (self.mode << 1) | u8::from(self.bcd)
    }

    /// Accept one data-port write. Returns the new count once it is complete.
    fn write_byte(&mut self, byte: u8) -> Option<u32> {
        let word = match self.access {
            Access::Latch | Access::Lsb => u16::from(byte),
            Access::Msb => u16::from(byte) << 8,
            Access::LsbMsb => match self.write_lsb.take() {
                None => {
                    self.write_lsb = Some(byte);
                    return None;
                }
                Some(lsb) => u16::from(lsb) | (u16::from(byte) << 8),
            },
        };
        let raw = if self.bcd { bcd_decode(word) } else { u32::from(word) };
        let value = raw % self.modulus();
        Some(if value == 0 { self.modulus() } else { value })
    }

    /// Serve one data-port read.
    fn read_byte(&mut self, now: Duration) -> u8 {
        if let Some(status) = self.status_latched.take() {
            return status;
        }
        match self.access {
            Access::LsbMsb if !self.read_msb_next => {
                // Latch so the MSB read that follows sees the same sample.
                let word = self.latched.unwrap_or_else(|| self.word(now));
                self.latched = Some(word);
                self.read_msb_next = true;
                word as u8
            }
            Access::LsbMsb => {
                self.read_msb_next = false;
                let word = self.latched.take().unwrap_or_else(|| self.word(now));
                (word >> 8) as u8
            }
            Access::Msb => {
                let word = self.latched.take().unwrap_or_else(|| self.word(now));
                (word >> 8) as u8
            }
            Access::Latch | Access::Lsb => {
                let word = self.latched.take().unwrap_or_else(|| self.word(now));
                word as u8
            }
        }
    }
}

struct State {
    channels: [Channel; 3],
    /// Port 0x61 bit 1.
    speaker: bool,
}

struct Inner {
    clock: Arc<dyn Clock>,
    timers: Arc<dyn TimerQueue>,
    irq0: Arc<dyn IrqLine>,
    state: Mutex<State>,
}

/// The 8254 PIT. Register it with `Bus::add_pio(PIT_BASE, PIT_LEN, ..)`.
pub struct Pit {
    inner: Arc<Inner>,
}

impl Pit {
    /// A PIT whose channel 0 output pulses `irq0` (ISA IRQ0) on each rising edge.
    pub fn new(clock: Arc<dyn Clock>, timers: Arc<dyn TimerQueue>, irq0: Arc<dyn IrqLine>) -> Self {
        let state = State {
            channels: [Channel::new(true), Channel::new(true), Channel::new(false)],
            speaker: false,
        };
        Self { inner: Arc::new(Inner { clock, timers, irq0, state: Mutex::new(state) }) }
    }

    /// The port 0x61 device, sharing this PIT's channel 2. Register it with
    /// `Bus::add_pio(SYSTEM_CONTROL_PORT, 1, ..)`.
    pub fn system_control(&self) -> SystemControlB {
        SystemControlB { inner: Arc::clone(&self.inner) }
    }
}

impl PioDevice for Pit {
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

/// Port 0x61 (system control port B), device view of PIT channel 2.
pub struct SystemControlB {
    inner: Arc<Inner>,
}

impl PioDevice for SystemControlB {
    fn read(&self, offset: u64, data: &mut [u8]) {
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = if offset + i as u64 == 0 { self.inner.read_system_control() } else { 0xFF };
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        for (i, &byte) in data.iter().enumerate() {
            if offset + i as u64 == 0 {
                self.inner.write_system_control(byte);
            }
        }
    }
}

impl Inner {
    fn read_port(self: &Arc<Self>, offset: u64) -> u8 {
        let mut st = lock(&self.state);
        let now = self.clock.now();
        match offset {
            0..=2 => st.channels[offset as usize].read_byte(now),
            _ => 0xFF,
        }
    }

    fn write_port(self: &Arc<Self>, offset: u64, value: u8) {
        let mut st = lock(&self.state);
        let now = self.clock.now();
        match offset {
            0..=2 => {
                let channel = offset as usize;
                if let Some(count) = st.channels[channel].write_byte(value) {
                    st.channels[channel].count = Some(count);
                    self.restart(&mut st, channel, 0, now);
                }
            }
            3 => self.write_control(&mut st, value, now),
            _ => {}
        }
    }

    fn write_control(self: &Arc<Self>, st: &mut State, value: u8, now: Duration) {
        let channel = usize::from(value >> 6);
        if channel == 3 {
            self.read_back(st, value, now);
            return;
        }
        let access = Access::from_bits(value >> 4);
        if access == Access::Latch {
            // Counter latch command.
            let ch = &mut st.channels[channel];
            if ch.latched.is_none() {
                ch.latched = Some(ch.word(now));
            }
            return;
        }
        let mode = (value >> 1) & 7;
        let ch = &mut st.channels[channel];
        self.freeze(ch, now);
        ch.count = None;
        ch.mode = if mode > 5 { mode - 4 } else { mode };
        ch.bcd = value & 1 != 0;
        ch.access = access;
        ch.write_lsb = None;
        ch.read_msb_next = false;
        ch.latched = None;
    }

    fn read_back(self: &Arc<Self>, st: &mut State, value: u8, now: Duration) {
        for (channel, ch) in st.channels.iter_mut().enumerate() {
            if value & (2 << channel) == 0 {
                continue;
            }
            if value & 0x20 == 0 && ch.latched.is_none() {
                ch.latched = Some(ch.word(now));
            }
            if value & 0x10 == 0 && ch.status_latched.is_none() {
                ch.status_latched = Some(ch.status(now));
            }
        }
    }

    /// Stop `ch` and remember how far it had counted.
    fn freeze(&self, ch: &mut Channel, now: Duration) {
        ch.base = ch.elapsed(now);
        ch.run_start = None;
        ch.generation += 1;
        ch.next_edge = None;
        if let Some(id) = ch.timer.take() {
            self.timers.cancel(id);
        }
    }

    /// (Re)start channel `channel` with `base` cycles already counted. It runs
    /// from `now` if its gate is high.
    fn restart(self: &Arc<Self>, st: &mut State, channel: usize, base: u64, now: Duration) {
        let ch = &mut st.channels[channel];
        ch.generation += 1;
        if let Some(id) = ch.timer.take() {
            self.timers.cancel(id);
        }
        ch.base = base;
        ch.run_start = ch.gate.then_some(now);
        ch.next_edge = ch.count.and_then(|count| next_edge(ch.mode, u64::from(count), base));
        if channel == 0 {
            self.arm_edge(st);
        }
    }

    /// Schedule the callback for channel 0's next OUT rising edge.
    fn arm_edge(self: &Arc<Self>, st: &mut State) {
        let ch = &mut st.channels[0];
        if let Some(id) = ch.timer.take() {
            self.timers.cancel(id);
        }
        let (Some(start), Some(edge)) = (ch.run_start, ch.next_edge) else {
            return;
        };
        let deadline = start + duration_of_clocks(edge.saturating_sub(ch.base));
        let generation = ch.generation;
        let worker = Arc::clone(self);
        ch.timer = Some(
            self.timers
                .schedule(deadline, Box::new(move || worker.on_edge(generation))),
        );
    }

    fn on_edge(self: &Arc<Self>, generation: u64) {
        let pulse = {
            let mut st = lock(&self.state);
            let ch = &mut st.channels[0];
            if ch.generation != generation {
                return;
            }
            ch.timer = None;
            let Some(edge) = ch.next_edge else {
                return;
            };
            let periodic = matches!(ch.mode, 2 | 3);
            ch.next_edge = if periodic { ch.count.map(|n| edge + u64::from(n)) } else { None };
            self.arm_edge(&mut st);
            true
        };
        if pulse {
            self.irq0.pulse();
        }
    }

    /// Gate input of channel 2, driven by port 0x61 bit 0.
    fn set_gate2(self: &Arc<Self>, st: &mut State, gate: bool, now: Duration) {
        let ch = &mut st.channels[2];
        if ch.gate == gate {
            return;
        }
        ch.gate = gate;
        match (gate, ch.mode) {
            (false, 0 | 2 | 3 | 4) => self.freeze(ch, now),
            // Modes 0 and 4 resume where they stopped.
            (true, 0 | 4) if ch.count.is_some() && ch.run_start.is_none() => {
                ch.run_start = Some(now);
            }
            // Modes 2 and 3 reload on a rising gate. Modes 1 and 5 are
            // triggered by it.
            (true, 1 | 2 | 3 | 5) if ch.count.is_some() => {
                let base = 0;
                self.restart(st, 2, base, now);
            }
            _ => {}
        }
    }

    fn read_system_control(self: &Arc<Self>) -> u8 {
        let st = lock(&self.state);
        let now = self.clock.now();
        let refresh = (now.as_nanos() / REFRESH_TOGGLE_NS) & 1 == 1;
        let ch2 = &st.channels[2];
        u8::from(ch2.gate)
            | (u8::from(st.speaker) << 1)
            | (u8::from(refresh) << 4)
            | (u8::from(ch2.out(now)) << 5)
    }

    fn write_system_control(self: &Arc<Self>, value: u8) {
        let mut st = lock(&self.state);
        let now = self.clock.now();
        st.speaker = value & 0x02 != 0;
        self.set_gate2(&mut st, value & 0x01 != 0, now);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::manual_time::{ManualClock, ManualTimers};

    /// Counts rising edges: each `pulse` is one interrupt.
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
        clock: Arc<ManualClock>,
        timers: Arc<ManualTimers>,
        irq: Arc<EdgeCounter>,
        pit: Pit,
    }

    fn rig() -> Rig {
        let clock = Arc::new(ManualClock::new());
        let timers = Arc::new(ManualTimers::new(Arc::clone(&clock)));
        let irq = Arc::new(EdgeCounter::default());
        let pit = Pit::new(
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::clone(&timers) as Arc<dyn TimerQueue>,
            Arc::clone(&irq) as Arc<dyn IrqLine>,
        );
        Rig { clock, timers, irq, pit }
    }

    fn put(dev: &impl PioDevice, offset: u64, value: u8) {
        dev.write(offset, &[value]);
    }

    fn get(dev: &impl PioDevice, offset: u64) -> u8 {
        let mut byte = [0];
        dev.read(offset, &mut byte);
        byte[0]
    }

    /// Port 0x43 control word: channel, access, mode, BCD.
    fn control(channel: u8, access: u8, mode: u8, bcd: bool) -> u8 {
        (channel << 6) | (access << 4) | (mode << 1) | u8::from(bcd)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn us(n: u64) -> Duration {
        Duration::from_micros(n)
    }

    #[test]
    fn mode2_periodic_irq_count_over_one_second() {
        let r = rig();
        put(&r.pit, 3, control(0, 3, 2, false)); // mode 2, LSB then MSB
        put(&r.pit, 0, 0xE8);
        put(&r.pit, 0, 0x03); // count 1000 -> period 838.1 µs
        r.timers.advance(Duration::from_secs(1));
        // 1193.182 periods fit in one second.
        assert_eq!(r.irq.rises(), 1193);
        assert_eq!(r.timers.pending(), 1, "one pending edge, not one per tick");
    }

    #[test]
    fn mode3_square_wave_irq_count_over_one_second() {
        let r = rig();
        put(&r.pit, 3, control(0, 3, 3, false));
        put(&r.pit, 0, 0xE8);
        put(&r.pit, 0, 0x03);
        r.timers.advance(Duration::from_secs(1));
        assert_eq!(r.irq.rises(), 1193);
    }

    #[test]
    fn mode0_one_shot_fires_once_at_terminal_count() {
        let r = rig();
        put(&r.pit, 3, control(0, 3, 0, false));
        put(&r.pit, 0, (11_931 & 0xFF) as u8);
        put(&r.pit, 0, (11_931 >> 8) as u8); // 11931 cycles = 9.99931 ms
        r.timers.advance(ms(9));
        assert_eq!(r.irq.rises(), 0);
        r.timers.advance(ms(1));
        assert_eq!(r.irq.rises(), 1);
        r.timers.advance(Duration::from_secs(1));
        assert_eq!(r.irq.rises(), 1, "mode 0 does not repeat");
        assert_eq!(r.timers.pending(), 0);
    }

    #[test]
    fn mode4_strobe_rises_one_cycle_after_terminal_count() {
        let r = rig();
        put(&r.pit, 3, control(0, 3, 4, false));
        put(&r.pit, 0, 0xE8);
        put(&r.pit, 0, 0x03); // count 1000
        // Clock 1000 is terminal count (OUT low for one cycle), clock 1001 is
        // the rising edge.
        r.timers.advance(us(838)); // 999 cycles
        assert_eq!(r.irq.rises(), 0);
        r.timers.advance(us(2)); // 1002 cycles
        assert_eq!(r.irq.rises(), 1);
    }

    #[test]
    fn lsb_msb_and_single_byte_access_modes_read_the_live_count() {
        let r = rig();
        // LSB+MSB: count 10000 in mode 2, read after 1 ms (1193 cycles).
        put(&r.pit, 3, control(0, 3, 2, false));
        put(&r.pit, 0, 0x10);
        put(&r.pit, 0, 0x27);
        r.timers.advance(ms(1));
        assert_eq!(get(&r.pit, 0), 0x67);
        assert_eq!(get(&r.pit, 0), 0x22, "8807 = 0x2267");

        // LSB only: reads the low byte of the count.
        put(&r.pit, 3, control(1, 1, 2, false));
        put(&r.pit, 1, 0x20);
        assert_eq!(get(&r.pit, 1), 0x20);

        // MSB only: count = 0x0500, reads the high byte.
        put(&r.pit, 3, control(2, 2, 2, false));
        put(&r.pit, 2, 0x05);
        assert_eq!(get(&r.pit, 2), 0x05);
    }

    #[test]
    fn counter_latch_freezes_the_value_until_both_bytes_are_read() {
        let r = rig();
        put(&r.pit, 3, control(0, 3, 2, false));
        put(&r.pit, 0, 0x10);
        put(&r.pit, 0, 0x27); // 10000
        r.timers.advance(ms(1)); // counter 8807
        put(&r.pit, 3, control(0, 0, 0, false)); // latch command for channel 0
        r.timers.advance(ms(5));
        assert_eq!(get(&r.pit, 0), 0x67);
        assert_eq!(get(&r.pit, 0), 0x22);
        // Latch consumed: reads are live again.
        assert_ne!(get(&r.pit, 0), 0x22);
    }

    #[test]
    fn read_back_returns_status_then_latched_count() {
        let r = rig();
        put(&r.pit, 3, control(0, 3, 3, false));
        put(&r.pit, 0, 0xE8);
        put(&r.pit, 0, 0x03); // count 1000, mode 3, OUT high at load
        // Channel 0, latch count and status (bits 5 and 4 clear).
        put(&r.pit, 3, 0xC2);
        assert_eq!(get(&r.pit, 0), 0xB6, "OUT=1, access=3, mode=3, binary");
        assert_eq!(get(&r.pit, 0), 0xE8);
        assert_eq!(get(&r.pit, 0), 0x03);
    }

    #[test]
    fn bcd_mode_counts_in_decimal() {
        let r = rig();
        put(&r.pit, 3, control(0, 3, 2, true));
        put(&r.pit, 0, 0x00);
        put(&r.pit, 0, 0x12); // BCD 1200
        assert_eq!(get(&r.pit, 0), 0x00);
        assert_eq!(get(&r.pit, 0), 0x12);
    }

    #[test]
    fn channel2_gate_pauses_counting_and_port61_reads_out2() {
        let r = rig();
        let sys = r.pit.system_control();
        put(&r.pit, 3, control(2, 3, 2, false));
        put(&r.pit, 2, 0xE8);
        put(&r.pit, 2, 0x03); // 1000, gate still low: not counting
        r.timers.advance(ms(1));
        put(&sys, 0, 0x01); // gate on at t=1ms: counting starts
        r.timers.advance(us(419)); // 499 cycles
        put(&sys, 0, 0x00); // gate off: pause at 499
        r.timers.advance(Duration::from_secs(1));
        put(&r.pit, 3, 0x80); // latch channel 2 (access 0 = latch)
        assert_eq!(get(&r.pit, 2), 0xF5, "1000 - 499 = 0x1F5, low byte");
        assert_eq!(get(&r.pit, 2), 0x01, "high byte");

        // Mode 2: a rising gate reloads the count instead of resuming it.
        put(&sys, 0, 0x01);
        put(&r.pit, 3, 0x80);
        assert_eq!(get(&r.pit, 2), 0xE8);
    }

    #[test]
    fn port61_out2_follows_channel2_mode0() {
        let r = rig();
        let sys = r.pit.system_control();
        put(&r.pit, 3, control(2, 3, 0, false)); // mode 0, OUT low after the control word
        put(&r.pit, 2, 10);
        put(&r.pit, 2, 0);
        put(&sys, 0, 0x01); // gate on
        assert_eq!(get(&sys, 0) & 0x20, 0);
        r.timers.advance(us(8)); // 9 cycles
        assert_eq!(get(&sys, 0) & 0x20, 0);
        r.timers.advance(us(2)); // 11 cycles
        assert_eq!(get(&sys, 0) & 0x20, 0x20);
        assert_eq!(get(&sys, 0) & 0x01, 0x01, "gate readback");
    }

    #[test]
    fn channel2_mode1_is_triggered_by_a_rising_gate() {
        let r = rig();
        let sys = r.pit.system_control();
        put(&r.pit, 3, control(2, 3, 1, false));
        put(&r.pit, 2, 100);
        put(&r.pit, 2, 0);
        assert_eq!(get(&sys, 0) & 0x20, 0x20, "OUT high until triggered");
        put(&sys, 0, 0x01); // trigger
        r.timers.advance(us(10)); // 11 cycles
        assert_eq!(get(&sys, 0) & 0x20, 0);
        r.timers.advance(us(100)); // about 130 cycles
        assert_eq!(get(&sys, 0) & 0x20, 0x20);
    }

    #[test]
    fn port61_speaker_bit_is_stored_and_refresh_toggles() {
        let r = rig();
        let sys = r.pit.system_control();
        put(&sys, 0, 0x02);
        assert_eq!(get(&sys, 0) & 0x02, 0x02);
        // Bit 4 flips every 15085 ns: sample at successive toggle points.
        for k in 0..4u64 {
            r.clock.advance_to(Duration::from_nanos(15_085 * k));
            assert_eq!(get(&sys, 0) & 0x10, ((k & 1) << 4) as u8, "toggle {k}");
        }
    }
}
