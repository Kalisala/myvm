//! ICH9 AHCI 1.3 SATA controller (`8086:2922`, class `01:06:01`) with an ATAPI
//! optical drive (CD/DVD-ROM) for mounting ISO images.
//!
//! All port command execution runs asynchronously on a dedicated [`IoWorker`]
//! thread so vCPU `PxCI` doorbell writes never block on host disk I/O.

use std::sync::{Arc, Mutex, PoisonError};

use storage::{BlockBackend, CDROM_SECTOR_SIZE, IoWorker};

use crate::irq::IrqLine;
use crate::pci::{
    BarKind, BarSpec, ConfigSpace, Header, MsiSink, PciAddress, PciDevice, PciError, PciInterrupt,
    PciRoot, Region, Type0Function,
};
use crate::{Bus, GuestRam, MmioDevice};

pub const VENDOR_ID: u16 = 0x8086;
pub const DEVICE_ID: u16 = 0x2922;
pub const REVISION: u8 = 0x02;
/// Mass Storage / SATA / AHCI 1.0.
pub const CLASS_CODE: u32 = 0x01_06_01;
pub const SUBSYSTEM_VENDOR_ID: u16 = 0x1AF4;
pub const SUBSYSTEM_ID: u16 = 0x1100;
/// Standard QEMU Q35 ICH9 SATA address (`00:1F.2`).
pub const DEFAULT_ADDRESS: PciAddress = PciAddress { bus: 0, device: 0x1F, function: 2 };
/// ABAR (BAR5) MMIO window size: 4 KiB.
pub const ABAR_SIZE: u64 = 0x1000;

const NUM_PORTS: usize = 2;
const NUM_SLOTS: usize = 32;

// HBA Generic Host Control registers.
const REG_CAP: u64 = 0x00;
const REG_GHC: u64 = 0x04;
const REG_IS: u64 = 0x08;
const REG_PI: u64 = 0x0C;
const REG_VS: u64 = 0x10;
const REG_CAP2: u64 = 0x24;

// CAP bits: 2 ports (NP=1), 32 cmd slots (NCS=31), PIO multi-DRQ, AHCI only,
// Gen3 (ISS=3), SCLO, 64-bit addressing (S64A).
const HBA_CAP: u32 =
    ((NUM_PORTS as u32) - 1) | (((NUM_SLOTS as u32) - 1) << 8) | (1 << 15) | (1 << 18) | (3 << 20) | (1 << 24) | (1 << 31);
const HBA_VS: u32 = 0x0001_0300; // AHCI 1.3

const GHC_HR: u32 = 1 << 0;
const GHC_IE: u32 = 1 << 1;
const GHC_AE: u32 = 1 << 31;

// Port register block geometry.
const PORT_BASE: u64 = 0x100;
const PORT_STRIDE: u64 = 0x80;

const PORT_CLB: u64 = 0x00;
const PORT_CLBU: u64 = 0x04;
const PORT_FB: u64 = 0x08;
const PORT_FBU: u64 = 0x0C;
const PORT_IS: u64 = 0x10;
const PORT_IE: u64 = 0x14;
const PORT_CMD: u64 = 0x18;
const PORT_TFD: u64 = 0x20;
const PORT_SIG: u64 = 0x24;
const PORT_SSTS: u64 = 0x28;
const PORT_SCTL: u64 = 0x2C;
const PORT_SERR: u64 = 0x30;
const PORT_SACT: u64 = 0x34;
const PORT_CI: u64 = 0x38;

// PxIS bits.
const PXIS_DHRS: u32 = 1 << 0;
const PXIS_PSS: u32 = 1 << 1;
const PXIS_TFES: u32 = 1 << 30;

// PxCMD bits.
const PXCMD_ST: u32 = 1 << 0;
const PXCMD_SUD: u32 = 1 << 1;
const PXCMD_POD: u32 = 1 << 2;
const PXCMD_CLO: u32 = 1 << 3;
const PXCMD_FRE: u32 = 1 << 4;
const PXCMD_FR: u32 = 1 << 14;
const PXCMD_CR: u32 = 1 << 15;
const PXCMD_ATAPI: u32 = 1 << 24;
const PXCMD_WRITABLE: u32 = PXCMD_ST | PXCMD_SUD | PXCMD_POD | PXCMD_FRE | PXCMD_ATAPI | (0xF << 28);

// Signatures & status values.
const SATA_SIG_ATAPI: u32 = 0xEB14_0101;
const SATA_SIG_NONE: u32 = 0xFFFF_FFFF;
const SSTS_PRESENT_GEN3: u32 = 0x0000_0133;
const TFD_READY: u32 = 0x0000_0050; // DRDY | DSC
const TFD_NONE: u32 = 0x0000_007F;

// ATA status / error bits.
const ATA_STS_ERR: u8 = 0x01;
const ATA_STS_DRDY: u8 = 0x40;
const ATA_STS_DSC: u8 = 0x10;
const ATA_ERR_ABRT: u8 = 0x04;

// ATA commands.
const ATA_CMD_DEVICE_RESET: u8 = 0x08;
const ATA_CMD_PACKET: u8 = 0xA0;
const ATA_CMD_IDENTIFY_PACKET: u8 = 0xA1;
const ATA_CMD_CHECK_POWER_MODE: u8 = 0xE5;
const ATA_CMD_FLUSH_CACHE: u8 = 0xE7;
const ATA_CMD_IDENTIFY: u8 = 0xEC;
const ATA_CMD_SET_FEATURES: u8 = 0xEF;

// FIS types.
const FIS_REG_H2D: u8 = 0x27;
const FIS_REG_D2H: u8 = 0x34;
const FIS_PIO_SETUP: u8 = 0x5F;

// Sense keys / ASC.
const SENSE_NONE: (u8, u8, u8) = (0x00, 0x00, 0x00);
const SENSE_NOT_READY_NO_MEDIUM: (u8, u8, u8) = (0x02, 0x3A, 0x00);
const SENSE_ILLEGAL_OP: (u8, u8, u8) = (0x05, 0x20, 0x00);
const SENSE_ILLEGAL_LBA: (u8, u8, u8) = (0x05, 0x21, 0x00);
const SENSE_ILLEGAL_CDB_FIELD: (u8, u8, u8) = (0x05, 0x24, 0x00);
const SENSE_MEDIUM_CHANGED: (u8, u8, u8) = (0x06, 0x28, 0x00);

// MMC-3 Media Event codes for GET EVENT STATUS NOTIFICATION (0x4A).
const MEDIA_EVENT_NO_CHANGE: u8 = 0x00;
const MEDIA_EVENT_NEW_MEDIA: u8 = 0x02;
const MEDIA_EVENT_MEDIA_REMOVAL: u8 = 0x03;

#[derive(Clone, Copy, Default)]
struct Sense {
    key: u8,
    asc: u8,
    ascq: u8,
}

struct Port {
    /// True if a physical SATA ATAPI drive is attached to this port (even if its tray is empty).
    has_drive: bool,
    backend: Option<Arc<dyn BlockBackend>>,
    clb: u64,
    fb: u64,
    is: u32,
    ie: u32,
    cmd: u32,
    tfd: u32,
    sig: u32,
    ssts: u32,
    sctl: u32,
    serr: u32,
    sact: u32,
    ci: u32,
    in_flight: u32,
    srst: bool,
    sense: Sense,
    unit_attention: Option<Sense>,
    media_event: u8,
}

impl Port {
    fn new(backend: Option<Arc<dyn BlockBackend>>) -> Self {
        let has_drive = backend.is_some();
        let mut p = Self {
            has_drive,
            backend,
            clb: 0,
            fb: 0,
            is: 0,
            ie: 0,
            cmd: PXCMD_SUD | PXCMD_POD,
            tfd: TFD_NONE,
            sig: SATA_SIG_NONE,
            ssts: 0,
            sctl: 0,
            serr: 0,
            sact: 0,
            ci: 0,
            in_flight: 0,
            srst: false,
            sense: Sense::default(),
            unit_attention: None,
            media_event: MEDIA_EVENT_NO_CHANGE,
        };
        p.reset_link();
        p
    }

    fn reset_link(&mut self) {
        self.ci = 0;
        self.sact = 0;
        self.in_flight = 0;
        self.srst = false;
        self.sense = Sense::default();
        self.unit_attention = None;
        if self.has_drive {
            self.sig = SATA_SIG_ATAPI;
            self.ssts = SSTS_PRESENT_GEN3;
            self.tfd = TFD_READY;
            self.cmd |= PXCMD_ATAPI;
        } else {
            self.sig = SATA_SIG_NONE;
            self.ssts = 0;
            self.tfd = TFD_NONE;
            self.cmd &= !PXCMD_ATAPI;
        }
    }

    fn post_initial_d2h_fis(&self, ram: &dyn GuestRam) {
        if !self.has_drive || self.fb == 0 || (self.cmd & PXCMD_FRE == 0) {
            return;
        }
        let mut fis = [0u8; 20];
        fis[0] = FIS_REG_D2H;
        fis[2] = ATA_STS_DRDY | ATA_STS_DSC;
        fis[3] = 0x01; // diagnostic passed
        fis[4] = 0x01; // LBA low = 1
        fis[5] = 0x14; // LBA mid = 0x14 (ATAPI signature)
        fis[6] = 0xEB; // LBA high = 0xEB (ATAPI signature)
        fis[12] = 0x01; // Sector count = 1
        let _ = ram.write(self.fb + 0x40, &fis);
    }
}

struct State {
    ghc: u32,
    is: u32,
    ports: [Port; NUM_PORTS],
}

impl State {
    fn new(port0: Option<Arc<dyn BlockBackend>>) -> Self {
        Self {
            ghc: GHC_AE,
            is: 0,
            ports: [Port::new(port0), Port::new(None)],
        }
    }

    fn reset(&mut self) {
        self.ghc = GHC_AE;
        self.is = 0;
        for port in &mut self.ports {
            port.clb = 0;
            port.fb = 0;
            port.is = 0;
            port.ie = 0;
            port.cmd = PXCMD_SUD | PXCMD_POD;
            port.sctl = 0;
            port.serr = 0;
            port.reset_link();
        }
    }

    fn sync_is(&mut self) {
        let mut hba_is = 0u32;
        for (i, port) in self.ports.iter().enumerate() {
            if (port.is & port.ie) != 0 {
                hba_is |= 1 << i;
            }
        }
        self.is = hba_is;
    }

    fn irq_level(&self) -> bool {
        (self.ghc & GHC_IE != 0) && (self.is != 0)
    }

    fn read_u32(&self, offset: u64) -> u32 {
        match offset {
            REG_CAP => HBA_CAP,
            REG_GHC => self.ghc,
            REG_IS => self.is,
            REG_PI => (1u32 << NUM_PORTS) - 1,
            REG_VS => HBA_VS,
            REG_CAP2 => 0,
            o if o >= PORT_BASE && o < PORT_BASE + (NUM_PORTS as u64) * PORT_STRIDE => {
                let idx = ((o - PORT_BASE) / PORT_STRIDE) as usize;
                let reg = (o - PORT_BASE) % PORT_STRIDE;
                let p = &self.ports[idx];
                match reg {
                    PORT_CLB => p.clb as u32,
                    PORT_CLBU => (p.clb >> 32) as u32,
                    PORT_FB => p.fb as u32,
                    PORT_FBU => (p.fb >> 32) as u32,
                    PORT_IS => p.is,
                    PORT_IE => p.ie,
                    PORT_CMD => p.cmd,
                    PORT_TFD => p.tfd,
                    PORT_SIG => p.sig,
                    PORT_SSTS => p.ssts,
                    PORT_SCTL => p.sctl,
                    PORT_SERR => p.serr,
                    PORT_SACT => p.sact,
                    PORT_CI => p.ci,
                    _ => 0,
                }
            }
            _ => 0,
        }
    }
}

struct AhciCore {
    state: Mutex<State>,
    ram: Arc<dyn GuestRam>,
    irq: PciInterrupt,
    worker: IoWorker,
}

impl AhciCore {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_u32(self: &Arc<Self>, offset: u64, val: u32) {
        let mut to_dispatch: Vec<(usize, usize)> = Vec::new();
        let irq_level = {
            let mut st = self.lock();
            match offset {
                REG_GHC => {
                    if val & GHC_HR != 0 {
                        st.reset();
                    } else {
                        st.ghc = (val & GHC_IE) | GHC_AE;
                    }
                }
                REG_IS => {
                    st.is &= !val;
                    st.sync_is();
                }
                o if o >= PORT_BASE && o < PORT_BASE + (NUM_PORTS as u64) * PORT_STRIDE => {
                    let idx = ((o - PORT_BASE) / PORT_STRIDE) as usize;
                    let reg = (o - PORT_BASE) % PORT_STRIDE;
                    let p = &mut st.ports[idx];
                    match reg {
                        PORT_CLB => p.clb = (p.clb & 0xFFFF_FFFF_0000_0000) | u64::from(val & !0x3FF),
                        PORT_CLBU => p.clb = (p.clb & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32),
                        PORT_FB => p.fb = (p.fb & 0xFFFF_FFFF_0000_0000) | u64::from(val & !0xFF),
                        PORT_FBU => p.fb = (p.fb & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32),
                        PORT_IS => p.is &= !val,
                        PORT_IE => p.ie = val,
                        PORT_CMD => {
                            let old_fre = p.cmd & PXCMD_FRE != 0;
                            let new_bits = val & PXCMD_WRITABLE;
                            p.cmd = new_bits & !(0xF << 28);
                            if p.cmd & PXCMD_FRE != 0 {
                                p.cmd |= PXCMD_FR;
                                if !old_fre {
                                    p.post_initial_d2h_fis(&*self.ram);
                                }
                            } else {
                                p.cmd &= !PXCMD_FR;
                            }
                            if p.cmd & PXCMD_ST != 0 {
                                p.cmd |= PXCMD_CR;
                            } else {
                                p.cmd &= !PXCMD_CR;
                                p.ci = 0;
                                p.in_flight = 0;
                            }
                            if val & PXCMD_CLO != 0 {
                                p.tfd &= !0x88; // clear BSY and DRQ
                            }
                        }
                        PORT_SCTL => {
                            let old_det = p.sctl & 0xF;
                            let new_det = val & 0xF;
                            p.sctl = val;
                            if new_det == 1 {
                                p.ssts = 0;
                                p.tfd = TFD_NONE;
                            } else if old_det == 1 && new_det == 0 {
                                p.reset_link();
                                p.post_initial_d2h_fis(&*self.ram);
                            }
                        }
                        PORT_SERR => p.serr &= !val,
                        PORT_SACT => p.sact |= val,
                        PORT_CI if p.cmd & PXCMD_ST != 0 => {
                            p.ci |= val;
                            let pending = p.ci & !p.in_flight;
                            for slot in 0..NUM_SLOTS {
                                if pending & (1 << slot) != 0 {
                                    p.in_flight |= 1 << slot;
                                    to_dispatch.push((idx, slot));
                                }
                            }
                        }
                        _ => {}
                    }
                    st.sync_is();
                }
                _ => {}
            }
            st.irq_level()
        };

        self.irq.set_level(irq_level);

        for (port_idx, slot) in to_dispatch {
            let core = Arc::clone(self);
            self.worker.submit(move || {
                core.execute_slot(port_idx, slot);
            });
        }
    }

    fn execute_slot(&self, port_idx: usize, slot: usize) {
        let (clb, fb, fre, has_drive, backend, prev_srst, prev_sense, prev_ua, prev_event) = {
            let st = self.lock();
            let p = &st.ports[port_idx];
            (
                p.clb,
                p.fb,
                p.cmd & PXCMD_FRE != 0,
                p.has_drive,
                p.backend.clone(),
                p.srst,
                p.sense,
                p.unit_attention,
                p.media_event,
            )
        };

        let ram: &dyn GuestRam = &*self.ram;
        let hdr_gpa = clb.wrapping_add((slot as u64) * 32);
        let mut hdr = [0u8; 32];
        if clb == 0 || !ram.read(hdr_gpa, &mut hdr) {
            self.finish_slot(port_idx, slot, TFD_READY, 0, None, None, None, None, None);
            return;
        }

        let dw0 = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let is_write = (dw0 & (1 << 6)) != 0;
        let prdtl = (dw0 >> 16) as usize;
        let ctba = (u64::from(u32::from_le_bytes(hdr[8..12].try_into().unwrap()))
            | (u64::from(u32::from_le_bytes(hdr[12..16].try_into().unwrap())) << 32))
            & !0x7F;

        let mut cfis = [0u8; 64];
        if ctba == 0 || !ram.read(ctba, &mut cfis) {
            self.finish_slot(port_idx, slot, TFD_READY, 0, None, None, None, None, None);
            return;
        }

        if cfis[0] != FIS_REG_H2D {
            self.finish_slot(port_idx, slot, TFD_READY, PXIS_DHRS, None, None, None, None, None);
            return;
        }

        let is_cmd = (cfis[1] & 0x80) != 0;
        if !has_drive {
            self.finish_slot(
                port_idx,
                slot,
                u32::from(ATA_STS_ERR) | (u32::from(ATA_ERR_ABRT) << 8),
                PXIS_DHRS | PXIS_TFES,
                None,
                None,
                None,
                None,
                None,
            );
            return;
        }

        // Control FIS (C=0): handle software reset (SRST 1 -> 0).
        if !is_cmd {
            let srst_now = (cfis[15] & 0x04) != 0;
            if prev_srst && !srst_now {
                if fre && fb != 0 {
                    write_d2h_fis(ram, fb, ATA_STS_DRDY | ATA_STS_DSC, 0x01, 0x01, 0x14, 0xEB, 0x01, true);
                }
                self.finish_slot(
                    port_idx,
                    slot,
                    TFD_READY,
                    PXIS_DHRS,
                    Some(false),
                    Some(Sense::default()),
                    Some(SATA_SIG_ATAPI),
                    Some(None),
                    None,
                );
            } else {
                self.finish_slot(port_idx, slot, TFD_READY, 0, Some(srst_now), None, None, None, None);
            }
            return;
        }

        let cmd = cfis[2];
        let prdt_base = ctba + 0x80;

        match cmd {
            ATA_CMD_IDENTIFY => {
                // On an ATAPI drive, ATA IDENTIFY DEVICE aborts and places the
                // ATAPI signature (0x14 / 0xEB) in LBA mid/high.
                let status = ATA_STS_DRDY | ATA_STS_DSC | ATA_STS_ERR;
                let err = ATA_ERR_ABRT;
                if fre && fb != 0 {
                    write_d2h_fis(ram, fb, status, err, 0x01, 0x14, 0xEB, 0x01, true);
                }
                self.finish_slot(
                    port_idx,
                    slot,
                    u32::from(status) | (u32::from(err) << 8),
                    PXIS_DHRS | PXIS_TFES,
                    None,
                    None,
                    Some(SATA_SIG_ATAPI),
                    None,
                    None,
                );
            }
            ATA_CMD_IDENTIFY_PACKET => {
                let id_block = build_atapi_identify();
                let written = write_prdt(ram, prdt_base, prdtl, &id_block);
                let _ = ram.write(hdr_gpa + 4, &(written as u32).to_le_bytes());
                let status = ATA_STS_DRDY | ATA_STS_DSC;
                if fre && fb != 0 {
                    write_pio_setup_fis(ram, fb, status, 0, written as u16);
                    write_d2h_fis(ram, fb, status, 0, 0, 0, 0, 0, true);
                }
                self.finish_slot(port_idx, slot, u32::from(status), PXIS_PSS | PXIS_DHRS, None, None, None, None, None);
            }
            ATA_CMD_PACKET => {
                let mut acmd = [0u8; 16];
                let _ = ram.read(ctba + 0x40, &mut acmd);
                let dma = (cfis[3] & 0x01) != 0;
                let (result, new_sense, new_ua, new_event) = execute_atapi_packet(
                    backend.as_deref(),
                    &acmd,
                    prev_sense,
                    prev_ua,
                    prev_event,
                    is_write,
                );
                match result {
                    PacketOutcome::DataIn(data) => {
                        let written = write_prdt(ram, prdt_base, prdtl, &data);
                        let _ = ram.write(hdr_gpa + 4, &(written as u32).to_le_bytes());
                        let status = ATA_STS_DRDY | ATA_STS_DSC;
                        if fre && fb != 0 {
                            if !dma {
                                write_pio_setup_fis(ram, fb, status, 0, written as u16);
                            }
                            write_d2h_fis(ram, fb, status, 0, 0, 0, 0, 0x03, true);
                        }
                        let is_bits = if dma { PXIS_DHRS } else { PXIS_PSS | PXIS_DHRS };
                        self.finish_slot(
                            port_idx,
                            slot,
                            u32::from(status),
                            is_bits,
                            None,
                            Some(new_sense),
                            None,
                            new_ua,
                            new_event,
                        );
                    }
                    PacketOutcome::NoData => {
                        let _ = ram.write(hdr_gpa + 4, &0u32.to_le_bytes());
                        let status = ATA_STS_DRDY | ATA_STS_DSC;
                        if fre && fb != 0 {
                            write_d2h_fis(ram, fb, status, 0, 0, 0, 0, 0x03, true);
                        }
                        self.finish_slot(
                            port_idx,
                            slot,
                            u32::from(status),
                            PXIS_DHRS,
                            None,
                            Some(new_sense),
                            None,
                            new_ua,
                            new_event,
                        );
                    }
                    PacketOutcome::CheckCondition(sense) => {
                        let _ = ram.write(hdr_gpa + 4, &0u32.to_le_bytes());
                        let status = ATA_STS_DRDY | ATA_STS_DSC | ATA_STS_ERR;
                        let err = (sense.key << 4) | ATA_ERR_ABRT;
                        if fre && fb != 0 {
                            write_d2h_fis(ram, fb, status, err, 0, 0, 0, 0x03, true);
                        }
                        self.finish_slot(
                            port_idx,
                            slot,
                            u32::from(status) | (u32::from(err) << 8),
                            PXIS_DHRS | PXIS_TFES,
                            None,
                            Some(sense),
                            None,
                            new_ua,
                            new_event,
                        );
                    }
                }
            }
            ATA_CMD_DEVICE_RESET => {
                let status = ATA_STS_DRDY | ATA_STS_DSC;
                if fre && fb != 0 {
                    write_d2h_fis(ram, fb, status, 0x01, 0x01, 0x14, 0xEB, 0x01, true);
                }
                self.finish_slot(
                    port_idx,
                    slot,
                    u32::from(status),
                    PXIS_DHRS,
                    Some(false),
                    Some(Sense::default()),
                    Some(SATA_SIG_ATAPI),
                    Some(None),
                    None,
                );
            }
            ATA_CMD_SET_FEATURES | ATA_CMD_FLUSH_CACHE | ATA_CMD_CHECK_POWER_MODE => {
                let status = ATA_STS_DRDY | ATA_STS_DSC;
                let sc = if cmd == ATA_CMD_CHECK_POWER_MODE { 0xFF } else { 0 };
                if fre && fb != 0 {
                    write_d2h_fis(ram, fb, status, 0, 0, 0, 0, sc, true);
                }
                self.finish_slot(port_idx, slot, u32::from(status), PXIS_DHRS, None, None, None, None, None);
            }
            other => {
                log::debug!("ahci: unsupported ATA command {other:#04x} on ATAPI port {port_idx}");
                let status = ATA_STS_DRDY | ATA_STS_DSC | ATA_STS_ERR;
                let err = ATA_ERR_ABRT;
                if fre && fb != 0 {
                    write_d2h_fis(ram, fb, status, err, 0, 0, 0, 0, true);
                }
                self.finish_slot(
                    port_idx,
                    slot,
                    u32::from(status) | (u32::from(err) << 8),
                    PXIS_DHRS | PXIS_TFES,
                    None,
                    None,
                    None,
                    None,
                    None,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_slot(
        &self,
        port_idx: usize,
        slot: usize,
        tfd: u32,
        is_bits: u32,
        srst: Option<bool>,
        sense: Option<Sense>,
        sig: Option<u32>,
        unit_attention: Option<Option<Sense>>,
        media_event: Option<u8>,
    ) {
        let irq_level = {
            let mut st = self.lock();
            let p = &mut st.ports[port_idx];
            p.tfd = tfd;
            p.ci &= !(1 << slot);
            p.sact &= !(1 << slot);
            p.in_flight &= !(1 << slot);
            p.is |= is_bits;
            if let Some(s) = srst {
                p.srst = s;
            }
            if let Some(s) = sense {
                p.sense = s;
            }
            if let Some(sg) = sig {
                p.sig = sg;
            }
            if let Some(ua) = unit_attention {
                p.unit_attention = ua;
            }
            if let Some(ev) = media_event {
                p.media_event = ev;
            }
            st.sync_is();
            st.irq_level()
        };
        self.irq.set_level(irq_level);
    }
}

enum PacketOutcome {
    DataIn(Vec<u8>),
    NoData,
    CheckCondition(Sense),
}

fn sense_of((key, asc, ascq): (u8, u8, u8)) -> Sense {
    Sense { key, asc, ascq }
}

fn execute_atapi_packet(
    backend: Option<&dyn BlockBackend>,
    cdb: &[u8; 16],
    prev_sense: Sense,
    prev_ua: Option<Sense>,
    prev_event: u8,
    _is_write: bool,
) -> (PacketOutcome, Sense, Option<Option<Sense>>, Option<u8>) {
    let op = cdb[0];
    let sectors = backend.map_or(0, |b| b.sector_count());
    let has_media = backend.is_some() && sectors > 0;
    let ok = sense_of(SENSE_NONE);

    // SPC-3 §5.14: deliver pending UNIT ATTENTION on any command other than
    // INQUIRY, REQUEST SENSE, GET CONFIGURATION, or GET EVENT STATUS NOTIFICATION.
    if let Some(ua) = prev_ua
        && !matches!(op, 0x03 | 0x12 | 0x46 | 0x4A)
    {
        return (PacketOutcome::CheckCondition(ua), ua, Some(None), None);
    }

    match op {
        // TEST UNIT READY
        0x00 => {
            if !has_media {
                let s = sense_of(SENSE_NOT_READY_NO_MEDIUM);
                (PacketOutcome::CheckCondition(s), s, None, None)
            } else {
                (PacketOutcome::NoData, ok, None, None)
            }
        }
        // REQUEST SENSE
        0x03 => {
            let alloc = usize::from(cdb[4]).max(18);
            let mut buf = vec![0u8; alloc.min(252)];
            buf[0] = 0x70; // current error, fixed format
            buf[2] = prev_sense.key & 0x0F;
            buf[7] = 10; // additional sense length
            buf[12] = prev_sense.asc;
            buf[13] = prev_sense.ascq;
            buf.truncate(usize::from(cdb[4]));
            (PacketOutcome::DataIn(buf), ok, None, None)
        }
        // INQUIRY
        0x12 => {
            let alloc = usize::from(cdb[4]);
            let evpd = cdb[1] & 1 != 0;
            if evpd {
                let page = cdb[2];
                let mut buf = match page {
                    0x00 => vec![0x05, 0x00, 0x00, 0x02, 0x00, 0x80],
                    0x80 => {
                        let mut v = vec![0x05, 0x80, 0x00, 0x08];
                        v.extend_from_slice(b"MYVMCD01");
                        v
                    }
                    _ => {
                        let s = sense_of(SENSE_ILLEGAL_CDB_FIELD);
                        return (PacketOutcome::CheckCondition(s), s, None, None);
                    }
                };
                buf.truncate(alloc);
                return (PacketOutcome::DataIn(buf), ok, None, None);
            }
            let mut buf = vec![0u8; 36];
            buf[0] = 0x05; // CD/DVD-ROM peripheral device type
            buf[1] = 0x80; // removable media (RMB=1)
            buf[2] = 0x05; // SPC-3
            buf[3] = 0x32; // response data format = 2, ATAPI
            buf[4] = 31; // additional length
            buf[8..16].copy_from_slice(b"MYVM    ");
            buf[16..32].copy_from_slice(b"DVD-ROM         ");
            buf[32..36].copy_from_slice(b"1.0 ");
            buf.truncate(alloc);
            (PacketOutcome::DataIn(buf), ok, None, None)
        }
        // MODE SENSE (6) / MODE SENSE (10)
        0x1A | 0x5A => {
            let page_code = cdb[2] & 0x3F;
            let alloc = if op == 0x1A {
                usize::from(cdb[4])
            } else {
                usize::from(u16::from_be_bytes([cdb[7], cdb[8]]))
            };
            let mut page = Vec::new();
            if page_code == 0x2A || page_code == 0x3F {
                // CD/DVD Capabilities & Mechanical Status page (0x2A).
                let mut p2a = vec![0u8; 28];
                p2a[0] = 0x2A;
                p2a[1] = 26;
                p2a[2] = 0x0B; // reads CD-R/RW/DVD
                p2a[6] = 0x29; // tray loader, lock supported
                p2a[8..10].copy_from_slice(&0x1B90u16.to_be_bytes()); // max speed
                p2a[12..14].copy_from_slice(&0x0800u16.to_be_bytes()); // buffer size
                p2a[14..16].copy_from_slice(&0x1B90u16.to_be_bytes()); // current speed
                page.extend_from_slice(&p2a);
            } else if page_code == 0x01 {
                // Read-Write Error Recovery page.
                page.extend_from_slice(&[0x01, 0x06, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00]);
            }
            let medium_type = if has_media { 0x01 } else { 0x70 };
            let mut out = if op == 0x1A {
                let mut hdr = vec![0u8; 4];
                hdr[0] = (3 + page.len()) as u8;
                hdr[1] = medium_type;
                hdr.extend_from_slice(&page);
                hdr
            } else {
                let mut hdr = vec![0u8; 8];
                let total = (6 + page.len()) as u16;
                hdr[0..2].copy_from_slice(&total.to_be_bytes());
                hdr[2] = medium_type;
                hdr.extend_from_slice(&page);
                hdr
            };
            out.truncate(alloc);
            (PacketOutcome::DataIn(out), ok, None, None)
        }
        // START STOP UNIT / PREVENT ALLOW MEDIUM REMOVAL / SYNCHRONIZE CACHE
        0x1B | 0x1E | 0x35 => (PacketOutcome::NoData, ok, None, None),
        // READ CAPACITY (10)
        0x25 => {
            if !has_media {
                let s = sense_of(SENSE_NOT_READY_NO_MEDIUM);
                return (PacketOutcome::CheckCondition(s), s, None, None);
            }
            let last_lba = u32::try_from(sectors.saturating_sub(1)).unwrap_or(u32::MAX);
            let mut buf = vec![0u8; 8];
            buf[0..4].copy_from_slice(&last_lba.to_be_bytes());
            buf[4..8].copy_from_slice(&CDROM_SECTOR_SIZE.to_be_bytes());
            (PacketOutcome::DataIn(buf), ok, None, None)
        }
        // SERVICE ACTION IN (16): READ CAPACITY (16)
        0x9E if (cdb[1] & 0x1F) == 0x10 => {
            if !has_media {
                let s = sense_of(SENSE_NOT_READY_NO_MEDIUM);
                return (PacketOutcome::CheckCondition(s), s, None, None);
            }
            let alloc = u32::from_be_bytes([cdb[10], cdb[11], cdb[12], cdb[13]]) as usize;
            let last_lba = sectors.saturating_sub(1);
            let mut buf = vec![0u8; 32];
            buf[0..8].copy_from_slice(&last_lba.to_be_bytes());
            buf[8..12].copy_from_slice(&CDROM_SECTOR_SIZE.to_be_bytes());
            buf.truncate(alloc);
            (PacketOutcome::DataIn(buf), ok, None, None)
        }
        // READ (10), READ (12), READ (16)
        0x28 | 0xA8 | 0x88 => {
            let Some(backend) = backend else {
                let s = sense_of(SENSE_NOT_READY_NO_MEDIUM);
                return (PacketOutcome::CheckCondition(s), s, None, None);
            };
            let (lba, count): (u64, u64) = match op {
                0x28 => (
                    u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]])),
                    u64::from(u16::from_be_bytes([cdb[7], cdb[8]])),
                ),
                0xA8 => (
                    u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]])),
                    u64::from(u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]])),
                ),
                _ => (
                    u64::from_be_bytes(cdb[2..10].try_into().unwrap()),
                    u64::from(u32::from_be_bytes([cdb[10], cdb[11], cdb[12], cdb[13]])),
                ),
            };
            if count == 0 {
                return (PacketOutcome::NoData, ok, None, None);
            }
            if lba.checked_add(count).is_none_or(|end| end > sectors) {
                let s = sense_of(SENSE_ILLEGAL_LBA);
                return (PacketOutcome::CheckCondition(s), s, None, None);
            }
            let byte_off = lba * u64::from(CDROM_SECTOR_SIZE);
            let byte_len = (count * u64::from(CDROM_SECTOR_SIZE)) as usize;
            let mut data = vec![0u8; byte_len];
            match backend.read_at(byte_off, &mut data) {
                Ok(()) => (PacketOutcome::DataIn(data), ok, None, None),
                Err(e) => {
                    log::warn!("ahci: ISO read failed at LBA {lba} (+{count}): {e}");
                    let s = sense_of(SENSE_ILLEGAL_LBA);
                    (PacketOutcome::CheckCondition(s), s, None, None)
                }
            }
        }
        // READ TOC/PMA/ATIP
        0x43 => {
            if !has_media {
                let s = sense_of(SENSE_NOT_READY_NO_MEDIUM);
                return (PacketOutcome::CheckCondition(s), s, None, None);
            }
            let msf = cdb[1] & 0x02 != 0;
            let format = cdb[2] & 0x0F;
            let alloc = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));
            let lead_out = u32::try_from(sectors).unwrap_or(u32::MAX);
            let mut buf = match format {
                0 => {
                    // Formatted TOC: 4-byte header + track 1 + lead-out (0xAA).
                    let mut v = vec![0u8; 20];
                    v[0..2].copy_from_slice(&18u16.to_be_bytes());
                    v[2] = 1; // first track
                    v[3] = 1; // last track
                    // Track 1 descriptor
                    v[5] = 0x14; // data track
                    v[6] = 1;
                    write_lba_or_msf(&mut v[8..12], 0, msf);
                    // Lead-out track 0xAA
                    v[13] = 0x14;
                    v[14] = 0xAA;
                    write_lba_or_msf(&mut v[16..20], lead_out, msf);
                    v
                }
                1 => {
                    // Multi-session info: single session starting at track 1, LBA 0.
                    let mut v = vec![0u8; 12];
                    v[0..2].copy_from_slice(&10u16.to_be_bytes());
                    v[2] = 1;
                    v[3] = 1;
                    v[5] = 0x14;
                    v[6] = 1;
                    write_lba_or_msf(&mut v[8..12], 0, msf);
                    v
                }
                _ => {
                    let s = sense_of(SENSE_ILLEGAL_CDB_FIELD);
                    return (PacketOutcome::CheckCondition(s), s, None, None);
                }
            };
            buf.truncate(alloc);
            (PacketOutcome::DataIn(buf), ok, None, None)
        }
        // GET CONFIGURATION
        0x46 => {
            let alloc = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));
            let mut buf = vec![0u8; 8];
            // Data length = 4, Current Profile = 0x0008 (CD-ROM) when media loaded, 0 when empty.
            buf[0..4].copy_from_slice(&4u32.to_be_bytes());
            let profile: u16 = if has_media { 0x0008 } else { 0x0000 };
            buf[6..8].copy_from_slice(&profile.to_be_bytes());
            buf.truncate(alloc);
            (PacketOutcome::DataIn(buf), ok, None, None)
        }
        // GET EVENT STATUS NOTIFICATION
        0x4A => {
            let alloc = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));
            let mut buf = vec![0u8; 8];
            buf[0..2].copy_from_slice(&6u16.to_be_bytes());
            buf[2] = 0x04; // Media class
            buf[3] = 0x10; // supported classes: media
            buf[4] = prev_event;
            buf[5] = if has_media { 0x02 } else { 0x00 }; // bit 1 = media present
            buf.truncate(alloc);
            (PacketOutcome::DataIn(buf), ok, None, Some(MEDIA_EVENT_NO_CHANGE))
        }
        // READ DISC INFORMATION
        0x51 => {
            if !has_media {
                let s = sense_of(SENSE_NOT_READY_NO_MEDIUM);
                return (PacketOutcome::CheckCondition(s), s, None, None);
            }
            let alloc = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));
            let mut buf = vec![0u8; 34];
            buf[0..2].copy_from_slice(&32u16.to_be_bytes());
            buf[2] = 0x0E; // finalized disc, complete session
            buf[3] = 1; // first track
            buf[4] = 1; // number of sessions
            buf[5] = 1; // first track in last session
            buf[6] = 1; // last track in last session
            buf.truncate(alloc);
            (PacketOutcome::DataIn(buf), ok, None, None)
        }
        other => {
            log::trace!("ahci: unsupported ATAPI CDB {other:#04x}");
            let s = sense_of(SENSE_ILLEGAL_OP);
            (PacketOutcome::CheckCondition(s), s, None, None)
        }
    }
}

fn write_lba_or_msf(dst: &mut [u8], lba: u32, msf: bool) {
    if msf {
        let frames_total = lba.saturating_add(150);
        let frames = (frames_total % 75) as u8;
        let secs_total = frames_total / 75;
        let secs = (secs_total % 60) as u8;
        let mins = (secs_total / 60).min(255) as u8;
        dst[0] = 0;
        dst[1] = mins;
        dst[2] = secs;
        dst[3] = frames;
    } else {
        dst.copy_from_slice(&lba.to_be_bytes());
    }
}

/// Copy `src` into the guest's PRDT scatter-gather buffers, returning bytes written.
fn write_prdt(ram: &dyn GuestRam, prdt_base: u64, prdtl: usize, src: &[u8]) -> usize {
    let mut pos = 0usize;
    for i in 0..prdtl {
        if pos >= src.len() {
            break;
        }
        let mut entry = [0u8; 16];
        if !ram.read(prdt_base + (i as u64) * 16, &mut entry) {
            break;
        }
        let dba = (u64::from(u32::from_le_bytes(entry[0..4].try_into().unwrap()))
            | (u64::from(u32::from_le_bytes(entry[4..8].try_into().unwrap())) << 32))
            & !1;
        let dbc = ((u32::from_le_bytes(entry[12..16].try_into().unwrap()) & 0x3F_FFFF) + 1) as usize;
        let take = dbc.min(src.len() - pos);
        if take > 0 {
            let _ = ram.write(dba, &src[pos..pos + take]);
            pos += take;
        }
    }
    pos
}

#[allow(clippy::too_many_arguments)]
fn write_d2h_fis(
    ram: &dyn GuestRam,
    fb: u64,
    status: u8,
    error: u8,
    lba0: u8,
    lba1: u8,
    lba2: u8,
    count: u8,
    interrupt: bool,
) {
    let mut fis = [0u8; 20];
    fis[0] = FIS_REG_D2H;
    fis[1] = if interrupt { 0x40 } else { 0 };
    fis[2] = status;
    fis[3] = error;
    fis[4] = lba0;
    fis[5] = lba1;
    fis[6] = lba2;
    fis[12] = count;
    let _ = ram.write(fb + 0x40, &fis);
}

fn write_pio_setup_fis(ram: &dyn GuestRam, fb: u64, status: u8, error: u8, transfer_count: u16) {
    let mut fis = [0u8; 20];
    fis[0] = FIS_PIO_SETUP;
    fis[1] = 0x60; // direction = D2H (bit 5), interrupt = 1 (bit 6)
    fis[2] = status;
    fis[3] = error;
    fis[15] = status; // E_Status
    fis[16..18].copy_from_slice(&transfer_count.to_le_bytes());
    let _ = ram.write(fb + 0x20, &fis);
}

/// Build a 512-byte ATA `IDENTIFY PACKET DEVICE` (`0xA1`) block for an ATAPI CD-ROM.
fn build_atapi_identify() -> [u8; 512] {
    let mut w = [0u16; 256];
    // Word 0: ATAPI (bits 15:14 = 2), CD-ROM (bits 12:8 = 5), removable (bit 7 = 1), 12-byte packet (bits 1:0 = 0).
    w[0] = 0x8580;
    write_ata_str(&mut w[10..20], "MYVMCD000001");
    write_ata_str(&mut w[23..27], "1.0");
    write_ata_str(&mut w[27..47], "MyVM ATAPI CD-ROM");
    // Word 49: DMA (bit 8) | LBA (bit 9).
    w[49] = (1 << 8) | (1 << 9);
    // Word 53: fields 64-70 and 88 valid.
    w[53] = (1 << 1) | (1 << 2);
    // Word 63: MDMA2 supported and active.
    w[63] = 0x0407;
    // Word 64: PIO3/4 supported.
    w[64] = 0x0003;
    // Word 76: SATA Gen1/Gen2/Gen3 signaling.
    w[76] = (1 << 1) | (1 << 2) | (1 << 3);
    // Word 80: ATA/ATAPI-6 & 7.
    w[80] = 0x00F0;
    // Word 82/83: PACKET command feature set, NOP/FLUSH.
    w[82] = (1 << 4) | (1 << 2);
    w[83] = 1 << 14;
    w[84] = 1 << 14;
    w[85] = (1 << 4) | (1 << 2);
    w[86] = 1 << 14;
    w[87] = 1 << 14;
    // Word 88: UDMA0-5 supported, UDMA5 active.
    w[88] = 0x203F;

    let mut out = [0u8; 512];
    for (i, &word) in w.iter().enumerate() {
        out[i * 2..i * 2 + 2].copy_from_slice(&word.to_le_bytes());
    }
    // Checksum byte (byte 511) with signature 0xA5 in byte 510.
    out[510] = 0xA5;
    let sum = out[..511].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    out[511] = 0u8.wrapping_sub(sum);
    out
}

/// ATA identify strings are big-endian byte pairs inside 16-bit words, space-padded.
fn write_ata_str(words: &mut [u16], text: &str) {
    let bytes = text.as_bytes();
    for (i, slot) in words.iter_mut().enumerate() {
        let hi = bytes.get(i * 2).copied().unwrap_or(b' ');
        let lo = bytes.get(i * 2 + 1).copied().unwrap_or(b' ');
        *slot = (u16::from(hi) << 8) | u16::from(lo);
    }
}

struct AhciMmio(Arc<AhciCore>);

impl MmioDevice for AhciMmio {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let st = self.0.lock();
        let mut pos = 0usize;
        while pos < data.len() {
            let cur = offset + pos as u64;
            let aligned = cur & !3;
            let val = st.read_u32(aligned).to_le_bytes();
            let byte_off = (cur & 3) as usize;
            let take = (4 - byte_off).min(data.len() - pos);
            data[pos..pos + take].copy_from_slice(&val[byte_off..byte_off + take]);
            pos += take;
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut pos = 0usize;
        while pos < data.len() {
            let cur = offset + pos as u64;
            let aligned = cur & !3;
            if cur.is_multiple_of(4) && pos + 4 <= data.len() {
                let word = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
                self.0.write_u32(aligned, word);
                pos += 4;
            } else {
                let mut bytes = self.0.lock().read_u32(aligned).to_le_bytes();
                let byte_off = (cur & 3) as usize;
                let take = (4 - byte_off).min(data.len() - pos);
                bytes[byte_off..byte_off + take].copy_from_slice(&data[pos..pos + take]);
                self.0.write_u32(aligned, u32::from_le_bytes(bytes));
                pos += take;
            }
        }
    }
}

/// PCI ICH9 AHCI SATA controller (`00:1F.2`).
pub struct Ahci {
    core: Arc<AhciCore>,
}

impl Ahci {
    /// Create the AHCI controller with an optional ATAPI CD-ROM backend on port 0,
    /// and attach it to `root` at `addr` (typically [`DEFAULT_ADDRESS`] = `00:1F.2`).
    pub fn new(
        bus: Arc<Bus>,
        root: &Arc<PciRoot>,
        addr: PciAddress,
        ram: Arc<dyn GuestRam>,
        intx: Arc<dyn IrqLine>,
        msi_sink: Option<MsiSink>,
        cdrom: Option<Arc<dyn BlockBackend>>,
    ) -> Result<Arc<Self>, PciError> {
        let mut config = ConfigSpace::new(&Header {
            vendor_id: VENDOR_ID,
            device_id: DEVICE_ID,
            revision: REVISION,
            class_code: CLASS_CODE,
            subsystem_vendor_id: SUBSYSTEM_VENDOR_ID,
            subsystem_id: SUBSYSTEM_ID,
            multifunction: false,
        });
        config.set_interrupt_pin(1); // INTA
        config
            .define_bar(
                5,
                BarSpec { kind: BarKind::Mem32, size: ABAR_SIZE, prefetchable: false },
            )
            .expect("valid AHCI BAR5 spec");
        let msi_off = config.add_msi_capability().expect("MSI cap fits");

        let core = Arc::new(AhciCore {
            state: Mutex::new(State::new(cdrom)),
            ram,
            irq: PciInterrupt::new(intx, msi_sink),
            worker: IoWorker::new("myvm-ahci-io"),
        });

        let mut func = Type0Function::new(bus, config);
        func.bind_bar(5, Region::Mmio(Arc::new(AhciMmio(Arc::clone(&core)))))
            .expect("bind AHCI BAR5");
        let func = Arc::new(func);
        core.irq.bind_msi(&func, msi_off);
        root.attach(addr, func as Arc<dyn PciDevice>)?;
        Ok(Arc::new(Self { core }))
    }

    /// Wait for all currently queued async I/O commands to complete (for tests).
    pub fn flush_worker(&self) {
        self.core.worker.barrier();
    }

    /// Hot-swap the ISO/CD-ROM medium in Port 0 (`None` ejects the disc;
    /// `Some(iso)` inserts a new disc). Drains in-flight ATAPI I/O cleanly,
    /// latches SCSI `UNIT ATTENTION` (`0x06/0x28/0x00`), and updates MMC-3
    /// `GET EVENT STATUS NOTIFICATION` (`NewMedia` / `MediaRemoval`).
    pub fn swap_cdrom(&self, new_media: Option<Arc<dyn BlockBackend>>) {
        self.core.worker.barrier();
        let mut st = self.core.lock();
        let p = &mut st.ports[0];
        let had_media = p.backend.is_some();
        let has_new = new_media.is_some();
        p.has_drive = true;
        p.backend = new_media;
        p.sense = Sense::default();
        if has_new {
            p.media_event = MEDIA_EVENT_NEW_MEDIA;
            p.unit_attention = Some(sense_of(SENSE_MEDIUM_CHANGED));
        } else if had_media {
            p.media_event = MEDIA_EVENT_MEDIA_REMOVAL;
            p.unit_attention = Some(sense_of(SENSE_MEDIUM_CHANGED));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hv::IoHandler;
    use std::sync::atomic::{AtomicBool, Ordering};
    use storage::MemDisk;

    struct VecRam(Mutex<Vec<u8>>);
    impl VecRam {
        fn new(size: usize) -> Arc<Self> {
            Arc::new(Self(Mutex::new(vec![0u8; size])))
        }
        fn write_bytes(&self, addr: u64, data: &[u8]) {
            let mut m = self.0.lock().unwrap();
            let a = addr as usize;
            m[a..a + data.len()].copy_from_slice(data);
        }
        fn read_bytes(&self, addr: u64, len: usize) -> Vec<u8> {
            let m = self.0.lock().unwrap();
            let a = addr as usize;
            m[a..a + len].to_vec()
        }
    }
    impl GuestRam for VecRam {
        fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
            let m = self.0.lock().unwrap();
            let a = gpa as usize;
            if a + buf.len() > m.len() {
                return false;
            }
            buf.copy_from_slice(&m[a..a + buf.len()]);
            true
        }
        fn write(&self, gpa: u64, buf: &[u8]) -> bool {
            let mut m = self.0.lock().unwrap();
            let a = gpa as usize;
            if a + buf.len() > m.len() {
                return false;
            }
            m[a..a + buf.len()].copy_from_slice(buf);
            true
        }
    }

    struct SpyIrq(AtomicBool);
    impl IrqLine for SpyIrq {
        fn set_level(&self, asserted: bool) {
            self.0.store(asserted, Ordering::SeqCst);
        }
    }

    fn rd32(bus: &Bus, addr: u64) -> u32 {
        let mut b = [0u8; 4];
        bus.mmio_read(addr, &mut b);
        u32::from_le_bytes(b)
    }

    fn wr32(bus: &Bus, addr: u64, val: u32) {
        bus.mmio_write(addr, &val.to_le_bytes());
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_fis(
        bus: &Bus,
        ram: &VecRam,
        abar: u64,
        clb: u64,
        ctba: u64,
        cfis: &[u8],
        acmd: Option<&[u8]>,
        dst_gpa: u64,
        dst_len: usize,
        ahci: &Ahci,
    ) {
        // Command Header slot 0: cfl=5 dwords, prdtl=(dst_len > 0), ctba.
        let mut hdr = [0u8; 32];
        let prdtl: u32 = if dst_len > 0 { 1 } else { 0 };
        let atapi_bit: u32 = if acmd.is_some() { 1 << 5 } else { 0 };
        hdr[0..4].copy_from_slice(&(5u32 | atapi_bit | (prdtl << 16)).to_le_bytes());
        hdr[8..12].copy_from_slice(&(ctba as u32).to_le_bytes());
        hdr[12..16].copy_from_slice(&((ctba >> 32) as u32).to_le_bytes());
        ram.write_bytes(clb, &hdr);

        // Command Table: CFIS + optional ACMD + PRDT[0].
        ram.write_bytes(ctba, cfis);
        if let Some(cdb) = acmd {
            ram.write_bytes(ctba + 0x40, cdb);
        }
        if dst_len > 0 {
            let mut prd = [0u8; 16];
            prd[0..4].copy_from_slice(&(dst_gpa as u32).to_le_bytes());
            prd[4..8].copy_from_slice(&((dst_gpa >> 32) as u32).to_le_bytes());
            prd[12..16].copy_from_slice(&((dst_len as u32) - 1).to_le_bytes());
            ram.write_bytes(ctba + 0x80, &prd);
        }

        wr32(bus, abar + PORT_BASE + PORT_CI, 1);
        ahci.flush_worker();
    }

    #[test]
    fn ahci_identifies_atapi_cdrom_and_reads_iso_sectors_async() {
        let bus = Arc::new(Bus::new());
        let root = PciRoot::new();
        root.map_config_ports(&bus).unwrap();
        let ram = VecRam::new(1 << 20);
        let irq = Arc::new(SpyIrq(AtomicBool::new(false)));

        // Build a 4-sector (8 KiB) synthetic ISO with a signature at sector 2.
        let mut iso_bytes = vec![0u8; 4 * 2048];
        iso_bytes[2 * 2048..2 * 2048 + 8].copy_from_slice(b"ELTORITO");
        let cdrom: Arc<dyn BlockBackend> = Arc::new(MemDisk::from_bytes(iso_bytes, 2048, true));

        let ahci = Ahci::new(
            Arc::clone(&bus),
            &root,
            DEFAULT_ADDRESS,
            ram.clone(),
            irq.clone(),
            None,
            Some(cdrom),
        )
        .unwrap();

        // Map BAR5 via PCI config ports at 0xFE02_0000 and enable MEM+BM.
        let abar = 0xFE02_0000u64;
        let cfg_addr = |reg: u32| 0x8000_0000u32 | (0x1F << 11) | (2 << 8) | reg;
        bus.pio_write(0xCF8, &cfg_addr(0x24).to_le_bytes());
        bus.pio_write(0xCFC, &(abar as u32).to_le_bytes());
        bus.pio_write(0xCF8, &cfg_addr(0x04).to_le_bytes());
        bus.pio_write(0xCFC, &0x0006u32.to_le_bytes());

        // Check HBA CAP, VS, PI, and Port 0 ATAPI signature.
        assert_eq!(rd32(&bus, abar + REG_VS), HBA_VS);
        assert_eq!(rd32(&bus, abar + REG_PI), 0x3);
        assert_eq!(rd32(&bus, abar + PORT_BASE + PORT_SIG), SATA_SIG_ATAPI);
        assert_eq!(rd32(&bus, abar + PORT_BASE + PORT_SSTS), SSTS_PRESENT_GEN3);

        // Configure Port 0 CLB/FB, enable FRE + ST + interrupts.
        let clb = 0x1_0000u64;
        let fb = 0x1_1000u64;
        let ctba = 0x1_2000u64;
        let buf = 0x2_0000u64;
        wr32(&bus, abar + PORT_BASE + PORT_CLB, clb as u32);
        wr32(&bus, abar + PORT_BASE + PORT_FB, fb as u32);
        wr32(&bus, abar + PORT_BASE + PORT_IE, PXIS_DHRS | PXIS_PSS | PXIS_TFES);
        wr32(&bus, abar + PORT_BASE + PORT_CMD, PXCMD_FRE | PXCMD_ST | PXCMD_SUD | PXCMD_POD);
        wr32(&bus, abar + REG_GHC, GHC_AE | GHC_IE);

        // 1. IDENTIFY PACKET DEVICE (0xA1).
        let mut cfis = [0u8; 20];
        cfis[0] = FIS_REG_H2D;
        cfis[1] = 0x80;
        cfis[2] = ATA_CMD_IDENTIFY_PACKET;
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, None, buf, 512, &ahci);
        assert_eq!(rd32(&bus, abar + PORT_BASE + PORT_CI), 0);
        assert!(irq.0.load(Ordering::SeqCst));
        let id = ram.read_bytes(buf, 512);
        assert_eq!(u16::from_le_bytes([id[0], id[1]]), 0x8580);
        // Clear interrupts.
        wr32(&bus, abar + PORT_BASE + PORT_IS, 0xFFFF_FFFF);
        wr32(&bus, abar + REG_IS, 0xFFFF_FFFF);
        assert!(!irq.0.load(Ordering::SeqCst));

        // 2. ATAPI READ CAPACITY (10) via PACKET (0xA0).
        cfis[2] = ATA_CMD_PACKET;
        cfis[3] = 0x01; // DMA
        let mut cdb = [0u8; 16];
        cdb[0] = 0x25;
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), buf, 8, &ahci);
        let cap = ram.read_bytes(buf, 8);
        assert_eq!(u32::from_be_bytes(cap[0..4].try_into().unwrap()), 3, "last LBA = 3");
        assert_eq!(u32::from_be_bytes(cap[4..8].try_into().unwrap()), 2048);

        // 3. ATAPI READ (10) of sector 2.
        cdb = [0u8; 16];
        cdb[0] = 0x28;
        cdb[5] = 2; // LBA 2
        cdb[8] = 1; // 1 sector
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), buf, 2048, &ahci);
        let sec = ram.read_bytes(buf, 8);
        assert_eq!(&sec, b"ELTORITO");

        // 4. Unsupported CDB sets CHECK CONDITION and REQUEST SENSE reports ILLEGAL REQUEST.
        cdb = [0u8; 16];
        cdb[0] = 0xFE;
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), 0, 0, &ahci);
        assert_ne!(rd32(&bus, abar + PORT_BASE + PORT_TFD) & u32::from(ATA_STS_ERR), 0);

        cdb = [0u8; 16];
        cdb[0] = 0x03;
        cdb[4] = 18;
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), buf, 18, &ahci);
        let sense = ram.read_bytes(buf, 18);
        assert_eq!(sense[2] & 0x0F, 0x05, "ILLEGAL REQUEST");
        assert_eq!(sense[12], 0x20, "INVALID COMMAND OPERATION CODE");

        // 5. Hot-swap eject -> GET EVENT STATUS reports MediaRemoval + empty,
        //    TEST UNIT READY gets UNIT ATTENTION (0x06/0x28), then NOT READY (0x02/0x3A).
        ahci.swap_cdrom(None);
        cdb = [0u8; 16];
        cdb[0] = 0x4A; // GET EVENT STATUS NOTIFICATION
        cdb[8] = 8;
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), buf, 8, &ahci);
        let ev = ram.read_bytes(buf, 8);
        assert_eq!(ev[4], MEDIA_EVENT_MEDIA_REMOVAL);
        assert_eq!(ev[5], 0x00, "tray empty");

        // First TUR gets UNIT ATTENTION (medium changed).
        cdb = [0u8; 16];
        cdb[0] = 0x00;
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), 0, 0, &ahci);
        assert_ne!(rd32(&bus, abar + PORT_BASE + PORT_TFD) & u32::from(ATA_STS_ERR), 0);
        cdb = [0u8; 16];
        cdb[0] = 0x03;
        cdb[4] = 18;
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), buf, 18, &ahci);
        let sense = ram.read_bytes(buf, 18);
        assert_eq!((sense[2] & 0x0F, sense[12]), (0x06, 0x28), "UNIT ATTENTION: medium changed");

        // Second TUR gets NOT READY / MEDIUM NOT PRESENT.
        cdb = [0u8; 16];
        cdb[0] = 0x00;
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), 0, 0, &ahci);
        cdb = [0u8; 16];
        cdb[0] = 0x03;
        cdb[4] = 18;
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), buf, 18, &ahci);
        let sense = ram.read_bytes(buf, 18);
        assert_eq!((sense[2] & 0x0F, sense[12]), (0x02, 0x3A), "NOT READY: medium not present");

        // 6. Hot-swap insert ISO B (8 sectors, marker at LBA 0) -> NewMedia + UNIT ATTENTION + new data.
        let mut iso_b = vec![0u8; 8 * 2048];
        iso_b[0..8].copy_from_slice(b"NEWDISC2");
        ahci.swap_cdrom(Some(Arc::new(MemDisk::from_bytes(iso_b, 2048, true))));

        cdb = [0u8; 16];
        cdb[0] = 0x4A;
        cdb[8] = 8;
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), buf, 8, &ahci);
        let ev = ram.read_bytes(buf, 8);
        assert_eq!(ev[4], MEDIA_EVENT_NEW_MEDIA);
        assert_eq!(ev[5], 0x02, "media present");

        // Clear UNIT ATTENTION with TUR, then read new capacity & sector 0.
        cdb = [0u8; 16];
        cdb[0] = 0x00;
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), 0, 0, &ahci);
        assert_ne!(rd32(&bus, abar + PORT_BASE + PORT_TFD) & u32::from(ATA_STS_ERR), 0);

        cdb = [0u8; 16];
        cdb[0] = 0x25; // READ CAPACITY (10)
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), buf, 8, &ahci);
        let cap = ram.read_bytes(buf, 8);
        assert_eq!(u32::from_be_bytes(cap[0..4].try_into().unwrap()), 7, "new ISO last LBA = 7");

        cdb = [0u8; 16];
        cdb[0] = 0x28;
        cdb[8] = 1;
        submit_fis(&bus, &ram, abar, clb, ctba, &cfis, Some(&cdb), buf, 2048, &ahci);
        assert_eq!(&ram.read_bytes(buf, 8), b"NEWDISC2");
    }
}
