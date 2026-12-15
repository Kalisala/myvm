//! Interrupt wiring between devices and interrupt controllers.
//!
//! A device raising an interrupt only sees an [`IrqLine`]. The machine decides
//! where the line goes (PIC pin, IOAPIC pin, both — ISA IRQs are wired to both
//! the 8259 and the IOAPIC, with ISA IRQ0 on IOAPIC pin 2).

use std::sync::Arc;

/// One interrupt input wire. Callable from any thread (vCPU threads, timer
/// thread, I/O threads). Must be cheap and must never block on guest progress.
pub trait IrqLine: Send + Sync {
    /// Drive the line high (asserted) or low.
    fn set_level(&self, asserted: bool);

    /// Edge-triggered convenience: assert then deassert.
    fn pulse(&self) {
        self.set_level(true);
        self.set_level(false);
    }
}

/// A controller with numbered input pins (8259 pair, IOAPIC).
pub trait IrqChip: Send + Sync {
    fn set_irq(&self, pin: u32, asserted: bool);
}

/// An [`IrqLine`] bound to one pin of an [`IrqChip`].
pub struct ChipLine {
    chip: Arc<dyn IrqChip>,
    pin: u32,
}

impl ChipLine {
    pub fn new(chip: Arc<dyn IrqChip>, pin: u32) -> Self {
        Self { chip, pin }
    }
}

impl IrqLine for ChipLine {
    fn set_level(&self, asserted: bool) {
        self.chip.set_irq(self.pin, asserted);
    }
}

/// Fans one line out to several (e.g. ISA IRQ n → PIC pin n + IOAPIC pin m).
pub struct SplitLine(pub Vec<Arc<dyn IrqLine>>);

impl IrqLine for SplitLine {
    fn set_level(&self, asserted: bool) {
        for l in &self.0 {
            l.set_level(asserted);
        }
    }
}

/// A line that goes nowhere (unconnected pins, tests).
pub struct NullLine;

impl IrqLine for NullLine {
    fn set_level(&self, _asserted: bool) {}
}
