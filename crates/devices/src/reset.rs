//! Reset and system-control ports.
//!
//! - **0xCF9 RST_CNT** (ICH9 reset control): bit 1 SYS_RST and bit 2 RST_CPU.
//!   Writing a value with both set (0x06, 0x0E) requests a reset. The last value
//!   written reads back. A write with only one of the two bits set does nothing.
//! - **0x92 System Control Port A**: bit 0 INIT_NOW; a 0 → 1 transition
//!   requests a reset. Bit 1 is the A20 gate: it is stored and reads back, but
//!   A20 is always enabled. Other bits read 0 and are ignored.
//!
//! Reset requests call the `on_reset` callback on the thread that did the port
//! write. No lock is held during the call.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::PioDevice;

/// Reset control port (ICH9 RST_CNT).
pub const RST_CNT_PORT: u16 = 0xCF9;
/// System Control Port A.
pub const SYSTEM_CONTROL_A_PORT: u16 = 0x92;

/// RST_CNT bit 1: SYS_RST.
pub const RST_CNT_SYS_RST: u8 = 1 << 1;
/// RST_CNT bit 2: RST_CPU.
pub const RST_CNT_RST_CPU: u8 = 1 << 2;

/// FADT RESET_REG address: I/O port 0xCF9, 8 bits wide.
pub const FADT_RESET_REG_ADDRESS: u64 = RST_CNT_PORT as u64;
/// FADT RESET_VALUE: written to `FADT_RESET_REG_ADDRESS` to reset the system.
pub const FADT_RESET_VALUE: u8 = 0x06;

/// System Control Port A bit 0: INIT_NOW.
pub const SCA_INIT_NOW: u8 = 1 << 0;
/// System Control Port A bit 1: A20 gate (stored, always enabled).
pub const SCA_A20: u8 = 1 << 1;

/// The reset ports. Create the two port devices with [`ResetControl::rst_cnt_port`]
/// and [`ResetControl::system_control_a_port`] and register each with the bus.
pub struct ResetControl {
    shared: Arc<Shared>,
}

struct Shared {
    on_reset: Box<dyn Fn() + Send + Sync>,
    rst_cnt: AtomicU8,
    system_control_a: AtomicU8,
}

impl ResetControl {
    /// `on_reset` runs when either port requests a reset.
    pub fn new(on_reset: Box<dyn Fn() + Send + Sync>) -> Self {
        Self {
            shared: Arc::new(Shared {
                on_reset,
                rst_cnt: AtomicU8::new(0),
                system_control_a: AtomicU8::new(0),
            }),
        }
    }

    /// The device for 0xCF9 (register it at [`RST_CNT_PORT`], length 1).
    pub fn rst_cnt_port(&self) -> RstCntPort {
        RstCntPort(Arc::clone(&self.shared))
    }

    /// The device for 0x92 (register it at [`SYSTEM_CONTROL_A_PORT`], length 1).
    pub fn system_control_a_port(&self) -> SystemControlAPort {
        SystemControlAPort(Arc::clone(&self.shared))
    }
}

/// Port 0xCF9, RST_CNT.
pub struct RstCntPort(Arc<Shared>);

/// Port 0x92, System Control Port A.
pub struct SystemControlAPort(Arc<Shared>);

/// Reads a one-byte register at offset 0; any other byte reads as open bus.
fn read_one(offset: u64, data: &mut [u8], value: u8) {
    for (i, byte) in data.iter_mut().enumerate() {
        *byte = if offset + i as u64 == 0 { value } else { 0xFF };
    }
}

impl PioDevice for RstCntPort {
    fn read(&self, offset: u64, data: &mut [u8]) {
        read_one(offset, data, self.0.rst_cnt.load(Ordering::SeqCst));
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let Some(&value) = data.first() else { return };
        if offset != 0 {
            return;
        }
        self.0.rst_cnt.store(value, Ordering::SeqCst);
        let reset = RST_CNT_SYS_RST | RST_CNT_RST_CPU;
        if value & reset == reset {
            (self.0.on_reset)();
        }
    }
}

impl PioDevice for SystemControlAPort {
    fn read(&self, offset: u64, data: &mut [u8]) {
        read_one(offset, data, self.0.system_control_a.load(Ordering::SeqCst));
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let Some(&value) = data.first() else { return };
        if offset != 0 {
            return;
        }
        let value = value & (SCA_INIT_NOW | SCA_A20);
        let old = self.0.system_control_a.swap(value, Ordering::SeqCst);
        if old & SCA_INIT_NOW == 0 && value & SCA_INIT_NOW != 0 {
            (self.0.on_reset)();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Fixture {
        count: Arc<AtomicUsize>,
        cf9: RstCntPort,
        p92: SystemControlAPort,
    }

    fn fixture() -> Fixture {
        let count = Arc::new(AtomicUsize::new(0));
        let sink = Arc::clone(&count);
        let ctl = ResetControl::new(Box::new(move || {
            sink.fetch_add(1, Ordering::SeqCst);
        }));
        Fixture {
            count,
            cf9: ctl.rst_cnt_port(),
            p92: ctl.system_control_a_port(),
        }
    }

    fn rd1(dev: &dyn PioDevice) -> u8 {
        let mut b = [0u8; 1];
        dev.read(0, &mut b);
        b[0]
    }

    fn wr1(dev: &dyn PioDevice, value: u8) {
        dev.write(0, &[value]);
    }

    #[test]
    fn rst_cnt_full_reset_requests_trigger_callback() {
        let f = fixture();
        wr1(&f.cf9, 0x06);
        assert_eq!(f.count.load(Ordering::SeqCst), 1);
        wr1(&f.cf9, 0x0E);
        assert_eq!(f.count.load(Ordering::SeqCst), 2);
        assert_eq!(FADT_RESET_VALUE, 0x06);
        assert_eq!(FADT_RESET_REG_ADDRESS, 0xCF9);
    }

    #[test]
    fn rst_cnt_partial_bits_do_not_reset_and_value_reads_back() {
        let f = fixture();
        wr1(&f.cf9, 0x00);
        wr1(&f.cf9, 0x02);
        wr1(&f.cf9, 0x04);
        assert_eq!(f.count.load(Ordering::SeqCst), 0);
        assert_eq!(rd1(&f.cf9), 0x04);
    }

    #[test]
    fn system_control_a_a20_is_stored_and_does_not_reset() {
        let f = fixture();
        wr1(&f.p92, SCA_A20);
        assert_eq!(f.count.load(Ordering::SeqCst), 0);
        assert_eq!(rd1(&f.p92), SCA_A20);
        // Unimplemented bits are dropped.
        wr1(&f.p92, 0xFC);
        assert_eq!(rd1(&f.p92), 0);
    }

    #[test]
    fn system_control_a_init_resets_on_rising_edge_only() {
        let f = fixture();
        wr1(&f.p92, SCA_INIT_NOW);
        assert_eq!(f.count.load(Ordering::SeqCst), 1);
        assert_eq!(rd1(&f.p92), SCA_INIT_NOW);

        // Still high: no new edge.
        wr1(&f.p92, SCA_INIT_NOW | SCA_A20);
        assert_eq!(f.count.load(Ordering::SeqCst), 1);

        wr1(&f.p92, 0);
        wr1(&f.p92, SCA_INIT_NOW);
        assert_eq!(f.count.load(Ordering::SeqCst), 2);
    }
}
