//! Dual 8259A programmable interrupt controller: master and slave cascaded on
//! master IRQ2, plus the ELCR (edge/level control) register. Behaviour follows
//! the Intel 8259A datasheet and QEMU's `hw/intc/i8259.c`.
//!
//! # Bus registration
//!
//! [`Pic::pio`] returns one [`PioDevice`] per port range. Register each with
//! `bus.add_pio(port.base(), PicPort::LEN, Arc::new(pic.pio(port)))`:
//!
//! | [`PicPort`] | Ports          | Offsets                                              |
//! |-------------|----------------|------------------------------------------------------|
//! | `Master`    | `0x20..0x22`   | `+0` ICW1/OCW2/OCW3 (write), IRR/ISR/poll (read);    |
//! |             |                | `+1` ICW2-4/OCW1 (IMR)                               |
//! | `Slave`     | `0xA0..0xA2`   | same layout as the master                            |
//! | `Elcr`      | `0x4D0..0x4D2` | `+0` master ELCR, `+1` slave ELCR                    |
//!
//! # Integration (vCPU loop)
//!
//! - Pins: [`IrqChip`] pins 0..=15 are ISA IRQ 0..=15. Pin 2 is the cascade,
//!   driven by the slave; `set_irq(2, _)` is ignored with a warning.
//! - While [`Pic::output`] is true and the vCPU can take an ExtINT, call
//!   [`Pic::acknowledge`] (INTA) and inject the returned vector.
//! - The `notify` callback given to [`Pic::new`] runs on every low→high edge of
//!   `output`. It never runs while the internal lock is held, so it may call
//!   back into the PIC.
//!
//! # Choices
//!
//! - Edge or level per pin comes from ELCR only; ICW1 bit 3 (LTIM) is ignored,
//!   as in QEMU. ELCR bits that are hard-wired to edge on a PC (IRQ0, IRQ1,
//!   IRQ2, IRQ8, IRQ13) are masked off on write.
//! - Cascade: while the slave has a deliverable request, master IRR2 is latched
//!   on every update (QEMU's pulse). A request therefore survives while IRQ2 is
//!   in service. If the slave request is withdrawn before INTA, INTA returns the
//!   slave's spurious vector (slave IR7 = IRQ15).
//! - ICW4 bit 0 (8086 mode) is ignored: the chip always works in 8086 mode.
//! - Power-on: operational, IMR 0, vector base 0.
//! - Poll (OCW3 with P=1) acknowledges like INTA. The master's poll word for a
//!   cascade is `0x82`; the slave is polled separately through `Slave`.
//! - Port offsets beyond the 2-byte range read `0xFF` and are dropped on write.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::PioDevice;
use crate::irq::IrqChip;

const MASTER: usize = 0;
const SLAVE: usize = 1;
/// Master IR line the slave cascades onto.
const CASCADE_IRQ: u8 = 2;
/// ELCR bits that may be set (level). IRQ0, IRQ1, IRQ2, IRQ8 and IRQ13 are
/// hard-wired to edge on a PC.
const ELCR_WRITABLE: [u8; 2] = [0xF8, 0xDE];

/// The three port ranges a [`Pic`] occupies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PicPort {
    /// Master 8259A, ports `0x20..0x22`.
    Master,
    /// Slave 8259A, ports `0xA0..0xA2`.
    Slave,
    /// Edge/level control register, ports `0x4D0..0x4D2`.
    Elcr,
}

impl PicPort {
    /// Every port range is two bytes long.
    pub const LEN: u16 = 2;

    /// First port of this range.
    pub const fn base(self) -> u16 {
        match self {
            PicPort::Master => 0x20,
            PicPort::Slave => 0xA0,
            PicPort::Elcr => 0x4D0,
        }
    }
}

/// Initialization Command Word sequence position.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Init {
    #[default]
    Ready,
    Icw2,
    Icw3,
    Icw4,
}

/// State of one 8259A.
#[derive(Clone, Copy, Debug, Default)]
struct Chip {
    /// Interrupt request register.
    irr: u8,
    /// In-service register.
    isr: u8,
    /// Interrupt mask register (OCW1).
    imr: u8,
    /// Previous input level, for edge detection.
    last_irr: u8,
    /// Edge (0) / level (1) select per input.
    elcr: u8,
    /// Vector base (ICW2, bits 7..3).
    irq_base: u8,
    /// IRQ number that has the highest priority.
    priority_add: u8,
    /// OCW3 RIS: reads of port 0 return ISR (true) or IRR (false).
    read_isr: bool,
    /// OCW3 P: the next read of port 0 is a poll word.
    poll: bool,
    /// Special mask mode.
    special_mask: bool,
    init: Init,
    /// ICW1 SNGL: no slave, ICW3 is not sent.
    single: bool,
    /// ICW1 IC4: ICW4 is sent.
    icw4: bool,
    auto_eoi: bool,
    rotate_on_auto_eoi: bool,
    /// ICW4 SFNM (meaningful on the master only).
    special_fully_nested: bool,
}

impl Chip {
    /// Lowest set IRQ in `mask`, scanning from the highest priority.
    fn highest(&self, mask: u8) -> Option<u8> {
        (0..8u8)
            .map(|i| (self.priority_add + i) & 7)
            .find(|&irq| mask & (1 << irq) != 0)
    }

    /// Priority rank of `irq`: 0 is the highest.
    fn rank(&self, irq: u8) -> u8 {
        irq.wrapping_sub(self.priority_add) & 7
    }

    /// The IRQ this chip would present to its consumer, if any: the INT output
    /// for the master, or the cascade request for the slave.
    fn deliverable(&self, is_master: bool) -> Option<u8> {
        let candidate = self.highest(self.irr & !self.imr)?;
        let mut blocking = self.isr;
        if self.special_mask {
            // Special mask mode: an in-service level whose mask bit is set no
            // longer blocks lower-priority levels.
            blocking &= !self.imr;
        }
        if is_master && self.special_fully_nested {
            blocking &= !(1 << CASCADE_IRQ);
        }
        match self.highest(blocking) {
            Some(b) if self.rank(b) <= self.rank(candidate) => None,
            _ => Some(candidate),
        }
    }

    /// Interrupt acknowledge bookkeeping for `irq`.
    fn intack(&mut self, irq: u8) {
        let bit = 1u8 << irq;
        if self.auto_eoi {
            if self.rotate_on_auto_eoi {
                self.priority_add = (irq + 1) & 7;
            }
        } else {
            self.isr |= bit;
        }
        // Level inputs stay requested while the line is high.
        if (self.elcr & bit) == 0 {
            self.irr &= !bit;
        }
    }

    /// OCW2 non-specific EOI: clear the highest-priority in-service level.
    fn non_specific_eoi(&mut self, rotate: bool) {
        if let Some(irq) = self.highest(self.isr) {
            self.isr &= !(1 << irq);
            if rotate {
                self.priority_add = (irq + 1) & 7;
            }
        }
    }

    /// OCW2 specific EOI for `irq`.
    fn specific_eoi(&mut self, irq: u8, rotate: bool) {
        self.isr &= !(1 << irq);
        if rotate {
            self.priority_add = (irq + 1) & 7;
        }
    }
}

#[derive(Debug, Default)]
struct State {
    /// `[master, slave]`.
    chips: [Chip; 2],
    /// INT output as of the last update, for edge detection.
    output: bool,
}

impl State {
    /// Drive one input of one chip (datasheet input logic, QEMU `pic_set_irq1`).
    fn set_line(&mut self, c: usize, irq: u8, level: bool) {
        let bit = 1u8 << irq;
        let chip = &mut self.chips[c];
        if (chip.elcr & bit) != 0 {
            // Level: the request follows the line.
            if level {
                chip.irr |= bit;
            } else {
                chip.irr &= !bit;
            }
        } else if level && (chip.last_irr & bit) == 0 {
            // Edge: a rising edge latches a request.
            chip.irr |= bit;
        }
        if level {
            chip.last_irr |= bit;
        } else {
            chip.last_irr &= !bit;
        }
    }

    /// Re-evaluate the cascade and the INT output. Returns true on a low→high
    /// edge of INT.
    fn refresh(&mut self) -> bool {
        if self.chips[SLAVE].deliverable(false).is_some() {
            self.chips[MASTER].irr |= 1 << CASCADE_IRQ;
        }
        let out = self.chips[MASTER].deliverable(true).is_some();
        let rising = out && !self.output;
        self.output = out;
        rising
    }

    /// INTA cycle: pick the vector, update ISR/IRR. Returns the vector.
    fn acknowledge(&mut self) -> u8 {
        let Some(irq) = self.chips[MASTER].deliverable(true) else {
            // Spurious master IRQ7: no ISR bit is set.
            return self.chips[MASTER].irq_base + 7;
        };
        self.chips[MASTER].intack(irq);
        if irq == CASCADE_IRQ {
            match self.chips[SLAVE].deliverable(false) {
                Some(s) => {
                    self.chips[SLAVE].intack(s);
                    self.chips[SLAVE].irq_base + s
                }
                // Spurious slave IRQ7 (IRQ15).
                None => self.chips[SLAVE].irq_base + 7,
            }
        } else {
            self.chips[MASTER].irq_base + irq
        }
    }

    fn read_port(&mut self, port: PicPort, off: u8) -> u8 {
        let c = match port {
            PicPort::Elcr => return self.chips[usize::from(off)].elcr,
            PicPort::Master => MASTER,
            PicPort::Slave => SLAVE,
        };
        let chip = &mut self.chips[c];
        if off != 0 {
            return chip.imr;
        }
        if chip.poll {
            chip.poll = false;
            return match chip.deliverable(c == MASTER) {
                Some(irq) => {
                    chip.intack(irq);
                    0x80 | irq
                }
                None => 0,
            };
        }
        if chip.read_isr { chip.isr } else { chip.irr }
    }

    fn write_port(&mut self, port: PicPort, off: u8, val: u8) {
        let c = match port {
            PicPort::Elcr => {
                let c = usize::from(off);
                self.chips[c].elcr = val & ELCR_WRITABLE[c];
                return;
            }
            PicPort::Master => MASTER,
            PicPort::Slave => SLAVE,
        };
        self.write_chip(c, off, val);
    }

    fn write_chip(&mut self, c: usize, off: u8, val: u8) {
        let chip = &mut self.chips[c];
        if off == 0 {
            if (val & 0x10) != 0 {
                // ICW1: restart the initialization sequence.
                chip.icw4 = (val & 0x01) != 0;
                chip.single = (val & 0x02) != 0;
                chip.irr = 0;
                chip.last_irr = 0;
                chip.isr = 0;
                chip.imr = 0;
                chip.priority_add = 0;
                chip.read_isr = false;
                chip.poll = false;
                chip.special_mask = false;
                chip.auto_eoi = false;
                chip.rotate_on_auto_eoi = false;
                chip.special_fully_nested = false;
                chip.init = Init::Icw2;
            } else if (val & 0x08) == 0 {
                // OCW2: EOI, rotation, priority.
                let level = val & 7;
                match val >> 5 {
                    0 => chip.rotate_on_auto_eoi = false,
                    4 => chip.rotate_on_auto_eoi = true,
                    1 => chip.non_specific_eoi(false),
                    5 => chip.non_specific_eoi(true),
                    3 => chip.specific_eoi(level, false),
                    7 => chip.specific_eoi(level, true),
                    6 => chip.priority_add = (level + 1) & 7,
                    // 2: no operation.
                    _ => {}
                }
            } else {
                // OCW3: special mask, poll, read register select.
                if (val & 0x40) != 0 {
                    chip.special_mask = (val & 0x20) != 0;
                }
                if (val & 0x04) != 0 {
                    chip.poll = true;
                }
                if (val & 0x02) != 0 {
                    chip.read_isr = (val & 0x01) != 0;
                }
            }
        } else {
            match chip.init {
                Init::Icw2 => {
                    chip.irq_base = val & 0xF8;
                    chip.init = if !chip.single {
                        Init::Icw3
                    } else if chip.icw4 {
                        Init::Icw4
                    } else {
                        Init::Ready
                    };
                }
                Init::Icw3 => {
                    chip.init = if chip.icw4 { Init::Icw4 } else { Init::Ready };
                }
                Init::Icw4 => {
                    chip.auto_eoi = (val & 0x02) != 0;
                    chip.special_fully_nested = (val & 0x10) != 0;
                    chip.init = Init::Ready;
                }
                Init::Ready => chip.imr = val,
            }
        }
    }
}

struct Shared {
    state: Mutex<State>,
    notify: Box<dyn Fn() + Send + Sync>,
}

/// The dual 8259A pair. Cheap to clone; all clones share one controller.
#[derive(Clone)]
pub struct Pic {
    shared: Arc<Shared>,
}

impl Pic {
    /// A reset PIC. `notify` is called whenever [`Pic::output`] goes from low to
    /// high. It runs without the internal lock held.
    pub fn new(notify: Box<dyn Fn() + Send + Sync>) -> Self {
        let state = State {
            chips: [Chip::default(); 2],
            output: false,
        };
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(state),
                notify,
            }),
        }
    }

    /// Whether the INT line to the CPU is asserted.
    pub fn output(&self) -> bool {
        self.lock().output
    }

    /// INTA cycle: returns the interrupt vector and updates ISR/IRR. Call only
    /// while [`Pic::output`] is true and the CPU can take an external interrupt.
    /// A request withdrawn in between yields the spurious vector (base + 7).
    pub fn acknowledge(&self) -> u8 {
        self.with_state(State::acknowledge)
    }

    /// A [`PioDevice`] for one of the three port ranges. See the module docs.
    pub fn pio(&self, port: PicPort) -> PicPio {
        PicPio {
            pic: self.clone(),
            port,
        }
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let (result, rising) = {
            let mut st = self.lock();
            let result = f(&mut st);
            let rising = st.refresh();
            (result, rising)
        };
        if rising {
            (self.shared.notify)();
        }
        result
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl IrqChip for Pic {
    /// Pins 0..=15 (ISA IRQ numbers). Pin 2 is the cascade and is ignored.
    fn set_irq(&self, pin: u32, asserted: bool) {
        if pin == u32::from(CASCADE_IRQ) {
            log::warn!("PIC: pin 2 is the slave cascade and cannot be driven directly");
            return;
        }
        let (c, irq) = match pin {
            0..=7 => (MASTER, pin as u8),
            8..=15 => (SLAVE, (pin - 8) as u8),
            _ => {
                log::warn!("PIC: pin {pin} out of range");
                return;
            }
        };
        self.with_state(|st| st.set_line(c, irq, asserted));
    }
}

/// One port range of a [`Pic`], as a [`PioDevice`]. Create with [`Pic::pio`].
pub struct PicPio {
    pic: Pic,
    port: PicPort,
}

impl PioDevice for PicPio {
    fn read(&self, offset: u64, data: &mut [u8]) {
        for (i, byte) in data.iter_mut().enumerate() {
            let off = offset + i as u64;
            *byte = if off < u64::from(PicPort::LEN) {
                let off = off as u8;
                self.pic.with_state(|st| st.read_port(self.port, off))
            } else {
                0xFF
            };
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        for (i, &val) in data.iter().enumerate() {
            let off = offset + i as u64;
            if off < u64::from(PicPort::LEN) {
                let off = off as u8;
                self.pic.with_state(|st| st.write_port(self.port, off, val));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::OnceLock;

    use super::*;
    use crate::PioDevice;
    use crate::irq::IrqChip;

    /// A PIC with its notify counter and the three port devices.
    struct Rig {
        pic: Pic,
        notes: Arc<AtomicUsize>,
        m: PicPio,
        s: PicPio,
        e: PicPio,
    }

    impl Rig {
        fn new() -> Self {
            let notes = Arc::new(AtomicUsize::new(0));
            let n = Arc::clone(&notes);
            let pic = Pic::new(Box::new(move || {
                n.fetch_add(1, Ordering::SeqCst);
            }));
            Self {
                m: pic.pio(PicPort::Master),
                s: pic.pio(PicPort::Slave),
                e: pic.pio(PicPort::Elcr),
                pic,
                notes,
            }
        }

        /// Full ICW1-4 sequence as the PC firmware and Linux send it.
        /// `icw4` is the ICW4 byte, or `None` to omit ICW4 (IC4=0).
        fn init(&self, mbase: u8, sbase: u8, icw4: Option<u8>) {
            let ic4 = if icw4.is_some() { 0x01 } else { 0x00 };
            wr(&self.m, 0, 0x10 | ic4);
            wr(&self.m, 1, mbase);
            wr(&self.m, 1, 0x04); // slave on IR2
            if let Some(v) = icw4 {
                wr(&self.m, 1, v);
            }
            wr(&self.s, 0, 0x10 | ic4);
            wr(&self.s, 1, sbase);
            wr(&self.s, 1, 0x02); // slave id 2
            if let Some(v) = icw4 {
                wr(&self.s, 1, v);
            }
        }

        fn raise(&self, pin: u32) {
            self.pic.set_irq(pin, true);
        }

        fn lower(&self, pin: u32) {
            self.pic.set_irq(pin, false);
        }

        /// OCW3 read-ISR, then read port 0.
        fn master_isr(&self) -> u8 {
            wr(&self.m, 0, 0x0B);
            rd(&self.m, 0)
        }

        fn slave_isr(&self) -> u8 {
            wr(&self.s, 0, 0x0B);
            rd(&self.s, 0)
        }
    }

    fn wr(d: &PicPio, off: u64, v: u8) {
        d.write(off, &[v]);
    }

    fn rd(d: &PicPio, off: u64) -> u8 {
        let mut b = [0u8];
        d.read(off, &mut b);
        b[0]
    }

    #[test]
    fn port_ranges_match_pc_layout() {
        assert_eq!(PicPort::Master.base(), 0x20);
        assert_eq!(PicPort::Slave.base(), 0xA0);
        assert_eq!(PicPort::Elcr.base(), 0x4D0);
        assert_eq!(PicPort::LEN, 2);
    }

    #[test]
    fn power_on_is_idle_and_unmasked() {
        let rig = Rig::new();
        assert!(!rig.pic.output());
        rig.raise(0);
        assert!(rig.pic.output());
        // Vector base 0 before any ICW2.
        assert_eq!(rig.pic.acknowledge(), 0x00);
    }

    #[test]
    fn ovmf_init_timer_vector_0x68() {
        let rig = Rig::new();
        rig.init(0x68, 0x70, Some(0x01));
        rig.raise(0);
        assert!(rig.pic.output());
        assert_eq!(rig.pic.acknowledge(), 0x68);
        assert!(!rig.pic.output());
        assert_eq!(rig.master_isr(), 0x01);
        wr(&rig.m, 0, 0x20); // non-specific EOI
        assert_eq!(rig.master_isr(), 0x00);
    }

    #[test]
    fn linux_init_0x20_0x28_slave_irq_through_cascade() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(9); // slave IR1
        assert!(rig.pic.output());
        assert_eq!(rig.pic.acknowledge(), 0x29);
        assert_eq!(rig.master_isr(), 0x04, "IR2 in service on master");
        assert_eq!(rig.slave_isr(), 0x02, "slave IR1 in service");
        wr(&rig.s, 0, 0x20);
        wr(&rig.m, 0, 0x20);
        assert_eq!(rig.master_isr(), 0);
        assert_eq!(rig.slave_isr(), 0);
    }

    #[test]
    fn seabios_style_init_without_icw4_keeps_auto_eoi_off() {
        let rig = Rig::new();
        rig.init(0x08, 0x70, None);
        rig.raise(0);
        assert_eq!(rig.pic.acknowledge(), 0x08);
        assert_eq!(rig.master_isr(), 0x01, "without AEOI the ISR is set");
    }

    #[test]
    fn single_mode_skips_icw3() {
        let rig = Rig::new();
        wr(&rig.m, 0, 0x13); // ICW1: IC4=1, SNGL=1
        wr(&rig.m, 1, 0x20); // ICW2
        wr(&rig.m, 1, 0x03); // ICW4 directly: AEOI, 8086 mode
        rig.raise(0);
        assert_eq!(rig.pic.acknowledge(), 0x20);
        assert_eq!(rig.master_isr(), 0, "AEOI means nothing stays in service");
    }

    #[test]
    fn icw2_low_three_bits_are_ignored() {
        let rig = Rig::new();
        rig.init(0x6B, 0x73, Some(0x01));
        rig.raise(0);
        assert_eq!(rig.pic.acknowledge(), 0x68);
    }

    #[test]
    fn icw1_clears_mask_requests_and_service() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(3);
        rig.pic.acknowledge();
        wr(&rig.m, 1, 0xFE); // mask all but IR0
        wr(&rig.m, 0, 0x11); // re-init
        assert_eq!(rd(&rig.m, 1), 0x00, "IMR cleared by ICW1");
        assert_eq!(rig.master_isr(), 0x00, "ISR cleared by ICW1");
        wr(&rig.m, 0, 0x0A);
        assert_eq!(rd(&rig.m, 0), 0x00, "IRR cleared by ICW1");
    }

    #[test]
    fn ocw1_mask_blocks_and_unmask_releases() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        wr(&rig.m, 1, 0x08); // mask IR3
        assert_eq!(rd(&rig.m, 1), 0x08);
        rig.raise(3);
        assert!(!rig.pic.output());
        wr(&rig.m, 1, 0x00);
        assert!(rig.pic.output());
        assert_eq!(rig.pic.acknowledge(), 0x23);
    }

    #[test]
    fn fixed_priority_lowest_number_first() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(3);
        rig.raise(1);
        assert_eq!(rig.pic.acknowledge(), 0x21);
        // IR3 is blocked by the in-service IR1.
        assert!(!rig.pic.output());
        wr(&rig.m, 0, 0x20);
        assert_eq!(rig.pic.acknowledge(), 0x23);
    }

    #[test]
    fn higher_priority_preempts_in_service_lower_blocks() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(5);
        assert_eq!(rig.pic.acknowledge(), 0x25);
        rig.raise(6);
        assert!(!rig.pic.output(), "IR6 is lower priority than in-service IR5");
        rig.raise(1);
        assert!(rig.pic.output(), "IR1 preempts IR5");
        assert_eq!(rig.pic.acknowledge(), 0x21);
    }

    #[test]
    fn non_specific_eoi_clears_highest_in_service() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(3);
        assert_eq!(rig.pic.acknowledge(), 0x23);
        rig.raise(1);
        assert_eq!(rig.pic.acknowledge(), 0x21);
        assert_eq!(rig.master_isr(), 0x0A);
        wr(&rig.m, 0, 0x20);
        assert_eq!(rig.master_isr(), 0x08, "IR1 cleared first, IR3 still in service");
        wr(&rig.m, 0, 0x20);
        assert_eq!(rig.master_isr(), 0x00);
    }

    #[test]
    fn specific_eoi_clears_named_level_only() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(3);
        rig.pic.acknowledge();
        rig.raise(1);
        rig.pic.acknowledge();
        wr(&rig.m, 0, 0x63); // specific EOI, IR3
        assert_eq!(rig.master_isr(), 0x02);
        wr(&rig.m, 0, 0x61); // specific EOI, IR1
        assert_eq!(rig.master_isr(), 0x00);
    }

    #[test]
    fn rotate_on_non_specific_eoi() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(1);
        rig.pic.acknowledge();
        wr(&rig.m, 0, 0xA0); // EOI and rotate: IR1 becomes lowest
        assert_eq!(rig.master_isr(), 0x00);
        // Priority now starts at IR2: IR4 beats IR1.
        rig.raise(1);
        rig.raise(4);
        assert_eq!(rig.pic.acknowledge(), 0x24);
    }

    #[test]
    fn rotate_on_specific_eoi() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(3);
        rig.pic.acknowledge();
        wr(&rig.m, 0, 0xE3); // rotate on specific EOI, IR3: IR4 becomes highest
        assert_eq!(rig.master_isr(), 0x00);
        rig.raise(1);
        rig.raise(4);
        assert_eq!(rig.pic.acknowledge(), 0x24);
    }

    #[test]
    fn set_priority_command() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        wr(&rig.m, 0, 0xC4); // set priority: IR4 becomes lowest, IR5 highest
        rig.raise(0);
        rig.raise(5);
        assert_eq!(rig.pic.acknowledge(), 0x25);
    }

    #[test]
    fn rotate_in_auto_eoi_mode() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x03)); // AEOI
        wr(&rig.m, 0, 0x80); // rotate in AEOI mode on
        rig.raise(4);
        assert_eq!(rig.pic.acknowledge(), 0x24);
        assert_eq!(rig.master_isr(), 0x00, "AEOI leaves nothing in service");
        // Rotation after IR4: IR5, IR6, IR7 ... IR3 is lowest, so IR6 wins over IR3.
        rig.raise(3);
        rig.raise(6);
        assert_eq!(rig.pic.acknowledge(), 0x26);
        wr(&rig.m, 0, 0x00); // rotate in AEOI mode off
    }

    #[test]
    fn auto_eoi_does_not_set_isr() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x03));
        rig.raise(0);
        assert_eq!(rig.pic.acknowledge(), 0x20);
        assert_eq!(rig.master_isr(), 0x00);
        assert!(!rig.pic.output());
    }

    #[test]
    fn ocw3_read_isr_and_irr() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(4);
        wr(&rig.m, 0, 0x0A); // read IRR
        assert_eq!(rd(&rig.m, 0), 0x10);
        rig.pic.acknowledge();
        wr(&rig.m, 0, 0x0B); // read ISR
        assert_eq!(rd(&rig.m, 0), 0x10);
        wr(&rig.m, 0, 0x0A); // read IRR again: edge request was consumed
        assert_eq!(rd(&rig.m, 0), 0x00);
    }

    #[test]
    fn poll_mode_acknowledges_and_returns_word() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(4);
        wr(&rig.m, 0, 0x0C); // poll command
        assert_eq!(rd(&rig.m, 0), 0x84, "bit7 + IR4");
        assert_eq!(rig.master_isr(), 0x10, "poll acknowledges IR4");
        wr(&rig.m, 0, 0x0C);
        assert_eq!(rd(&rig.m, 0), 0x00, "nothing pending now");
    }

    #[test]
    fn poll_word_is_zero_without_request() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        wr(&rig.m, 0, 0x0C);
        assert_eq!(rd(&rig.m, 0), 0x00);
    }

    #[test]
    fn special_mask_mode_lets_lower_priority_through() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(1);
        assert_eq!(rig.pic.acknowledge(), 0x21);
        // Mask the in-service IR1, then set special mask mode (ESMM=1, SMM=1).
        wr(&rig.m, 1, 0x02);
        wr(&rig.m, 0, 0x68);
        rig.raise(5);
        assert!(rig.pic.output(), "IR5 passes the masked in-service IR1");
        assert_eq!(rig.pic.acknowledge(), 0x25);
        // Reset special mask mode (ESMM=1, SMM=0): IR1 blocks again.
        wr(&rig.m, 0, 0x48);
        rig.raise(6);
        assert!(!rig.pic.output());
    }

    #[test]
    fn special_mask_ignored_without_esmm() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(1);
        rig.pic.acknowledge();
        wr(&rig.m, 1, 0x02);
        wr(&rig.m, 0, 0x28); // SMM bit without ESMM: no effect
        rig.raise(5);
        assert!(!rig.pic.output());
    }

    #[test]
    fn edge_pin_latches_once_per_rising_edge() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(4);
        assert_eq!(rig.pic.acknowledge(), 0x24);
        wr(&rig.m, 0, 0x20);
        assert!(!rig.pic.output(), "line still high: no new edge");
        rig.lower(4);
        rig.raise(4);
        assert!(rig.pic.output());
    }

    #[test]
    fn edge_pin_request_withdrawn_before_ack_is_still_latched() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(4);
        rig.lower(4);
        assert!(rig.pic.output(), "edge request is latched, not level");
    }

    #[test]
    fn level_pin_stays_requested_while_high() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        wr(&rig.e, 0, 1 << 4); // IR4 level
        rig.raise(4);
        assert_eq!(rig.pic.acknowledge(), 0x24);
        assert!(!rig.pic.output(), "in service blocks it");
        assert_eq!(rd(&rig.m, 0), 0x10, "IRR still set for a high level line");
        wr(&rig.m, 0, 0x20); // EOI while line still high
        assert!(rig.pic.output(), "redelivered");
        assert_eq!(rig.pic.acknowledge(), 0x24);
    }

    #[test]
    fn level_pin_deasserted_before_ack_is_withdrawn() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        wr(&rig.e, 0, 1 << 4);
        rig.raise(4);
        assert!(rig.pic.output());
        rig.lower(4);
        assert!(!rig.pic.output());
    }

    #[test]
    fn level_and_edge_coexist_on_different_pins() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        wr(&rig.e, 0, 1 << 6); // IR6 level, IR4 edge
        rig.raise(6);
        rig.raise(4);
        assert_eq!(rig.pic.acknowledge(), 0x24);
        wr(&rig.m, 0, 0x20);
        assert_eq!(rig.pic.acknowledge(), 0x26);
    }

    #[test]
    fn elcr_bits_masked_per_chip() {
        let rig = Rig::new();
        wr(&rig.e, 0, 0xFF);
        assert_eq!(rd(&rig.e, 0), 0xF8, "IRQ0-2 are hard-wired edge");
        wr(&rig.e, 1, 0xFF);
        assert_eq!(rd(&rig.e, 1), 0xDE, "IRQ8 and IRQ13 are hard-wired edge");
        wr(&rig.e, 0, 0x00);
        assert_eq!(rd(&rig.e, 0), 0x00);
    }

    #[test]
    fn cascade_masked_ir2_blocks_slave() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        wr(&rig.m, 1, 0x04); // mask IR2 on master
        rig.raise(9);
        assert!(!rig.pic.output());
        wr(&rig.m, 1, 0x00);
        assert!(rig.pic.output());
        assert_eq!(rig.pic.acknowledge(), 0x29);
    }

    #[test]
    fn slave_priority_order_inside_slave() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(14); // slave IR6
        rig.raise(10); // slave IR2
        assert_eq!(rig.pic.acknowledge(), 0x2A);
        assert_eq!(rig.slave_isr(), 0x04);
        // Slave IR2 in service: IR6 blocked on slave, master IR2 still in service.
        assert!(!rig.pic.output());
    }

    #[test]
    fn irq8_to_15_route_to_slave_pins() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(8); // slave IR0 = RTC
        assert_eq!(rig.pic.acknowledge(), 0x28);
    }

    #[test]
    fn spurious_slave_irq7_when_cascade_request_withdrawn() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(9); // slave IR1 latches master IR2
        assert!(rig.pic.output());
        wr(&rig.s, 1, 0x02); // mask slave IR1 before INTA
        assert!(rig.pic.output(), "master IR2 stays latched");
        assert_eq!(rig.pic.acknowledge(), 0x2F, "spurious IRQ15 = slave base + 7");
        assert_eq!(rig.master_isr(), 0x04, "master IR2 is in service");
        assert_eq!(rig.slave_isr(), 0x00, "no slave ISR bit for spurious");
    }

    #[test]
    fn spurious_master_irq7_sets_no_isr() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(3);
        assert!(rig.pic.output());
        wr(&rig.m, 1, 0x08); // mask IR3 before INTA
        assert!(!rig.pic.output());
        assert_eq!(rig.pic.acknowledge(), 0x27);
        assert_eq!(rig.master_isr(), 0x00);
    }

    #[test]
    fn acknowledge_with_nothing_pending_returns_base_plus_7() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        assert_eq!(rig.pic.acknowledge(), 0x27);
        assert_eq!(rig.master_isr(), 0x00);
    }

    #[test]
    fn cascade_pin_is_not_external() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(2);
        assert!(!rig.pic.output());
    }

    #[test]
    fn out_of_range_pins_are_ignored() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(16);
        rig.raise(1000);
        assert!(!rig.pic.output());
    }

    #[test]
    fn notify_fires_on_rising_output_only() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(1);
        assert_eq!(rig.notes.load(Ordering::SeqCst), 1);
        rig.raise(3); // already high, lower priority: no new rising edge
        assert_eq!(rig.notes.load(Ordering::SeqCst), 1);
        rig.pic.acknowledge(); // IR1 in service: IR3 is blocked, output drops
        assert!(!rig.pic.output());
        assert_eq!(rig.notes.load(Ordering::SeqCst), 1);
        wr(&rig.m, 0, 0x20); // EOI: pending IR3 now rises the output again
        assert!(rig.pic.output());
        assert_eq!(rig.notes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn notify_runs_without_lock_held() {
        // The callback calls back into the PIC; this would deadlock if the lock
        // were held during notify.
        let cell: Arc<OnceLock<Pic>> = Arc::new(OnceLock::new());
        let cell2 = Arc::clone(&cell);
        let count = Arc::new(AtomicUsize::new(0));
        let count2 = Arc::clone(&count);
        let pic = Pic::new(Box::new(move || {
            count2.fetch_add(1, Ordering::SeqCst);
            let p = cell2.get().expect("pic stored");
            assert!(p.output());
        }));
        assert!(cell.set(pic.clone()).is_ok());
        let m = pic.pio(PicPort::Master);
        wr(&m, 0, 0x11);
        wr(&m, 1, 0x20);
        wr(&m, 1, 0x04);
        wr(&m, 1, 0x01);
        pic.set_irq(0, true);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn imr_reads_back_and_is_independent_of_isr() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        wr(&rig.m, 1, 0xA5);
        assert_eq!(rd(&rig.m, 1), 0xA5);
        assert_eq!(rig.master_isr(), 0x00);
    }

    #[test]
    fn oversized_access_reads_ff_past_the_range() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        let mut buf = [0u8; 4];
        rig.m.read(0, &mut buf);
        assert_eq!(buf[2], 0xFF);
        assert_eq!(buf[3], 0xFF);
        // Writes past the range are dropped, not applied to port 0/1 again.
        rig.m.write(2, &[0x00, 0x00]);
        assert_eq!(rd(&rig.m, 1), 0x00);
    }

    #[test]
    fn ocw2_noop_and_eoi_without_service_are_harmless() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        wr(&rig.m, 0, 0x20); // non-specific EOI with nothing in service
        wr(&rig.m, 0, 0x40); // OCW2 "no operation" (bits 7..5 = 010)
        rig.raise(4);
        assert_eq!(rig.pic.acknowledge(), 0x24);
    }

    #[test]
    fn slave_vectors_use_slave_base() {
        let rig = Rig::new();
        rig.init(0x08, 0x70, Some(0x01));
        rig.raise(12); // slave IR4 = IRQ12
        assert_eq!(rig.pic.acknowledge(), 0x74);
    }

    #[test]
    fn sfnm_lets_slave_preempt_while_slave_in_service() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x11)); // AEOI off, SFNM on (bit 4)
        rig.raise(9); // slave IR1
        assert_eq!(rig.pic.acknowledge(), 0x29);
        // Slave IR0 (IRQ8) is higher priority inside the slave.
        rig.raise(8);
        assert!(rig.pic.output(), "SFNM ignores the cascade ISR bit on master");
        assert_eq!(rig.pic.acknowledge(), 0x28);
    }

    #[test]
    fn without_sfnm_cascade_isr_blocks_slave_preemption() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        rig.raise(9);
        assert_eq!(rig.pic.acknowledge(), 0x29);
        rig.raise(8);
        assert!(!rig.pic.output(), "master IR2 in service blocks everything below it");
    }

    #[test]
    fn icw1_resets_priority_rotation() {
        let rig = Rig::new();
        rig.init(0x20, 0x28, Some(0x01));
        wr(&rig.m, 0, 0xC5); // set priority: IR5 lowest, IR6 highest
        wr(&rig.m, 0, 0x11); // re-init resets priority to IR0 highest
        wr(&rig.m, 1, 0x20);
        wr(&rig.m, 1, 0x04);
        wr(&rig.m, 1, 0x01);
        rig.raise(0);
        rig.raise(6);
        assert_eq!(rig.pic.acknowledge(), 0x20);
    }
}
