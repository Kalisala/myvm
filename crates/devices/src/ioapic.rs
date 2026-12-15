//! I/O APIC, modelled on the Intel 82093AA (register version `0x20`, with the
//! EOI register) and on QEMU's `hw/intc/ioapic.c`.
//!
//! # Bus registration
//!
//! [`IoApic`] is a cheap handle; clones share one controller. Register it as:
//!
//! ```text
//! bus.add_mmio(IOAPIC_BASE, IOAPIC_MMIO_LEN, Arc::new(ioapic.clone()))
//! ```
//!
//! `IOAPIC_BASE` is `0xFEC0_0000`; the window is 4 KiB. Registers, decoded from
//! the low 8 bits of the offset (as QEMU does):
//!
//! | Offset | Register                                          |
//! |--------|---------------------------------------------------|
//! | `+0x00`| IOREGSEL: 8-bit index of the indirect register    |
//! | `+0x10`| IOWIN: 32-bit data for the selected register      |
//! | `+0x40`| EOI: write a vector (low byte) to clear remote IRR |
//!
//! Indirect registers: `0x00` ID (bits 27..24), `0x01` VER (`0x0017_0020`:
//! 24 entries, version `0x20`), `0x02` ARB (= ID, read-only), `0x10 + 2n`
//! and `0x11 + 2n` the low and high dwords of redirection entry `n` (`n` < 24).
//! Other indices read 0 and ignore writes.
//!
//! # Pins and polarity
//!
//! [`IrqChip::set_irq`] takes the **logical request**: `asserted == true` means
//! the device is requesting an interrupt, whatever the electrical polarity.
//! Devices never think about polarity. The redirection entry's polarity bit is
//! stored and readable, but it does not invert `set_irq`: the integrator (or the
//! device) supplies the logical request.
//!
//! # Delivery
//!
//! - Edge entries: a rising request latches the pin. The latch is delivered once,
//!   when the entry is unmasked. A request raised while masked is not lost.
//! - Level entries: while the request is high, unmasked and Remote IRR is clear,
//!   the interrupt is delivered and Remote IRR is set. [`IoApic::end_of_interrupt`]
//!   clears Remote IRR for matching vectors and delivers again if the line is still
//!   high.
//! - Delivery mode bits map to [`hv::DeliveryMode`]. ExtINT (`0b111`) is not
//!   delivered here (the 8259 path handles it) and logs a warning. Reserved modes
//!   (`0b011`, `0b110`) are never delivered.
//! - The `deliver` callback runs without any lock held.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use hv::{DeliveryMode, InterruptRequest};

use crate::MmioDevice;
use crate::irq::IrqChip;

/// Guest physical base of the IOAPIC window.
pub const IOAPIC_BASE: u64 = 0xFEC0_0000;
/// Length of the IOAPIC MMIO window.
pub const IOAPIC_MMIO_LEN: u64 = 0x1000;

const PINS: usize = 24;
/// Number of interrupt input pins.
pub const IOAPIC_PINS: u32 = PINS as u32;
const VERSION: u32 = 0x20;
const MAX_REDIR_INDEX: u32 = IOAPIC_PINS - 1;

const REG_ID: u8 = 0x00;
const REG_VER: u8 = 0x01;
const REG_ARB: u8 = 0x02;
const REG_REDIR: u8 = 0x10;
const REG_REDIR_END: u8 = REG_REDIR + 2 * PINS as u8;

const MMIO_SELECT: u64 = 0x00;
const MMIO_WINDOW: u64 = 0x10;
const MMIO_EOI: u64 = 0x40;

// Redirection entry bits (64-bit entry: low dword bits 0..31, high dword 32..63).
const BIT_LOGICAL: u64 = 1 << 11;
const BIT_REMOTE_IRR: u64 = 1 << 14;
const BIT_LEVEL: u64 = 1 << 15;
const BIT_MASK: u64 = 1 << 16;
/// Writable bits of the low dword: vector, delivery mode, destination mode,
/// polarity, trigger mode and mask. Delivery status (bit 12) and Remote IRR
/// (bit 14) are read-only.
const LOW_WRITABLE: u64 = 0x0001_AFFF;
/// Writable bits of the high dword: destination (bits 31..24).
const HIGH_WRITABLE: u32 = 0xFF00_0000;

/// Maps the 3-bit delivery mode field of a redirection entry.
fn delivery_mode(bits: u8) -> Option<DeliveryMode> {
    match bits & 7 {
        0 => Some(DeliveryMode::Fixed),
        1 => Some(DeliveryMode::LowestPriority),
        2 => Some(DeliveryMode::Smi),
        4 => Some(DeliveryMode::Nmi),
        5 => Some(DeliveryMode::Init),
        7 => Some(DeliveryMode::ExtInt),
        // 3 and 6 are reserved.
        _ => None,
    }
}

fn entry_delivery_bits(entry: u64) -> u8 {
    ((entry >> 8) & 7) as u8
}

struct State {
    id: u8,
    /// IOREGSEL.
    select: u8,
    /// Raw redirection entries; the read-only bits are maintained here.
    entries: [u64; PINS],
    /// Logical request state of each pin.
    line: u32,
    /// Edge pins: a rising edge that has not been delivered yet.
    pending: u32,
}

impl State {
    fn new(id: u8) -> Self {
        Self {
            id: id & 0x0F,
            select: 0,
            // Reset: every entry is masked.
            entries: [BIT_MASK; PINS],
            line: 0,
            pending: 0,
        }
    }

    fn read_window(&self) -> u32 {
        match self.select {
            REG_ID | REG_ARB => u32::from(self.id) << 24,
            REG_VER => (MAX_REDIR_INDEX << 16) | VERSION,
            sel @ REG_REDIR..REG_REDIR_END => {
                let entry = self.entries[usize::from((sel - REG_REDIR) >> 1)];
                if (sel - REG_REDIR) & 1 == 0 {
                    entry as u32
                } else {
                    (entry >> 32) as u32
                }
            }
            _ => 0,
        }
    }

    fn write_window(&mut self, val: u32) {
        match self.select {
            REG_ID => self.id = ((val >> 24) & 0x0F) as u8,
            sel @ REG_REDIR..REG_REDIR_END => {
                let index = usize::from((sel - REG_REDIR) >> 1);
                let entry = &mut self.entries[index];
                if (sel - REG_REDIR) & 1 == 0 {
                    *entry = (*entry & !LOW_WRITABLE) | (u64::from(val) & LOW_WRITABLE);
                    let mode = delivery_mode(entry_delivery_bits(*entry));
                    if matches!(mode, None | Some(DeliveryMode::ExtInt)) {
                        log::warn!(
                            "IOAPIC: pin {index} programmed with delivery mode {:#b}; \
                             it will not be delivered",
                            entry_delivery_bits(*entry)
                        );
                    }
                } else {
                    *entry = (*entry & 0xFFFF_FFFF) | (u64::from(val & HIGH_WRITABLE) << 32);
                }
            }
            _ => {}
        }
    }

    /// Remote IRR of every level entry with `vector` is cleared (datasheet EOI).
    fn end_of_interrupt(&mut self, vector: u8) {
        for entry in &mut self.entries {
            if *entry & BIT_LEVEL != 0 && *entry as u8 == vector {
                *entry &= !BIT_REMOTE_IRR;
            }
        }
    }

    /// Collects every interrupt that is now deliverable into `out`, updating
    /// pending/Remote IRR state. Callers deliver `out` after unlocking.
    fn service(&mut self, out: &mut Vec<InterruptRequest>) {
        for pin in 0..PINS {
            let bit = 1u32 << pin;
            let entry = self.entries[pin];
            if entry & BIT_MASK != 0 {
                continue;
            }
            let level = entry & BIT_LEVEL != 0;
            let requested = if level {
                (self.line & bit) != 0 && (entry & BIT_REMOTE_IRR) == 0
            } else {
                (self.pending & bit) != 0
            };
            if !requested {
                continue;
            }
            if !level {
                self.pending &= !bit;
            }
            let delivery = match delivery_mode(entry_delivery_bits(entry)) {
                Some(DeliveryMode::ExtInt) | None => continue,
                Some(delivery) => delivery,
            };
            if level {
                self.entries[pin] |= BIT_REMOTE_IRR;
            }
            out.push(InterruptRequest {
                vector: entry as u8,
                delivery,
                destination: ((entry >> 56) & 0xFF) as u32,
                logical_destination: (entry & BIT_LOGICAL) != 0,
                level_triggered: level,
            });
        }
    }
}

struct Shared {
    state: Mutex<State>,
    deliver: Arc<dyn Fn(&InterruptRequest) + Send + Sync>,
}

/// The I/O APIC. Cheap to clone; all clones share one controller.
#[derive(Clone)]
pub struct IoApic {
    shared: Arc<Shared>,
}

impl IoApic {
    /// A reset IOAPIC with ID `id` (low 4 bits used). Every entry is masked.
    /// `deliver` receives each interrupt message to deliver to the local APICs.
    pub fn new(id: u8, deliver: Arc<dyn Fn(&InterruptRequest) + Send + Sync>) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State::new(id)),
                deliver,
            }),
        }
    }

    /// EOI from the local APIC (the integrator calls this on `VcpuExit::ApicEoi`).
    /// Clears Remote IRR of level entries with `vector`, then re-delivers any
    /// level line that is still asserted.
    pub fn end_of_interrupt(&self, vector: u8) {
        self.locked(|st, out| {
            st.end_of_interrupt(vector);
            st.service(out);
        });
    }

    /// Runs `f` under the lock, then delivers whatever it queued, unlocked.
    fn locked<R>(&self, f: impl FnOnce(&mut State, &mut Vec<InterruptRequest>) -> R) -> R {
        let mut out = Vec::new();
        let result = {
            let mut st = self.lock();
            f(&mut st, &mut out)
        };
        for req in &out {
            (self.shared.deliver)(req);
        }
        result
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads the aligned dword at `addr` (low 8 bits decoded).
    fn read_dword(&self, addr: u64) -> u32 {
        match addr & 0xFF {
            MMIO_SELECT => u32::from(self.lock().select),
            MMIO_WINDOW => self.lock().read_window(),
            _ => 0,
        }
    }

    /// Writes the aligned dword at `addr` (low 8 bits decoded).
    fn write_dword(&self, addr: u64, val: u32) {
        match addr & 0xFF {
            MMIO_SELECT => {
                let mut st = self.lock();
                st.select = val as u8;
            }
            MMIO_WINDOW => self.locked(|st, out| {
                st.write_window(val);
                st.service(out);
            }),
            MMIO_EOI => self.end_of_interrupt(val as u8),
            _ => {}
        }
    }
}

impl MmioDevice for IoApic {
    fn read(&self, offset: u64, data: &mut [u8]) {
        for (i, byte) in data.iter_mut().enumerate() {
            let addr = offset + i as u64;
            let word = self.read_dword(addr & !3);
            *byte = word.to_le_bytes()[(addr & 3) as usize];
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut i = 0;
        while i < data.len() {
            let addr = offset + i as u64;
            let start = (addr & 3) as usize;
            let n = (4 - start).min(data.len() - i);
            // A partial dword is merged with its current value first.
            let mut bytes = if n == 4 {
                [0u8; 4]
            } else {
                self.read_dword(addr & !3).to_le_bytes()
            };
            bytes[start..start + n].copy_from_slice(&data[i..i + n]);
            self.write_dword(addr & !3, u32::from_le_bytes(bytes));
            i += n;
        }
    }
}

impl IrqChip for IoApic {
    /// Logical request on `pin` (0..24): `asserted` means "requesting".
    fn set_irq(&self, pin: u32, asserted: bool) {
        if pin >= IOAPIC_PINS {
            log::warn!("IOAPIC: pin {pin} out of range");
            return;
        }
        self.locked(|st, out| {
            let index = pin as usize;
            let bit = 1u32 << pin;
            let rising = asserted && (st.line & bit) == 0;
            if asserted {
                st.line |= bit;
            } else {
                st.line &= !bit;
            }
            if rising {
                let entry = st.entries[index];
                if entry & BIT_LEVEL == 0 {
                    st.pending |= bit;
                }
                if delivery_mode(entry_delivery_bits(entry)) == Some(DeliveryMode::ExtInt) {
                    log::warn!("IOAPIC: pin {pin} is an ExtINT entry; ignored (use the 8259 path)");
                }
            }
            st.service(out);
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::MmioDevice;
    use crate::irq::IrqChip;

    type Log = Arc<Mutex<Vec<InterruptRequest>>>;

    fn recorder() -> (IoApic, Log) {
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&log);
        let io = IoApic::new(
            0,
            Arc::new(move |r: &InterruptRequest| {
                sink.lock().unwrap().push(*r);
            }),
        );
        (io, log)
    }

    fn delivered(log: &Log) -> Vec<InterruptRequest> {
        log.lock().unwrap().clone()
    }

    fn mmio_w32(io: &IoApic, off: u64, v: u32) {
        io.write(off, &v.to_le_bytes());
    }

    fn mmio_r32(io: &IoApic, off: u64) -> u32 {
        let mut b = [0u8; 4];
        io.read(off, &mut b);
        u32::from_le_bytes(b)
    }

    fn reg_read(io: &IoApic, sel: u8) -> u32 {
        mmio_w32(io, MMIO_SELECT, u32::from(sel));
        mmio_r32(io, MMIO_WINDOW)
    }

    fn reg_write(io: &IoApic, sel: u8, val: u32) {
        mmio_w32(io, MMIO_SELECT, u32::from(sel));
        mmio_w32(io, MMIO_WINDOW, val);
    }

    fn low_sel(pin: u8) -> u8 {
        REG_REDIR + 2 * pin
    }

    /// Programs redirection entry `pin` through the indirect registers.
    fn program(
        io: &IoApic,
        pin: u8,
        vector: u8,
        delivery: u8,
        level: bool,
        masked: bool,
        dest: u8,
    ) {
        let low = u32::from(vector)
            | (u32::from(delivery & 7) << 8)
            | (u32::from(level) << 15)
            | (u32::from(masked) << 16);
        reg_write(io, low_sel(pin), low);
        reg_write(io, low_sel(pin) + 1, u32::from(dest) << 24);
    }

    fn unmask(io: &IoApic, pin: u8) {
        let low = reg_read(io, low_sel(pin)) & !(1 << 16);
        reg_write(io, low_sel(pin), low);
    }

    #[test]
    fn version_and_id_registers() {
        let (io, _) = recorder();
        assert_eq!(reg_read(&io, REG_VER), 0x0017_0020);
        assert_eq!(reg_read(&io, REG_ID), 0);
        assert_eq!(reg_read(&io, REG_ARB), 0);
        let io = IoApic::new(5, Arc::new(|_: &InterruptRequest| {}));
        assert_eq!(reg_read(&io, REG_ID), 5 << 24);
        assert_eq!(reg_read(&io, REG_ARB), 5 << 24);
    }

    #[test]
    fn id_is_writable_in_bits_27_24_only() {
        let (io, _) = recorder();
        reg_write(&io, REG_ID, 0xFFFF_FFFF);
        assert_eq!(reg_read(&io, REG_ID), 0x0F00_0000);
        reg_write(&io, REG_ARB, 0x0700_0000);
        assert_eq!(reg_read(&io, REG_ARB), 0x0F00_0000, "ARB is read-only");
        reg_write(&io, REG_VER, 0);
        assert_eq!(reg_read(&io, REG_VER), 0x0017_0020, "VER is read-only");
    }

    #[test]
    fn reset_masks_every_entry() {
        let (io, _) = recorder();
        for pin in 0..IOAPIC_PINS as u8 {
            assert_eq!(reg_read(&io, low_sel(pin)) & (1 << 16), 1 << 16, "pin {pin}");
        }
    }

    #[test]
    fn redirection_low_dword_writable_bits() {
        let (io, _) = recorder();
        reg_write(&io, low_sel(3), 0xFFFF_FFFF);
        // Delivery status (bit 12) and Remote IRR (bit 14) are read-only and stay 0.
        assert_eq!(reg_read(&io, low_sel(3)), 0x0001_AFFF);
    }

    #[test]
    fn redirection_high_dword_destination_only() {
        let (io, _) = recorder();
        reg_write(&io, low_sel(3) + 1, 0xFFFF_FFFF);
        assert_eq!(reg_read(&io, low_sel(3) + 1), 0xFF00_0000);
    }

    #[test]
    fn index_outside_redirection_range_reads_zero_and_ignores_writes() {
        let (io, _) = recorder();
        assert_eq!(reg_read(&io, 0x04), 0);
        assert_eq!(reg_read(&io, 0x40), 0);
        reg_write(&io, 0x04, 0xFFFF_FFFF);
        assert_eq!(reg_read(&io, 0x04), 0);
        assert_eq!(reg_read(&io, REG_VER), 0x0017_0020);
    }

    #[test]
    fn ioregsel_reads_back() {
        let (io, _) = recorder();
        mmio_w32(&io, MMIO_SELECT, 0x12);
        assert_eq!(mmio_r32(&io, MMIO_SELECT), 0x12);
    }

    #[test]
    fn edge_pin_delivers_on_each_rising_edge_when_unmasked() {
        let (io, log) = recorder();
        program(&io, 1, 0x41, 0, false, false, 0);
        io.set_irq(1, true);
        io.set_irq(1, false);
        io.set_irq(1, true);
        let got = delivered(&log);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].vector, 0x41);
        assert_eq!(got[0].delivery, DeliveryMode::Fixed);
        assert!(!got[0].level_triggered);
    }

    #[test]
    fn edge_pin_held_high_delivers_once() {
        let (io, log) = recorder();
        program(&io, 1, 0x41, 0, false, false, 0);
        io.set_irq(1, true);
        io.set_irq(1, true);
        assert_eq!(delivered(&log).len(), 1);
    }

    #[test]
    fn edge_pin_raised_while_masked_is_latched_until_unmask() {
        let (io, log) = recorder();
        program(&io, 4, 0x34, 0, false, true, 0);
        io.set_irq(4, true);
        io.set_irq(4, false);
        assert!(delivered(&log).is_empty());
        unmask(&io, 4);
        let got = delivered(&log);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].vector, 0x34);
        // Delivered once: a second unmask does not repeat it.
        unmask(&io, 4);
        assert_eq!(delivered(&log).len(), 1);
    }

    #[test]
    fn level_pin_delivers_once_then_waits_for_eoi() {
        let (io, log) = recorder();
        program(&io, 9, 0x50, 0, true, false, 0);
        io.set_irq(9, true);
        assert_eq!(delivered(&log).len(), 1);
        assert_eq!(reg_read(&io, low_sel(9)) & (1 << 14), 1 << 14, "Remote IRR set");
        io.set_irq(9, true); // still high
        assert_eq!(delivered(&log).len(), 1, "no re-delivery before EOI");
        io.end_of_interrupt(0x50);
        // EOI clears Remote IRR, then the still-high line is delivered again,
        // which sets it once more.
        assert_eq!(delivered(&log).len(), 2, "line still high: re-delivered");
        assert_eq!(reg_read(&io, low_sel(9)) & (1 << 14), 1 << 14, "Remote IRR set again");
        assert!(delivered(&log)[1].level_triggered);
    }

    #[test]
    fn level_pin_deasserted_before_eoi_is_not_redelivered() {
        let (io, log) = recorder();
        program(&io, 9, 0x50, 0, true, false, 0);
        io.set_irq(9, true);
        io.set_irq(9, false);
        io.end_of_interrupt(0x50);
        assert_eq!(delivered(&log).len(), 1);
        assert_eq!(reg_read(&io, low_sel(9)) & (1 << 14), 0);
    }

    #[test]
    fn eoi_clears_only_matching_vector() {
        let (io, log) = recorder();
        program(&io, 9, 0x50, 0, true, false, 0);
        program(&io, 10, 0x51, 0, true, false, 0);
        io.set_irq(9, true);
        io.set_irq(10, true);
        assert_eq!(delivered(&log).len(), 2);
        io.end_of_interrupt(0x50);
        let got = delivered(&log);
        assert_eq!(got.len(), 3, "only pin 9 re-delivered");
        assert_eq!(got[2].vector, 0x50);
        assert_eq!(reg_read(&io, low_sel(10)) & (1 << 14), 1 << 14, "pin 10 still in service");
    }

    #[test]
    fn eoi_register_write_is_an_eoi() {
        let (io, log) = recorder();
        program(&io, 9, 0x50, 0, true, false, 0);
        io.set_irq(9, true);
        mmio_w32(&io, MMIO_EOI, 0x50);
        assert_eq!(delivered(&log).len(), 2);
    }

    #[test]
    fn unmasking_a_pending_level_line_delivers() {
        let (io, log) = recorder();
        program(&io, 6, 0x60, 0, true, true, 0);
        io.set_irq(6, true);
        assert!(delivered(&log).is_empty());
        unmask(&io, 6);
        assert_eq!(delivered(&log).len(), 1);
    }

    #[test]
    fn masked_level_line_is_not_redelivered_on_eoi() {
        let (io, log) = recorder();
        program(&io, 6, 0x60, 0, true, false, 0);
        io.set_irq(6, true);
        // Mask it again while in service: EOI must not re-deliver.
        let low = reg_read(&io, low_sel(6)) | (1 << 16);
        reg_write(&io, low_sel(6), low);
        io.end_of_interrupt(0x60);
        assert_eq!(delivered(&log).len(), 1);
    }

    #[test]
    fn delivery_mode_mapping() {
        let (io, log) = recorder();
        let modes = [
            (0u8, DeliveryMode::Fixed),
            (1, DeliveryMode::LowestPriority),
            (2, DeliveryMode::Smi),
            (4, DeliveryMode::Nmi),
            (5, DeliveryMode::Init),
        ];
        for (pin, (bits, _)) in modes.iter().enumerate() {
            program(&io, pin as u8, 0x30 + pin as u8, *bits, false, false, 0);
        }
        for pin in 0..modes.len() {
            io.set_irq(pin as u32, true);
            io.set_irq(pin as u32, false);
        }
        let got = delivered(&log);
        assert_eq!(got.len(), modes.len());
        for (req, (_, expected)) in got.iter().zip(modes.iter()) {
            assert_eq!(req.delivery, *expected);
        }
    }

    #[test]
    fn reserved_and_extint_modes_are_not_delivered() {
        let (io, log) = recorder();
        program(&io, 0, 0x30, 3, false, false, 0); // reserved
        program(&io, 1, 0x31, 6, false, false, 0); // reserved
        program(&io, 2, 0x32, 7, false, false, 0); // ExtINT
        for pin in 0..3 {
            io.set_irq(pin, true);
            io.set_irq(pin, false);
        }
        assert!(delivered(&log).is_empty());
    }

    #[test]
    fn extint_edge_latched_while_masked_is_consumed_on_unmask() {
        let (io, log) = recorder();
        program(&io, 2, 0x32, 7, false, true, 0);
        io.set_irq(2, true);
        unmask(&io, 2);
        assert!(delivered(&log).is_empty());
    }

    #[test]
    fn request_fields_come_from_the_entry() {
        let (io, log) = recorder();
        // Logical destination mode (bit 11), destination 0x03.
        let low = 0x42u32 | (1 << 11);
        reg_write(&io, low_sel(7), low);
        reg_write(&io, low_sel(7) + 1, 0x03 << 24);
        io.set_irq(7, true);
        let req = delivered(&log)[0];
        assert_eq!(req.vector, 0x42);
        assert_eq!(req.destination, 3);
        assert!(req.logical_destination);
        assert!(!req.level_triggered);
    }

    #[test]
    fn polarity_bit_is_stored_but_does_not_invert_requests() {
        let (io, log) = recorder();
        // Active-low polarity (bit 13); the logical request still delivers.
        let low = 0x45u32 | (1 << 13);
        reg_write(&io, low_sel(8), low);
        assert_eq!(reg_read(&io, low_sel(8)) & (1 << 13), 1 << 13);
        io.set_irq(8, true);
        assert_eq!(delivered(&log).len(), 1);
    }

    #[test]
    fn pins_out_of_range_are_ignored() {
        let (io, log) = recorder();
        io.set_irq(24, true);
        io.set_irq(1000, true);
        assert!(delivered(&log).is_empty());
    }

    #[test]
    fn mmio_byte_writes_compose_a_dword() {
        let (io, log) = recorder();
        // Program pin 5 vector 0x55, unmasked, via byte writes to IOWIN.
        mmio_w32(&io, MMIO_SELECT, u32::from(low_sel(5)));
        let low = 0x55u32.to_le_bytes();
        for (i, b) in low.iter().enumerate() {
            io.write(MMIO_WINDOW + i as u64, &[*b]);
        }
        assert_eq!(reg_read(&io, low_sel(5)), 0x55);
        io.set_irq(5, true);
        assert_eq!(delivered(&log)[0].vector, 0x55);
    }

    #[test]
    fn mmio_select_byte_write_and_16_bit_access() {
        let (io, _) = recorder();
        // IOREGSEL is one byte written at +0; the other bytes stay zero.
        io.write(MMIO_SELECT, &[0x01]);
        assert_eq!(mmio_r32(&io, MMIO_WINDOW), 0x0017_0020);
        // A 16-bit read at IOWIN returns the low half of VER.
        let mut b = [0u8; 2];
        io.read(MMIO_WINDOW, &mut b);
        assert_eq!(u16::from_le_bytes(b), 0x0020);
    }

    #[test]
    fn unknown_mmio_offsets_read_zero_and_ignore_writes() {
        let (io, _) = recorder();
        let mut b = [0xAAu8; 4];
        io.read(0x20, &mut b);
        assert_eq!(b, [0; 4]);
        io.write(0x20, &[0xFF; 4]);
        assert_eq!(reg_read(&io, REG_ID), 0);
    }

    #[test]
    fn deliver_runs_without_the_lock_held() {
        // The callback calls back into the IOAPIC; this would deadlock if the
        // lock were held during delivery.
        let cell: Arc<OnceLock<IoApic>> = Arc::new(OnceLock::new());
        let cell2 = Arc::clone(&cell);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = Arc::clone(&calls);
        let io = IoApic::new(
            0,
            Arc::new(move |_: &InterruptRequest| {
                calls2.fetch_add(1, Ordering::SeqCst);
                // Re-entering the IOAPIC from the callback must not deadlock.
                let io = cell2.get().expect("stored");
                let _ = reg_read(io, REG_VER);
            }),
        );
        assert!(cell.set(io.clone()).is_ok());
        program(&io, 9, 0x50, 0, true, false, 0);
        io.set_irq(9, true);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn handle_clones_share_state() {
        let (io, log) = recorder();
        let other = io.clone();
        program(&other, 3, 0x33, 0, false, false, 0);
        io.set_irq(3, true);
        assert_eq!(delivered(&log)[0].vector, 0x33);
    }

    #[test]
    fn reprogramming_entry_applies_immediately() {
        let (io, log) = recorder();
        program(&io, 2, 0x30, 0, false, true, 0);
        io.set_irq(2, true);
        // Unmasking with a new vector delivers the latched edge with that vector.
        program(&io, 2, 0x38, 0, false, false, 0);
        assert_eq!(delivered(&log).len(), 1);
        assert_eq!(delivered(&log)[0].vector, 0x38);
    }
}
