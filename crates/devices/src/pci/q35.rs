//! Q35 memory controller hub: host bridge at 00:00.0 (8086:29C0).
//!
//! Matches QEMU's `hw/pci-host/q35.c` for the registers OVMF and guests touch.
//! Only PCIEXBAR has behaviour: it maps the ECAM window on the bus. PAM,
//! SMRAM/ESMRAMC, TSEG, GGC and TOLUD are stored with QEMU's write masks and
//! reset values and have no effect (no SMRAM, no shadowing).
//!
//! Register values (QEMU `include/hw/pci-host/q35.h`, EDK2 `Q35MchIch9.h`):
//! PCIEXBAR 0x60 (reset 0xB0000000, EN bit 0, length bits 2:1, base bits 35:28);
//! PAM0..6 0x90..0x96; F_SMBASE 0x9C; SMRAM 0x9D (reset 0x02, writable 0x78,
//! D_LCK bit 4 narrows the mask); ESMRAMC 0x9E (reset 0x38, writable 0x87);
//! EXT_TSEG_MB 0x50 (query 0xFFFF, replaced by the configured size on write);
//! GGC 0x52; TOLUD 0xB0 (bits 31:20, set from the RAM layout, read-only).

use std::sync::{Arc, Mutex, PoisonError};

use super::config::{ConfigSpace, Header};
use super::region::{Region, Span, retarget};
use super::{PciAddress, PciDevice, PciEcam, PciError, PciRoot};
use crate::Bus;

pub const VENDOR_ID: u16 = 0x8086;
pub const DEVICE_ID: u16 = 0x29C0;
/// Class code: host bridge.
pub const CLASS_CODE: u32 = 0x06_00_00;
/// The host bridge's address on bus 0.
pub const ADDRESS: PciAddress = PciAddress { bus: 0, device: 0, function: 0 };

/// Extended TSEG size QEMU reports by default, in MiB.
pub const DEFAULT_EXT_TSEG_MB: u16 = 64;

const EXT_TSEG_MB: usize = 0x50;
const EXT_TSEG_QUERY: u64 = 0xFFFF;
const GGC: usize = 0x52;
const PCIEXBAR: usize = 0x60;
const PAM0: usize = 0x90;
const PAM_COUNT: usize = 7;
const DEFAULT_SMBASE_CTL: usize = 0x9C;
const SMRAM: usize = 0x9D;
const ESMRAMC: usize = 0x9E;
const TOLUD: usize = 0xB0;

const PCIEXBAR_RESET: u64 = 0xB000_0000;
/// Writable PCIEXBAR bits: EN (0), length (2:1), and base bits 35:26, which
/// cover the 64 MiB, 128 MiB and 256 MiB alignments.
const PCIEXBAR_WRITABLE: u64 = (0x3FF << 26) | 0x7;
const PAM_WRITABLE: u64 = 0x33;
const SMRAM_RESET: u64 = 0x02;
const SMRAM_WRITABLE: u8 = 0x78;
/// With D_LCK set, only D_CLS remains writable (QEMU's `SMRAM_WRITABLE_LCK`).
const SMRAM_WRITABLE_LOCKED: u8 = 0x20;
const SMRAM_D_LCK: u8 = 0x10;
const ESMRAMC_RESET: u64 = 0x38;
const ESMRAMC_WRITABLE: u8 = 0x87;

/// Bus-visible PCIEXBAR decoding: EN is bit 0. The length field selects 256,
/// 128 or 64 MiB; the base is aligned to the length.
fn ecam_span(pciexbar: u64) -> Option<Span> {
    if pciexbar & 1 == 0 {
        return None;
    }
    let (len, base_mask): (u64, u64) = match (pciexbar >> 1) & 0x3 {
        0 => (0x1000_0000, 0xFF << 28),     // 256 MiB: base bits 35:28
        1 => (0x0800_0000, 0x1FF << 27),    // 128 MiB: base bits 35:27
        2 => (0x0400_0000, 0x3FF << 26),    // 64 MiB: base bits 35:26
        _ => return None,                   // reserved
    };
    Some(Span { base: pciexbar & base_mask, len })
}

pub struct Q35Mch {
    bus: Arc<Bus>,
    ecam: Region,
    state: Mutex<State>,
}

struct State {
    config: ConfigSpace,
    ecam: Option<Span>,
}

impl Q35Mch {
    /// Create the host bridge and attach it at 00:00.0 on `root`.
    ///
    /// `low_ram_bytes` is the RAM below 4 GiB; TOLUD reports it (bits 31:20).
    /// The ECAM window is registered on `bus` only once the guest enables
    /// PCIEXBAR.
    pub fn new(bus: Arc<Bus>, root: &Arc<PciRoot>, low_ram_bytes: u64) -> Result<Arc<Self>, PciError> {
        let mut config = ConfigSpace::new(&Header {
            vendor_id: VENDOR_ID,
            device_id: DEVICE_ID,
            revision: 0,
            class_code: CLASS_CODE,
            subsystem_vendor_id: 0,
            subsystem_id: 0,
            multifunction: false,
        });
        config.define_register(EXT_TSEG_MB, 2, EXT_TSEG_QUERY, 0xFFFF);
        config.define_register(GGC, 2, 0, 0x0FF3);
        config.define_register(PCIEXBAR, 8, PCIEXBAR_RESET, PCIEXBAR_WRITABLE);
        for i in 0..PAM_COUNT {
            config.define_register(PAM0 + i, 1, 0, PAM_WRITABLE);
        }
        config.define_register(DEFAULT_SMBASE_CTL, 1, 0, 0xFF);
        config.define_register(SMRAM, 1, SMRAM_RESET, u64::from(SMRAM_WRITABLE));
        config.define_register(ESMRAMC, 1, ESMRAMC_RESET, u64::from(ESMRAMC_WRITABLE));
        config.define_register(TOLUD, 4, low_ram_bytes & 0xFFF0_0000, 0);

        let mch = Arc::new(Self {
            bus,
            ecam: Region::Mmio(Arc::new(PciEcam::new(root.clone()))),
            state: Mutex::new(State { config, ecam: None }),
        });
        root.attach(ADDRESS, mch.clone())?;
        Ok(mch)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The ECAM window the bus currently has, if PCIEXBAR is enabled.
    pub fn ecam_span(&self) -> Option<Span> {
        self.lock().ecam
    }
}

impl PciDevice for Q35Mch {
    fn config_read(&self, offset: u16, data: &mut [u8]) {
        self.lock().config.read(offset.into(), data);
    }

    fn config_write(&self, offset: u16, data: &[u8]) {
        let off = usize::from(offset);
        let len = data.len();
        let mut st = self.lock();

        // SMRAM lock: once D_LCK is set, SMRAM and ESMRAMC narrow to D_CLS and nothing.
        let locked = st.config.register(SMRAM, 1) as u8 & SMRAM_D_LCK != 0;
        st.config.set_writable(SMRAM, 1, u64::from(if locked { SMRAM_WRITABLE_LOCKED } else { SMRAM_WRITABLE }));
        st.config.set_writable(ESMRAMC, 1, if locked { 0 } else { u64::from(ESMRAMC_WRITABLE) });

        st.config.write(off, data);

        // The EXT_TSEG query is answered with the real size.
        if off < EXT_TSEG_MB + 2 && off + len > EXT_TSEG_MB && st.config.register(EXT_TSEG_MB, 2) == EXT_TSEG_QUERY {
            st.config.set_register(EXT_TSEG_MB, 2, u64::from(DEFAULT_EXT_TSEG_MB));
        }

        // PCIEXBAR: any write to bytes 0x60..0x68 may change the ECAM mapping.
        if off < PCIEXBAR + 8 && off + len > PCIEXBAR {
            let want = ecam_span(st.config.register(PCIEXBAR, 8));
            st.ecam = retarget(&self.bus, &self.ecam, st.ecam, want);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pci::PciRoot;
    use hv::IoHandler;

    fn cf8(reg: u16) -> u32 {
        0x8000_0000 | (u32::from(reg) & 0xFC)
    }

    fn cfg_read(bus: &Bus, reg: u16) -> u32 {
        bus.pio_write(0xCF8, &cf8(reg).to_le_bytes());
        let mut b = [0u8; 4];
        bus.pio_read(0xCFC, &mut b);
        u32::from_le_bytes(b)
    }

    fn cfg_write(bus: &Bus, reg: u16, v: u32) {
        bus.pio_write(0xCF8, &cf8(reg).to_le_bytes());
        bus.pio_write(0xCFC, &v.to_le_bytes());
    }

    /// One config byte: reads the containing dword and selects the byte.
    fn cfg_byte(bus: &Bus, reg: u16) -> u8 {
        (cfg_read(bus, reg & !3) >> (8 * (reg & 3))) as u8
    }

    fn cfg_write_byte(bus: &Bus, reg: u16, v: u8) {
        bus.pio_write(0xCF8, &cf8(reg).to_le_bytes());
        bus.pio_write(0xCFC + (reg & 3), &[v]);
    }

    fn setup() -> (Arc<Bus>, Arc<PciRoot>, Arc<Q35Mch>) {
        let bus = Arc::new(Bus::new());
        let root = PciRoot::new();
        root.map_config_ports(&bus).unwrap();
        let mch = Q35Mch::new(bus.clone(), &root, 0x8000_0000).unwrap();
        (bus, root, mch)
    }

    fn mmio_u32(bus: &Bus, addr: u64) -> u32 {
        let mut b = [0u8; 4];
        bus.mmio_read(addr, &mut b);
        u32::from_le_bytes(b)
    }

    #[test]
    fn identity_and_class_match_qemu() {
        let (bus, _root, _mch) = setup();
        assert_eq!(cfg_read(&bus, 0x00), 0x29C0_8086);
        assert_eq!(cfg_read(&bus, 0x08), 0x0600_0000); // class 06:00:00, revision 0
        assert_eq!(cfg_read(&bus, 0x0C) & 0x00FF_0000, 0, "single-function header");
    }

    #[test]
    fn reset_values_and_write_masks() {
        let (bus, _root, _mch) = setup();
        assert_eq!(cfg_read(&bus, 0x60), 0xB000_0000, "PCIEXBAR low at reset");
        assert_eq!(cfg_read(&bus, 0x64), 0, "PCIEXBAR high at reset");
        assert_eq!(cfg_byte(&bus, 0x9C), 0, "F_SMBASE");

        // PAM: only the HI/LO enable bits take writes.
        cfg_write_byte(&bus, 0x90, 0xFF);
        assert_eq!(cfg_byte(&bus, 0x90), 0x33);

        // ESMRAMC: reset 0x38, writable 0x87. Checked before SMRAM is locked.
        assert_eq!(cfg_byte(&bus, 0x9E), 0x38);
        cfg_write_byte(&bus, 0x9E, 0xFF);
        assert_eq!(cfg_byte(&bus, 0x9E), 0xBF);

        // SMRAM: reset 0x02 (C_BASE_SEG), writable 0x78.
        assert_eq!(cfg_byte(&bus, 0x9D), 0x02);
        cfg_write_byte(&bus, 0x9D, 0xFF);
        assert_eq!(cfg_byte(&bus, 0x9D), 0x7A);
    }

    #[test]
    fn tolud_reports_low_ram_and_is_read_only() {
        let (bus, _root, _mch) = setup();
        assert_eq!(cfg_read(&bus, 0xB0), 0x8000_0000);
        cfg_write(&bus, 0xB0, 0);
        assert_eq!(cfg_read(&bus, 0xB0), 0x8000_0000);
    }

    #[test]
    fn ext_tseg_query_returns_the_configured_size() {
        let (bus, _root, _mch) = setup();
        assert_eq!(cfg_read(&bus, 0x50) & 0xFFFF, 0xFFFF);
        // Writing the query value gets the size back.
        cfg_write(&bus, 0x50, 0xFFFF);
        assert_eq!(cfg_read(&bus, 0x50) & 0xFFFF, 64);
    }

    #[test]
    fn pciexbar_enable_maps_ecam_and_disable_unmaps_it() {
        let (bus, _root, mch) = setup();
        // Unmapped at reset: the bus answers 0xFF.
        assert_eq!(mmio_u32(&bus, 0xB000_0000), 0xFFFF_FFFF);
        assert_eq!(mch.ecam_span(), None);

        cfg_write(&bus, 0x60, 0xB000_0001);
        assert_eq!(mch.ecam_span(), Some(Span { base: 0xB000_0000, len: 0x1000_0000 }));
        // ECAM offset 0 is 00:00.0 vendor/device.
        assert_eq!(mmio_u32(&bus, 0xB000_0000), 0x29C0_8086);

        cfg_write(&bus, 0x60, 0);
        assert_eq!(mch.ecam_span(), None);
        assert_eq!(mmio_u32(&bus, 0xB000_0000), 0xFFFF_FFFF);
    }

    #[test]
    fn pciexbar_length_and_base_move_the_window() {
        let (bus, _root, mch) = setup();
        // 128 MiB at 0xC000_0000 (length field 01).
        cfg_write(&bus, 0x60, 0xC000_0003);
        assert_eq!(mch.ecam_span(), Some(Span { base: 0xC000_0000, len: 0x0800_0000 }));
        assert_eq!(mmio_u32(&bus, 0xC000_0000), 0x29C0_8086);
        assert_eq!(mmio_u32(&bus, 0xB000_0000), 0xFFFF_FFFF);

        // 64 MiB at 0xFC00_0000 (length field 10); the old window is gone.
        cfg_write(&bus, 0x60, 0xFC00_0005);
        assert_eq!(mch.ecam_span(), Some(Span { base: 0xFC00_0000, len: 0x0400_0000 }));
        assert_eq!(mmio_u32(&bus, 0xC000_0000), 0xFFFF_FFFF);
        assert_eq!(mmio_u32(&bus, 0xFC00_0000), 0x29C0_8086);
    }

    #[test]
    fn ecam_maps_only_after_both_halves_are_written() {
        let (bus, _root, mch) = setup();
        // OVMF: clear low, write high, then low with EN.
        cfg_write(&bus, 0x60, 0);
        cfg_write(&bus, 0x64, 0);
        assert_eq!(mch.ecam_span(), None);
        cfg_write(&bus, 0x60, 0xB000_0001);
        assert_eq!(mch.ecam_span(), Some(Span { base: 0xB000_0000, len: 0x1000_0000 }));
    }

    #[test]
    fn smram_d_lck_narrows_the_writable_bits() {
        let (bus, _root, _mch) = setup();
        // D_OPEN, D_CLS, D_LCK, G_SMRAME set (plus C_BASE_SEG): locks SMRAM.
        cfg_write_byte(&bus, 0x9D, 0x7A);
        assert_eq!(cfg_byte(&bus, 0x9D), 0x7A);

        // Locked: a write of zero clears D_CLS only.
        cfg_write_byte(&bus, 0x9D, 0x00);
        assert_eq!(cfg_byte(&bus, 0x9D), 0x5A);
        // ESMRAMC is frozen while locked.
        cfg_write_byte(&bus, 0x9E, 0xFF);
        assert_eq!(cfg_byte(&bus, 0x9E), 0x38);
    }

    #[test]
    fn ecam_access_to_the_bridge_itself_is_consistent_with_the_port_path() {
        let (bus, _root, _mch) = setup();
        cfg_write(&bus, 0x60, 0xB000_0001);
        // Config register 0x08 through ECAM equals the port path.
        let mut b = [0u8; 4];
        bus.mmio_read(0xB000_0008, &mut b);
        assert_eq!(u32::from_le_bytes(b), cfg_read(&bus, 0x08));
    }
}
