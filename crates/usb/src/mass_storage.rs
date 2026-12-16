//! Emulated USB 2.0 High-Speed Mass Storage Bulk-Only Transport (BOT) device
//! backed by any [`storage::BlockBackend`] (`raw`, `qcow2`, `vhdx`, `MemDisk`).
//!
//! Works out-of-the-box with OVMF `UsbMassStorageDxe`, Linux `usb-storage`,
//! and Windows `usbstor.sys` without any guest drivers.

use std::sync::{Arc, Mutex, PoisonError};

use storage::BlockBackend;

use crate::{ControlResult, EndpointType, SetupPacket, TransferInResult, TransferOutResult, UsbDevice, UsbSpeed};

const VID: u16 = 0x46F4;
const PID: u16 = 0x0001;

const DESC_DEVICE: u8 = 0x01;
const DESC_CONFIG: u8 = 0x02;
const DESC_STRING: u8 = 0x03;

const REQ_GET_STATUS: u8 = 0x00;
const REQ_CLEAR_FEATURE: u8 = 0x01;
const REQ_SET_ADDRESS: u8 = 0x05;
const REQ_GET_DESCRIPTOR: u8 = 0x06;
const REQ_GET_CONFIGURATION: u8 = 0x08;
const REQ_SET_CONFIGURATION: u8 = 0x09;
const REQ_GET_INTERFACE: u8 = 0x0A;
const REQ_SET_INTERFACE: u8 = 0x0B;

// USB Mass Storage BOT class requests.
const REQ_BOT_RESET: u8 = 0xFF;
const REQ_GET_MAX_LUN: u8 = 0xFE;

const CBW_SIGNATURE: u32 = 0x4342_5355; // "USBC"
const CSW_SIGNATURE: u32 = 0x5342_5355; // "USBS"
const CSW_PASSED: u8 = 0x00;
const CSW_FAILED: u8 = 0x01;

const EP_BULK_IN: u8 = 1;
const EP_BULK_OUT: u8 = 2;

const DEVICE_DESCRIPTOR: [u8; 18] = [
    18,
    DESC_DEVICE,
    0x00, 0x02, // USB 2.00
    0x00, // class defined at interface
    0x00,
    0x00,
    64, // bMaxPacketSize0
    (VID & 0xFF) as u8, (VID >> 8) as u8,
    (PID & 0xFF) as u8, (PID >> 8) as u8,
    0x00, 0x01, // bcdDevice 1.00
    1, // iManufacturer
    2, // iProduct
    3, // iSerialNumber
    1, // bNumConfigurations
];

const CONFIG_DESCRIPTOR: [u8; 32] = [
    // Configuration descriptor (9 bytes)
    9, DESC_CONFIG,
    32, 0, // wTotalLength
    1, // bNumInterfaces
    1, // bConfigurationValue
    0, // iConfiguration
    0xC0, // bmAttributes: self-powered
    50, // bMaxPower: 100 mA
    // Interface descriptor (9 bytes): Mass Storage / SCSI Transparent / Bulk-Only
    9, 0x04,
    0, // bInterfaceNumber
    0, // bAlternateSetting
    2, // bNumEndpoints
    0x08, // Mass Storage
    0x06, // SCSI transparent command set
    0x50, // Bulk-Only Transport
    0,
    // Endpoint 1 IN (Bulk, 512 bytes)
    7, 0x05,
    0x80 | EP_BULK_IN,
    0x02, // Bulk
    0x00, 0x02, // wMaxPacketSize = 512
    0,
    // Endpoint 2 OUT (Bulk, 512 bytes)
    7, 0x05,
    EP_BULK_OUT,
    0x02, // Bulk
    0x00, 0x02, // wMaxPacketSize = 512
    0,
];

#[derive(Clone, Copy, Default)]
struct Sense {
    key: u8,
    asc: u8,
    ascq: u8,
}

enum BotPhase {
    Idle,
    DataIn {
        tag: u32,
        data: Vec<u8>,
        offset: usize,
        residue: u32,
        status: u8,
    },
    DataOut {
        tag: u32,
        lba: u64,
        expected: usize,
        buf: Vec<u8>,
    },
    Status {
        csw: [u8; 13],
    },
}

struct State {
    configured: bool,
    sense: Sense,
    phase: BotPhase,
}

impl State {
    fn new() -> Self {
        Self { configured: false, sense: Sense::default(), phase: BotPhase::Idle }
    }
}

/// Emulated USB 2.0 High-Speed Mass Storage (BOT) thumb drive.
pub struct UsbMassStorage {
    backend: Arc<dyn BlockBackend>,
    state: Mutex<State>,
}

impl UsbMassStorage {
    pub fn new(backend: Arc<dyn BlockBackend>) -> Arc<Self> {
        Arc::new(Self { backend, state: Mutex::new(State::new()) })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn handle_cbw(&self, st: &mut State, cbw: &[u8]) {
        if cbw.len() < 31 || u32::from_le_bytes(cbw[0..4].try_into().unwrap()) != CBW_SIGNATURE {
            st.phase = BotPhase::Idle;
            return;
        }
        let tag = u32::from_le_bytes(cbw[4..8].try_into().unwrap());
        let data_len = u32::from_le_bytes(cbw[8..12].try_into().unwrap());
        let _dir_in = (cbw[12] & 0x80) != 0;
        let cdb = &cbw[15..31];
        let op = cdb[0];

        let sector_size = u64::from(self.backend.sector_size());
        let sector_count = self.backend.sector_count();

        let make_csw = |status: u8, residue: u32| -> [u8; 13] {
            let mut c = [0u8; 13];
            c[0..4].copy_from_slice(&CSW_SIGNATURE.to_le_bytes());
            c[4..8].copy_from_slice(&tag.to_le_bytes());
            c[8..12].copy_from_slice(&residue.to_le_bytes());
            c[12] = status;
            c
        };

        let finish_data_in = |st: &mut State, mut data: Vec<u8>| {
            let max = data_len as usize;
            if data.len() > max {
                data.truncate(max);
            }
            let residue = data_len.saturating_sub(data.len() as u32);
            st.sense = Sense::default();
            if data.is_empty() {
                st.phase = BotPhase::Status { csw: make_csw(CSW_PASSED, residue) };
            } else {
                st.phase = BotPhase::DataIn { tag, data, offset: 0, residue, status: CSW_PASSED };
            }
        };

        let fail = |st: &mut State, key: u8, asc: u8, ascq: u8| {
            st.sense = Sense { key, asc, ascq };
            st.phase = BotPhase::Status { csw: make_csw(CSW_FAILED, data_len) };
        };

        match op {
            // TEST UNIT READY
            0x00 => {
                st.sense = Sense::default();
                st.phase = BotPhase::Status { csw: make_csw(CSW_PASSED, 0) };
            }
            // REQUEST SENSE
            0x03 => {
                let alloc = usize::from(cdb[4]).max(18);
                let mut buf = vec![0u8; alloc.min(252)];
                buf[0] = 0x70;
                buf[2] = st.sense.key & 0x0F;
                buf[7] = 10;
                buf[12] = st.sense.asc;
                buf[13] = st.sense.ascq;
                buf.truncate(usize::from(cdb[4]));
                finish_data_in(st, buf);
            }
            // INQUIRY
            0x12 => {
                let alloc = usize::from(u16::from_be_bytes([cdb[3], cdb[4]]));
                let evpd = (cdb[1] & 1) != 0;
                if evpd {
                    let page = cdb[2];
                    let mut buf = match page {
                        0x00 => vec![0x00, 0x00, 0x00, 0x02, 0x00, 0x80],
                        0x80 => {
                            let mut v = vec![0x00, 0x80, 0x00, 0x0C];
                            v.extend_from_slice(b"MYVMUSB00001");
                            v
                        }
                        _ => {
                            fail(st, 0x05, 0x24, 0x00);
                            return;
                        }
                    };
                    buf.truncate(alloc);
                    finish_data_in(st, buf);
                } else {
                    let mut buf = vec![0u8; 36];
                    buf[0] = 0x00; // Direct-access block device
                    buf[1] = 0x80; // Removable media
                    buf[2] = 0x05; // SPC-3
                    buf[3] = 0x02; // Response data format 2
                    buf[4] = 31;
                    buf[8..16].copy_from_slice(b"MyVM    ");
                    buf[16..32].copy_from_slice(b"USB Mass Storage");
                    buf[32..36].copy_from_slice(b"1.0 ");
                    buf.truncate(alloc);
                    finish_data_in(st, buf);
                }
            }
            // MODE SENSE (6) / MODE SENSE (10)
            0x1A | 0x5A => {
                let wp = if self.backend.read_only() { 0x80 } else { 0x00 };
                let buf = if op == 0x1A {
                    vec![3, 0, wp, 0]
                } else {
                    vec![0, 6, 0, wp, 0, 0, 0, 0]
                };
                finish_data_in(st, buf);
            }
            // START STOP UNIT / PREVENT ALLOW MEDIUM REMOVAL
            0x1B | 0x1E => {
                st.sense = Sense::default();
                st.phase = BotPhase::Status { csw: make_csw(CSW_PASSED, 0) };
            }
            // SYNCHRONIZE CACHE (10)
            0x35 => {
                let _ = self.backend.flush();
                st.sense = Sense::default();
                st.phase = BotPhase::Status { csw: make_csw(CSW_PASSED, 0) };
            }
            // READ CAPACITY (10)
            0x25 => {
                let last_lba = u32::try_from(sector_count.saturating_sub(1)).unwrap_or(u32::MAX);
                let mut buf = vec![0u8; 8];
                buf[0..4].copy_from_slice(&last_lba.to_be_bytes());
                buf[4..8].copy_from_slice(&(sector_size as u32).to_be_bytes());
                finish_data_in(st, buf);
            }
            // SERVICE ACTION IN (16): READ CAPACITY (16)
            0x9E if (cdb[1] & 0x1F) == 0x10 => {
                let last_lba = sector_count.saturating_sub(1);
                let mut buf = vec![0u8; 32];
                buf[0..8].copy_from_slice(&last_lba.to_be_bytes());
                buf[8..12].copy_from_slice(&(sector_size as u32).to_be_bytes());
                finish_data_in(st, buf);
            }
            // READ (10), READ (12), READ (16)
            0x28 | 0xA8 | 0x88 => {
                let (lba, count) = parse_rw_cdb(op, cdb);
                if lba.checked_add(count).is_none_or(|e| e > sector_count) {
                    fail(st, 0x05, 0x21, 0x00); // LBA out of range
                    return;
                }
                let byte_len = (count * sector_size) as usize;
                let mut buf = vec![0u8; byte_len];
                if self.backend.read_at(lba * sector_size, &mut buf).is_err() {
                    fail(st, 0x03, 0x11, 0x00); // Unrecovered read error
                } else {
                    finish_data_in(st, buf);
                }
            }
            // WRITE (10), WRITE (12), WRITE (16)
            0x2A | 0xAA | 0x8A => {
                if self.backend.read_only() {
                    fail(st, 0x07, 0x27, 0x00); // Write protected
                    return;
                }
                let (lba, count) = parse_rw_cdb(op, cdb);
                if lba.checked_add(count).is_none_or(|e| e > sector_count) {
                    fail(st, 0x05, 0x21, 0x00);
                    return;
                }
                let expected = (count * sector_size) as usize;
                if expected == 0 {
                    st.sense = Sense::default();
                    st.phase = BotPhase::Status { csw: make_csw(CSW_PASSED, 0) };
                } else {
                    st.phase = BotPhase::DataOut {
                        tag,
                        lba,
                        expected,
                        buf: Vec::with_capacity(expected),
                    };
                }
            }
            _ => fail(st, 0x05, 0x20, 0x00), // Illegal opcode
        }
    }
}

fn parse_rw_cdb(op: u8, cdb: &[u8]) -> (u64, u64) {
    match op {
        0x28 | 0x2A => (
            u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]])),
            u64::from(u16::from_be_bytes([cdb[7], cdb[8]])),
        ),
        0xA8 | 0xAA => (
            u64::from(u32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]])),
            u64::from(u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]])),
        ),
        _ => (
            u64::from_be_bytes(cdb[2..10].try_into().unwrap()),
            u64::from(u32::from_be_bytes([cdb[10], cdb[11], cdb[12], cdb[13]])),
        ),
    }
}

fn encode_string(s: &str) -> Vec<u8> {
    let utf16: Vec<u16> = s.encode_utf16().collect();
    let mut out = Vec::with_capacity(2 + utf16.len() * 2);
    out.push((2 + utf16.len() * 2) as u8);
    out.push(DESC_STRING);
    for ch in utf16 {
        out.extend_from_slice(&ch.to_le_bytes());
    }
    out
}

impl UsbDevice for UsbMassStorage {
    fn speed(&self) -> UsbSpeed {
        UsbSpeed::High
    }

    fn reset(&self) {
        let mut st = self.lock();
        st.configured = false;
        st.sense = Sense::default();
        st.phase = BotPhase::Idle;
    }

    fn control_transfer(&self, setup: SetupPacket, _data_out: &[u8]) -> ControlResult {
        match (setup.kind(), setup.request) {
            // Standard requests
            (0, REQ_GET_STATUS) => ControlResult::Data(vec![0, 0]),
            (0, REQ_CLEAR_FEATURE | REQ_SET_ADDRESS | REQ_SET_INTERFACE) => ControlResult::Ack,
            (0, REQ_GET_DESCRIPTOR) => {
                let dtype = (setup.value >> 8) as u8;
                let dindex = (setup.value & 0xFF) as u8;
                let mut bytes = match dtype {
                    DESC_DEVICE => DEVICE_DESCRIPTOR.to_vec(),
                    DESC_CONFIG => CONFIG_DESCRIPTOR.to_vec(),
                    DESC_STRING => match dindex {
                        0 => vec![4, DESC_STRING, 0x09, 0x04],
                        1 => encode_string("MyVM"),
                        2 => encode_string("MyVM USB Mass Storage"),
                        3 => encode_string("MYVMUSB00001"),
                        _ => return ControlResult::Stall,
                    },
                    _ => return ControlResult::Stall,
                };
                bytes.truncate(usize::from(setup.length));
                ControlResult::Data(bytes)
            }
            (0, REQ_GET_CONFIGURATION) => ControlResult::Data(vec![u8::from(self.lock().configured)]),
            (0, REQ_SET_CONFIGURATION) => {
                self.lock().configured = (setup.value & 0xFF) != 0;
                ControlResult::Ack
            }
            (0, REQ_GET_INTERFACE) => ControlResult::Data(vec![0]),
            // Class-specific Mass Storage BOT requests
            (1, REQ_GET_MAX_LUN) => ControlResult::Data(vec![0]),
            (1, REQ_BOT_RESET) => {
                self.lock().phase = BotPhase::Idle;
                ControlResult::Ack
            }
            _ => ControlResult::Stall,
        }
    }

    fn transfer_out(&self, endpoint: u8, ep_type: EndpointType, data: &[u8]) -> TransferOutResult {
        if endpoint != EP_BULK_OUT || ep_type != EndpointType::Bulk {
            return TransferOutResult::Stall;
        }
        let mut st = self.lock();
        let consumed = data.len();
        match &mut st.phase {
            BotPhase::Idle => {
                self.handle_cbw(&mut st, data);
                TransferOutResult::Ack(consumed)
            }
            BotPhase::DataOut { tag, lba, expected, buf } => {
                let need = expected.saturating_sub(buf.len());
                let take = need.min(data.len());
                buf.extend_from_slice(&data[..take]);
                if buf.len() >= *expected {
                    let sector_size = u64::from(self.backend.sector_size());
                    let status = if self.backend.write_at(*lba * sector_size, buf).is_ok() {
                        CSW_PASSED
                    } else {
                        CSW_FAILED
                    };
                    let mut csw = [0u8; 13];
                    csw[0..4].copy_from_slice(&CSW_SIGNATURE.to_le_bytes());
                    csw[4..8].copy_from_slice(&tag.to_le_bytes());
                    csw[12] = status;
                    st.phase = BotPhase::Status { csw };
                }
                TransferOutResult::Ack(consumed)
            }
            _ => TransferOutResult::Stall,
        }
    }

    fn transfer_in(&self, endpoint: u8, ep_type: EndpointType, max_len: usize) -> TransferInResult {
        if endpoint != EP_BULK_IN || ep_type != EndpointType::Bulk {
            return TransferInResult::Stall;
        }
        let mut st = self.lock();
        match &mut st.phase {
            BotPhase::DataIn { tag, data, offset, residue, status } => {
                let avail = data.len().saturating_sub(*offset);
                let n = avail.min(max_len);
                let out = data[*offset..*offset + n].to_vec();
                *offset += n;
                if *offset >= data.len() {
                    let mut csw = [0u8; 13];
                    csw[0..4].copy_from_slice(&CSW_SIGNATURE.to_le_bytes());
                    csw[4..8].copy_from_slice(&tag.to_le_bytes());
                    csw[8..12].copy_from_slice(&residue.to_le_bytes());
                    csw[12] = *status;
                    st.phase = BotPhase::Status { csw };
                }
                TransferInResult::Data(out)
            }
            BotPhase::Status { csw } => {
                let out = csw[..max_len.min(13)].to_vec();
                st.phase = BotPhase::Idle;
                TransferInResult::Data(out)
            }
            _ => TransferInResult::Stall,
        }
    }

    fn set_notify(&self, _notify: Arc<dyn Fn() + Send + Sync>) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use storage::MemDisk;

    fn make_cbw(tag: u32, len: u32, dir_in: bool, cdb: &[u8]) -> [u8; 31] {
        let mut cbw = [0u8; 31];
        cbw[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
        cbw[4..8].copy_from_slice(&tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&len.to_le_bytes());
        cbw[12] = if dir_in { 0x80 } else { 0x00 };
        cbw[14] = cdb.len() as u8;
        cbw[15..15 + cdb.len()].copy_from_slice(cdb);
        cbw
    }

    #[test]
    fn usb_mass_storage_inquiry_capacity_write_and_read_round_trip() {
        let mem = Arc::new(MemDisk::from_bytes(vec![0u8; 16 * 512], 512, false));
        let dev = UsbMassStorage::new(mem);

        // GET_MAX_LUN -> 0
        let ControlResult::Data(lun) = dev.control_transfer(
            SetupPacket { request_type: 0xA1, request: REQ_GET_MAX_LUN, value: 0, index: 0, length: 1 },
            &[],
        ) else {
            panic!("expected max lun");
        };
        assert_eq!(lun, vec![0]);

        // READ CAPACITY (10) -> last LBA = 15, sector = 512
        let cbw = make_cbw(1, 8, true, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(dev.transfer_out(EP_BULK_OUT, EndpointType::Bulk, &cbw), TransferOutResult::Ack(31));
        let TransferInResult::Data(cap) = dev.transfer_in(EP_BULK_IN, EndpointType::Bulk, 8) else {
            panic!("expected capacity");
        };
        assert_eq!(u32::from_be_bytes(cap[0..4].try_into().unwrap()), 15);
        assert_eq!(u32::from_be_bytes(cap[4..8].try_into().unwrap()), 512);
        let TransferInResult::Data(csw) = dev.transfer_in(EP_BULK_IN, EndpointType::Bulk, 13) else {
            panic!("expected csw");
        };
        assert_eq!(&csw[0..4], &CSW_SIGNATURE.to_le_bytes());
        assert_eq!(csw[12], CSW_PASSED);

        // WRITE (10) sector 3
        let payload = [0xABu8; 512];
        let cbw_w = make_cbw(2, 512, false, &[0x2A, 0, 0, 0, 0, 3, 0, 0, 1, 0]);
        assert_eq!(dev.transfer_out(EP_BULK_OUT, EndpointType::Bulk, &cbw_w), TransferOutResult::Ack(31));
        assert_eq!(dev.transfer_out(EP_BULK_OUT, EndpointType::Bulk, &payload), TransferOutResult::Ack(512));
        let TransferInResult::Data(csw_w) = dev.transfer_in(EP_BULK_IN, EndpointType::Bulk, 13) else {
            panic!("expected write csw");
        };
        assert_eq!(csw_w[12], CSW_PASSED);

        // READ (10) sector 3
        let cbw_r = make_cbw(3, 512, true, &[0x28, 0, 0, 0, 0, 3, 0, 0, 1, 0]);
        assert_eq!(dev.transfer_out(EP_BULK_OUT, EndpointType::Bulk, &cbw_r), TransferOutResult::Ack(31));
        let TransferInResult::Data(back) = dev.transfer_in(EP_BULK_IN, EndpointType::Bulk, 512) else {
            panic!("expected read data");
        };
        assert_eq!(back, payload);
        let TransferInResult::Data(csw_r) = dev.transfer_in(EP_BULK_IN, EndpointType::Bulk, 13) else {
            panic!("expected read csw");
        };
        assert_eq!(csw_r[12], CSW_PASSED);
    }
}
