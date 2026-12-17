//! Intel 82574L Gigabit Ethernet PCIe controller (`e1000e`, PCI `8086:10D3`).
//!
//! Supported by inbox drivers in both Linux (`e1000e`) and Windows 10/11
//! (`e1i`/`e1d`). Exposes:
//! - PCIe Endpoint + PM + 64-bit MSI capabilities (`00:04.0`, INTA → GSI 20)
//! - 128 KiB BAR0 MMIO register bank (`CTRL`, `STATUS`, `EECD`/`EERD` 64-word
//!   NVM with valid `0xBABA` checksum, `MDIC` BM82574 copper PHY `0141:0CB1`,
//!   `EXTCNF_CTRL`/`SWSM` semaphores, `ICR`/`ICS`/`IMS`/`IMC`/`IAM`, RX/TX rings)
//! - Legacy and TCP/IP Context+Data TX descriptors (hardware IPv4/TCP/UDP
//!   checksum offload and TSO segmentation)
//! - Legacy and Extended RX descriptors
//! - Non-blocking handoff to [`UserNet`] (or a custom TX callback in unit tests)

use std::collections::VecDeque;
use std::io;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::bus::Bus;
use crate::guest_ram::GuestRam;
use crate::irq::IrqLine;
use crate::net_nat::{DEFAULT_GUEST_MAC, NetControl, PortForward, UserNet, internet_checksum, udp_tcp_checksum};
use crate::pci::{
    BarKind, BarSpec, ConfigSpace, Header, MsiSink, PciAddress, PciDevice, PciError, PciInterrupt,
    PciRoot, Region, Type0Function,
};
use crate::MmioDevice;

/// PCI device/function `00:04.0`.
pub const DEFAULT_ADDRESS: PciAddress = PciAddress { bus: 0, device: 4, function: 0 };
/// Size of BAR0 MMIO register space (128 KiB).
pub const BAR0_SIZE: u64 = 0x20000;

const PCI_VENDOR_INTEL: u16 = 0x8086;
const PCI_DEVICE_82574L: u16 = 0x10D3;
const PCI_CLASS_ETHERNET: u32 = 0x02_00_00;

// MMIO register offsets.
const REG_CTRL: u64 = 0x0000;
const REG_STATUS: u64 = 0x0008;
const REG_EECD: u64 = 0x0010;
const REG_EERD: u64 = 0x0014;
const REG_CTRL_EXT: u64 = 0x0018;
const REG_MDIC: u64 = 0x0020;
const REG_FCAL: u64 = 0x0028;
const REG_FCAH: u64 = 0x002C;
const REG_FCT: u64 = 0x0030;
const REG_VET: u64 = 0x0038;
const REG_ICR: u64 = 0x00C0;
const REG_ITR: u64 = 0x00C4;
const REG_ICS: u64 = 0x00C8;
const REG_IMS: u64 = 0x00D0;
const REG_IMC: u64 = 0x00D8;
const REG_EIAC: u64 = 0x00DC;
const REG_IAM: u64 = 0x00E0;
const REG_IVAR: u64 = 0x00E4;
const REG_RCTL: u64 = 0x0100;
const REG_FCTTV: u64 = 0x0170;
const REG_TCTL: u64 = 0x0400;
const REG_TIPG: u64 = 0x0410;
const REG_LEDCTL: u64 = 0x0E00;
const REG_EXTCNF_CTRL: u64 = 0x0F00;
const REG_PBA: u64 = 0x1000;
const REG_PBS: u64 = 0x1008;
const REG_FCRTL: u64 = 0x2160;
const REG_FCRTH: u64 = 0x2168;
const REG_RDBAL: u64 = 0x2800;
const REG_RDBAH: u64 = 0x2804;
const REG_RDLEN: u64 = 0x2808;
const REG_RDH: u64 = 0x2810;
const REG_RDT: u64 = 0x2818;
const REG_RDTR: u64 = 0x2820;
const REG_RXDCTL: u64 = 0x2828;
const REG_RADV: u64 = 0x282C;
const REG_TDBAL: u64 = 0x3800;
const REG_TDBAH: u64 = 0x3804;
const REG_TDLEN: u64 = 0x3808;
const REG_TDH: u64 = 0x3810;
const REG_TDT: u64 = 0x3818;
const REG_TIDV: u64 = 0x3820;
const REG_TXDCTL: u64 = 0x3828;
const REG_TADV: u64 = 0x382C;
const REG_RXCSUM: u64 = 0x5000;
const REG_RFCTL: u64 = 0x5008;
const REG_MTA_BASE: u64 = 0x5200;
const REG_MTA_END: u64 = 0x5400;
const REG_RA_BASE: u64 = 0x5400;
const REG_RA_END: u64 = 0x5480;
const REG_MANC: u64 = 0x5820;
const REG_SWSM: u64 = 0x5B50;
const REG_FWSM: u64 = 0x5B54;

// Control / Status bits.
const CTRL_GIO_MASTER_DISABLE: u32 = 1 << 2;
const CTRL_SLU: u32 = 1 << 6;
const CTRL_RST: u32 = 1 << 26;
const CTRL_PHY_RST: u32 = 1 << 31;

const STATUS_FD: u32 = 1 << 0;
const STATUS_LU: u32 = 1 << 1;
const STATUS_SPEED_1000: u32 = 2 << 6;
const STATUS_ASDV_1000: u32 = 2 << 8;
const STATUS_GIO_MASTER_EN: u32 = 1 << 19;

const CTRL_EXT_IAME: u32 = 1 << 27;

const EECD_EE_PRES: u32 = 1 << 8;
const EECD_AUTO_RD: u32 = 1 << 9;

// Interrupt Cause bits.
const ICR_TXDW: u32 = 1 << 0;
const ICR_TXQE: u32 = 1 << 1;
const ICR_LSC: u32 = 1 << 2;
const ICR_RXDMT0: u32 = 1 << 4;
const ICR_RXT0: u32 = 1 << 7;
const ICR_MDAC: u32 = 1 << 9;
const ICR_INT_ASSERTED: u32 = 1 << 31;

const RCTL_EN: u32 = 1 << 1;
const RCTL_SECRC: u32 = 1 << 26;
const RFCTL_EXSTEN: u32 = 1 << 15;

const TCTL_EN: u32 = 1 << 1;

const TXD_CMD_EOP: u8 = 1 << 0;
const TXD_CMD_TSE: u8 = 1 << 2;
const TXD_POPTS_IXSM: u8 = 1 << 0;
const TXD_POPTS_TXSM: u8 = 1 << 1;

const RXD_STAT_DD: u8 = 1 << 0;
const RXD_STAT_EOP: u8 = 1 << 1;

const MAX_PENDING_RX: usize = 128;
const MAX_RING_STEP: usize = 4096;

/// Outbound frame sink for the NIC.
pub type FrameTxCallback = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

#[derive(Clone, Copy, Default)]
struct TxContext {
    ipcss: usize,
    ipcso: usize,
    ipcse: usize,
    tucss: usize,
    tucso: usize,
    tucse: usize,
    mss: usize,
    hdrlen: usize,
    tcp: bool,
}

struct State {
    mac: [u8; 6],
    nvm: [u16; 64],
    phy_regs: [u16; 32],
    phy_page: u16,

    ctrl: u32,
    ctrl_ext: u32,
    eerd: u32,
    mdic: u32,
    fcal: u32,
    fcah: u32,
    fct: u32,
    vet: u32,
    fcttv: u32,
    fcrtl: u32,
    fcrth: u32,
    pba: u32,
    pbs: u32,
    ledctl: u32,
    extcnf_ctrl: u32,
    manc: u32,
    swsm: u32,
    fwsm: u32,

    icr: u32,
    itr: u32,
    ims: u32,
    eiac: u32,
    iam: u32,
    ivar: u32,

    rctl: u32,
    rdbal: u32,
    rdbah: u32,
    rdlen: u32,
    rdh: u32,
    rdt: u32,
    rdtr: u32,
    rxdctl: u32,
    radv: u32,
    rxcsum: u32,
    rfctl: u32,

    tctl: u32,
    tipg: u32,
    tdbal: u32,
    tdbah: u32,
    tdlen: u32,
    tdh: u32,
    tdt: u32,
    tidv: u32,
    txdctl: u32,
    tadv: u32,

    mta: [u32; 128],
    ral: [u32; 16],
    rah: [u32; 16],

    tx_ctx: TxContext,
    tx_pkt: Vec<u8>,
    rx_pending: VecDeque<Vec<u8>>,
}

impl State {
    fn new(mac: [u8; 6]) -> Self {
        let mut s = Self {
            mac,
            nvm: build_nvm(mac),
            phy_regs: default_phy_regs(),
            phy_page: 0,
            ctrl: CTRL_SLU,
            ctrl_ext: 0,
            eerd: 0,
            mdic: 1 << 28, // READY
            fcal: 0,
            fcah: 0,
            fct: 0,
            vet: 0x8100,
            fcttv: 0,
            fcrtl: 0,
            fcrth: 0,
            pba: 0x0014_0014, // 20K RX / 20K TX
            pbs: 0x0000_0028,
            ledctl: 0,
            extcnf_ctrl: 0,
            manc: 0,
            swsm: 0,
            fwsm: 0,
            icr: 0,
            itr: 0,
            ims: 0,
            eiac: 0,
            iam: 0,
            ivar: 0,
            rctl: 0,
            rdbal: 0,
            rdbah: 0,
            rdlen: 0,
            rdh: 0,
            rdt: 0,
            rdtr: 0,
            rxdctl: 0x0001_0000,
            radv: 0,
            rxcsum: 0,
            rfctl: 0,
            tctl: 0,
            tipg: 0x0060_2008,
            tdbal: 0,
            tdbah: 0,
            tdlen: 0,
            tdh: 0,
            tdt: 0,
            tidv: 0,
            txdctl: 0x0001_0000,
            tadv: 0,
            mta: [0; 128],
            ral: [0; 16],
            rah: [0; 16],
            tx_ctx: TxContext::default(),
            tx_pkt: Vec::new(),
            rx_pending: VecDeque::new(),
        };
        s.load_mac_to_rar0();
        s
    }

    fn load_mac_to_rar0(&mut self) {
        self.ral[0] = u32::from_le_bytes([self.mac[0], self.mac[1], self.mac[2], self.mac[3]]);
        self.rah[0] = u32::from(u16::from_le_bytes([self.mac[4], self.mac[5]])) | (1 << 31); // AV
    }

    fn soft_reset(&mut self) {
        self.ctrl = CTRL_SLU;
        self.ctrl_ext = 0;
        self.icr = 0;
        self.ims = 0;
        self.iam = 0;
        self.eiac = 0;
        self.rctl = 0;
        self.tctl = 0;
        self.rdh = 0;
        self.rdt = 0;
        self.tdh = 0;
        self.tdt = 0;
        self.tx_pkt.clear();
        self.tx_ctx = TxContext::default();
        self.swsm = 0;
        self.extcnf_ctrl = 0;
        self.load_mac_to_rar0();
    }

    fn status(&self) -> u32 {
        let mut st = STATUS_FD | STATUS_LU | STATUS_SPEED_1000 | STATUS_ASDV_1000;
        if self.ctrl & CTRL_GIO_MASTER_DISABLE == 0 {
            st |= STATUS_GIO_MASTER_EN;
        }
        st
    }

    fn rx_buf_size(&self) -> usize {
        let bsize = (self.rctl >> 16) & 0x3;
        let bsex = (self.rctl >> 25) & 0x1;
        if bsex == 0 {
            match bsize {
                0 => 2048,
                1 => 1024,
                2 => 512,
                _ => 256,
            }
        } else {
            match bsize {
                1 => 16384,
                2 => 8192,
                3 => 4096,
                _ => 2048,
            }
        }
    }

    fn handle_mdic(&mut self, val: u32) -> bool {
        let reg = ((val >> 16) & 0x1F) as usize;
        let phy = (val >> 21) & 0x1F;
        let op = (val >> 26) & 0x03;
        let ie = (val >> 29) & 1 != 0;

        if phy != 1 {
            // Only PHY address 1 exists on 82574L.
            self.mdic = (val & 0x0FFF_FFFF) | (1 << 28) | (1 << 30);
            return ie;
        }

        let mut data = (val & 0xFFFF) as u16;
        match op {
            1 => {
                // Write
                if reg == 22 || reg == 31 {
                    self.phy_page = data;
                } else if self.phy_page == 0 {
                    if reg == 0 {
                        // Self-clear PHY reset & restart auto-neg bits.
                        data &= !((1 << 15) | (1 << 9));
                    }
                    self.phy_regs[reg] = data;
                }
                self.mdic = (val & 0x0FFF_FFFF) | (1 << 28);
            }
            2 => {
                // Read
                let out = if reg == 22 || reg == 31 {
                    self.phy_page
                } else if self.phy_page == 0 {
                    self.phy_regs[reg]
                } else {
                    0
                };
                self.mdic = (val & 0x0FFF_0000) | u32::from(out) | (1 << 28);
            }
            _ => {
                self.mdic = (val & 0x0FFF_FFFF) | (1 << 28) | (1 << 30);
            }
        }
        ie
    }

    fn drain_tx(&mut self, ram: &dyn GuestRam, out_frames: &mut Vec<Vec<u8>>) -> bool {
        if (self.tctl & TCTL_EN) == 0 || self.tdlen < 16 {
            return false;
        }
        let ring_base = u64::from(self.tdbal) | (u64::from(self.tdbah) << 32);
        let ring_count = self.tdlen / 16;
        if ring_base == 0 || ring_count == 0 {
            return false;
        }

        let mut processed = false;
        for _ in 0..MAX_RING_STEP {
            let head = self.tdh % ring_count;
            let tail = self.tdt % ring_count;
            if head == tail {
                break;
            }
            processed = true;
            let desc_gpa = ring_base + u64::from(head) * 16;
            let mut raw = [0u8; 16];
            if !ram.read(desc_gpa, &mut raw) {
                break;
            }
            let lo = u64::from_le_bytes(raw[0..8].try_into().unwrap());
            let mut hi = u64::from_le_bytes(raw[8..16].try_into().unwrap());
            let dext = (hi >> 29) & 1 != 0;

            if !dext {
                // Legacy TX descriptor.
                let len = (hi & 0xFFFF) as usize;
                let cmd = ((hi >> 24) & 0xFF) as u8;
                if len > 0 {
                    let start = self.tx_pkt.len();
                    self.tx_pkt.resize(start + len, 0);
                    let _ = ram.read(lo, &mut self.tx_pkt[start..]);
                }
                if cmd & TXD_CMD_EOP != 0 {
                    let pkt = std::mem::take(&mut self.tx_pkt);
                    if pkt.len() >= 14 {
                        out_frames.push(pkt);
                    }
                }
            } else {
                let dtyp = (hi >> 20) & 0xF;
                if dtyp == 0 {
                    // TCP/IP Context Descriptor (82574L §7.2.4).
                    let ipcss = raw[0] as usize;
                    let ipcso = raw[1] as usize;
                    let ipcse = u16::from_le_bytes([raw[2], raw[3]]) as usize;
                    let tucss = raw[4] as usize;
                    let tucso = raw[5] as usize;
                    let tucse = u16::from_le_bytes([raw[6], raw[7]]) as usize;
                    let tucmd = raw[11];
                    let hdrlen = raw[13] as usize;
                    let mss = u16::from_le_bytes([raw[14], raw[15]]) as usize;
                    self.tx_ctx = TxContext {
                        ipcss,
                        ipcso,
                        ipcse,
                        tucss,
                        tucso,
                        tucse,
                        mss,
                        hdrlen,
                        tcp: (tucmd & 0x01) != 0,
                    };
                } else if dtyp == 1 {
                    // TCP/IP Data Descriptor.
                    let len = (hi & 0x000F_FFFF) as usize;
                    let cmd = ((hi >> 24) & 0xFF) as u8;
                    let popts = ((hi >> 40) & 0xFF) as u8;
                    if len > 0 {
                        let start = self.tx_pkt.len();
                        self.tx_pkt.resize(start + len, 0);
                        let _ = ram.read(lo, &mut self.tx_pkt[start..]);
                    }
                    if cmd & TXD_CMD_EOP != 0 {
                        let mut pkt = std::mem::take(&mut self.tx_pkt);
                        if pkt.len() >= 14 {
                            if (cmd & TXD_CMD_TSE != 0) && self.tx_ctx.mss > 0 && pkt.len() > self.tx_ctx.hdrlen {
                                segment_tso(&pkt, self.tx_ctx, out_frames);
                            } else {
                                apply_tx_checksums(&mut pkt, self.tx_ctx, popts);
                                out_frames.push(pkt);
                            }
                        }
                    }
                }
            }

            // Write back DD (Descriptor Done, bit 32 of hi).
            hi |= 1u64 << 32;
            raw[8..16].copy_from_slice(&hi.to_le_bytes());
            let _ = ram.write(desc_gpa, &raw);

            self.tdh = (head + 1) % ring_count;
        }
        processed
    }

    fn drain_rx(&mut self, ram: &dyn GuestRam) -> bool {
        if (self.rctl & RCTL_EN) == 0 || self.rdlen < 16 || self.rx_pending.is_empty() {
            return false;
        }
        let ring_base = u64::from(self.rdbal) | (u64::from(self.rdbah) << 32);
        let ring_count = self.rdlen / 16;
        if ring_base == 0 || ring_count == 0 {
            return false;
        }

        let buf_size = self.rx_buf_size();
        let extended = (self.rfctl & RFCTL_EXSTEN) != 0;
        let strip_crc = (self.rctl & RCTL_SECRC) != 0;
        let mut delivered = false;

        while let Some(mut frame) = self.rx_pending.pop_front() {
            // Pad to 60 bytes (minimum Ethernet payload before FCS), plus 4-byte FCS unless SECRC.
            if frame.len() < 60 {
                frame.resize(60, 0);
            }
            if !strip_crc {
                frame.extend_from_slice(&[0u8; 4]);
            }

            let needed = frame.len().div_ceil(buf_size) as u32;
            let avail = (self.rdt + ring_count - self.rdh) % ring_count;
            if avail < needed {
                // Not enough RX descriptors; put frame back and wait for guest to replenish RDT.
                self.rx_pending.push_front(frame);
                break;
            }

            let mut offset = 0usize;
            while offset < frame.len() {
                let head = self.rdh % ring_count;
                let desc_gpa = ring_base + u64::from(head) * 16;
                let mut raw = [0u8; 16];
                if !ram.read(desc_gpa, &mut raw) {
                    break;
                }
                let buf_gpa = u64::from_le_bytes(raw[0..8].try_into().unwrap());
                let chunk_len = (frame.len() - offset).min(buf_size);
                let _ = ram.write(buf_gpa, &frame[offset..offset + chunk_len]);
                offset += chunk_len;
                let is_last = offset >= frame.len();
                let status = RXD_STAT_DD | if is_last { RXD_STAT_EOP } else { 0 };

                if extended {
                    // Extended RX write-back descriptor (16 bytes).
                    let mut wb = [0u8; 16];
                    wb[8..12].copy_from_slice(&u32::from(status).to_le_bytes());
                    wb[12..14].copy_from_slice(&(chunk_len as u16).to_le_bytes());
                    let _ = ram.write(desc_gpa, &wb);
                } else {
                    // Legacy RX descriptor write-back.
                    raw[8..10].copy_from_slice(&(chunk_len as u16).to_le_bytes());
                    raw[10..12].copy_from_slice(&0u16.to_le_bytes()); // checksum
                    raw[12] = status;
                    raw[13] = 0; // errors
                    raw[14..16].copy_from_slice(&0u16.to_le_bytes()); // special
                    let _ = ram.write(desc_gpa, &raw);
                }
                self.rdh = (head + 1) % ring_count;
            }
            delivered = true;
        }
        delivered
    }
}

/// Apply 82574L hardware TX IPv4 and TCP/UDP checksum offload using the latched
/// context descriptor.
fn apply_tx_checksums(pkt: &mut [u8], ctx: TxContext, popts: u8) {
    if popts & TXD_POPTS_IXSM != 0 {
        let start = ctx.ipcss;
        let end = if ctx.ipcse == 0 { pkt.len().saturating_sub(1) } else { ctx.ipcse };
        if start < end && end < pkt.len() && ctx.ipcso + 2 <= pkt.len() {
            pkt[ctx.ipcso] = 0;
            pkt[ctx.ipcso + 1] = 0;
            let csum = internet_checksum(&pkt[start..=end]);
            pkt[ctx.ipcso..ctx.ipcso + 2].copy_from_slice(&csum.to_be_bytes());
        }
    }
    if popts & TXD_POPTS_TXSM != 0 {
        let start = ctx.tucss;
        let end = if ctx.tucse == 0 { pkt.len().saturating_sub(1) } else { ctx.tucse };
        if start < end && end < pkt.len() && ctx.tucso + 2 <= pkt.len() {
            // Driver placed partial pseudo-header sum at `tucso`; summing the
            // entire range including `tucso` folds it in per Intel 82574L §7.2.4.1.
            let csum = internet_checksum(&pkt[start..=end]);
            let csum = if !ctx.tcp && csum == 0 { 0xFFFF } else { csum };
            pkt[ctx.tucso..ctx.tucso + 2].copy_from_slice(&csum.to_be_bytes());
        }
    }
}

/// Perform IPv4/TCP TSO segmentation for `TXD_CMD_TSE`.
fn segment_tso(pkt: &[u8], ctx: TxContext, out_frames: &mut Vec<Vec<u8>>) {
    let hdrlen = ctx.hdrlen;
    let ip_off = ctx.ipcss;
    let tcp_off = ctx.tucss;
    if hdrlen < ip_off + 20 || hdrlen < tcp_off + 20 || hdrlen > pkt.len() {
        out_frames.push(pkt.to_vec());
        return;
    }
    let payload = &pkt[hdrlen..];
    let base_ip_id = u16::from_be_bytes([pkt[ip_off + 4], pkt[ip_off + 5]]);
    let base_seq = u32::from_be_bytes([
        pkt[tcp_off + 4],
        pkt[tcp_off + 5],
        pkt[tcp_off + 6],
        pkt[tcp_off + 7],
    ]);
    let src_ip = Ipv4Addr::new(pkt[ip_off + 12], pkt[ip_off + 13], pkt[ip_off + 14], pkt[ip_off + 15]);
    let dst_ip = Ipv4Addr::new(pkt[ip_off + 16], pkt[ip_off + 17], pkt[ip_off + 18], pkt[ip_off + 19]);

    let chunks: Vec<&[u8]> = payload.chunks(ctx.mss).collect();
    let total_chunks = chunks.len();
    let mut seq_off = 0u32;
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let mut seg = Vec::with_capacity(hdrlen + chunk.len());
        seg.extend_from_slice(&pkt[..hdrlen]);
        seg.extend_from_slice(chunk);

        let ip_total_len = (seg.len() - ip_off) as u16;
        seg[ip_off + 2..ip_off + 4].copy_from_slice(&ip_total_len.to_be_bytes());
        seg[ip_off + 4..ip_off + 6].copy_from_slice(&base_ip_id.wrapping_add(idx as u16).to_be_bytes());
        seg[ip_off + 10] = 0;
        seg[ip_off + 11] = 0;
        let ip_ihl = ((seg[ip_off] & 0x0F) as usize) * 4;
        if ip_off + ip_ihl <= seg.len() {
            let ip_csum = internet_checksum(&seg[ip_off..ip_off + ip_ihl]);
            seg[ip_off + 10..ip_off + 12].copy_from_slice(&ip_csum.to_be_bytes());
        }

        seg[tcp_off + 4..tcp_off + 8].copy_from_slice(&base_seq.wrapping_add(seq_off).to_be_bytes());
        if idx + 1 < total_chunks {
            // Clear FIN (0x01) and PSH (0x08) on non-final TSO segments.
            seg[tcp_off + 13] &= !0x09;
        }
        seg[tcp_off + 16] = 0;
        seg[tcp_off + 17] = 0;
        let tcp_csum = udp_tcp_checksum(src_ip, dst_ip, 6, &seg[tcp_off..]);
        seg[tcp_off + 16..tcp_off + 18].copy_from_slice(&tcp_csum.to_be_bytes());

        seq_off = seq_off.wrapping_add(chunk.len() as u32);
        out_frames.push(seg);
    }
}

fn build_nvm(mac: [u8; 6]) -> [u16; 64] {
    let mut nvm = [0u16; 64];
    nvm[0] = u16::from_le_bytes([mac[0], mac[1]]);
    nvm[1] = u16::from_le_bytes([mac[2], mac[3]]);
    nvm[2] = u16::from_le_bytes([mac[4], mac[5]]);
    nvm[0x0A] = 0x020B; // Init Control 1
    nvm[0x0B] = 0x0000; // Subsystem ID
    nvm[0x0C] = PCI_VENDOR_INTEL; // Subsystem Vendor ID
    nvm[0x0D] = PCI_DEVICE_82574L; // Device ID
    nvm[0x0E] = PCI_VENDOR_INTEL; // Vendor ID
    nvm[0x0F] = 0x3040; // Init Control 2
    let sum: u16 = nvm[..0x3F].iter().fold(0u16, |acc, &w| acc.wrapping_add(w));
    nvm[0x3F] = 0xBABA_u16.wrapping_sub(sum);
    nvm
}

fn default_phy_regs() -> [u16; 32] {
    let mut r = [0u16; 32];
    r[0] = 0x1140; // BMCR: 1000 Mbps, Auto-Neg, Full Duplex
    r[1] = 0x796D; // BMSR: Link Up, AN Complete, 100/10, Extended Status
    r[2] = 0x0141; // PHYSID1 (BM82574)
    r[3] = 0x0CB1; // PHYSID2 (BME1000_E_PHY_ID_R2)
    r[4] = 0x0DE1; // ADVERTISE
    r[5] = 0xCDE1; // LPA
    r[9] = 0x0200; // CTRL1000 (1000Base-T FD)
    r[10] = 0x3800; // STAT1000 (Local/Remote RX OK, LP 1000T FD)
    r[15] = 0x3000; // ESTATUS (1000Base-T FD/HD)
    r[17] = 0xAC00; // BM_PHY_SPEC_STATUS: 1000Mbps, FD, Resolved, Link Up
    r
}

/// Intel 82574L (`e1000e`) PCIe Ethernet controller.
pub struct E1000e {
    state: Mutex<State>,
    ram: Arc<dyn GuestRam>,
    irq: PciInterrupt,
    tx_cb: FrameTxCallback,
    /// Keeps the built-in `UserNet` worker alive until the NIC is dropped.
    _nat: Mutex<Option<UserNet>>,
}

impl E1000e {
    /// Register an Intel 82574L NIC with a custom MAC and TX callback (used by
    /// unit tests and by [`E1000e::new_nat`]).
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_tx(
        bus: Arc<Bus>,
        root: &PciRoot,
        address: PciAddress,
        ram: Arc<dyn GuestRam>,
        irq: Arc<dyn IrqLine>,
        msi_sink: Option<MsiSink>,
        mac: [u8; 6],
        tx_cb: FrameTxCallback,
    ) -> Result<Arc<Self>, PciError> {
        let mut config = ConfigSpace::new(&Header {
            vendor_id: PCI_VENDOR_INTEL,
            device_id: PCI_DEVICE_82574L,
            class_code: PCI_CLASS_ETHERNET,
            revision: 0x00,
            subsystem_vendor_id: PCI_VENDOR_INTEL,
            subsystem_id: 0x0000,
            multifunction: false,
        });
        config.set_interrupt_pin(1); // INTA#
        config
            .define_bar(0, BarSpec { kind: BarKind::Mem32, size: BAR0_SIZE, prefetchable: false })
            .expect("valid e1000e BAR0");
        // Power Management capability (ID 0x01, 8 bytes: PMC=0x0022, PMCSR writable D-state).
        let pm_off = config
            .add_capability(0x01, &[0x22, 0x00, 0x00, 0x00, 0x00, 0x00])
            .expect("PM cap fits");
        config.set_writable(pm_off + 4, 2, 0x0003);
        let msi_off = config.add_msi_capability().expect("MSI cap fits");
        let _pcie_off = config.add_pcie_endpoint_capability().expect("PCIe cap fits");

        let dev = Arc::new(Self {
            state: Mutex::new(State::new(mac)),
            ram,
            irq: PciInterrupt::new(irq, msi_sink),
            tx_cb,
            _nat: Mutex::new(None),
        });

        let mut func = Type0Function::new(bus, config);
        func.bind_bar(0, Region::Mmio(Arc::clone(&dev) as Arc<dyn MmioDevice>))
            .expect("bind e1000e BAR0");
        let func = Arc::new(func);
        dev.irq.bind_msi(&func, msi_off);
        root.attach(address, func as Arc<dyn PciDevice>)?;
        Ok(dev)
    }

    /// Create an Intel 82574L NIC wired directly to a [`UserNet`] NAT worker
    /// whose lifetime is tied to this `E1000e` instance. `forwards` are bound
    /// before the NIC is registered; a port already in use is an error.
    pub fn new_nat(
        bus: Arc<Bus>,
        root: &PciRoot,
        address: PciAddress,
        ram: Arc<dyn GuestRam>,
        irq: Arc<dyn IrqLine>,
        msi_sink: Option<MsiSink>,
        forwards: Vec<PortForward>,
    ) -> Result<Arc<Self>, io::Error> {
        // Channel indirection lets `E1000e` own `UserNet` cleanly in `_nat`
        // without an `Arc` cycle.
        let tx_cell: Arc<std::sync::OnceLock<std::sync::Weak<E1000e>>> = Arc::new(std::sync::OnceLock::new());
        let tx_cell_cb = Arc::clone(&tx_cell);
        let tx_cb: FrameTxCallback = Arc::new(move |frame| {
            if let Some(weak) = tx_cell_cb.get()
                && let Some(nic) = weak.upgrade()
                && let Some(nat) = nic._nat.lock().unwrap_or_else(PoisonError::into_inner).as_ref()
            {
                nat.send_guest_frame(frame);
            }
        });
        let dev = Self::new_with_tx(bus, root, address, ram, irq, msi_sink, DEFAULT_GUEST_MAC, tx_cb)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let _ = tx_cell.set(Arc::downgrade(&dev));

        let weak = Arc::downgrade(&dev);
        let nat = UserNet::start(
            DEFAULT_GUEST_MAC,
            Arc::new(move |frame| {
                if let Some(nic) = weak.upgrade() {
                    nic.receive_frame(frame);
                }
            }),
            forwards,
        )?;
        *dev._nat.lock().unwrap_or_else(PoisonError::into_inner) = Some(nat);
        Ok(dev)
    }

    /// Runtime control of this NIC's host-to-guest port forwards, or `None` if it has no NAT backend.
    pub fn net_control(&self) -> Option<NetControl> {
        self._nat
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(UserNet::control)
    }

    /// Deliver an inbound Ethernet frame into the guest RX ring and signal an
    /// interrupt if masked in.
    pub fn receive_frame(&self, frame: Vec<u8>) {
        let (fire_msi, intx_level) = {
            let mut st = self.lock();
            if st.rx_pending.len() >= MAX_PENDING_RX {
                st.rx_pending.pop_front();
            }
            st.rx_pending.push_back(frame);
            if st.drain_rx(self.ram.as_ref()) {
                log::debug!(
                    "e1000e: RX delivered RDH={} RDT={} pending={} icr={:#x} ims={:#x}",
                    st.rdh, st.rdt, st.rx_pending.len(), st.icr, st.ims
                );
                st.icr |= ICR_RXT0 | ICR_RXDMT0;
                let active = (st.icr & st.ims) != 0;
                (active, active)
            } else {
                log::debug!(
                    "e1000e: RX queued (not drained) RCTL={:#x} RDH={} RDT={} RDLEN={} pending={}",
                    st.rctl, st.rdh, st.rdt, st.rdlen, st.rx_pending.len()
                );
                (false, (st.icr & st.ims) != 0)
            }
        };
        self.update_irq(fire_msi, intx_level);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update_irq(&self, pulse_msi: bool, level: bool) {
        if self.irq.msi_enabled() {
            if pulse_msi {
                self.irq.trigger();
            }
        } else {
            self.irq.set_level(level);
        }
    }

    fn read_u32(&self, offset: u64) -> u32 {
        let (val, intx_level) = {
            let mut st = self.lock();
            let v = match offset {
                REG_CTRL => st.ctrl,
                REG_STATUS => st.status(),
                REG_EECD => EECD_EE_PRES | EECD_AUTO_RD,
                REG_EERD => st.eerd,
                REG_CTRL_EXT => st.ctrl_ext,
                REG_MDIC => st.mdic,
                REG_FCAL => st.fcal,
                REG_FCAH => st.fcah,
                REG_FCT => st.fct,
                REG_VET => st.vet,
                REG_ICR => {
                    let asserted = if (st.icr & st.ims) != 0 { ICR_INT_ASSERTED } else { 0 };
                    let out = st.icr | asserted;
                    // Clear ICR on read (82574L §10.2.4.1).
                    st.icr = 0;
                    if st.ctrl_ext & CTRL_EXT_IAME != 0 {
                        st.ims &= !st.iam;
                    }
                    out
                }
                REG_ITR => st.itr,
                REG_IMS => st.ims,
                REG_EIAC => st.eiac,
                REG_IAM => st.iam,
                REG_IVAR => st.ivar,
                REG_RCTL => st.rctl,
                REG_FCTTV => st.fcttv,
                REG_TCTL => st.tctl,
                REG_TIPG => st.tipg,
                REG_LEDCTL => st.ledctl,
                REG_EXTCNF_CTRL => st.extcnf_ctrl,
                REG_PBA => st.pba,
                REG_PBS => st.pbs,
                REG_FCRTL => st.fcrtl,
                REG_FCRTH => st.fcrth,
                REG_RDBAL => st.rdbal,
                REG_RDBAH => st.rdbah,
                REG_RDLEN => st.rdlen,
                REG_RDH => st.rdh,
                REG_RDT => st.rdt,
                REG_RDTR => st.rdtr,
                REG_RXDCTL => st.rxdctl,
                REG_RADV => st.radv,
                REG_TDBAL => st.tdbal,
                REG_TDBAH => st.tdbah,
                REG_TDLEN => st.tdlen,
                REG_TDH => st.tdh,
                REG_TDT => st.tdt,
                REG_TIDV => st.tidv,
                REG_TXDCTL => st.txdctl,
                REG_TADV => st.tadv,
                REG_RXCSUM => st.rxcsum,
                REG_RFCTL => st.rfctl,
                REG_MANC => st.manc,
                REG_SWSM => {
                    // Hardware test-and-set SMBI (bit 0) on read.
                    let cur = st.swsm;
                    st.swsm |= 1;
                    cur
                }
                REG_FWSM => st.fwsm,
                REG_MTA_BASE..REG_MTA_END => st.mta[((offset - REG_MTA_BASE) / 4) as usize],
                REG_RA_BASE..REG_RA_END => {
                    let idx = ((offset - REG_RA_BASE) / 8) as usize;
                    if (offset & 4) == 0 { st.ral[idx] } else { st.rah[idx] }
                }
                _ => 0,
            };
            (v, (st.icr & st.ims) != 0)
        };
        if !self.irq.msi_enabled() {
            self.irq.set_level(intx_level);
        }
        val
    }

    fn write_u32(&self, offset: u64, val: u32) {
        let mut tx_frames = Vec::new();
        let (pulse_msi, intx_level) = {
            let mut st = self.lock();
            let mut new_cause = false;
            match offset {
                REG_CTRL => {
                    if val & CTRL_RST != 0 {
                        st.soft_reset();
                    } else {
                        let prev_slu = (st.ctrl & CTRL_SLU) != 0;
                        st.ctrl = val & !(CTRL_RST | CTRL_PHY_RST);
                        if !prev_slu && (val & CTRL_SLU != 0) {
                            st.icr |= ICR_LSC;
                            new_cause = true;
                        }
                    }
                }
                REG_EERD => {
                    if val & 1 != 0 {
                        let addr = ((val >> 2) & 0x3FFF) as usize;
                        let word = st.nvm.get(addr).copied().unwrap_or(0xFFFF);
                        st.eerd = (u32::from(word) << 16) | ((addr as u32) << 2) | 0x2; // DONE
                    }
                }
                REG_CTRL_EXT => st.ctrl_ext = val,
                REG_MDIC => {
                    if st.handle_mdic(val) {
                        st.icr |= ICR_MDAC;
                        new_cause = true;
                    }
                }
                REG_FCAL => st.fcal = val,
                REG_FCAH => st.fcah = val,
                REG_FCT => st.fct = val,
                REG_VET => st.vet = val,
                REG_ICR => st.icr &= !val,
                REG_ITR => st.itr = val,
                REG_ICS => {
                    st.icr |= val;
                    new_cause = true;
                }
                REG_IMS => {
                    st.ims |= val;
                    if (st.icr & st.ims) != 0 {
                        new_cause = true;
                    }
                }
                REG_IMC => st.ims &= !val,
                REG_EIAC => st.eiac = val,
                REG_IAM => st.iam = val,
                REG_IVAR => st.ivar = val,
                REG_RCTL => {
                    st.rctl = val;
                    if st.drain_rx(self.ram.as_ref()) {
                        st.icr |= ICR_RXT0 | ICR_RXDMT0;
                        new_cause = true;
                    }
                }
                REG_FCTTV => st.fcttv = val,
                REG_TCTL => {
                    st.tctl = val;
                    if st.drain_tx(self.ram.as_ref(), &mut tx_frames) {
                        st.icr |= ICR_TXDW | ICR_TXQE;
                        new_cause = true;
                    }
                }
                REG_TIPG => st.tipg = val,
                REG_LEDCTL => st.ledctl = val,
                REG_EXTCNF_CTRL => st.extcnf_ctrl = val,
                REG_PBA => st.pba = val,
                REG_PBS => st.pbs = val,
                REG_FCRTL => st.fcrtl = val,
                REG_FCRTH => st.fcrth = val,
                REG_RDBAL => st.rdbal = val & !0xF,
                REG_RDBAH => st.rdbah = val,
                REG_RDLEN => st.rdlen = val & 0x000F_FF80,
                REG_RDH => st.rdh = val & 0xFFFF,
                REG_RDT => {
                    st.rdt = val & 0xFFFF;
                    if st.drain_rx(self.ram.as_ref()) {
                        st.icr |= ICR_RXT0 | ICR_RXDMT0;
                        new_cause = true;
                    }
                }
                REG_RDTR => st.rdtr = val,
                REG_RXDCTL => st.rxdctl = val,
                REG_RADV => st.radv = val,
                REG_TDBAL => st.tdbal = val & !0xF,
                REG_TDBAH => st.tdbah = val,
                REG_TDLEN => st.tdlen = val & 0x000F_FF80,
                REG_TDH => st.tdh = val & 0xFFFF,
                REG_TDT => {
                    st.tdt = val & 0xFFFF;
                    if st.drain_tx(self.ram.as_ref(), &mut tx_frames) {
                        st.icr |= ICR_TXDW | ICR_TXQE;
                        new_cause = true;
                    }
                }
                REG_TIDV => st.tidv = val,
                REG_TXDCTL => st.txdctl = val,
                REG_TADV => st.tadv = val,
                REG_RXCSUM => st.rxcsum = val,
                REG_RFCTL => st.rfctl = val,
                REG_MANC => st.manc = val,
                REG_SWSM => st.swsm = val & 0x03,
                REG_FWSM => st.fwsm = val,
                REG_MTA_BASE..REG_MTA_END => st.mta[((offset - REG_MTA_BASE) / 4) as usize] = val,
                REG_RA_BASE..REG_RA_END => {
                    let idx = ((offset - REG_RA_BASE) / 8) as usize;
                    if (offset & 4) == 0 {
                        st.ral[idx] = val;
                    } else {
                        st.rah[idx] = val;
                    }
                }
                _ => {}
            }
            let active = (st.icr & st.ims) != 0;
            (new_cause && active, active)
        };

        // Hand off TX frames outside the device lock so vCPU threads never block.
        for frame in tx_frames {
            (self.tx_cb)(frame);
        }
        self.update_irq(pulse_msi, intx_level);
    }
}

impl MmioDevice for E1000e {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let aligned = offset & !3;
        let shift = ((offset & 3) * 8) as u32;
        let val = self.read_u32(aligned) >> shift;
        let bytes = val.to_le_bytes();
        let n = data.len().min(bytes.len());
        data[..n].copy_from_slice(&bytes[..n]);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut buf = [0u8; 4];
        let n = data.len().min(4);
        buf[..n].copy_from_slice(&data[..n]);
        self.write_u32(offset & !3, u32::from_le_bytes(buf));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct VecRam(Mutex<Vec<u8>>);
    impl VecRam {
        fn new(size: usize) -> Arc<Self> {
            Arc::new(Self(Mutex::new(vec![0u8; size])))
        }
    }
    impl GuestRam for VecRam {
        fn read(&self, gpa: u64, dst: &mut [u8]) -> bool {
            let mem = self.0.lock().unwrap();
            let end = gpa as usize + dst.len();
            if end > mem.len() {
                return false;
            }
            dst.copy_from_slice(&mem[gpa as usize..end]);
            true
        }
        fn write(&self, gpa: u64, src: &[u8]) -> bool {
            let mut mem = self.0.lock().unwrap();
            let end = gpa as usize + src.len();
            if end > mem.len() {
                return false;
            }
            mem[gpa as usize..end].copy_from_slice(src);
            true
        }
    }

    struct SpyIrq(AtomicBool);
    impl IrqLine for SpyIrq {
        fn set_level(&self, asserted: bool) {
            self.0.store(asserted, Ordering::SeqCst);
        }
    }

    #[test]
    fn e1000e_nvm_checksum_phy_id_tx_and_rx_rings_work() {
        let bus = Arc::new(Bus::new());
        let root = PciRoot::new();
        let ram = VecRam::new(0x10_000);
        let irq = Arc::new(SpyIrq(AtomicBool::new(false)));
        let sent: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_cb = Arc::clone(&sent);

        let nic = E1000e::new_with_tx(
            bus,
            &root,
            DEFAULT_ADDRESS,
            ram.clone(),
            irq.clone(),
            None,
            DEFAULT_GUEST_MAC,
            Arc::new(move |f| sent_cb.lock().unwrap().push(f)),
        )
        .unwrap();

        // 1. Validate 64-word NVM checksum == 0xBABA via EERD.
        let mut sum = 0u16;
        for addr in 0u32..64 {
            nic.write_u32(REG_EERD, (addr << 2) | 1);
            let res = nic.read_u32(REG_EERD);
            assert_ne!(res & 0x2, 0, "EERD DONE must be set");
            sum = sum.wrapping_add((res >> 16) as u16);
        }
        assert_eq!(sum, 0xBABA);

        // 2. Validate BM82574 PHY ID and link status via MDIC.
        nic.write_u32(REG_MDIC, (2 << 26) | (1 << 21) | (2 << 16)); // read PHY_ID1
        assert_eq!(nic.read_u32(REG_MDIC) & 0xFFFF, 0x0141);
        nic.write_u32(REG_MDIC, (2 << 26) | (1 << 21) | (3 << 16)); // read PHY_ID2
        assert_eq!(nic.read_u32(REG_MDIC) & 0xFFFF, 0x0CB1);
        assert_ne!(nic.read_u32(REG_STATUS) & STATUS_LU, 0);

        // 3. Validate SWSM semaphore test-and-set semantics.
        assert_eq!(nic.read_u32(REG_SWSM) & 1, 0);
        assert_eq!(nic.read_u32(REG_SWSM) & 1, 1);
        nic.write_u32(REG_SWSM, 0);
        assert_eq!(nic.read_u32(REG_SWSM) & 1, 0);

        // 4. Enable interrupts and transmit a 60-byte frame via Legacy TX ring.
        nic.write_u32(REG_IMS, ICR_TXDW | ICR_RXT0);
        let pkt = vec![0xAAu8; 60];
        ram.write(0x2000, &pkt);
        let mut txd = [0u8; 16];
        txd[0..8].copy_from_slice(&0x2000u64.to_le_bytes());
        let hi: u64 = (60u64) | (u64::from(TXD_CMD_EOP) << 24);
        txd[8..16].copy_from_slice(&hi.to_le_bytes());
        ram.write(0x1000, &txd);

        nic.write_u32(REG_TDBAL, 0x1000);
        nic.write_u32(REG_TDLEN, 128);
        nic.write_u32(REG_TDH, 0);
        nic.write_u32(REG_TCTL, TCTL_EN);
        nic.write_u32(REG_TDT, 1);

        assert_eq!(sent.lock().unwrap().len(), 1);
        assert_eq!(sent.lock().unwrap()[0], pkt);
        assert!(irq.0.load(Ordering::SeqCst));
        assert_ne!(nic.read_u32(REG_ICR) & ICR_TXDW, 0);
        assert!(!irq.0.load(Ordering::SeqCst));

        // 5. Receive a frame into the RX ring and verify DD+EOP writeback.
        let mut rxd = [0u8; 16];
        rxd[0..8].copy_from_slice(&0x4000u64.to_le_bytes());
        ram.write(0x3000, &rxd);
        nic.write_u32(REG_RDBAL, 0x3000);
        nic.write_u32(REG_RDLEN, 128);
        nic.write_u32(REG_RDH, 0);
        nic.write_u32(REG_RDT, 2);
        nic.write_u32(REG_RCTL, RCTL_EN | RCTL_SECRC);

        let rx_frame = vec![0x55u8; 64];
        nic.receive_frame(rx_frame.clone());
        assert!(irq.0.load(Ordering::SeqCst));
        assert_eq!(nic.read_u32(REG_RDH), 1);

        let mut rxd_wb = [0u8; 16];
        ram.read(0x3000, &mut rxd_wb);
        assert_eq!(u16::from_le_bytes([rxd_wb[8], rxd_wb[9]]), 64);
        assert_eq!(rxd_wb[12], RXD_STAT_DD | RXD_STAT_EOP);
        let mut got = vec![0u8; 64];
        ram.read(0x4000, &mut got);
        assert_eq!(got, rx_frame);
    }
}
