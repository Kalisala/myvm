//! QEMU-compatible USB HID Absolute Pointer Tablet (`0627:0001`).
//!
//! Exposes a 6-byte HID report `[buttons, x_lo, x_hi, y_lo, y_hi, wheel]` with
//! absolute coordinates in `0..=32767` on Interrupt IN endpoint 1 (`0x81`).
//! Compatible with OVMF `UsbMouseAbsolutePointerDxe`, Linux `usbhid`, and
//! Windows `hidusb`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::{ControlResult, SetupPacket, UsbDevice, UsbSpeed};

pub const TABLET_MAX_COORD: u16 = 32_767;
const MAX_REPORT_QUEUE: usize = 64;

// Standard USB request codes.
const REQ_GET_STATUS: u8 = 0x00;
const REQ_CLEAR_FEATURE: u8 = 0x01;
const REQ_SET_FEATURE: u8 = 0x03;
const REQ_SET_ADDRESS: u8 = 0x05;
const REQ_GET_DESCRIPTOR: u8 = 0x06;
const REQ_GET_CONFIGURATION: u8 = 0x08;
const REQ_SET_CONFIGURATION: u8 = 0x09;
const REQ_GET_INTERFACE: u8 = 0x0A;
const REQ_SET_INTERFACE: u8 = 0x0B;

// Descriptor types.
const DESC_DEVICE: u8 = 0x01;
const DESC_CONFIGURATION: u8 = 0x02;
const DESC_STRING: u8 = 0x03;
const DESC_HID: u8 = 0x21;
const DESC_HID_REPORT: u8 = 0x22;

// HID class request codes.
const HID_GET_REPORT: u8 = 0x01;
const HID_GET_IDLE: u8 = 0x02;
const HID_GET_PROTOCOL: u8 = 0x03;
const HID_SET_IDLE: u8 = 0x0A;
const HID_SET_PROTOCOL: u8 = 0x0B;

/// QEMU `qemu_tablet_hid_report_descriptor` (74 bytes):
/// - 3 buttons + 5 pad bits (byte 0)
/// - Absolute X, Y 16-bit `0..=32767` (bytes 1..5)
/// - Relative Wheel 8-bit `-127..=127` (byte 5)
pub const HID_REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, //     Usage Page (Button)
    0x19, 0x01, //     Usage Minimum (1)
    0x29, 0x03, //     Usage Maximum (3)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x01, //     Logical Maximum (1)
    0x95, 0x03, //     Report Count (3)
    0x75, 0x01, //     Report Size (1)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x95, 0x01, //     Report Count (1)
    0x75, 0x05, //     Report Size (5)
    0x81, 0x01, //     Input (Constant)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, //     Usage (X)
    0x09, 0x31, //     Usage (Y)
    0x15, 0x00, //     Logical Minimum (0)
    0x26, 0xFF, 0x7F, // Logical Maximum (32767)
    0x35, 0x00, //     Physical Minimum (0)
    0x46, 0xFF, 0x7F, // Physical Maximum (32767)
    0x75, 0x10, //     Report Size (16)
    0x95, 0x02, //     Report Count (2)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x38, //     Usage (Wheel)
    0x15, 0x81, //     Logical Minimum (-127)
    0x25, 0x7F, //     Logical Maximum (127)
    0x35, 0x00, //     Physical Minimum (0)
    0x45, 0x00, //     Physical Maximum (0)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x06, //     Input (Data, Variable, Relative)
    0xC0, //         End Collection
    0xC0, //       End Collection
];

const DEVICE_DESCRIPTOR: [u8; 18] = [
    18,         // bLength
    0x01,       // bDescriptorType = Device
    0x00, 0x02, // bcdUSB = 2.00
    0x00,       // bDeviceClass (defined in interface)
    0x00,       // bDeviceSubClass
    0x00,       // bDeviceProtocol
    64,         // bMaxPacketSize0
    0x27, 0x06, // idVendor = 0x0627 (QEMU / Adomax)
    0x01, 0x00, // idProduct = 0x0001 (USB Tablet)
    0x00, 0x00, // bcdDevice = 0.00
    1,          // iManufacturer
    2,          // iProduct
    3,          // iSerialNumber
    1,          // bNumConfigurations
];

const HID_DESCRIPTOR: [u8; 9] = [
    9,                                  // bLength
    DESC_HID,                           // bDescriptorType = HID
    0x00, 0x01,                         // bcdHID = 1.00 (little-endian 0x0100)
    0x00,                               // bCountryCode
    1,                                  // bNumDescriptors
    DESC_HID_REPORT,                    // bDescriptorType = Report
    HID_REPORT_DESCRIPTOR.len() as u8,  // wDescriptorLength low
    0x00,                               // wDescriptorLength high
];

/// Full configuration descriptor: Configuration (9) + Interface (9) + HID (9) + Endpoint (7) = 34 bytes.
const CONFIG_DESCRIPTOR: [u8; 34] = [
    // Configuration descriptor
    9,          // bLength
    0x02,       // bDescriptorType = Configuration
    34, 0x00,   // wTotalLength = 34
    1,          // bNumInterfaces
    1,          // bConfigurationValue
    0,          // iConfiguration
    0xA0,       // bmAttributes (bus-powered, remote wakeup)
    50,         // bMaxPower (100 mA)
    // Interface descriptor
    9,          // bLength
    0x04,       // bDescriptorType = Interface
    0,          // bInterfaceNumber
    0,          // bAlternateSetting
    1,          // bNumEndpoints
    0x03,       // bInterfaceClass = HID
    0x00,       // bInterfaceSubClass = None
    0x00,       // bInterfaceProtocol = None
    0,          // iInterface
    // HID descriptor
    HID_DESCRIPTOR[0],
    HID_DESCRIPTOR[1],
    HID_DESCRIPTOR[2],
    HID_DESCRIPTOR[3],
    HID_DESCRIPTOR[4],
    HID_DESCRIPTOR[5],
    HID_DESCRIPTOR[6],
    HID_DESCRIPTOR[7],
    HID_DESCRIPTOR[8],
    // Interrupt IN endpoint descriptor (EP1 IN, 0x81)
    7,          // bLength
    0x05,       // bDescriptorType = Endpoint
    0x81,       // bEndpointAddress = EP1 IN
    0x03,       // bmAttributes = Interrupt
    8, 0x00,    // wMaxPacketSize = 8
    10,         // bInterval = 10 ms
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TabletReport {
    buttons: u8,
    x: u16,
    y: u16,
    wheel: i8,
    /// True if this entry represents a button state change that must not be
    /// overwritten by subsequent motion-only updates.
    button_change: bool,
}

impl TabletReport {
    fn encode(self) -> [u8; 6] {
        let [xl, xh] = self.x.to_le_bytes();
        let [yl, yh] = self.y.to_le_bytes();
        [self.buttons & 0x07, xl, xh, yl, yh, self.wheel as u8]
    }
}

struct State {
    configured: bool,
    idle_rate: u8,
    protocol: u8,
    last: TabletReport,
    queue: VecDeque<TabletReport>,
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
    // Diagnostics counters, read via `UsbTablet::diag`.
    injected: u64,
    consumed: u64,
    resets: u64,
    dropped: u64,
    last_consumed: Option<Instant>,
    set_config_count: u64,
}

impl State {
    fn new() -> Self {
        Self {
            configured: false,
            idle_rate: 0,
            protocol: 1, // Report protocol
            last: TabletReport { buttons: 0, x: 0, y: 0, wheel: 0, button_change: false },
            queue: VecDeque::with_capacity(MAX_REPORT_QUEUE),
            notify: None,
            injected: 0,
            consumed: 0,
            resets: 0,
            dropped: 0,
            last_consumed: None,
            set_config_count: 0,
        }
    }

    /// Record that the guest took one queued report (interrupt IN or HID GET_REPORT).
    fn note_consumed(&mut self) {
        self.consumed += 1;
        self.last_consumed = Some(Instant::now());
    }
}

/// Point-in-time diagnostic snapshot of a [`UsbTablet`], from [`UsbTablet::diag`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabletDiag {
    /// The guest has issued `SET_CONFIGURATION(1)` and not reset the device since.
    pub configured: bool,
    /// Reports currently queued and not yet taken by the guest.
    pub queue_len: usize,
    /// Host pointer updates accepted by `inject_abs`, including ones coalesced into the queue tail.
    pub injected: u64,
    /// Queued reports taken by the guest through `interrupt_in` or HID `GET_REPORT`.
    pub consumed: u64,
    /// Queued reports discarded because the queue was full (oldest first).
    pub dropped: u64,
    /// Device resets (port reset, Reset Device, or the controller's HCRST).
    pub resets: u64,
    /// Accepted `SET_CONFIGURATION` requests.
    pub set_config_count: u64,
    /// Time since the last consumed report; `None` if the guest has never taken one.
    pub since_last_consumed: Option<Duration>,
}

/// Absolute USB HID tablet device (`0627:0001`).
pub struct UsbTablet {
    state: Mutex<State>,
}

impl UsbTablet {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(State::new()) })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// True once the guest has issued `SET_CONFIGURATION(1)`.
    pub fn is_configured(&self) -> bool {
        self.lock().configured
    }

    /// Snapshot the diagnostic counters. Cheap: one short lock, no allocation.
    pub fn diag(&self) -> TabletDiag {
        let st = self.lock();
        TabletDiag {
            configured: st.configured,
            queue_len: st.queue.len(),
            injected: st.injected,
            consumed: st.consumed,
            dropped: st.dropped,
            resets: st.resets,
            set_config_count: st.set_config_count,
            since_last_consumed: st.last_consumed.map(|t| t.elapsed()),
        }
    }

    /// Inject an absolute pointer update (`x`, `y` clamped to `0..=32767`,
    /// `buttons_mask` bits 0=left, 1=right, 2=middle, `wheel` relative delta).
    ///
    /// Consecutive motion-only updates are coalesced into the queue tail so
    /// high-rate mouse movement never builds a backlog, while button transitions
    /// are always preserved as distinct reports.
    pub fn inject_abs(&self, x: u16, y: u16, buttons_mask: u8, wheel: i8) {
        let x = x.min(TABLET_MAX_COORD);
        let y = y.min(TABLET_MAX_COORD);
        let buttons = buttons_mask & 0x07;

        let notify = {
            let mut st = self.lock();
            st.injected += 1;
            let button_change = buttons != st.last.buttons;
            let report = TabletReport { buttons, x, y, wheel, button_change };
            st.last = TabletReport { wheel: 0, button_change: false, ..report };

            if !button_change
                && let Some(tail) = st.queue.back_mut()
                && !tail.button_change
                && tail.buttons == buttons
            {
                tail.x = x;
                tail.y = y;
                tail.wheel = tail.wheel.saturating_add(wheel);
            } else {
                if st.queue.len() >= MAX_REPORT_QUEUE {
                    st.queue.pop_front();
                    st.dropped += 1;
                }
                st.queue.push_back(report);
            }
            st.notify.clone()
        };

        if let Some(cb) = notify {
            cb();
        }
    }
}

fn encode_string_descriptor(s: &str) -> Vec<u8> {
    let utf16: Vec<u16> = s.encode_utf16().collect();
    let len = 2 + utf16.len() * 2;
    let mut out = Vec::with_capacity(len);
    out.push(len as u8);
    out.push(DESC_STRING);
    for ch in utf16 {
        out.extend_from_slice(&ch.to_le_bytes());
    }
    out
}

fn truncate_to_len(mut data: Vec<u8>, max_len: u16) -> ControlResult {
    data.truncate(usize::from(max_len));
    ControlResult::Data(data)
}

impl UsbDevice for UsbTablet {
    fn speed(&self) -> UsbSpeed {
        UsbSpeed::Full
    }

    fn reset(&self) {
        let mut st = self.lock();
        st.configured = false;
        st.idle_rate = 0;
        st.protocol = 1;
        st.queue.clear();
        st.resets += 1;
    }

    fn control_transfer(&self, setup: SetupPacket, _data_out: &[u8]) -> ControlResult {
        let mut st = self.lock();
        match (setup.kind(), setup.request) {
            // Standard requests.
            (0, REQ_GET_STATUS) => truncate_to_len(vec![0x00, 0x00], setup.length),
            (0, REQ_CLEAR_FEATURE | REQ_SET_FEATURE | REQ_SET_ADDRESS | REQ_SET_INTERFACE) => {
                ControlResult::Ack
            }
            (0, REQ_GET_CONFIGURATION) => {
                truncate_to_len(vec![u8::from(st.configured)], setup.length)
            }
            (0, REQ_SET_CONFIGURATION) => {
                let cfg = (setup.value & 0xFF) as u8;
                if cfg == 0 || cfg == 1 {
                    st.configured = cfg == 1;
                    st.set_config_count += 1;
                    ControlResult::Ack
                } else {
                    ControlResult::Stall
                }
            }
            (0, REQ_GET_INTERFACE) => truncate_to_len(vec![0], setup.length),
            (0, REQ_GET_DESCRIPTOR) => {
                let desc_type = (setup.value >> 8) as u8;
                let desc_idx = (setup.value & 0xFF) as u8;
                match desc_type {
                    DESC_DEVICE => truncate_to_len(DEVICE_DESCRIPTOR.to_vec(), setup.length),
                    DESC_CONFIGURATION => truncate_to_len(CONFIG_DESCRIPTOR.to_vec(), setup.length),
                    DESC_STRING => match desc_idx {
                        0 => truncate_to_len(vec![4, DESC_STRING, 0x09, 0x04], setup.length),
                        1 => truncate_to_len(encode_string_descriptor("MyVM"), setup.length),
                        2 => truncate_to_len(encode_string_descriptor("MyVM USB Tablet"), setup.length),
                        3 => truncate_to_len(encode_string_descriptor("1"), setup.length),
                        _ => ControlResult::Stall,
                    },
                    DESC_HID => truncate_to_len(HID_DESCRIPTOR.to_vec(), setup.length),
                    DESC_HID_REPORT => {
                        truncate_to_len(HID_REPORT_DESCRIPTOR.to_vec(), setup.length)
                    }
                    _ => ControlResult::Stall,
                }
            }
            // HID class requests.
            (1, HID_GET_REPORT) => {
                let report = match st.queue.pop_front() {
                    Some(report) => {
                        st.note_consumed();
                        report
                    }
                    None => st.last,
                };
                truncate_to_len(report.encode().to_vec(), setup.length)
            }
            (1, HID_GET_IDLE) => truncate_to_len(vec![st.idle_rate], setup.length),
            (1, HID_SET_IDLE) => {
                st.idle_rate = (setup.value >> 8) as u8;
                ControlResult::Ack
            }
            (1, HID_GET_PROTOCOL) => truncate_to_len(vec![st.protocol], setup.length),
            (1, HID_SET_PROTOCOL) => {
                st.protocol = (setup.value & 0xFF) as u8;
                ControlResult::Ack
            }
            _ => ControlResult::Stall,
        }
    }

    fn interrupt_in(&self, endpoint: u8, max_len: usize) -> Option<Vec<u8>> {
        if (endpoint & 0x0F) != 1 {
            return None;
        }
        let mut st = self.lock();
        let report = st.queue.pop_front()?;
        st.note_consumed();
        let mut bytes = report.encode().to_vec();
        bytes.truncate(max_len);
        Some(bytes)
    }

    fn set_notify(&self, notify: Arc<dyn Fn() + Send + Sync>) {
        self.lock().notify = Some(notify);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn descriptors_and_hid_report_match_qemu_tablet() {
        let dev = UsbTablet::new();
        assert!(!dev.is_configured());

        // Device descriptor.
        let ControlResult::Data(d) = dev.control_transfer(
            SetupPacket { request_type: 0x80, request: REQ_GET_DESCRIPTOR, value: 0x0100, index: 0, length: 18 },
            &[],
        ) else {
            panic!("expected device descriptor");
        };
        assert_eq!(d.len(), 18);
        assert_eq!(u16::from_le_bytes([d[8], d[9]]), 0x0627);
        assert_eq!(u16::from_le_bytes([d[10], d[11]]), 0x0001);

        // Configuration descriptor.
        let ControlResult::Data(c) = dev.control_transfer(
            SetupPacket { request_type: 0x80, request: REQ_GET_DESCRIPTOR, value: 0x0200, index: 0, length: 64 },
            &[],
        ) else {
            panic!("expected config descriptor");
        };
        assert_eq!(c.len(), 34);
        assert_eq!(c[2 + 9 + 9 + 7 + 2], 0x81, "EP1 IN");

        // HID Report descriptor.
        let ControlResult::Data(r) = dev.control_transfer(
            SetupPacket { request_type: 0x81, request: REQ_GET_DESCRIPTOR, value: 0x2200, index: 0, length: 128 },
            &[],
        ) else {
            panic!("expected HID report descriptor");
        };
        assert_eq!(r, HID_REPORT_DESCRIPTOR);

        // SET_CONFIGURATION(1).
        assert_eq!(
            dev.control_transfer(
                SetupPacket { request_type: 0x00, request: REQ_SET_CONFIGURATION, value: 1, index: 0, length: 0 },
                &[],
            ),
            ControlResult::Ack
        );
        assert!(dev.is_configured());
    }

    #[test]
    fn motion_coalesces_while_preserving_button_transitions_and_notify() {
        let dev = UsbTablet::new();
        let kicks = Arc::new(AtomicUsize::new(0));
        let k = Arc::clone(&kicks);
        dev.set_notify(Arc::new(move || {
            k.fetch_add(1, Ordering::SeqCst);
        }));

        // Consecutive motion-only moves coalesce into one report.
        dev.inject_abs(100, 200, 0, 1);
        dev.inject_abs(500, 600, 0, 2);
        // Button press pushes a distinct report.
        dev.inject_abs(500, 600, 0b001, 0);
        // Motion while held pushes after the button press, and subsequent held moves coalesce.
        dev.inject_abs(700, 800, 0b001, 0);
        dev.inject_abs(40_000, 40_000, 0b001, -1); // clamped to 32767
        // Button release pushes a distinct report.
        dev.inject_abs(32_767, 32_767, 0, 0);

        assert_eq!(kicks.load(Ordering::SeqCst), 6);

        let r1 = dev.interrupt_in(1, 8).unwrap();
        assert_eq!(r1, [0, 0xF4, 0x01, 0x58, 0x02, 3], "coalesced 500,600 wheel=3");

        let r2 = dev.interrupt_in(1, 8).unwrap();
        assert_eq!(r2, [1, 0xF4, 0x01, 0x58, 0x02, 0], "button down preserved");

        let r3 = dev.interrupt_in(1, 8).unwrap();
        assert_eq!(r3, [1, 0xFF, 0x7F, 0xFF, 0x7F, (-1i8) as u8], "clamped & coalesced");

        let r4 = dev.interrupt_in(1, 8).unwrap();
        assert_eq!(r4, [0, 0xFF, 0x7F, 0xFF, 0x7F, 0], "button up preserved");

        assert!(dev.interrupt_in(1, 8).is_none());
    }

    #[test]
    fn diagnostic_counters_track_inject_consume_drop_configure_and_reset() {
        let dev = UsbTablet::new();
        let d = dev.diag();
        assert_eq!(d, TabletDiag {
            configured: false,
            queue_len: 0,
            injected: 0,
            consumed: 0,
            dropped: 0,
            resets: 0,
            set_config_count: 0,
            since_last_consumed: None,
        });

        dev.control_transfer(
            SetupPacket { request_type: 0x00, request: REQ_SET_CONFIGURATION, value: 1, index: 0, length: 0 },
            &[],
        );
        let d = dev.diag();
        assert!(d.configured);
        assert_eq!(d.set_config_count, 1);

        // Alternating button states never coalesce, so each injection queues one report.
        dev.inject_abs(1, 1, 0, 0);
        dev.inject_abs(2, 2, 1, 0);
        dev.inject_abs(3, 3, 0, 0);
        let d = dev.diag();
        assert_eq!((d.injected, d.queue_len, d.consumed), (3, 3, 0));
        assert_eq!(d.since_last_consumed, None, "nothing consumed yet");

        // interrupt IN and HID GET_REPORT both count as consumption.
        assert!(dev.interrupt_in(1, 8).is_some());
        dev.control_transfer(
            SetupPacket { request_type: 0xA1, request: HID_GET_REPORT, value: 0x0100, index: 0, length: 6 },
            &[],
        );
        let d = dev.diag();
        assert_eq!((d.queue_len, d.consumed, d.dropped), (1, 2, 0));
        assert!(d.since_last_consumed.is_some());

        // A GET_REPORT with an empty queue returns the last state without counting as consumed.
        dev.interrupt_in(1, 8);
        dev.control_transfer(
            SetupPacket { request_type: 0xA1, request: HID_GET_REPORT, value: 0x0100, index: 0, length: 6 },
            &[],
        );
        assert_eq!(dev.diag().consumed, 3);

        // Overflow: the queue is empty here; 70 alternating button injections into a 64-entry queue drop 6.
        for i in 0..70u16 {
            dev.inject_abs(10 + i, 10, u8::from(i % 2 == 0), 0);
        }
        let d = dev.diag();
        assert_eq!(d.injected, 73);
        assert_eq!(d.queue_len, MAX_REPORT_QUEUE);
        assert_eq!(d.dropped, 6);

        dev.reset();
        let d = dev.diag();
        assert!(!d.configured);
        assert_eq!((d.queue_len, d.resets, d.consumed), (0, 1, 3));
        assert_eq!(d.set_config_count, 1);
    }
}
