//! QEMU-compatible debug console (`isa-debugcon`).
//!
//! Guest byte writes go to a sink; reads return `0xE9`, the value QEMU uses
//! so that probing code recognises the device. OVMF writes its debug log here.

use std::io::Write;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::PioDevice;

/// Default I/O port of QEMU's debug console.
pub const DEBUGCON_PORT: u16 = 0x402;

/// Value returned by reads, matching QEMU's `isa-debugcon`.
const READ_VALUE: u8 = 0xE9;

pub struct DebugCon {
    sink: Mutex<Box<dyn Write + Send>>,
}

impl DebugCon {
    /// A debug console whose output goes to `sink`. The sink is flushed when a
    /// write contains a `\n`.
    pub fn new(sink: Box<dyn Write + Send>) -> Self {
        Self { sink: Mutex::new(sink) }
    }

    fn lock(&self) -> MutexGuard<'_, Box<dyn Write + Send>> {
        self.sink.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl PioDevice for DebugCon {
    fn read(&self, _offset: u64, data: &mut [u8]) {
        data.fill(READ_VALUE);
    }

    fn write(&self, _offset: u64, data: &[u8]) {
        let mut sink = self.lock();
        if let Err(e) = sink.write_all(data) {
            log::warn!("debugcon sink write failed: {e}");
        }
        if data.contains(&b'\n')
            && let Err(e) = sink.flush()
        {
            log::warn!("debugcon sink flush failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SharedBuffer;

    #[test]
    fn writes_go_to_the_sink() {
        let out = SharedBuffer::new();
        let dev = DebugCon::new(Box::new(out.clone()));
        dev.write(0, b"OVMF: ");
        dev.write(0, b"ok\n");
        assert_eq!(out.contents(), b"OVMF: ok\n");
    }

    #[test]
    fn reads_return_0xe9_for_any_width() {
        let dev = DebugCon::new(Box::new(std::io::sink()));
        let mut one = [0u8; 1];
        dev.read(0, &mut one);
        assert_eq!(one, [0xE9]);
        let mut four = [0u8; 4];
        dev.read(0, &mut four);
        assert_eq!(four, [0xE9; 4]);
    }

    #[test]
    fn registered_at_qemu_default_port() {
        use crate::Bus;
        use hv::IoHandler;
        use std::sync::Arc;

        let out = SharedBuffer::new();
        let mut bus = Bus::new();
        bus.add_pio(DEBUGCON_PORT, 1, Arc::new(DebugCon::new(Box::new(out.clone())))).unwrap();
        bus.pio_write(DEBUGCON_PORT, b"X");
        let mut buf = [0u8; 1];
        bus.pio_read(DEBUGCON_PORT, &mut buf);
        assert_eq!(out.contents(), b"X");
        assert_eq!(buf, [0xE9]);
    }
}
