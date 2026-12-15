//! PCIe enhanced configuration access (ECAM): memory-mapped config space.
//!
//! Each function owns a 4 KiB window: bus at bits 27:20, device 19:15,
//! function 14:12, register 11:0. The window is an [`MmioDevice`] that the
//! chipset maps (Q35: at the PCIEXBAR base, 256/128/64 buses). Only bus 0 is
//! populated; other buses read all ones.

use std::sync::Arc;

use super::{PciAddress, PciRoot};
use crate::MmioDevice;

/// ECAM window onto a [`PciRoot`]. Offset 0 of the window is bus 0, device 0,
/// function 0, register 0.
pub struct PciEcam {
    root: Arc<PciRoot>,
}

impl PciEcam {
    pub fn new(root: Arc<PciRoot>) -> Self {
        Self { root }
    }
}

impl MmioDevice for PciEcam {
    fn read(&self, offset: u64, data: &mut [u8]) {
        for_each_function(offset, data.len(), |addr, reg, r| self.root.config_read(addr, reg, &mut data[r]));
    }

    fn write(&self, offset: u64, data: &[u8]) {
        for_each_function(offset, data.len(), |addr, reg, r| self.root.config_write(addr, reg, &data[r]));
    }
}

/// Split an access at window `offset` into per-function pieces. `f` gets the
/// function, the register within it and the piece's range in the buffer.
fn for_each_function(offset: u64, len: usize, mut f: impl FnMut(PciAddress, u16, std::ops::Range<usize>)) {
    let mut pos = 0;
    while pos < len {
        let cur = offset + pos as u64;
        let reg = (cur & 0xFFF) as u16;
        let n = (0x1000 - usize::from(reg)).min(len - pos);
        let addr = PciAddress {
            bus: ((cur >> 20) & 0xFF) as u8,
            device: ((cur >> 15) & 0x1F) as u8,
            function: ((cur >> 12) & 0x7) as u8,
        };
        f(addr, reg, pos..pos + n);
        pos += n;
    }
}
