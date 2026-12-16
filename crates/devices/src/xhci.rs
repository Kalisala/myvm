//! Minimal PCI xHCI 1.1 host controller (`1B36:000D`, class `0C:03:30`).
//!
//! Supports 4 root hub ports (ports 1-2 USB 2.0, ports 3-4 USB 3.0), up to 16
//! device slots, 32-byte contexts, Command/Transfer/Event rings with Link TRBs,
//! control transfers on EP0, and asynchronous interrupt-IN transfers for
//! [`usb::UsbDevice`] implementations such as [`usb::UsbTablet`].

use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Instant;

use usb::{ControlResult, EndpointType, SetupPacket, TransferInResult, TransferOutResult, UsbDevice, UsbSpeed};

use crate::irq::IrqLine;
use crate::pci::{
    BarKind, BarSpec, ConfigSpace, Header, MsiSink, PciAddress, PciDevice, PciError, PciInterrupt,
    PciRoot, Region, Type0Function,
};
use crate::{Bus, GuestRam, MmioDevice};

pub const VENDOR_ID: u16 = 0x1B36;
pub const DEVICE_ID: u16 = 0x000D;
pub const REVISION: u8 = 0x01;
/// Serial Bus Controller / USB / xHCI.
pub const CLASS_CODE: u32 = 0x0C_03_30;
pub const SUBSYSTEM_VENDOR_ID: u16 = 0x1AF4;
pub const SUBSYSTEM_ID: u16 = 0x1100;
/// Default PCI slot on bus 0 (`00:02.0`, INTA -> IOAPIC GSI 18).
pub const DEFAULT_ADDRESS: PciAddress = PciAddress { bus: 0, device: 2, function: 0 };

pub const BAR0_SIZE: u64 = 0x4000;
pub const MAX_SLOTS: usize = 16;
/// 8 root hub ports: ports 1..=4 are USB 2.0 (LS/FS/HS), ports 5..=8 are USB 3.0 (SS).
pub const MAX_PORTS: usize = 8;
const USB2_PORTS: usize = 4;

const CAP_LENGTH: u64 = 0x40;
const OP_BASE: u64 = CAP_LENGTH;
const PORT_BASE: u64 = OP_BASE + 0x400;
const RT_BASE: u64 = 0x1000;
#[cfg(test)]
const IR0_BASE: u64 = RT_BASE + 0x20;
const DB_BASE: u64 = 0x2000;

// USBCMD / USBSTS bits.
const USBCMD_RS: u32 = 1 << 0;
const USBCMD_HCRST: u32 = 1 << 1;
const USBCMD_INTE: u32 = 1 << 2;
const USBSTS_HCH: u32 = 1 << 0;
const USBSTS_EINT: u32 = 1 << 3;
const USBSTS_PCD: u32 = 1 << 4;

// PORTSC bits.
const PORTSC_CCS: u32 = 1 << 0;
const PORTSC_PED: u32 = 1 << 1;
const PORTSC_PR: u32 = 1 << 4;
const PORTSC_PLS_SHIFT: u32 = 5;
const PORTSC_PLS_MASK: u32 = 0xF << PORTSC_PLS_SHIFT;
const PORTSC_PP: u32 = 1 << 9;
const PORTSC_SPEED_SHIFT: u32 = 10;
const PORTSC_CSC: u32 = 1 << 17;
const PORTSC_PEC: u32 = 1 << 18;
const PORTSC_WRC: u32 = 1 << 19;
const PORTSC_OCC: u32 = 1 << 20;
const PORTSC_PRC: u32 = 1 << 21;
const PORTSC_PLC: u32 = 1 << 22;
const PORTSC_CEC: u32 = 1 << 23;
const PORTSC_WPR: u32 = 1 << 31;
const PORTSC_W1C_MASK: u32 =
    PORTSC_CSC | PORTSC_PEC | PORTSC_WRC | PORTSC_OCC | PORTSC_PRC | PORTSC_PLC | PORTSC_CEC;

const IMAN_IP: u32 = 1 << 0;
const IMAN_IE: u32 = 1 << 1;

// TRB types (xHCI 1.1 Table 6-91).
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_EVENT_DATA: u32 = 7;
const TRB_NOOP: u32 = 8;
const TRB_CMD_ENABLE_SLOT: u32 = 9;
const TRB_CMD_DISABLE_SLOT: u32 = 10;
const TRB_CMD_ADDRESS_DEVICE: u32 = 11;
const TRB_CMD_CONFIGURE_EP: u32 = 12;
const TRB_CMD_EVALUATE_CTX: u32 = 13;
const TRB_CMD_RESET_EP: u32 = 14;
const TRB_CMD_STOP_EP: u32 = 15;
const TRB_CMD_SET_TR_DEQUEUE: u32 = 16;
const TRB_CMD_RESET_DEVICE: u32 = 17;
const TRB_CMD_NOOP: u32 = 23;
const TRB_EVT_TRANSFER: u32 = 32;
const TRB_EVT_CMD_COMPLETION: u32 = 33;
const TRB_EVT_PORT_STATUS_CHANGE: u32 = 34;

// Completion codes (xHCI 1.1 Table 6-90).
const CC_SUCCESS: u32 = 1;
const CC_STALL_ERROR: u32 = 6;
const CC_NO_SLOTS_ERROR: u32 = 9;
const CC_SLOT_NOT_ENABLED: u32 = 11;
const CC_SHORT_PACKET: u32 = 13;
const CC_TRB_ERROR: u32 = 5;

const TRB_ISP: u32 = 1 << 2;
const TRB_CHAIN: u32 = 1 << 4;
const TRB_IOC: u32 = 1 << 5;
const TRB_IDT: u32 = 1 << 6;
const TRB_EVT_ED: u32 = 1 << 2;
const TRB_LINK_TC: u32 = 1 << 1;
const MAX_RING_STEPS: usize = 512;

#[derive(Clone, Copy, Debug, Default)]
struct Trb {
    param: u64,
    status: u32,
    control: u32,
}

impl Trb {
    fn from_bytes(b: [u8; 16]) -> Self {
        Self {
            param: u64::from_le_bytes(b[0..8].try_into().unwrap()),
            status: u32::from_le_bytes(b[8..12].try_into().unwrap()),
            control: u32::from_le_bytes(b[12..16].try_into().unwrap()),
        }
    }

    fn to_bytes(self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0..8].copy_from_slice(&self.param.to_le_bytes());
        b[8..12].copy_from_slice(&self.status.to_le_bytes());
        b[12..16].copy_from_slice(&self.control.to_le_bytes());
        b
    }

    fn cycle(self) -> bool {
        self.control & 1 != 0
    }

    fn trb_type(self) -> u32 {
        (self.control >> 10) & 0x3F
    }
}

#[derive(Clone, Copy, Default)]
struct RingCursor {
    dequeue: u64,
    cycle: bool,
}

#[derive(Default)]
struct ControlState {
    setup: Option<SetupPacket>,
    data_out: Vec<u8>,
    pending_result: Option<bool>,
}

struct EndpointState {
    enabled: bool,
    ep_type: EndpointType,
    ring: RingCursor,
    ctrl: ControlState,
}

impl Default for EndpointState {
    fn default() -> Self {
        Self {
            enabled: false,
            ep_type: EndpointType::Control,
            ring: RingCursor::default(),
            ctrl: ControlState::default(),
        }
    }
}

#[derive(Default)]
struct SlotState {
    enabled: bool,
    port_idx: Option<usize>, // 0-based root hub port
    output_ctx: u64,
    endpoints: [EndpointState; 32],
}

struct PortState {
    device: Option<Arc<dyn UsbDevice>>,
    portsc: u32,
}

impl Default for PortState {
    fn default() -> Self {
        Self {
            device: None,
            portsc: PORTSC_PP | (5 << PORTSC_PLS_SHIFT), // powered, RxDetect
        }
    }
}

struct Interrupter {
    iman: u32,
    imod: u32,
    erstsz: u32,
    erstba: u64,
    erdp: u64,
    /// Loaded ERST segments `(ring_base, ring_size)` (up to 16 segments per `ERSTMax = 4`).
    segments: Vec<(u64, u32)>,
    seg_idx: usize,
    ring_idx: u32,
    ring_cycle: bool,
}

impl Default for Interrupter {
    fn default() -> Self {
        Self {
            iman: 0,
            imod: 0,
            erstsz: 0,
            erstba: 0,
            erdp: 0,
            segments: Vec::new(),
            seg_idx: 0,
            ring_idx: 0,
            ring_cycle: true,
        }
    }
}

/// Diagnostic counters kept by the controller, shown by [`Xhci::diag_dump`]. Plain integers so
/// `State` stays small. They survive HCRST, so the history of a guest's stop/reset cycles is kept.
#[derive(Clone, Copy, Default)]
struct XhciDiag {
    events_written: u64,
    transfer_events: u64,
    cmd_stop_ep: u64,
    cmd_reset_ep: u64,
    cmd_set_tr_dequeue: u64,
    cmd_reset_device: u64,
    cmd_configure_ep: u64,
    cmd_disable_slot: u64,
    /// Last Set TR Dequeue Pointer command, as `(slot, dci, raw parameter)`.
    last_set_tr_dequeue: Option<(u8, u8, u64)>,
    /// Interrupts delivered: the IRQ level was asserted together with a newly pushed event.
    irq_triggers: u64,
    /// Dword writes to ERDP (low and high halves are counted separately).
    erdp_writes: u64,
    last_erdp_write: Option<Instant>,
    /// Events written since the guest last wrote ERDP. Reset by every ERDP write.
    events_since_erdp: u64,
    /// Endpoint doorbell rings (doorbell index other than 0).
    doorbells_ep: u64,
    /// `process_endpoint_ring` stopped because `UsbDevice::transfer_in` returned `Pending`.
    pending_breaks: u64,
    /// `process_endpoint_ring` stopped at a TRB whose cycle bit differs from the ring's. Normal
    /// whenever the guest has queued nothing new, so a rising count alone is not a fault.
    cycle_mismatch_breaks: u64,
    /// Heuristic overrun: an event is about to be written at the address ERDP points to, and events
    /// were written since the guest last moved ERDP. The ring is then full and an event the guest
    /// has not consumed gets overwritten.
    event_ring_overruns: u64,
}

struct State {
    usbcmd: u32,
    usbsts: u32,
    dnctrl: u32,
    crcr: u64,
    cmd_ring: RingCursor,
    dcbaap: u64,
    max_slots_en: usize,
    mfindex: u32,
    ir0: Interrupter,
    events_pushed: bool,
    ports: [PortState; MAX_PORTS],
    slots: Vec<SlotState>, // 1-based slot IDs (`0..=MAX_SLOTS`), heap-backed to keep stack small
    diag: XhciDiag,
}

impl State {
    fn new() -> Self {
        Self {
            usbcmd: 0,
            usbsts: USBSTS_HCH,
            dnctrl: 0,
            crcr: 0,
            cmd_ring: RingCursor::default(),
            dcbaap: 0,
            max_slots_en: 0,
            mfindex: 0,
            ir0: Interrupter::default(),
            events_pushed: false,
            ports: std::array::from_fn(|_| PortState::default()),
            slots: (0..=MAX_SLOTS).map(|_| SlotState::default()).collect(),
            diag: XhciDiag::default(),
        }
    }

    fn reset(&mut self) {
        self.usbcmd = 0;
        self.usbsts = USBSTS_HCH;
        self.dnctrl = 0;
        self.crcr = 0;
        self.cmd_ring = RingCursor::default();
        self.dcbaap = 0;
        self.max_slots_en = 0;
        self.mfindex = 0;
        self.ir0 = Interrupter::default();
        self.events_pushed = false;
        for slot in &mut self.slots {
            *slot = SlotState::default();
        }
        for (port_idx, port) in self.ports.iter_mut().enumerate() {
            if let Some(dev) = &port.device {
                dev.reset();
                port.portsc = portsc_connected(port_idx, dev.speed());
            } else {
                port.portsc = PORTSC_PP | (5 << PORTSC_PLS_SHIFT);
            }
        }
    }

    /// Bookkeeping for a guest write to ERDP: clears the overrun heuristic's "events since ERDP".
    fn note_erdp_write(&mut self) {
        self.diag.erdp_writes += 1;
        self.diag.last_erdp_write = Some(Instant::now());
        self.diag.events_since_erdp = 0;
    }

    fn irq_level(&self) -> bool {
        (self.usbcmd & USBCMD_INTE != 0) && (self.ir0.iman & IMAN_IE != 0) && (self.ir0.iman & IMAN_IP != 0)
    }

    fn reload_erst(&mut self, ram: &dyn GuestRam) {
        self.ir0.segments.clear();
        self.ir0.seg_idx = 0;
        self.ir0.ring_idx = 0;
        self.ir0.ring_cycle = true;
        if self.ir0.erstsz == 0 || self.ir0.erstba == 0 {
            return;
        }
        let base = self.ir0.erstba & !0x3F;
        let count = (self.ir0.erstsz as usize).min(16);
        let mut entry = [0u8; 16];
        for i in 0..count {
            if !ram.read(base + (i as u64) * 16, &mut entry) {
                break;
            }
            let seg_base = u64::from_le_bytes(entry[0..8].try_into().unwrap()) & !0x3F;
            let seg_size = u32::from_le_bytes(entry[8..12].try_into().unwrap()) & 0xFFFF;
            if seg_base != 0 && seg_size != 0 {
                self.ir0.segments.push((seg_base, seg_size));
            }
        }
    }

    fn push_event(&mut self, ram: &dyn GuestRam, trb: Trb) {
        let Some(&(seg_base, seg_size)) = self.ir0.segments.get(self.ir0.seg_idx) else {
            return;
        };
        let mut out = trb;
        if self.ir0.ring_cycle {
            out.control |= 1;
        } else {
            out.control &= !1;
        }
        let addr = seg_base + u64::from(self.ir0.ring_idx) * 16;
        let erdp_addr = self.ir0.erdp & !0xF;
        if erdp_addr != 0 && addr == erdp_addr && self.diag.events_since_erdp > 0 {
            self.diag.event_ring_overruns += 1;
        }
        let _ = ram.write(addr, &out.to_bytes());
        self.diag.events_written += 1;
        self.diag.events_since_erdp += 1;
        self.ir0.ring_idx += 1;
        if self.ir0.ring_idx >= seg_size {
            self.ir0.ring_idx = 0;
            self.ir0.seg_idx += 1;
            if self.ir0.seg_idx >= self.ir0.segments.len() {
                self.ir0.seg_idx = 0;
                self.ir0.ring_cycle = !self.ir0.ring_cycle;
            }
        }
        self.usbsts |= USBSTS_EINT;
        self.ir0.iman |= IMAN_IP;
        self.events_pushed = true;
    }

    fn push_cmd_completion(&mut self, ram: &dyn GuestRam, cmd_gpa: u64, cc: u32, slot_id: u8) {
        self.push_event(
            ram,
            Trb {
                param: cmd_gpa,
                status: cc << 24,
                control: (TRB_EVT_CMD_COMPLETION << 10) | (u32::from(slot_id) << 24),
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn push_transfer_event_raw(
        &mut self,
        ram: &dyn GuestRam,
        param: u64,
        cc: u32,
        len_or_residual: u32,
        slot_id: u8,
        dci: u8,
        event_data: bool,
    ) {
        self.diag.transfer_events += 1;
        self.push_event(
            ram,
            Trb {
                param,
                status: (cc << 24) | (len_or_residual & 0x00FF_FFFF),
                control: (TRB_EVT_TRANSFER << 10)
                    | if event_data { TRB_EVT_ED } else { 0 }
                    | (u32::from(dci) << 16)
                    | (u32::from(slot_id) << 24),
            },
        );
    }

    fn push_transfer_event(
        &mut self,
        ram: &dyn GuestRam,
        trb_gpa: u64,
        cc: u32,
        residual: u32,
        slot_id: u8,
        dci: u8,
    ) {
        self.push_transfer_event_raw(ram, trb_gpa, cc, residual, slot_id, dci, false);
    }

    fn push_port_change(&mut self, ram: &dyn GuestRam, port_1based: u8) {
        self.usbsts |= USBSTS_PCD;
        self.push_event(
            ram,
            Trb {
                param: u64::from(port_1based) << 24,
                status: CC_SUCCESS << 24,
                control: TRB_EVT_PORT_STATUS_CHANGE << 10,
            },
        );
    }

    fn process_command_ring(&mut self, ram: &dyn GuestRam) {
        if self.usbcmd & USBCMD_RS == 0 || self.cmd_ring.dequeue == 0 {
            return;
        }
        for _ in 0..MAX_RING_STEPS {
            let trb_gpa = self.cmd_ring.dequeue;
            let mut raw = [0u8; 16];
            if !ram.read(trb_gpa, &mut raw) {
                break;
            }
            let trb = Trb::from_bytes(raw);
            if trb.cycle() != self.cmd_ring.cycle {
                break;
            }
            if trb.trb_type() == TRB_LINK {
                self.cmd_ring.dequeue = trb.param & !0xF;
                if trb.control & TRB_LINK_TC != 0 {
                    self.cmd_ring.cycle = !self.cmd_ring.cycle;
                }
                continue;
            }
            self.cmd_ring.dequeue = self.cmd_ring.dequeue.wrapping_add(16);
            self.handle_command(ram, trb_gpa, trb);
        }
    }

    fn handle_command(&mut self, ram: &dyn GuestRam, trb_gpa: u64, trb: Trb) {
        let slot_id = ((trb.control >> 24) & 0xFF) as usize;
        match trb.trb_type() {
            TRB_CMD_NOOP => {
                self.push_cmd_completion(ram, trb_gpa, CC_SUCCESS, 0);
            }
            TRB_CMD_ENABLE_SLOT => {
                let limit = self.max_slots_en.min(MAX_SLOTS);
                if let Some(id) = (1..=limit).find(|&i| !self.slots[i].enabled) {
                    self.slots[id] = SlotState { enabled: true, ..SlotState::default() };
                    self.push_cmd_completion(ram, trb_gpa, CC_SUCCESS, id as u8);
                } else {
                    self.push_cmd_completion(ram, trb_gpa, CC_NO_SLOTS_ERROR, 0);
                }
            }
            TRB_CMD_DISABLE_SLOT => {
                self.diag.cmd_disable_slot += 1;
                if (1..=MAX_SLOTS).contains(&slot_id) && self.slots[slot_id].enabled {
                    self.slots[slot_id] = SlotState::default();
                    self.push_cmd_completion(ram, trb_gpa, CC_SUCCESS, slot_id as u8);
                } else {
                    self.push_cmd_completion(ram, trb_gpa, CC_SLOT_NOT_ENABLED, slot_id as u8);
                }
            }
            TRB_CMD_ADDRESS_DEVICE => {
                self.cmd_address_device(ram, trb_gpa, trb, slot_id);
            }
            TRB_CMD_CONFIGURE_EP => {
                self.diag.cmd_configure_ep += 1;
                self.cmd_configure_ep(ram, trb_gpa, trb, slot_id);
            }
            TRB_CMD_EVALUATE_CTX => {
                self.cmd_evaluate_ctx(ram, trb_gpa, trb, slot_id);
            }
            TRB_CMD_RESET_EP | TRB_CMD_STOP_EP => {
                if trb.trb_type() == TRB_CMD_STOP_EP {
                    self.diag.cmd_stop_ep += 1;
                } else {
                    self.diag.cmd_reset_ep += 1;
                }
                if (1..=MAX_SLOTS).contains(&slot_id) && self.slots[slot_id].enabled {
                    self.push_cmd_completion(ram, trb_gpa, CC_SUCCESS, slot_id as u8);
                } else {
                    self.push_cmd_completion(ram, trb_gpa, CC_SLOT_NOT_ENABLED, slot_id as u8);
                }
            }
            TRB_CMD_SET_TR_DEQUEUE => {
                let dci = ((trb.control >> 16) & 0x1F) as usize;
                self.diag.cmd_set_tr_dequeue += 1;
                self.diag.last_set_tr_dequeue = Some((slot_id as u8, dci as u8, trb.param));
                if (1..=MAX_SLOTS).contains(&slot_id) && self.slots[slot_id].enabled && (1..32).contains(&dci) {
                    self.slots[slot_id].endpoints[dci].ring = RingCursor {
                        dequeue: trb.param & !0xF,
                        cycle: trb.param & 1 != 0,
                    };
                    let output_ctx = self.slots[slot_id].output_ctx;
                    if output_ctx != 0 {
                        let ep_ctx_addr = output_ctx + (dci as u64) * 32;
                        let mut ep_ctx = [0u32; 8];
                        if read_ctx(ram, ep_ctx_addr, &mut ep_ctx) {
                            ep_ctx[2] = trb.param as u32;
                            ep_ctx[3] = (trb.param >> 32) as u32;
                            let _ = write_ctx(ram, ep_ctx_addr, &ep_ctx);
                        }
                    }
                    self.push_cmd_completion(ram, trb_gpa, CC_SUCCESS, slot_id as u8);
                } else {
                    self.push_cmd_completion(ram, trb_gpa, CC_SLOT_NOT_ENABLED, slot_id as u8);
                }
            }
            TRB_CMD_RESET_DEVICE => {
                self.diag.cmd_reset_device += 1;
                if (1..=MAX_SLOTS).contains(&slot_id) && self.slots[slot_id].enabled {
                    if let Some(p) = self.slots[slot_id].port_idx
                        && let Some(dev) = &self.ports[p].device
                    {
                        dev.reset();
                    }
                    self.push_cmd_completion(ram, trb_gpa, CC_SUCCESS, slot_id as u8);
                } else {
                    self.push_cmd_completion(ram, trb_gpa, CC_SLOT_NOT_ENABLED, slot_id as u8);
                }
            }
            other => {
                log::debug!("xhci: unsupported command TRB type {other}");
                self.push_cmd_completion(ram, trb_gpa, CC_TRB_ERROR, slot_id as u8);
            }
        }
    }

    fn cmd_address_device(&mut self, ram: &dyn GuestRam, trb_gpa: u64, trb: Trb, slot_id: usize) {
        if slot_id == 0 || slot_id > MAX_SLOTS || !self.slots[slot_id].enabled {
            self.push_cmd_completion(ram, trb_gpa, CC_SLOT_NOT_ENABLED, slot_id as u8);
            return;
        }
        let bsr = (trb.control >> 9) & 1 != 0;
        let input_ctx = trb.param & !0xF;
        let Some(output_ctx) = read_u64(ram, self.dcbaap + (slot_id as u64) * 8) else {
            self.push_cmd_completion(ram, trb_gpa, CC_TRB_ERROR, slot_id as u8);
            return;
        };

        // 32-byte contexts: Input Control at +0x00, Slot at +0x20, EP0 at +0x40.
        let mut slot_ctx = [0u32; 8];
        let mut ep0_ctx = [0u32; 8];
        if !read_ctx(ram, input_ctx + 32, &mut slot_ctx) || !read_ctx(ram, input_ctx + 64, &mut ep0_ctx) {
            self.push_cmd_completion(ram, trb_gpa, CC_TRB_ERROR, slot_id as u8);
            return;
        }

        let root_port_1based = ((slot_ctx[1] >> 16) & 0xFF) as usize;
        if root_port_1based == 0 || root_port_1based > MAX_PORTS {
            self.push_cmd_completion(ram, trb_gpa, CC_TRB_ERROR, slot_id as u8);
            return;
        }

        let tr_raw = u64::from(ep0_ctx[2]) | (u64::from(ep0_ctx[3]) << 32);
        let ring = RingCursor { dequeue: tr_raw & !0xF, cycle: tr_raw & 1 != 0 };

        // Output Slot Context: state = Default (1) if BSR else Addressed (2), address = slot_id.
        let state_val = if bsr { 1u32 } else { 2u32 };
        let dev_addr = if bsr { 0u32 } else { slot_id as u32 };
        slot_ctx[3] = (state_val << 27) | (dev_addr & 0xFF);
        // Output EP0 Context: EP State = Running (1).
        ep0_ctx[0] = (ep0_ctx[0] & !0x7) | 1;

        let _ = write_ctx(ram, output_ctx, &slot_ctx);
        let _ = write_ctx(ram, output_ctx + 32, &ep0_ctx);

        let slot = &mut self.slots[slot_id];
        slot.port_idx = Some(root_port_1based - 1);
        slot.output_ctx = output_ctx;
        slot.endpoints[1] = EndpointState {
            enabled: true,
            ep_type: EndpointType::Control,
            ring,
            ctrl: ControlState::default(),
        };

        self.push_cmd_completion(ram, trb_gpa, CC_SUCCESS, slot_id as u8);
    }

    fn cmd_configure_ep(&mut self, ram: &dyn GuestRam, trb_gpa: u64, trb: Trb, slot_id: usize) {
        if slot_id == 0 || slot_id > MAX_SLOTS || !self.slots[slot_id].enabled {
            self.push_cmd_completion(ram, trb_gpa, CC_SLOT_NOT_ENABLED, slot_id as u8);
            return;
        }
        let deconfigure = (trb.control >> 9) & 1 != 0;
        let output_ctx = self.slots[slot_id].output_ctx;
        if output_ctx == 0 {
            self.push_cmd_completion(ram, trb_gpa, CC_TRB_ERROR, slot_id as u8);
            return;
        }

        if deconfigure {
            for dci in 2..32 {
                self.slots[slot_id].endpoints[dci] = EndpointState::default();
            }
            let mut slot_ctx = [0u32; 8];
            if read_ctx(ram, output_ctx, &mut slot_ctx) {
                slot_ctx[3] = (slot_ctx[3] & !(0x1F << 27)) | (2 << 27); // Addressed
                let _ = write_ctx(ram, output_ctx, &slot_ctx);
            }
            self.push_cmd_completion(ram, trb_gpa, CC_SUCCESS, slot_id as u8);
            return;
        }

        let input_ctx = trb.param & !0xF;
        let mut icc = [0u32; 8];
        let mut in_slot = [0u32; 8];
        if !read_ctx(ram, input_ctx, &mut icc) || !read_ctx(ram, input_ctx + 32, &mut in_slot) {
            self.push_cmd_completion(ram, trb_gpa, CC_TRB_ERROR, slot_id as u8);
            return;
        }
        let drop_flags = icc[0];
        let add_flags = icc[1];

        let mut out_slot = [0u32; 8];
        let _ = read_ctx(ram, output_ctx, &mut out_slot);
        out_slot[0] = in_slot[0];
        out_slot[3] = (out_slot[3] & !(0x1F << 27)) | (3 << 27); // Configured
        let _ = write_ctx(ram, output_ctx, &out_slot);

        for dci in 2..32usize {
            if drop_flags & (1 << dci) != 0 {
                self.slots[slot_id].endpoints[dci] = EndpointState::default();
                let _ = write_ctx(ram, output_ctx + (dci as u64) * 32, &[0u32; 8]);
            }
            if add_flags & (1 << dci) != 0 {
                let mut ep_ctx = [0u32; 8];
                if read_ctx(ram, input_ctx + ((1 + dci) as u64) * 32, &mut ep_ctx) {
                    let tr_raw = u64::from(ep_ctx[2]) | (u64::from(ep_ctx[3]) << 32);
                    let ep_type = match (ep_ctx[1] >> 3) & 0x7 {
                        1 | 5 => EndpointType::Isoch,
                        2 | 6 => EndpointType::Bulk,
                        3 | 7 => EndpointType::Interrupt,
                        _ => EndpointType::Control,
                    };
                    self.slots[slot_id].endpoints[dci] = EndpointState {
                        enabled: true,
                        ep_type,
                        ring: RingCursor { dequeue: tr_raw & !0xF, cycle: tr_raw & 1 != 0 },
                        ctrl: ControlState::default(),
                    };
                    ep_ctx[0] = (ep_ctx[0] & !0x7) | 1; // Running
                    let _ = write_ctx(ram, output_ctx + (dci as u64) * 32, &ep_ctx);
                }
            }
        }
        self.push_cmd_completion(ram, trb_gpa, CC_SUCCESS, slot_id as u8);
    }

    fn cmd_evaluate_ctx(&mut self, ram: &dyn GuestRam, trb_gpa: u64, trb: Trb, slot_id: usize) {
        if slot_id == 0 || slot_id > MAX_SLOTS || !self.slots[slot_id].enabled {
            self.push_cmd_completion(ram, trb_gpa, CC_SLOT_NOT_ENABLED, slot_id as u8);
            return;
        }
        let input_ctx = trb.param & !0xF;
        let output_ctx = self.slots[slot_id].output_ctx;
        let mut icc = [0u32; 8];
        if read_ctx(ram, input_ctx, &mut icc) && output_ctx != 0 {
            let add_flags = icc[1];
            if add_flags & (1 << 1) != 0 {
                let mut in_ep0 = [0u32; 8];
                let mut out_ep0 = [0u32; 8];
                if read_ctx(ram, input_ctx + 64, &mut in_ep0) && read_ctx(ram, output_ctx + 32, &mut out_ep0) {
                    // Update Max Packet Size (bits 31:16 of dword 1).
                    out_ep0[1] = (out_ep0[1] & 0x0000_FFFF) | (in_ep0[1] & 0xFFFF_0000);
                    let _ = write_ctx(ram, output_ctx + 32, &out_ep0);
                }
            }
        }
        self.push_cmd_completion(ram, trb_gpa, CC_SUCCESS, slot_id as u8);
    }

    fn process_endpoint_ring(&mut self, ram: &dyn GuestRam, slot_id: usize, dci: usize) {
        if self.usbcmd & USBCMD_RS == 0 || slot_id == 0 || slot_id > MAX_SLOTS || dci == 0 || dci >= 32 {
            return;
        }
        if !self.slots[slot_id].enabled || !self.slots[slot_id].endpoints[dci].enabled {
            return;
        }
        let Some(port_idx) = self.slots[slot_id].port_idx else {
            return;
        };
        let Some(dev) = self.ports[port_idx].device.clone() else {
            return;
        };

        for _ in 0..MAX_RING_STEPS {
            let ring = self.slots[slot_id].endpoints[dci].ring;
            if ring.dequeue == 0 {
                break;
            }
            let trb_gpa = ring.dequeue;
            let mut raw = [0u8; 16];
            if !ram.read(trb_gpa, &mut raw) {
                break;
            }
            let trb = Trb::from_bytes(raw);
            if trb.cycle() != ring.cycle {
                self.diag.cycle_mismatch_breaks += 1;
                break;
            }
            match trb.trb_type() {
                TRB_LINK => {
                    let ep = &mut self.slots[slot_id].endpoints[dci];
                    ep.ring.dequeue = trb.param & !0xF;
                    if trb.control & TRB_LINK_TC != 0 {
                        ep.ring.cycle = !ep.ring.cycle;
                    }
                }
                TRB_NOOP => {
                    self.slots[slot_id].endpoints[dci].ring.dequeue = trb_gpa.wrapping_add(16);
                    if trb.control & TRB_IOC != 0 {
                        self.push_transfer_event(ram, trb_gpa, CC_SUCCESS, 0, slot_id as u8, dci as u8);
                    }
                }
                TRB_EVENT_DATA => {
                    self.slots[slot_id].endpoints[dci].ring.dequeue = trb_gpa.wrapping_add(16);
                    if trb.control & TRB_IOC != 0 {
                        self.push_transfer_event(ram, trb.param, CC_SUCCESS, 0, slot_id as u8, dci as u8);
                    }
                }
                TRB_SETUP if dci == 1 => {
                    let setup = SetupPacket::from_le_bytes(trb.param.to_le_bytes());
                    let ep = &mut self.slots[slot_id].endpoints[dci];
                    ep.ring.dequeue = trb_gpa.wrapping_add(16);
                    ep.ctrl = ControlState {
                        setup: Some(setup),
                        data_out: Vec::new(),
                        pending_result: None,
                    };
                    if trb.control & TRB_IOC != 0 {
                        self.push_transfer_event(ram, trb_gpa, CC_SUCCESS, 0, slot_id as u8, dci as u8);
                    }
                }
                TRB_DATA if dci == 1 => {
                    let len = (trb.status & 0x1_FFFF) as usize;
                    let dir_in = (trb.control >> 16) & 1 != 0;
                    let setup = self.slots[slot_id].endpoints[dci].ctrl.setup;
                    let Some(setup) = setup else {
                        self.slots[slot_id].endpoints[dci].ring.dequeue = trb_gpa.wrapping_add(16);
                        self.push_transfer_event(ram, trb_gpa, CC_TRB_ERROR, len as u32, slot_id as u8, dci as u8);
                        continue;
                    };
                    if dir_in {
                        match dev.control_transfer(setup, &[]) {
                            ControlResult::Pending => break,
                            ControlResult::Data(bytes) => {
                                self.slots[slot_id].endpoints[dci].ring.dequeue = trb_gpa.wrapping_add(16);
                                let n = bytes.len().min(len);
                                if n > 0 {
                                    let _ = ram.write(trb.param, &bytes[..n]);
                                }
                                let residual = (len - n) as u32;
                                let cc = if residual > 0 { CC_SHORT_PACKET } else { CC_SUCCESS };
                                self.slots[slot_id].endpoints[dci].ctrl.pending_result = Some(true);
                                if trb.control & TRB_IOC != 0 {
                                    self.push_transfer_event(ram, trb_gpa, cc, residual, slot_id as u8, dci as u8);
                                }
                            }
                            ControlResult::Ack => {
                                self.slots[slot_id].endpoints[dci].ring.dequeue = trb_gpa.wrapping_add(16);
                                self.slots[slot_id].endpoints[dci].ctrl.pending_result = Some(true);
                                if trb.control & TRB_IOC != 0 {
                                    self.push_transfer_event(ram, trb_gpa, CC_SUCCESS, len as u32, slot_id as u8, dci as u8);
                                }
                            }
                            ControlResult::Stall => {
                                self.slots[slot_id].endpoints[dci].ring.dequeue = trb_gpa.wrapping_add(16);
                                self.slots[slot_id].endpoints[dci].ctrl.pending_result = Some(false);
                                self.push_transfer_event(ram, trb_gpa, CC_STALL_ERROR, len as u32, slot_id as u8, dci as u8);
                            }
                        }
                    } else {
                        self.slots[slot_id].endpoints[dci].ring.dequeue = trb_gpa.wrapping_add(16);
                        let ep = &mut self.slots[slot_id].endpoints[dci];
                        let n = len.min(4096);
                        ep.ctrl.data_out.resize(n, 0);
                        if n > 0 {
                            if trb.control & TRB_IDT != 0 {
                                let imm = trb.param.to_le_bytes();
                                let cpy = n.min(8);
                                ep.ctrl.data_out[..cpy].copy_from_slice(&imm[..cpy]);
                            } else {
                                let _ = ram.read(trb.param, &mut ep.ctrl.data_out[..n]);
                            }
                        }
                        if trb.control & TRB_IOC != 0 {
                            self.push_transfer_event(ram, trb_gpa, CC_SUCCESS, 0, slot_id as u8, dci as u8);
                        }
                    }
                }
                TRB_STATUS if dci == 1 => {
                    let pending_res = self.slots[slot_id].endpoints[dci].ctrl.pending_result;
                    let ok = match pending_res {
                        Some(ok) => ok,
                        None => {
                            let Some(setup) = self.slots[slot_id].endpoints[dci].ctrl.setup else {
                                self.slots[slot_id].endpoints[dci].ring.dequeue = trb_gpa.wrapping_add(16);
                                self.slots[slot_id].endpoints[dci].ctrl = ControlState::default();
                                self.push_transfer_event(ram, trb_gpa, CC_STALL_ERROR, 0, slot_id as u8, dci as u8);
                                continue;
                            };
                            match dev.control_transfer(setup, &self.slots[slot_id].endpoints[dci].ctrl.data_out) {
                                ControlResult::Pending => break,
                                ControlResult::Stall => false,
                                ControlResult::Data(_) | ControlResult::Ack => true,
                            }
                        }
                    };
                    self.slots[slot_id].endpoints[dci].ctrl = ControlState::default();
                    self.slots[slot_id].endpoints[dci].ring.dequeue = trb_gpa.wrapping_add(16);
                    let cc = if ok { CC_SUCCESS } else { CC_STALL_ERROR };
                    if trb.control & TRB_IOC != 0 || !ok {
                        self.push_transfer_event(ram, trb_gpa, cc, 0, slot_id as u8, dci as u8);
                    }
                }
                TRB_NORMAL if dci >= 2 => {
                    let Some(td) = collect_td(ram, ring) else {
                        // Chained TD is still being populated by guest; wait for next doorbell.
                        break;
                    };
                    let ep_num = (dci >> 1) as u8;
                    let ep_type = self.slots[slot_id].endpoints[dci].ep_type;
                    let is_in = dci % 2 == 1;
                    if is_in {
                        let total_len: usize = td.segments.iter().map(|s| s.len).sum();
                        match dev.transfer_in(ep_num, ep_type, total_len) {
                            TransferInResult::Pending => {
                                self.diag.pending_breaks += 1;
                                break;
                            }
                            TransferInResult::Stall => {
                                self.slots[slot_id].endpoints[dci].ring = td.next_ring;
                                self.push_transfer_event(
                                    ram,
                                    td.last_normal_gpa,
                                    CC_STALL_ERROR,
                                    total_len as u32,
                                    slot_id as u8,
                                    dci as u8,
                                );
                            }
                            TransferInResult::Data(bytes) => {
                                self.slots[slot_id].endpoints[dci].ring = td.next_ring;
                                let mut offset = 0usize;
                                for seg in &td.segments {
                                    let avail = bytes.len().saturating_sub(offset);
                                    let n = avail.min(seg.len);
                                    if n > 0 {
                                        let _ = ram.write(seg.param, &bytes[offset..offset + n]);
                                        offset += n;
                                    }
                                }
                                let residual = total_len.saturating_sub(offset) as u32;
                                let cc = if residual > 0 { CC_SHORT_PACKET } else { CC_SUCCESS };
                                if td.any_ioc || (residual > 0 && td.any_isp) || residual > 0 {
                                    if let Some(ed_param) = td.event_data_param {
                                        self.push_transfer_event_raw(
                                            ram,
                                            ed_param,
                                            cc,
                                            offset as u32,
                                            slot_id as u8,
                                            dci as u8,
                                            true,
                                        );
                                    } else {
                                        self.push_transfer_event(
                                            ram,
                                            td.last_normal_gpa,
                                            cc,
                                            residual,
                                            slot_id as u8,
                                            dci as u8,
                                        );
                                    }
                                }
                            }
                        }
                    } else {
                        let total_len: usize = td.segments.iter().map(|s| s.len).sum();
                        let mut data = Vec::with_capacity(total_len);
                        for seg in &td.segments {
                            if seg.len == 0 {
                                continue;
                            }
                            if seg.idt {
                                let imm = seg.param.to_le_bytes();
                                data.extend_from_slice(&imm[..seg.len.min(8)]);
                            } else {
                                let start = data.len();
                                data.resize(start + seg.len, 0);
                                let _ = ram.read(seg.param, &mut data[start..]);
                            }
                        }
                        match dev.transfer_out(ep_num, ep_type, &data) {
                            TransferOutResult::Pending => break,
                            TransferOutResult::Stall => {
                                self.slots[slot_id].endpoints[dci].ring = td.next_ring;
                                self.push_transfer_event(
                                    ram,
                                    td.last_normal_gpa,
                                    CC_STALL_ERROR,
                                    total_len as u32,
                                    slot_id as u8,
                                    dci as u8,
                                );
                            }
                            TransferOutResult::Ack(consumed) => {
                                self.slots[slot_id].endpoints[dci].ring = td.next_ring;
                                let residual = total_len.saturating_sub(consumed) as u32;
                                if td.any_ioc {
                                    if let Some(ed_param) = td.event_data_param {
                                        self.push_transfer_event_raw(
                                            ram,
                                            ed_param,
                                            CC_SUCCESS,
                                            consumed as u32,
                                            slot_id as u8,
                                            dci as u8,
                                            true,
                                        );
                                    } else {
                                        self.push_transfer_event(
                                            ram,
                                            td.last_normal_gpa,
                                            CC_SUCCESS,
                                            residual,
                                            slot_id as u8,
                                            dci as u8,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                other => {
                    log::debug!("xhci: unsupported transfer TRB type {other} on slot {slot_id} dci {dci}");
                    self.slots[slot_id].endpoints[dci].ring.dequeue = trb_gpa.wrapping_add(16);
                    self.push_transfer_event(ram, trb_gpa, CC_TRB_ERROR, 0, slot_id as u8, dci as u8);
                }
            }
        }
    }

    fn read_u32(&mut self, offset: u64) -> u32 {
        match offset {
            // Capability registers (0x0000..0x0040).
            0x0000 => (0x0100 << 16) | (CAP_LENGTH as u32),
            0x0004 => ((MAX_PORTS as u32) << 24) | (1 << 8) | (MAX_SLOTS as u32),
            0x0008 => 4 << 4, // ERSTMax = 4 (16 segments), 0 scratchpad bufs
            0x000C => 0,
            0x0010 => (8 << 16) | 1, // xECP = 0x20 >> 2, AC64 = 1, CSZ = 0
            0x0014 => DB_BASE as u32,
            0x0018 => RT_BASE as u32,
            0x001C => 0,
            // Extended Cap 1: USB 2.0 Supported Protocol (ports 1..=4).
            0x0020 => 0x0200_0402,
            0x0024 => 0x2042_5355, // "USB "
            0x0028 => ((USB2_PORTS as u32) << 8) | 1,
            0x002C => 0,
            // Extended Cap 2: USB 3.0 Supported Protocol (ports 5..=8).
            0x0030 => 0x0300_0002,
            0x0034 => 0x2042_5355, // "USB "
            0x0038 => (((MAX_PORTS - USB2_PORTS) as u32) << 8) | ((USB2_PORTS + 1) as u32),
            0x003C => 0,
            // Operational registers (0x0040..).
            0x0040 => self.usbcmd,
            0x0044 => self.usbsts,
            0x0048 => 1, // PAGESIZE = 4 KiB
            0x0054 => self.dnctrl,
            0x0058 => (self.crcr as u32) & 0x3F, // CRR/RCS (pointer reads 0 per spec)
            0x005C => 0,
            0x0070 => self.dcbaap as u32,
            0x0074 => (self.dcbaap >> 32) as u32,
            0x0078 => self.max_slots_en as u32,
            // Root hub port registers (0x0440..0x0480).
            o if (PORT_BASE..PORT_BASE + (MAX_PORTS as u64) * 0x10).contains(&o) => {
                let port = ((o - PORT_BASE) / 0x10) as usize;
                let reg = (o - PORT_BASE) % 0x10;
                if reg == 0 { self.ports[port].portsc } else { 0 }
            }
            // Runtime registers (0x1000..).
            RT_BASE => {
                self.mfindex = self.mfindex.wrapping_add(1) & 0x3FFF;
                self.mfindex
            }
            0x1020 => self.ir0.iman,
            0x1024 => self.ir0.imod,
            0x1028 => self.ir0.erstsz,
            0x1030 => self.ir0.erstba as u32,
            0x1034 => (self.ir0.erstba >> 32) as u32,
            0x1038 => self.ir0.erdp as u32,
            0x103C => (self.ir0.erdp >> 32) as u32,
            _ => 0,
        }
    }

    fn write_u32(&mut self, ram: &dyn GuestRam, offset: u64, val: u32) {
        match offset {
            0x0040 => {
                if val & USBCMD_HCRST != 0 {
                    self.reset();
                    return;
                }
                self.usbcmd = val & !USBCMD_HCRST;
                if self.usbcmd & USBCMD_RS != 0 {
                    self.usbsts &= !USBSTS_HCH;
                } else {
                    self.usbsts |= USBSTS_HCH;
                }
            }
            0x0044 => {
                // W1C bits: EINT, PCD.
                self.usbsts &= !(val & (USBSTS_EINT | USBSTS_PCD));
            }
            0x0054 => self.dnctrl = val,
            0x0058 => {
                self.crcr = (self.crcr & 0xFFFF_FFFF_0000_0000) | u64::from(val);
                self.cmd_ring.dequeue = self.crcr & !0x3F;
                self.cmd_ring.cycle = self.crcr & 1 != 0;
            }
            0x005C => {
                self.crcr = (self.crcr & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32);
                self.cmd_ring.dequeue = self.crcr & !0x3F;
                self.cmd_ring.cycle = self.crcr & 1 != 0;
            }
            0x0070 => self.dcbaap = (self.dcbaap & 0xFFFF_FFFF_0000_0000) | u64::from(val & !0x3F),
            0x0074 => self.dcbaap = (self.dcbaap & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32),
            0x0078 => self.max_slots_en = (val & 0xFF) as usize,
            o if (PORT_BASE..PORT_BASE + (MAX_PORTS as u64) * 0x10).contains(&o) => {
                let port_idx = ((o - PORT_BASE) / 0x10) as usize;
                let reg = (o - PORT_BASE) % 0x10;
                if reg == 0 {
                    let port = &mut self.ports[port_idx];
                    // W1C status-change bits.
                    port.portsc &= !(val & PORTSC_W1C_MASK);
                    // Writing 1 to PED disables the port.
                    if val & PORTSC_PED != 0 {
                        port.portsc &= !PORTSC_PED;
                    }
                    // Writing 1 to PR (or WPR on USB 3.0) resets an attached device to Enabled / U0.
                    if (val & (PORTSC_PR | PORTSC_WPR)) != 0
                        && let Some(dev) = &port.device
                    {
                        dev.reset();
                        let spd = u32::from(dev.speed().xhci_port_speed_id());
                        let rc_bit = if val & PORTSC_WPR != 0 { PORTSC_WRC | PORTSC_PRC } else { PORTSC_PRC };
                        port.portsc = (port.portsc & !PORTSC_PLS_MASK)
                            | PORTSC_PP
                            | PORTSC_CCS
                            | PORTSC_PED
                            | rc_bit
                            | (spd << PORTSC_SPEED_SHIFT);
                        self.push_port_change(ram, (port_idx + 1) as u8);
                    }
                }
            }
            0x1020 => {
                // IMAN: IP (bit 0) is W1C, IE (bit 1) is RW.
                if val & IMAN_IP != 0 {
                    self.ir0.iman &= !IMAN_IP;
                }
                self.ir0.iman = (self.ir0.iman & !IMAN_IE) | (val & IMAN_IE);
            }
            0x1024 => self.ir0.imod = val,
            0x1028 => self.ir0.erstsz = val & 0xFFFF,
            0x1030 => {
                self.ir0.erstba = (self.ir0.erstba & 0xFFFF_FFFF_0000_0000) | u64::from(val & !0x3F);
                self.reload_erst(ram);
            }
            0x1034 => {
                self.ir0.erstba = (self.ir0.erstba & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32);
                self.reload_erst(ram);
            }
            0x1038 => {
                self.note_erdp_write();
                let ehb_clear = val & (1 << 3) != 0;
                let prev_ehb = self.ir0.erdp & (1 << 3);
                self.ir0.erdp = (self.ir0.erdp & 0xFFFF_FFFF_0000_0000)
                    | u64::from(val & !(1 << 3))
                    | if ehb_clear { 0 } else { prev_ehb };
            }
            0x103C => {
                self.note_erdp_write();
                self.ir0.erdp = (self.ir0.erdp & 0x0000_0000_FFFF_FFFF) | (u64::from(val) << 32);
            }
            o if (DB_BASE..DB_BASE + ((MAX_SLOTS + 1) as u64) * 4).contains(&o) => {
                let db = ((o - DB_BASE) / 4) as usize;
                if db == 0 {
                    self.process_command_ring(ram);
                } else {
                    self.diag.doorbells_ep += 1;
                    let dci = (val & 0xFF) as usize;
                    self.process_endpoint_ring(ram, db, dci);
                }
            }
            _ => {}
        }
    }
}

fn read_u64(ram: &dyn GuestRam, gpa: u64) -> Option<u64> {
    let mut b = [0u8; 8];
    ram.read(gpa, &mut b).then(|| u64::from_le_bytes(b))
}

fn read_ctx(ram: &dyn GuestRam, gpa: u64, out: &mut [u32; 8]) -> bool {
    let mut b = [0u8; 32];
    if !ram.read(gpa, &mut b) {
        return false;
    }
    for (slot, chunk) in out.iter_mut().zip(b.as_chunks::<4>().0) {
        *slot = u32::from_le_bytes(*chunk);
    }
    true
}

fn write_ctx(ram: &dyn GuestRam, gpa: u64, ctx: &[u32; 8]) -> bool {
    let mut b = [0u8; 32];
    for (chunk, &word) in b.as_chunks_mut::<4>().0.iter_mut().zip(ctx) {
        *chunk = word.to_le_bytes();
    }
    ram.write(gpa, &b)
}

struct XhciMmio {
    state: Mutex<State>,
    ram: Arc<dyn GuestRam>,
    irq: PciInterrupt,
}

impl XhciMmio {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update_irq(&self, st: &mut State) -> (bool, bool) {
        let pushed = std::mem::take(&mut st.events_pushed);
        let level = st.irq_level();
        // Per xHCI 1.1 §4.17.5: when MSI is enabled, asserting an interrupt
        // automatically clears IMAN.IP so subsequent events trigger new MSIs
        // even if the driver does not W1C IMAN.IP between completions.
        if level && self.irq.msi_enabled() {
            st.ir0.iman &= !IMAN_IP;
        }
        if level && pushed {
            st.diag.irq_triggers += 1;
        }
        (level, pushed)
    }

    fn deliver_irq(&self, level: bool, pushed: bool) {
        if level && pushed {
            self.irq.trigger();
        } else {
            self.irq.set_level(level);
        }
    }

    fn kick_port(&self, port_idx: usize) {
        let (level, pushed) = {
            let mut st = self.lock();
            let ram: &dyn GuestRam = &*self.ram;
            for slot_id in 1..=MAX_SLOTS {
                if st.slots[slot_id].enabled && st.slots[slot_id].port_idx == Some(port_idx) {
                    for dci in 1..32 {
                        if st.slots[slot_id].endpoints[dci].enabled {
                            st.process_endpoint_ring(ram, slot_id, dci);
                        }
                    }
                }
            }
            self.update_irq(&mut st)
        };
        self.deliver_irq(level, pushed);
    }
}

impl MmioDevice for XhciMmio {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut st = self.lock();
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
        let (level, pushed) = {
            let mut st = self.lock();
            let ram: &dyn GuestRam = &*self.ram;
            let mut pos = 0usize;
            while pos < data.len() {
                let cur = offset + pos as u64;
                let aligned = cur & !3;
                if cur.is_multiple_of(4) && pos + 4 <= data.len() {
                    let word = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
                    st.write_u32(ram, aligned, word);
                    pos += 4;
                } else {
                    let mut bytes = st.read_u32(aligned).to_le_bytes();
                    let byte_off = (cur & 3) as usize;
                    let take = (4 - byte_off).min(data.len() - pos);
                    bytes[byte_off..byte_off + take].copy_from_slice(&data[pos..pos + take]);
                    st.write_u32(ram, aligned, u32::from_le_bytes(bytes));
                    pos += take;
                }
            }
            self.update_irq(&mut st)
        };
        self.deliver_irq(level, pushed);
    }
}

/// PCI xHCI 1.1 controller.
pub struct Xhci {
    mmio: Arc<XhciMmio>,
}

impl Xhci {
    /// Create the xHCI controller and attach it to `root` at `addr` (typically
    /// [`DEFAULT_ADDRESS`] = `00:02.0`).
    pub fn new(
        bus: Arc<Bus>,
        root: &Arc<PciRoot>,
        addr: PciAddress,
        ram: Arc<dyn GuestRam>,
        irq: Arc<dyn IrqLine>,
        msi_sink: Option<MsiSink>,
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
                0,
                BarSpec { kind: BarKind::Mem64, size: BAR0_SIZE, prefetchable: false },
            )
            .expect("valid xHCI BAR0 spec");
        let msi_off = config.add_msi_capability().expect("MSI cap fits");

        let mmio = Arc::new(XhciMmio {
            state: Mutex::new(State::new()),
            ram,
            irq: PciInterrupt::new(irq, msi_sink),
        });
        let mut func = Type0Function::new(bus, config);
        func.bind_bar(0, Region::Mmio(Arc::clone(&mmio) as Arc<dyn MmioDevice>))
            .expect("bind xHCI BAR0");
        let func = Arc::new(func);
        mmio.irq.bind_msi(&func, msi_off);
        root.attach(addr, func as Arc<dyn PciDevice>)?;
        Ok(Arc::new(Self { mmio }))
    }

    /// Attach a [`UsbDevice`] to 1-based root hub port `port_1based` (`1..=8`).
    pub fn attach_device(&self, port_1based: u8, dev: Arc<dyn UsbDevice>) {
        assert!((1..=MAX_PORTS as u8).contains(&port_1based), "port {port_1based} out of range");
        let port_idx = (port_1based - 1) as usize;
        let weak: Weak<XhciMmio> = Arc::downgrade(&self.mmio);
        dev.set_notify(Arc::new(move || {
            if let Some(m) = weak.upgrade() {
                m.kick_port(port_idx);
            }
        }));

        let (level, pushed) = {
            let mut st = self.mmio.lock();
            let speed = dev.speed();
            st.ports[port_idx].device = Some(dev);
            st.ports[port_idx].portsc = portsc_connected(port_idx, speed);
            if st.usbcmd & USBCMD_RS != 0 {
                st.push_port_change(&*self.mmio.ram, port_1based);
            }
            self.mmio.update_irq(&mut st)
        };
        self.mmio.deliver_irq(level, pushed);
    }

    /// Attach `dev` to the first free root hub port matching its speed
    /// (ports `1..=4` for USB 2.0 Low/Full/High-Speed; ports `5..=8` for USB 3.0 SuperSpeed).
    /// Returns the 1-based port number if a free port was found.
    pub fn attach_auto(&self, dev: Arc<dyn UsbDevice>) -> Option<u8> {
        let range = if dev.speed() == UsbSpeed::Super {
            USB2_PORTS..MAX_PORTS
        } else {
            0..USB2_PORTS
        };
        let port_idx = {
            let st = self.mmio.lock();
            range.into_iter().find(|&i| st.ports[i].device.is_none())
        }?;
        let port_1based = (port_idx + 1) as u8;
        self.attach_device(port_1based, dev);
        Some(port_1based)
    }

    /// Hot-unplug the device on 1-based root hub port `port_1based` (`1..=8`).
    /// Returns `true` if a device was attached and has been detached.
    pub fn detach_device(&self, port_1based: u8) -> bool {
        if !(1..=MAX_PORTS as u8).contains(&port_1based) {
            return false;
        }
        let port_idx = (port_1based - 1) as usize;
        let (detached, level, pushed) = {
            let mut st = self.mmio.lock();
            if st.ports[port_idx].device.take().is_none() {
                return false;
            }
            st.ports[port_idx].portsc = PORTSC_PP | PORTSC_CSC | (5 << PORTSC_PLS_SHIFT);
            if st.usbcmd & USBCMD_RS != 0 {
                st.push_port_change(&*self.mmio.ram, port_1based);
            }
            let (l, p) = self.mmio.update_irq(&mut st);
            (true, l, p)
        };
        if detached {
            self.mmio.deliver_irq(level, pushed);
        }
        detached
    }

    /// Multi-line, human-readable snapshot for diagnosing a stalled guest: operational and interrupter
    /// registers, event-ring position, the diagnostic counters, and for every enabled endpoint with
    /// DCI >= 2 its device-side ring head (the next four TRBs from the dequeue pointer) plus the
    /// guest's output endpoint context (EP state and TR dequeue pointer read from guest RAM).
    ///
    /// The controller lock is held only while copying registers and ring cursors. Guest RAM is read
    /// after it is released.
    pub fn diag_dump(&self) -> String {
        use std::fmt::Write as _;

        struct Ep {
            slot: usize,
            port: Option<usize>,
            dci: usize,
            ring: RingCursor,
            output_ctx: u64,
        }

        let (regs, diag, msi, eps) = {
            let st = self.mmio.lock();
            let mut eps = Vec::new();
            for (slot_id, slot) in st.slots.iter().enumerate().skip(1) {
                if !slot.enabled {
                    continue;
                }
                for (dci, ep) in slot.endpoints.iter().enumerate().skip(2) {
                    if ep.enabled {
                        eps.push(Ep {
                            slot: slot_id,
                            port: slot.port_idx.map(|p| p + 1),
                            dci,
                            ring: ep.ring,
                            output_ctx: slot.output_ctx,
                        });
                    }
                }
            }
            let ir0 = &st.ir0;
            let enqueue = ir0
                .segments
                .get(ir0.seg_idx)
                .map(|&(base, _)| base + u64::from(ir0.ring_idx) * 16);
            let regs = (
                st.usbcmd,
                st.usbsts,
                ir0.iman,
                ir0.imod,
                ir0.erdp,
                (ir0.seg_idx, ir0.segments.len(), ir0.ring_idx, ir0.ring_cycle, enqueue),
            );
            (regs, st.diag, self.mmio.irq.msi_enabled(), eps)
        };
        let ram: &dyn GuestRam = &*self.mmio.ram;
        let (usbcmd, usbsts, iman, imod, erdp, (seg_idx, seg_count, ring_idx, ring_cycle, enqueue)) = regs;
        let bit = |v: u32, mask: u32| u8::from(v & mask != 0);
        let since = |t: Option<Instant>| {
            t.map_or_else(|| "never".to_owned(), |t| format!("{:.1}s ago", t.elapsed().as_secs_f64()))
        };

        let mut out = String::new();
        let _ = writeln!(
            out,
            "xhci: USBCMD={usbcmd:#010x} RS={} INTE={} HCRST={}",
            bit(usbcmd, USBCMD_RS),
            bit(usbcmd, USBCMD_INTE),
            bit(usbcmd, USBCMD_HCRST),
        );
        let _ = writeln!(
            out,
            "  USBSTS={usbsts:#010x} HCH={} EINT={} PCD={}",
            bit(usbsts, USBSTS_HCH),
            bit(usbsts, USBSTS_EINT),
            bit(usbsts, USBSTS_PCD),
        );
        let _ = writeln!(
            out,
            "  IMAN={iman:#010x} IP={} IE={}  IMOD={imod:#010x}",
            bit(iman, IMAN_IP),
            bit(iman, IMAN_IE),
        );
        let _ = writeln!(out, "  MSI enabled={msi} irq triggers={}", diag.irq_triggers);
        let _ = writeln!(
            out,
            "  ERDP={erdp:#018x} EHB={} erdp writes={} last={}",
            (erdp >> 3) & 1,
            diag.erdp_writes,
            since(diag.last_erdp_write),
        );
        let enqueue_txt = enqueue.map_or_else(|| "none".to_owned(), |a| format!("{a:#x}"));
        let _ = writeln!(
            out,
            "  event ring: seg {seg_idx}/{seg_count} ring_idx={ring_idx} cycle={} enqueue={enqueue_txt}",
            u8::from(ring_cycle),
        );
        let _ = writeln!(
            out,
            "  events written={} since erdp={} overruns={} transfer events={}",
            diag.events_written, diag.events_since_erdp, diag.event_ring_overruns, diag.transfer_events,
        );
        let _ = writeln!(
            out,
            "  commands: stop_ep={} reset_ep={} set_tr_dequeue={} reset_device={} configure_ep={} disable_slot={}",
            diag.cmd_stop_ep,
            diag.cmd_reset_ep,
            diag.cmd_set_tr_dequeue,
            diag.cmd_reset_device,
            diag.cmd_configure_ep,
            diag.cmd_disable_slot,
        );
        let last_stde = diag.last_set_tr_dequeue.map_or_else(
            || "none".to_owned(),
            |(slot, dci, param)| format!("slot {slot} dci {dci} param={param:#x}"),
        );
        let _ = writeln!(out, "  last set TR dequeue: {last_stde}");
        let _ = writeln!(
            out,
            "  endpoint doorbells={} pending breaks={} cycle-mismatch breaks={}",
            diag.doorbells_ep, diag.pending_breaks, diag.cycle_mismatch_breaks,
        );

        if eps.is_empty() {
            let _ = writeln!(out, "  no enabled endpoints with dci >= 2");
        }
        for ep in &eps {
            let port_txt = ep.port.map_or_else(|| "-".to_owned(), |p| p.to_string());
            let _ = writeln!(
                out,
                "  slot {} port {port_txt}: dci {} device ring dequeue={:#x} cycle={}",
                ep.slot,
                ep.dci,
                ep.ring.dequeue,
                u8::from(ep.ring.cycle),
            );
            let mut ctx = [0u32; 8];
            if ep.output_ctx != 0 && read_ctx(ram, ep.output_ctx + (ep.dci as u64) * 32, &mut ctx) {
                let tr_deq = u64::from(ctx[2]) | (u64::from(ctx[3]) << 32);
                let _ = writeln!(
                    out,
                    "    output ctx: dword0={:#010x} ep_state={} ({}) tr_dequeue={:#x} dcs={}",
                    ctx[0],
                    ctx[0] & 0x7,
                    ep_state_name(ctx[0] & 0x7),
                    tr_deq & !0xF,
                    tr_deq & 1,
                );
            } else {
                let _ = writeln!(out, "    output ctx: unreadable (output_ctx={:#x})", ep.output_ctx);
            }
            if ep.ring.dequeue == 0 {
                let _ = writeln!(out, "    (no ring)");
                continue;
            }
            for i in 0..4u64 {
                let addr = ep.ring.dequeue.wrapping_add(i * 16);
                let mut raw = [0u8; 16];
                if !ram.read(addr, &mut raw) {
                    let _ = writeln!(out, "    [{i}] {addr:#x} unreadable");
                    continue;
                }
                let trb = Trb::from_bytes(raw);
                let _ = writeln!(
                    out,
                    "    [{i}] {addr:#x} type={}({}) cycle={} ioc={} param={:#x}",
                    trb.trb_type(),
                    trb_type_name(trb.trb_type()),
                    u8::from(trb.cycle()),
                    u8::from(trb.control & TRB_IOC != 0),
                    trb.param,
                );
            }
        }
        out
    }
}

fn trb_type_name(trb_type: u32) -> &'static str {
    match trb_type {
        TRB_NORMAL => "Normal",
        TRB_SETUP => "Setup",
        TRB_DATA => "Data",
        TRB_STATUS => "Status",
        TRB_LINK => "Link",
        TRB_EVENT_DATA => "EventData",
        TRB_NOOP => "Noop",
        _ => "other",
    }
}

fn ep_state_name(state: u32) -> &'static str {
    match state {
        0 => "disabled",
        1 => "running",
        2 => "halted",
        3 => "stopped",
        4 => "error",
        _ => "reserved",
    }
}

fn portsc_connected(port_idx: usize, speed: UsbSpeed) -> u32 {
    let spd = u32::from(speed.xhci_port_speed_id());
    if port_idx >= USB2_PORTS && speed == UsbSpeed::Super {
        // USB 3.0 SuperSpeed ports transition straight to Enabled / U0 on connect.
        PORTSC_PP | PORTSC_CCS | PORTSC_PED | PORTSC_CSC | (spd << PORTSC_SPEED_SHIFT)
    } else {
        PORTSC_PP | PORTSC_CCS | PORTSC_CSC | (7 << PORTSC_PLS_SHIFT) | (spd << PORTSC_SPEED_SHIFT)
    }
}

struct TdSegment {
    param: u64,
    len: usize,
    idt: bool,
}

struct CollectedTd {
    segments: Vec<TdSegment>,
    last_normal_gpa: u64,
    event_data_param: Option<u64>,
    any_ioc: bool,
    any_isp: bool,
    next_ring: RingCursor,
}

/// Gather a (possibly chained) Normal TRB Transfer Descriptor starting at `start`,
/// following Link TRBs and consuming an optional trailing Event Data TRB.
/// Returns `None` if a chained TD's cycle bits have not finished being written yet.
fn collect_td(ram: &dyn GuestRam, start: RingCursor) -> Option<CollectedTd> {
    let mut cur = start;
    let mut segments = Vec::new();
    let mut last_normal_gpa = start.dequeue;
    let mut event_data_param = None;
    let mut any_ioc = false;
    let mut any_isp = false;

    for _ in 0..MAX_RING_STEPS {
        if cur.dequeue == 0 {
            return None;
        }
        let mut raw = [0u8; 16];
        if !ram.read(cur.dequeue, &mut raw) {
            return None;
        }
        let trb = Trb::from_bytes(raw);
        if trb.cycle() != cur.cycle {
            return None;
        }
        let trb_gpa = cur.dequeue;
        match trb.trb_type() {
            TRB_LINK => {
                cur.dequeue = trb.param & !0xF;
                if trb.control & TRB_LINK_TC != 0 {
                    cur.cycle = !cur.cycle;
                }
            }
            TRB_NORMAL => {
                cur.dequeue = trb_gpa.wrapping_add(16);
                last_normal_gpa = trb_gpa;
                if trb.control & TRB_IOC != 0 {
                    any_ioc = true;
                }
                if trb.control & TRB_ISP != 0 {
                    any_isp = true;
                }
                segments.push(TdSegment {
                    param: trb.param,
                    len: (trb.status & 0x1_FFFF) as usize,
                    idt: (trb.control & TRB_IDT) != 0,
                });
                if trb.control & TRB_CHAIN == 0 {
                    return Some(CollectedTd {
                        segments,
                        last_normal_gpa,
                        event_data_param,
                        any_ioc,
                        any_isp,
                        next_ring: cur,
                    });
                }
            }
            TRB_EVENT_DATA => {
                cur.dequeue = trb_gpa.wrapping_add(16);
                if trb.control & TRB_IOC != 0 {
                    any_ioc = true;
                }
                event_data_param = Some(trb.param);
                if trb.control & TRB_CHAIN == 0 {
                    return Some(CollectedTd {
                        segments,
                        last_normal_gpa,
                        event_data_param,
                        any_ioc,
                        any_isp,
                        next_ring: cur,
                    });
                }
            }
            _ => {
                // Unexpected TRB inside a chain; end TD here so we don't drop it.
                return (!segments.is_empty()).then_some(CollectedTd {
                    segments,
                    last_normal_gpa,
                    event_data_param,
                    any_ioc,
                    any_isp,
                    next_ring: cur,
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use usb::{HID_REPORT_DESCRIPTOR, UsbTablet};

    use super::*;
    use crate::pci::COMMAND_MEMORY;
    use hv::IoHandler;

    struct VecRam(Mutex<Vec<u8>>);
    impl VecRam {
        fn new(size: usize) -> Arc<Self> {
            Arc::new(Self(Mutex::new(vec![0u8; size])))
        }
        fn write_bytes(&self, gpa: u64, data: &[u8]) {
            let mut m = self.0.lock().unwrap();
            m[gpa as usize..gpa as usize + data.len()].copy_from_slice(data);
        }
        fn read_bytes(&self, gpa: u64, len: usize) -> Vec<u8> {
            let m = self.0.lock().unwrap();
            m[gpa as usize..gpa as usize + len].to_vec()
        }
        fn write_trb(&self, gpa: u64, trb: Trb) {
            self.write_bytes(gpa, &trb.to_bytes());
        }
        fn read_trb(&self, gpa: u64) -> Trb {
            let b = self.read_bytes(gpa, 16);
            Trb::from_bytes(b.try_into().unwrap())
        }
    }
    impl GuestRam for VecRam {
        fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
            let m = self.0.lock().unwrap();
            let Some(src) = m.get(gpa as usize..).and_then(|s| s.get(..buf.len())) else {
                return false;
            };
            buf.copy_from_slice(src);
            true
        }
        fn write(&self, gpa: u64, buf: &[u8]) -> bool {
            let mut m = self.0.lock().unwrap();
            let Some(dst) = m.get_mut(gpa as usize..).and_then(|s| s.get_mut(..buf.len())) else {
                return false;
            };
            dst.copy_from_slice(buf);
            true
        }
    }

    struct LevelIrq(AtomicBool);
    impl LevelIrq {
        fn new() -> Arc<Self> {
            Arc::new(Self(AtomicBool::new(false)))
        }
        fn asserted(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }
    impl IrqLine for LevelIrq {
        fn set_level(&self, asserted: bool) {
            self.0.store(asserted, Ordering::SeqCst);
        }
    }

    fn rd32(bus: &Bus, addr: u64) -> u32 {
        let mut b = [0u8; 4];
        bus.mmio_read(addr, &mut b);
        u32::from_le_bytes(b)
    }
    fn wr32(bus: &Bus, addr: u64, v: u32) {
        bus.mmio_write(addr, &v.to_le_bytes());
    }
    fn wr64(bus: &Bus, addr: u64, v: u64) {
        wr32(bus, addr, v as u32);
        wr32(bus, addr + 4, (v >> 32) as u32);
    }

    #[test]
    fn xhci_enumerates_usb_tablet_and_delivers_async_interrupt_in_report() {
        let bus = Arc::new(Bus::new());
        let root = PciRoot::new();
        root.map_config_ports(&bus).unwrap();
        let ram = VecRam::new(0x4_0000);
        let irq = LevelIrq::new();

        let xhci = Xhci::new(
            Arc::clone(&bus),
            &root,
            DEFAULT_ADDRESS,
            Arc::clone(&ram) as Arc<dyn GuestRam>,
            Arc::clone(&irq) as Arc<dyn IrqLine>,
            None,
        )
        .unwrap();
        let tablet = UsbTablet::new();
        xhci.attach_device(1, Arc::clone(&tablet) as Arc<dyn UsbDevice>);

        // Map xHCI BAR0 at 0x8200_0000 via PCI config mechanism #1.
        let base = 0x8200_0000u64;
        let cfg = |reg: u16| 0x8000_0000u32 | (2 << 11) | u32::from(reg & 0xFC);
        bus.pio_write(0xCF8, &cfg(0x10).to_le_bytes());
        bus.pio_write(0xCFC, &(base as u32).to_le_bytes());
        bus.pio_write(0xCF8, &cfg(0x14).to_le_bytes());
        bus.pio_write(0xCFC, &0u32.to_le_bytes());
        bus.pio_write(0xCF8, &cfg(0x04).to_le_bytes());
        bus.pio_write(0xCFC, &u32::from(COMMAND_MEMORY).to_le_bytes());

        // 1. Reset controller and configure ERST, DCBAAP, CRCR, CONFIG, IMAN, RS|INTE.
        wr32(&bus, base + OP_BASE, USBCMD_HCRST);
        assert_eq!(rd32(&bus, base + OP_BASE) & USBCMD_HCRST, 0);

        let dcbaa = 0x1000u64;
        let cmd_ring = 0x2000u64;
        let erst = 0x3000u64;
        let evt_ring = 0x4000u64;
        let out_ctx = 0x5000u64;
        let in_ctx = 0x6000u64;
        let ep0_ring = 0x7000u64;
        let ep1_ring = 0x8000u64;
        let dma_buf = 0x9000u64;

        // ERST entry 0: base = evt_ring, size = 32 TRBs.
        ram.write_bytes(erst, &evt_ring.to_le_bytes());
        ram.write_bytes(erst + 8, &32u32.to_le_bytes());
        wr32(&bus, base + IR0_BASE + 0x08, 1); // ERSTSZ = 1
        wr64(&bus, base + IR0_BASE + 0x18, evt_ring); // ERDP
        wr64(&bus, base + IR0_BASE + 0x10, erst); // ERSTBA
        wr32(&bus, base + IR0_BASE, IMAN_IE); // enable interrupter 0

        wr32(&bus, base + OP_BASE + 0x38, MAX_SLOTS as u32); // CONFIG
        wr64(&bus, base + OP_BASE + 0x30, dcbaa);
        wr64(&bus, base + OP_BASE + 0x18, cmd_ring | 1); // CRCR with RCS=1
        wr32(&bus, base + OP_BASE, USBCMD_RS | USBCMD_INTE);

        // 2. Port 1 must show connected Full-Speed device; issue Port Reset.
        let psc = rd32(&bus, base + PORT_BASE);
        assert_ne!(psc & PORTSC_CCS, 0);
        wr32(&bus, base + PORT_BASE, PORTSC_PP | PORTSC_PR);
        assert_ne!(rd32(&bus, base + PORT_BASE) & PORTSC_PED, 0);
        assert!(irq.asserted(), "port status change event raises IRQ");
        // Clear IMAN.IP -> IRQ deasserts.
        wr32(&bus, base + IR0_BASE, IMAN_IE | IMAN_IP);
        assert!(!irq.asserted());
        let evt0 = ram.read_trb(evt_ring);
        assert_eq!(evt0.trb_type(), TRB_EVT_PORT_STATUS_CHANGE);

        // 3. Enable Slot command.
        ram.write_trb(cmd_ring, Trb { param: 0, status: 0, control: (TRB_CMD_ENABLE_SLOT << 10) | 1 });
        wr32(&bus, base + DB_BASE, 0);
        let evt1 = ram.read_trb(evt_ring + 16);
        assert_eq!(evt1.trb_type(), TRB_EVT_CMD_COMPLETION);
        assert_eq!(evt1.status >> 24, CC_SUCCESS);
        let slot_id = (evt1.control >> 24) & 0xFF;
        assert_eq!(slot_id, 1);

        // 4. Address Device (slot 1, port 1, EP0 ring at ep0_ring).
        ram.write_bytes(dcbaa + 8, &out_ctx.to_le_bytes());
        let mut slot_ctx = [0u32; 8];
        slot_ctx[0] = 1 << 27; // Context Entries = 1
        slot_ctx[1] = 1 << 16; // Root Hub Port = 1
        let mut ep0_ctx = [0u32; 8];
        ep0_ctx[1] = (64 << 16) | (4 << 3); // MaxPacketSize=64, Control EP
        ep0_ctx[2] = (ep0_ring as u32) | 1; // DCS=1
        write_ctx(&*ram, in_ctx + 32, &slot_ctx);
        write_ctx(&*ram, in_ctx + 64, &ep0_ctx);
        ram.write_trb(
            cmd_ring + 16,
            Trb { param: in_ctx, status: 0, control: (TRB_CMD_ADDRESS_DEVICE << 10) | (1 << 24) | 1 },
        );
        wr32(&bus, base + DB_BASE, 0);
        let evt2 = ram.read_trb(evt_ring + 32);
        assert_eq!(evt2.status >> 24, CC_SUCCESS);

        // 5. EP0 control transfer: GET_DESCRIPTOR (HID Report Descriptor) + SET_CONFIGURATION(1).
        let get_hid = u64::from_le_bytes([0x81, 0x06, 0x00, 0x22, 0x00, 0x00, 0x80, 0x00]);
        ram.write_trb(ep0_ring, Trb { param: get_hid, status: 8, control: (TRB_SETUP << 10) | (1 << 6) | 1 });
        ram.write_trb(
            ep0_ring + 16,
            Trb { param: dma_buf, status: 128, control: (TRB_DATA << 10) | (1 << 16) | TRB_IOC | 1 },
        );
        ram.write_trb(
            ep0_ring + 32,
            Trb { param: 0, status: 0, control: (TRB_STATUS << 10) | TRB_IOC | 1 },
        );
        wr32(&bus, base + DB_BASE + 4, 1); // Slot 1, DCI 1 (EP0)
        assert_eq!(&ram.read_bytes(dma_buf, HID_REPORT_DESCRIPTOR.len()), HID_REPORT_DESCRIPTOR);

        let set_cfg = u64::from_le_bytes([0x00, 0x09, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00]);
        ram.write_trb(ep0_ring + 48, Trb { param: set_cfg, status: 8, control: (TRB_SETUP << 10) | (1 << 6) | 1 });
        ram.write_trb(
            ep0_ring + 64,
            Trb { param: 0, status: 0, control: (TRB_STATUS << 10) | (1 << 16) | TRB_IOC | 1 },
        );
        wr32(&bus, base + DB_BASE + 4, 1);
        assert!(tablet.is_configured());

        // 6. Configure Endpoint: add EP1 IN (DCI = 3, ring = ep1_ring).
        let mut icc = [0u32; 8];
        icc[1] = (1 << 0) | (1 << 3); // add Slot + DCI 3
        slot_ctx[0] = 3 << 27; // Context Entries = 3
        let mut ep1_ctx = [0u32; 8];
        ep1_ctx[1] = (8 << 16) | (7 << 3); // MaxPacketSize=8, Interrupt IN
        ep1_ctx[2] = (ep1_ring as u32) | 1;
        write_ctx(&*ram, in_ctx, &icc);
        write_ctx(&*ram, in_ctx + 32, &slot_ctx);
        write_ctx(&*ram, in_ctx + 4 * 32, &ep1_ctx);
        ram.write_trb(
            cmd_ring + 32,
            Trb { param: in_ctx, status: 0, control: (TRB_CMD_CONFIGURE_EP << 10) | (1 << 24) | 1 },
        );
        wr32(&bus, base + DB_BASE, 0);
        let evt_cfg = ram.read_trb(evt_ring + 6 * 16);
        assert_eq!(evt_cfg.trb_type(), TRB_EVT_CMD_COMPLETION);
        assert_eq!(evt_cfg.status >> 24, CC_SUCCESS);

        // 7. Queue Normal TRB on EP1 IN (DCI 3) before any mouse event -> parked.
        wr32(&bus, base + IR0_BASE, IMAN_IE | IMAN_IP);
        assert!(!irq.asserted());
        let report_buf = 0xA000u64;
        ram.write_trb(ep1_ring, Trb { param: report_buf, status: 8, control: (TRB_NORMAL << 10) | TRB_IOC | 1 });
        wr32(&bus, base + DB_BASE + 4, 3); // Slot 1, DCI 3
        assert!(!irq.asserted(), "no report yet, TRB stays parked");

        // 8. Inject absolute tablet event -> asynchronously completes Normal TRB & asserts IRQ!
        tablet.inject_abs(16384, 8192, 0b001, 1);
        assert!(irq.asserted(), "tablet notify must complete Transfer Event and assert IRQ");
        let report = ram.read_bytes(report_buf, 6);
        assert_eq!(report, [0b001, 0x00, 0x40, 0x00, 0x20, 1]);
        let evt_xfer = ram.read_trb(evt_ring + 7 * 16);
        assert_eq!(evt_xfer.trb_type(), TRB_EVT_TRANSFER);
        assert_eq!(evt_xfer.status >> 24, CC_SHORT_PACKET, "6 bytes into 8-byte buffer");
        assert_eq!(evt_xfer.status & 0x00FF_FFFF, 2, "2 bytes residual");
        assert_eq!((evt_xfer.control >> 16) & 0x1F, 3, "DCI 3");

        // Acknowledge IMAN.IP -> IRQ deasserts.
        wr32(&bus, base + IR0_BASE, IMAN_IE | IMAN_IP);
        assert!(!irq.asserted());

        // Diagnostics: the configured interrupt endpoint appears with its guest output context.
        let dump = xhci.diag_dump();
        assert!(dump.contains("slot 1 port 1: dci 3 device ring dequeue="), "{dump}");
        assert!(dump.contains("output ctx: dword0=0x00000001 ep_state=1 (running)"), "{dump}");
        assert!(dump.contains("commands: stop_ep=0"), "{dump}");
        println!("{dump}");
    }

    #[test]
    fn xhci_msi_fires_consecutive_completions_and_auto_clears_iman_ip() {
        let bus = Arc::new(Bus::new());
        let root = PciRoot::new();
        root.map_config_ports(&bus).unwrap();
        let ram = VecRam::new(0x1_0000);
        let irq = LevelIrq::new();
        let msis = Arc::new(Mutex::new(Vec::<hv::InterruptRequest>::new()));
        let msis_cb = Arc::clone(&msis);

        let _xhci = Xhci::new(
            Arc::clone(&bus),
            &root,
            DEFAULT_ADDRESS,
            Arc::clone(&ram) as Arc<dyn GuestRam>,
            Arc::clone(&irq) as Arc<dyn IrqLine>,
            Some(Arc::new(move |req| msis_cb.lock().unwrap().push(*req))),
        )
        .unwrap();

        let base = 0x8200_0000u64;
        let cfg_addr = |reg: u16| 0x8000_0000u32 | (2 << 11) | u32::from(reg & 0xFC);
        let cfg_write = |reg: u16, val: u32| {
            bus.pio_write(0xCF8, &cfg_addr(reg).to_le_bytes());
            bus.pio_write(0xCFC, &val.to_le_bytes());
        };
        let cfg_read = |reg: u16| -> u32 {
            bus.pio_write(0xCF8, &cfg_addr(reg).to_le_bytes());
            let mut b = [0u8; 4];
            bus.pio_read(0xCFC, &mut b);
            u32::from_le_bytes(b)
        };

        // Map BAR0 and locate/enable 64-bit MSI capability (vector 0x41 on CPU 0).
        cfg_write(0x10, base as u32);
        cfg_write(0x14, 0);
        cfg_write(0x04, u32::from(COMMAND_MEMORY));
        let msi_off = (cfg_read(0x34) & 0xFF) as u16;
        assert_eq!(cfg_read(msi_off) & 0xFF, 0x05, "MSI capability ID");
        cfg_write(msi_off + 4, 0xFEE0_0000);
        cfg_write(msi_off + 8, 0);
        cfg_write(msi_off + 12, 0x0041);
        cfg_write(msi_off, cfg_read(msi_off) | (1 << 16)); // MSI Enable

        // Set up Event Ring + Command Ring and start controller with interrupts enabled.
        let erst = 0x1000u64;
        let evt_ring = 0x2000u64;
        let cmd_ring = 0x3000u64;
        ram.write_bytes(erst, &evt_ring.to_le_bytes());
        ram.write_bytes(erst + 8, &16u32.to_le_bytes());
        wr32(&bus, base + IR0_BASE + 8, 1);
        wr64(&bus, base + IR0_BASE + 16, erst);
        wr64(&bus, base + OP_BASE + 0x18, cmd_ring | 1);
        wr32(&bus, base + IR0_BASE, IMAN_IE);
        wr32(&bus, base + OP_BASE, USBCMD_RS | USBCMD_INTE);

        // Issue two consecutive NOOP commands WITHOUT writing IMAN_IP in between.
        ram.write_trb(cmd_ring, Trb { param: 0, status: 0, control: (TRB_CMD_NOOP << 10) | 1 });
        wr32(&bus, base + DB_BASE, 0);
        assert_eq!(msis.lock().unwrap().len(), 1);
        assert_eq!(msis.lock().unwrap()[0].vector, 0x41);
        assert_eq!(rd32(&bus, base + IR0_BASE) & IMAN_IP, 0, "MSI auto-clears IMAN.IP");
        assert!(!irq.asserted(), "INTx stays deasserted under MSI");

        ram.write_trb(cmd_ring + 16, Trb { param: 0, status: 0, control: (TRB_CMD_NOOP << 10) | 1 });
        wr32(&bus, base + DB_BASE, 0);
        assert_eq!(msis.lock().unwrap().len(), 2, "second command must also fire MSI");
    }

    #[test]
    fn xhci_bulk_chained_out_in_and_usb3_hotplug_detach() {
        struct LoopbackBulk {
            buf: Mutex<Vec<u8>>,
        }
        impl UsbDevice for LoopbackBulk {
            fn speed(&self) -> UsbSpeed {
                UsbSpeed::Super
            }
            fn reset(&self) {
                self.buf.lock().unwrap().clear();
            }
            fn control_transfer(&self, _setup: SetupPacket, _data_out: &[u8]) -> ControlResult {
                ControlResult::Ack
            }
            fn transfer_out(&self, ep: u8, ep_type: EndpointType, data: &[u8]) -> TransferOutResult {
                assert_eq!((ep, ep_type), (1, EndpointType::Bulk));
                self.buf.lock().unwrap().extend_from_slice(data);
                TransferOutResult::Ack(data.len())
            }
            fn transfer_in(&self, ep: u8, ep_type: EndpointType, max_len: usize) -> TransferInResult {
                assert_eq!((ep, ep_type), (1, EndpointType::Bulk));
                let mut b = self.buf.lock().unwrap();
                let n = b.len().min(max_len);
                let out = b.drain(..n).collect();
                TransferInResult::Data(out)
            }
            fn set_notify(&self, _notify: Arc<dyn Fn() + Send + Sync>) {}
        }

        let bus = Arc::new(Bus::new());
        let root = PciRoot::new();
        root.map_config_ports(&bus).unwrap();
        let ram = VecRam::new(0x4_0000);
        let irq = LevelIrq::new();

        let xhci = Xhci::new(
            Arc::clone(&bus),
            &root,
            DEFAULT_ADDRESS,
            Arc::clone(&ram) as Arc<dyn GuestRam>,
            Arc::clone(&irq) as Arc<dyn IrqLine>,
            None,
        )
        .unwrap();

        let base = 0x8200_0000u64;
        let cfg = |reg: u16| 0x8000_0000u32 | (2 << 11) | u32::from(reg & 0xFC);
        bus.pio_write(0xCF8, &cfg(0x10).to_le_bytes());
        bus.pio_write(0xCFC, &(base as u32).to_le_bytes());
        bus.pio_write(0xCF8, &cfg(0x14).to_le_bytes());
        bus.pio_write(0xCFC, &0u32.to_le_bytes());
        bus.pio_write(0xCF8, &cfg(0x04).to_le_bytes());
        bus.pio_write(0xCFC, &u32::from(COMMAND_MEMORY).to_le_bytes());

        // Set up rings and start controller.
        let dcbaa = 0x1000u64;
        let erst = 0x2000u64;
        let evt_ring = 0x3000u64;
        let cmd_ring = 0x4000u64;
        let ep0_ring = 0x5000u64;
        let ep1_out_ring = 0x6000u64;
        let ep1_in_ring = 0x7000u64;
        let input_ctx = 0x8000u64;
        let output_ctx = 0x9000u64;
        ram.write_bytes(erst, &evt_ring.to_le_bytes());
        ram.write_bytes(erst + 8, &32u32.to_le_bytes());
        wr64(&bus, base + OP_BASE + 0x30, dcbaa);
        wr32(&bus, base + OP_BASE + 0x38, 4);
        wr32(&bus, base + IR0_BASE + 8, 1);
        wr64(&bus, base + IR0_BASE + 16, erst);
        wr64(&bus, base + OP_BASE + 0x18, cmd_ring | 1);
        wr32(&bus, base + IR0_BASE, IMAN_IE);
        wr32(&bus, base + OP_BASE, USBCMD_RS | USBCMD_INTE);

        // Hot-plug SuperSpeed device -> lands on USB 3.0 port 5 with CCS|PED|CSC and fires PSC event!
        let dev = Arc::new(LoopbackBulk { buf: Mutex::new(Vec::new()) });
        let port = xhci.attach_auto(dev).expect("free USB 3.0 port");
        assert_eq!(port, 5);
        let p5 = rd32(&bus, base + PORT_BASE + 4 * 0x10);
        assert_ne!(p5 & PORTSC_CCS, 0);
        assert_ne!(p5 & PORTSC_PED, 0, "USB 3.0 port enters U0/PED immediately");
        assert_eq!(ram.read_trb(evt_ring).trb_type(), TRB_EVT_PORT_STATUS_CHANGE);

        // Enable Slot 1, Address Device on port 5, Configure EP1 OUT (dci=2, BulkOut=2) & EP1 IN (dci=3, BulkIn=6).
        ram.write_bytes(dcbaa + 8, &output_ctx.to_le_bytes());
        ram.write_trb(cmd_ring, Trb { param: 0, status: 0, control: (TRB_CMD_ENABLE_SLOT << 10) | 1 });
        wr32(&bus, base + DB_BASE, 0);

        let mut slot_ctx = [0u32; 8];
        slot_ctx[1] = 5 << 16; // root hub port 5
        let mut ep0_ctx = [0u32; 8];
        ep0_ctx[2] = (ep0_ring | 1) as u32;
        write_ctx(&*ram, input_ctx + 32, &slot_ctx);
        write_ctx(&*ram, input_ctx + 64, &ep0_ctx);
        ram.write_trb(
            cmd_ring + 16,
            Trb { param: input_ctx, status: 0, control: (TRB_CMD_ADDRESS_DEVICE << 10) | (1 << 24) | 1 },
        );
        wr32(&bus, base + DB_BASE, 0);

        // Configure EP1 OUT (dci=2) and EP1 IN (dci=3).
        let mut icc = [0u32; 8];
        icc[1] = (1 << 0) | (1 << 2) | (1 << 3);
        write_ctx(&*ram, input_ctx, &icc);
        let mut ep1_out_ctx = [0u32; 8];
        ep1_out_ctx[1] = (2 << 3) | (1024 << 16); // Bulk OUT
        ep1_out_ctx[2] = (ep1_out_ring | 1) as u32;
        write_ctx(&*ram, input_ctx + 3 * 32, &ep1_out_ctx);
        let mut ep1_in_ctx = [0u32; 8];
        ep1_in_ctx[1] = (6 << 3) | (1024 << 16); // Bulk IN
        ep1_in_ctx[2] = (ep1_in_ring | 1) as u32;
        write_ctx(&*ram, input_ctx + 4 * 32, &ep1_in_ctx);
        ram.write_trb(
            cmd_ring + 32,
            Trb { param: input_ctx, status: 0, control: (TRB_CMD_CONFIGURE_EP << 10) | (1 << 24) | 1 },
        );
        wr32(&bus, base + DB_BASE, 0);

        // Chained Bulk OUT TD: segment 1 (IDT "ABCD") + segment 2 (RAM "EFGH1234") + EVENT_DATA!
        let src_buf = 0x1_0000u64;
        ram.write_bytes(src_buf, b"EFGH1234");
        ram.write_trb(
            ep1_out_ring,
            Trb {
                param: u64::from(u32::from_le_bytes(*b"ABCD")),
                status: 4,
                control: (TRB_NORMAL << 10) | TRB_IDT | TRB_CHAIN | 1,
            },
        );
        ram.write_trb(
            ep1_out_ring + 16,
            Trb { param: src_buf, status: 8, control: (TRB_NORMAL << 10) | TRB_CHAIN | 1 },
        );
        ram.write_trb(
            ep1_out_ring + 32,
            Trb { param: 0xBEEF_0001, status: 0, control: (TRB_EVENT_DATA << 10) | TRB_IOC | 1 },
        );
        wr32(&bus, base + DB_BASE + 4, 2); // Slot 1, DCI 2 (Bulk OUT)
        let out_evt = ram.read_trb(evt_ring + 4 * 16);
        assert_eq!(out_evt.trb_type(), TRB_EVT_TRANSFER);
        assert_ne!(out_evt.control & TRB_EVT_ED, 0, "EVENT_DATA flag set");
        assert_eq!(out_evt.param, 0xBEEF_0001);
        assert_eq!(out_evt.status & 0x00FF_FFFF, 12);

        // Chained Bulk IN TD: scatter into two 6-byte buffers.
        let dst1 = 0x1_1000u64;
        let dst2 = 0x1_2000u64;
        ram.write_trb(ep1_in_ring, Trb { param: dst1, status: 6, control: (TRB_NORMAL << 10) | TRB_CHAIN | 1 });
        ram.write_trb(
            ep1_in_ring + 16,
            Trb { param: dst2, status: 6, control: (TRB_NORMAL << 10) | TRB_IOC | 1 },
        );
        wr32(&bus, base + DB_BASE + 4, 3); // Slot 1, DCI 3 (Bulk IN)
        assert_eq!(&ram.read_bytes(dst1, 6), b"ABCDEF");
        assert_eq!(&ram.read_bytes(dst2, 6), b"GH1234");

        // Hot-unplug port 5 -> CCS/PED cleared, CSC set, PSC event posted!
        assert!(xhci.detach_device(5));
        let p5_after = rd32(&bus, base + PORT_BASE + 4 * 0x10);
        assert_eq!(p5_after & (PORTSC_CCS | PORTSC_PED), 0);
        assert_ne!(p5_after & PORTSC_CSC, 0);
        assert_eq!(ram.read_trb(evt_ring + 6 * 16).trb_type(), TRB_EVT_PORT_STATUS_CHANGE);
    }

    #[test]
    fn xhci_event_ring_advances_across_multiple_erst_segments_and_toggles_cycle() {
        let ram = VecRam::new(0x4000);
        let erstba = 0x1000u64;
        let seg0 = 0x2000u64;
        let seg1 = 0x3000u64;

        // 2 ERST segments of 2 TRBs each (mirrors Linux xhci_hcd's multi-segment ERST).
        ram.write_bytes(erstba, &seg0.to_le_bytes());
        ram.write_bytes(erstba + 8, &2u32.to_le_bytes());
        ram.write_bytes(erstba + 16, &seg1.to_le_bytes());
        ram.write_bytes(erstba + 24, &2u32.to_le_bytes());

        let mut st = State::new();
        st.ir0.erstsz = 2;
        st.ir0.erstba = erstba;
        st.reload_erst(&*ram);

        // Push 5 events: [0, 1] -> seg0 (cyc=1), [2, 3] -> seg1 (cyc=1), [4] -> seg0[0] (cyc=0).
        for i in 0..5u64 {
            st.push_event(&*ram, Trb { param: 0xAA00 + i, status: 0, control: TRB_EVT_CMD_COMPLETION << 10 });
        }

        assert_eq!(ram.read_trb(seg0).param, 0xAA04);
        assert!(!ram.read_trb(seg0).cycle(), "wrapped to seg0 with toggled cycle=false");
        assert_eq!(ram.read_trb(seg0 + 16).param, 0xAA01);
        assert!(ram.read_trb(seg0 + 16).cycle());
        assert_eq!(ram.read_trb(seg1).param, 0xAA02);
        assert!(ram.read_trb(seg1).cycle());
        assert_eq!(ram.read_trb(seg1 + 16).param, 0xAA03);
        assert!(ram.read_trb(seg1 + 16).cycle());
    }

    #[test]
    fn xhci_state_stays_small_on_the_stack() {
        assert!(
            std::mem::size_of::<State>() < 4096,
            "State is {} bytes on the stack; keep slot storage heap-backed so Windows 1 MiB main stacks never overflow",
            std::mem::size_of::<State>()
        );
    }

    #[test]
    fn diag_dump_on_fresh_controller_names_registers_and_counters() {
        let bus = Arc::new(Bus::new());
        let root = PciRoot::new();
        root.map_config_ports(&bus).unwrap();
        let ram = VecRam::new(0x4000);
        let xhci = Xhci::new(
            Arc::clone(&bus),
            &root,
            DEFAULT_ADDRESS,
            Arc::clone(&ram) as Arc<dyn GuestRam>,
            LevelIrq::new() as Arc<dyn IrqLine>,
            None,
        )
        .unwrap();
        let dump = xhci.diag_dump();
        assert!(!dump.is_empty());
        assert!(dump.contains("USBCMD"), "dump should name USBCMD:\n{dump}");
        assert!(dump.contains("events written=0"), "dump should include counters:\n{dump}");
        println!("{dump}");
    }

    #[test]
    fn event_ring_overrun_heuristic_counts_wrapping_onto_an_unconsumed_erdp() {
        let ram = VecRam::new(0x4000);
        let erstba = 0x1000u64;
        let seg0 = 0x2000u64;
        // One segment of 2 TRBs; the guest never moves ERDP off the segment start.
        ram.write_bytes(erstba, &seg0.to_le_bytes());
        ram.write_bytes(erstba + 8, &2u32.to_le_bytes());

        let mut st = State::new();
        st.ir0.erstsz = 1;
        st.ir0.erstba = erstba;
        st.reload_erst(&*ram);
        st.ir0.erdp = seg0;

        // Events 0 and 1 fill the ring; event 2 wraps onto ERDP while both are unconsumed.
        for i in 0..3u64 {
            st.push_event(&*ram, Trb { param: 0xBB00 + i, status: 0, control: TRB_EVT_CMD_COMPLETION << 10 });
        }
        assert_eq!(st.diag.events_written, 3);
        assert_eq!(st.diag.event_ring_overruns, 1);

        // The guest consumes everything and moves ERDP onto the current enqueue slot (seg0 + 16). The
        // next write there is not an overrun because no event is waiting.
        st.ir0.erdp = seg0 + 16;
        st.note_erdp_write();
        assert_eq!(st.diag.events_since_erdp, 0);
        assert_eq!(st.diag.erdp_writes, 1);
        st.push_event(&*ram, Trb { param: 0xCC00, status: 0, control: TRB_EVT_CMD_COMPLETION << 10 });
        assert_eq!(st.diag.event_ring_overruns, 1);
        assert_eq!(ram.read_trb(seg0 + 16).param, 0xCC00);
    }
}
