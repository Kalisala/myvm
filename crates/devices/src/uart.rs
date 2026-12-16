//! 16550 UART on COM1.
//!
//! Models the register file the way guests program it (DLAB, scratch,
//! interrupt-enable, line/modem control). Transmit is instantaneous: THR
//! writes go straight to the output sink and the line status always reports
//! the transmitter empty. Incoming bytes queued via [`Serial16550::push_rx`]
//! set LSR DR and are read from RBR in FIFO order; when empty, RBR reads 0.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::PioDevice;
use crate::irq::{IrqLine, NullLine};

/// COM1 I/O base port.
pub const COM1_BASE: u16 = 0x3F8;
/// COM2 I/O base port.
pub const COM2_BASE: u16 = 0x2F8;
/// Number of 16550 registers (ports).
pub const COM1_LEN: u16 = 8;
/// ISA interrupt line of COM1.
pub const COM1_IRQ: u8 = 4;
/// ISA interrupt line of COM2.
pub const COM2_IRQ: u8 = 3;

/// UART serial parity mode decoded from `LCR[5:3]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SerialParity {
    None,
    Odd,
    Even,
    Mark,
    Space,
}

/// Active UART framing decoded from `DLL`/`DLM` and `LCR`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SerialLineConfig {
    pub baud_rate: u32,
    pub data_bits: u8,
    pub stop_bits: u8,
    pub parity: SerialParity,
}

// Register offsets from the base port.
const RBR_THR_DLL: u64 = 0; // RBR (read), THR (write); DLL when DLAB=1
const IER_DLM: u64 = 1; // IER; DLM when DLAB=1
const IIR_FCR: u64 = 2; // IIR (read), FCR (write)
const LCR: u64 = 3;
const MCR: u64 = 4;
const LSR: u64 = 5;
const MSR: u64 = 6;
const SCR: u64 = 7;

const LCR_DLAB: u8 = 0x80;
const IER_RDI: u8 = 0x01; // received data available interrupt
const IER_THRI: u8 = 0x02; // transmitter holding register empty interrupt
const IER_MASK: u8 = 0x0F;
const FCR_FIFO_EN: u8 = 0x01;
const FCR_CLR_RX: u8 = 0x02;
const MCR_OUT2: u8 = 0x08; // gates INTR to ISA IRQ line on PC AT
const MCR_MASK: u8 = 0x1F;
const LSR_DR: u8 = 0x01; // data ready in RBR
const LSR_THRE: u8 = 0x20; // transmit holding register empty
const LSR_TEMT: u8 = 0x40; // transmitter empty
const IIR_NO_INTERRUPT: u8 = 0x01;
const IIR_THRI: u8 = 0x02;
const IIR_RDI: u8 = 0x04;
const IIR_FIFO_ENABLED: u8 = 0xC0;

/// Power-on divisor: 12 (9600 baud from a 1.8432 MHz clock). The real chip
/// leaves it undefined; a sane value keeps guest drivers happy.
const DEFAULT_DLL: u8 = 12;

pub struct Serial16550 {
    inner: Mutex<Inner>,
    irq: Arc<dyn IrqLine>,
}

struct Inner {
    dll: u8,
    dlm: u8,
    ier: u8,
    fcr_fifo: bool,
    lcr: u8,
    mcr: u8,
    scr: u8,
    thre_ipending: bool,
    rx: VecDeque<u8>,
    sink: Box<dyn Write + Send>,
    sink_error_reported: bool,
    on_line_config: Option<Box<dyn Fn(SerialLineConfig) + Send>>,
    last_line_config: Option<SerialLineConfig>,
}

impl Serial16550 {
    /// A UART whose transmitted bytes go to `sink` with no IRQ line attached.
    /// The sink is flushed after every `\n`.
    pub fn new(sink: Box<dyn Write + Send>) -> Self {
        Self::new_with_irq(sink, Arc::new(NullLine))
    }

    /// A UART wired to an [`IrqLine`] (typically ISA IRQ 4 for COM1).
    pub fn new_with_irq(sink: Box<dyn Write + Send>, irq: Arc<dyn IrqLine>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                dll: DEFAULT_DLL,
                dlm: 0,
                ier: 0,
                fcr_fifo: false,
                lcr: 0,
                mcr: 0,
                scr: 0,
                thre_ipending: true,
                rx: VecDeque::new(),
                sink,
                sink_error_reported: false,
                on_line_config: None,
                last_line_config: None,
            }),
            irq,
        }
    }

    /// Register a callback invoked whenever the guest updates baud rate or
    /// framing (word length, stop bits, parity) via `DLL`/`DLM`/`LCR`.
    pub fn set_line_config_callback(&self, cb: Box<dyn Fn(SerialLineConfig) + Send>) {
        self.lock().on_line_config = Some(cb);
    }

    /// Current baud rate and framing decoded from `DLL`/`DLM` and `LCR`.
    pub fn line_config(&self) -> SerialLineConfig {
        self.lock().line_config()
    }

    /// Queue incoming bytes for the guest to read from RBR and update IRQ4.
    pub fn push_rx(&self, bytes: &[u8]) {
        let level = {
            let mut inner = self.lock();
            inner.rx.extend(bytes);
            inner.irq_level()
        };
        self.irq.set_level(level);
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Inner {
    fn dlab(&self) -> bool {
        self.lcr & LCR_DLAB != 0
    }

    fn pending_iir(&self) -> u8 {
        if (self.ier & IER_RDI != 0) && !self.rx.is_empty() {
            IIR_RDI
        } else if (self.ier & IER_THRI != 0) && self.thre_ipending {
            IIR_THRI
        } else {
            IIR_NO_INTERRUPT
        }
    }

    fn irq_level(&self) -> bool {
        (self.mcr & MCR_OUT2 != 0) && self.pending_iir() != IIR_NO_INTERRUPT
    }

    fn read_reg(&mut self, reg: u64) -> u8 {
        match reg {
            RBR_THR_DLL if self.dlab() => self.dll,
            RBR_THR_DLL => self.rx.pop_front().unwrap_or(0),
            IER_DLM if self.dlab() => self.dlm,
            IER_DLM => self.ier,
            IIR_FCR => {
                let id = self.pending_iir();
                // Reading IIR when THRI is the reported cause clears THRI pending.
                if id == IIR_THRI {
                    self.thre_ipending = false;
                }
                id | if self.fcr_fifo { IIR_FIFO_ENABLED } else { 0 }
            }
            LCR => self.lcr,
            MCR => self.mcr,
            // Transmitter is always instantly empty; DR reflects queued RX bytes.
            LSR => LSR_THRE | LSR_TEMT | if self.rx.is_empty() { 0 } else { LSR_DR },
            // No modem lines are modelled, so no CTS/DSR/DCD/RI.
            MSR => 0,
            SCR => self.scr,
            _ => 0xFF,
        }
    }

    fn line_config(&self) -> SerialLineConfig {
        let divisor = u16::from_le_bytes([self.dll, self.dlm]);
        let baud_rate = if divisor == 0 { 115_200 } else { 115_200 / u32::from(divisor) };
        let data_bits = 5 + (self.lcr & 0x03);
        let stop_bits = if self.lcr & 0x04 != 0 { 2 } else { 1 };
        let parity = if self.lcr & 0x08 == 0 {
            SerialParity::None
        } else {
            match (self.lcr >> 4) & 0x03 {
                0 => SerialParity::Odd,
                1 => SerialParity::Even,
                2 => SerialParity::Mark,
                _ => SerialParity::Space,
            }
        };
        SerialLineConfig { baud_rate: baud_rate.max(1), data_bits, stop_bits, parity }
    }

    fn notify_line_config_if_changed(&mut self) {
        if self.dlab() || self.on_line_config.is_none() {
            return;
        }
        let cfg = self.line_config();
        if self.last_line_config == Some(cfg) {
            return;
        }
        self.last_line_config = Some(cfg);
        if let Some(cb) = &self.on_line_config {
            cb(cfg);
        }
    }

    fn write_reg(&mut self, reg: u64, value: u8) {
        match reg {
            RBR_THR_DLL if self.dlab() => self.dll = value,
            RBR_THR_DLL => {
                self.transmit(value);
                // Transmit completes immediately, so THR is empty again.
                self.thre_ipending = true;
            }
            IER_DLM if self.dlab() => self.dlm = value,
            IER_DLM => {
                let old = self.ier;
                self.ier = value & IER_MASK;
                // Enabling THRI while THR is empty raises a THRE interrupt.
                if (old & IER_THRI == 0) && (self.ier & IER_THRI != 0) {
                    self.thre_ipending = true;
                }
            }
            IIR_FCR => {
                self.fcr_fifo = value & FCR_FIFO_EN != 0;
                if value & FCR_CLR_RX != 0 {
                    self.rx.clear();
                }
            }
            LCR => {
                self.lcr = value;
                self.notify_line_config_if_changed();
            }
            // Loopback (MCR bit 4) is not modelled: transmitted bytes still go
            // to the sink.
            MCR => self.mcr = value & MCR_MASK,
            // LSR and MSR are read-only on a real 16550.
            LSR | MSR => {}
            SCR => self.scr = value,
            _ => {}
        }
    }

    fn transmit(&mut self, byte: u8) {
        let result = self.sink.write_all(&[byte]);
        self.report_sink(result);
        if byte == b'\n' {
            let result = self.sink.flush();
            self.report_sink(result);
        }
    }

    /// Log the first sink failure only, so a broken sink cannot flood the log.
    fn report_sink(&mut self, result: io::Result<()>) {
        if let Err(e) = result
            && !self.sink_error_reported
        {
            self.sink_error_reported = true;
            log::warn!("serial output sink failed: {e}; further failures are not reported");
        }
    }
}

impl PioDevice for Serial16550 {
    // A multi-byte access hits consecutive registers, as a byte-wide device
    // on a 16-bit bus does (e.g. OUT with AX writes AL to the base port and
    // AH to base+1).
    fn read(&self, offset: u64, data: &mut [u8]) {
        let level = {
            let mut inner = self.lock();
            for (i, byte) in data.iter_mut().enumerate() {
                *byte = inner.read_reg(offset + i as u64);
            }
            inner.irq_level()
        };
        self.irq.set_level(level);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let level = {
            let mut inner = self.lock();
            for (i, &byte) in data.iter().enumerate() {
                inner.write_reg(offset + i as u64, byte);
            }
            inner.irq_level()
        };
        self.irq.set_level(level);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SharedBuffer;

    fn uart() -> (Serial16550, SharedBuffer) {
        let out = SharedBuffer::new();
        (Serial16550::new(Box::new(out.clone())), out)
    }

    fn rd(uart: &Serial16550, reg: u64) -> u8 {
        let mut b = [0u8];
        uart.read(reg, &mut b);
        b[0]
    }

    fn wr(uart: &Serial16550, reg: u64, value: u8) {
        uart.write(reg, &[value]);
    }

    #[test]
    fn lsr_reports_transmitter_empty_at_all_times() {
        let (u, _out) = uart();
        assert_eq!(rd(&u, LSR), 0x60);
        wr(&u, RBR_THR_DLL, b'x');
        assert_eq!(rd(&u, LSR), 0x60);
        wr(&u, LCR, LCR_DLAB);
        assert_eq!(rd(&u, LSR), 0x60);
    }

    #[test]
    fn iir_and_irq_line_track_rx_and_thre_interrupts() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SpyIrq(AtomicBool);
        impl IrqLine for SpyIrq {
            fn set_level(&self, asserted: bool) {
                self.0.store(asserted, Ordering::SeqCst);
            }
        }

        let irq = Arc::new(SpyIrq(AtomicBool::new(false)));
        let u = Serial16550::new_with_irq(Box::new(SharedBuffer::new()), irq.clone());

        assert_eq!(rd(&u, IIR_FCR), IIR_NO_INTERRUPT);
        assert!(!irq.0.load(Ordering::SeqCst));

        // Enabling IER without MCR.OUT2 reports IIR_THRI but holds IRQ low.
        wr(&u, IER_DLM, IER_THRI | IER_RDI);
        assert!(!irq.0.load(Ordering::SeqCst));
        wr(&u, MCR, MCR_OUT2);
        assert!(irq.0.load(Ordering::SeqCst));
        // Reading IIR reports THRI and clears it.
        assert_eq!(rd(&u, IIR_FCR), IIR_THRI);
        assert_eq!(rd(&u, IIR_FCR), IIR_NO_INTERRUPT);
        assert!(!irq.0.load(Ordering::SeqCst));

        // Incoming RX raises RDI + IRQ until drained.
        u.push_rx(b"x");
        assert!(irq.0.load(Ordering::SeqCst));
        assert_eq!(rd(&u, IIR_FCR), IIR_RDI);
        assert_eq!(rd(&u, RBR_THR_DLL), b'x');
        assert_eq!(rd(&u, IIR_FCR), IIR_NO_INTERRUPT);
        assert!(!irq.0.load(Ordering::SeqCst));

        // FCR FIFO enable reflects in IIR bits 7:6.
        wr(&u, IIR_FCR, FCR_FIFO_EN);
        assert_eq!(rd(&u, IIR_FCR), IIR_NO_INTERRUPT | IIR_FIFO_ENABLED);
    }

    #[test]
    fn rbr_reads_zero_without_receive_data() {
        let (u, _out) = uart();
        assert_eq!(rd(&u, RBR_THR_DLL), 0);
    }

    #[test]
    fn push_rx_sets_lsr_dr_and_drains_in_fifo_order() {
        let (u, _out) = uart();
        u.push_rx(b"ab");
        assert_eq!(rd(&u, LSR), LSR_THRE | LSR_TEMT | LSR_DR);
        // DLAB=1 reads DLL without consuming queued RX data.
        wr(&u, LCR, LCR_DLAB);
        assert_eq!(rd(&u, RBR_THR_DLL), DEFAULT_DLL);
        wr(&u, LCR, 0x00);

        assert_eq!(rd(&u, RBR_THR_DLL), b'a');
        assert_eq!(rd(&u, LSR), LSR_THRE | LSR_TEMT | LSR_DR);
        assert_eq!(rd(&u, RBR_THR_DLL), b'b');
        assert_eq!(rd(&u, LSR), LSR_THRE | LSR_TEMT);
        assert_eq!(rd(&u, RBR_THR_DLL), 0);
    }

    #[test]
    fn dlab_switches_offsets_0_and_1_between_data_and_divisor() {
        let (u, _out) = uart();
        wr(&u, IER_DLM, 0x05);
        assert_eq!(rd(&u, IER_DLM), 0x05);

        // DLAB on: offsets 0/1 are the divisor latch, IER is untouched.
        wr(&u, LCR, 0x83);
        assert_eq!(rd(&u, LCR), 0x83);
        assert_eq!(rd(&u, RBR_THR_DLL), DEFAULT_DLL);
        assert_eq!(rd(&u, IER_DLM), 0x00);
        wr(&u, RBR_THR_DLL, 0x34);
        wr(&u, IER_DLM, 0x12);
        assert_eq!(rd(&u, RBR_THR_DLL), 0x34);
        assert_eq!(rd(&u, IER_DLM), 0x12);

        // DLAB off: IER comes back unchanged; the divisor is preserved.
        wr(&u, LCR, 0x03);
        assert_eq!(rd(&u, IER_DLM), 0x05);
        assert_eq!(rd(&u, RBR_THR_DLL), 0x00);

        wr(&u, LCR, 0x80);
        assert_eq!(rd(&u, RBR_THR_DLL), 0x34);
        assert_eq!(rd(&u, IER_DLM), 0x12);
    }

    #[test]
    fn dlab_writes_do_not_transmit() {
        let (u, out) = uart();
        wr(&u, LCR, LCR_DLAB);
        wr(&u, RBR_THR_DLL, b'A');
        wr(&u, LCR, 0x03);
        assert!(out.contents().is_empty());
    }

    #[test]
    fn thr_writes_reach_the_sink() {
        let (u, out) = uart();
        for &b in b"Hi" {
            wr(&u, RBR_THR_DLL, b);
        }
        assert_eq!(out.contents(), b"Hi");
    }

    #[test]
    fn sink_is_flushed_after_newline_only() {
        struct CountingSink {
            bytes: SharedBuffer,
            flushes: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }
        impl Write for CountingSink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.bytes.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.flushes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        }

        let bytes = SharedBuffer::new();
        let flushes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let u = Serial16550::new(Box::new(CountingSink { bytes: bytes.clone(), flushes: flushes.clone() }));
        let count = || flushes.load(std::sync::atomic::Ordering::SeqCst);

        wr(&u, RBR_THR_DLL, b'a');
        wr(&u, RBR_THR_DLL, b'b');
        assert_eq!(count(), 0);
        wr(&u, RBR_THR_DLL, b'\n');
        assert_eq!(count(), 1);
        assert_eq!(bytes.contents(), b"ab\n");
    }

    #[test]
    fn scratch_register_is_independent_of_everything_else() {
        let (u, out) = uart();
        assert_eq!(rd(&u, SCR), 0);
        wr(&u, SCR, 0xAB);
        wr(&u, LCR, 0x80);
        wr(&u, SCR, 0xCD);
        wr(&u, LCR, 0x00);
        assert_eq!(rd(&u, SCR), 0xCD);
        assert!(out.contents().is_empty());
    }

    #[test]
    fn ier_keeps_only_its_defined_bits() {
        let (u, _out) = uart();
        wr(&u, IER_DLM, 0xFF);
        assert_eq!(rd(&u, IER_DLM), 0x0F);
    }

    #[test]
    fn lcr_is_read_write() {
        let (u, _out) = uart();
        wr(&u, LCR, 0x1B);
        assert_eq!(rd(&u, LCR), 0x1B);
    }

    #[test]
    fn mcr_is_read_write_masked_and_loopback_does_not_crash() {
        let (u, out) = uart();
        wr(&u, MCR, 0xFF);
        assert_eq!(rd(&u, MCR), 0x1F);
        // Loopback bit set: transmit still goes to the sink (loopback is not modelled).
        wr(&u, MCR, 0x10);
        wr(&u, RBR_THR_DLL, b'x');
        assert_eq!(out.contents(), b"x");
    }

    #[test]
    fn msr_and_lsr_ignore_writes() {
        let (u, _out) = uart();
        wr(&u, MSR, 0xFF);
        wr(&u, LSR, 0x00);
        assert_eq!(rd(&u, MSR), 0);
        assert_eq!(rd(&u, LSR), 0x60);
    }

    #[test]
    fn multi_byte_access_hits_consecutive_registers() {
        let (u, out) = uart();
        // OUT AX to the base port: AL -> THR, AH -> IER.
        u.write(RBR_THR_DLL, &[b'Z', 0x0F]);
        assert_eq!(out.contents(), b"Z");
        assert_eq!(rd(&u, IER_DLM), 0x0F);

        // IN AX from the base port: THR-side reads 0, IER reads back.
        let mut buf = [0xEE; 2];
        u.read(RBR_THR_DLL, &mut buf);
        assert_eq!(buf, [0x00, 0x0F]);
    }

    #[test]
    fn reset_defaults_are_visible() {
        let (u, _out) = uart();
        assert_eq!(rd(&u, IER_DLM), 0);
        assert_eq!(rd(&u, LCR), 0);
        assert_eq!(rd(&u, MCR), 0);
        assert_eq!(rd(&u, SCR), 0);
        assert_eq!(rd(&u, MSR), 0);
    }
}
