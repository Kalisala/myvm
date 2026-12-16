//! Host USB device enumeration and non-blocking passthrough via pure-Rust `nusb`
//! (Windows `SetupAPI` + `WinUSB`, Linux `usbfs`).
//!
//! All blocking host USB transfers (control, bulk, interrupt) execute on a
//! dedicated background worker thread so guest vCPU threads never block on host
//! USB latency (PLAN.md §2).

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use nusb::transfer::{Buffer, Bulk, ControlIn, ControlOut, ControlType, In, Interrupt, Out, Recipient};
use nusb::{Device, Interface, MaybeFuture, Speed};

use crate::{ControlResult, EndpointType, SetupPacket, TransferInResult, TransferOutResult, UsbDevice, UsbSpeed};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(5);

/// Selector for choosing a host USB device on the CLI (`--usb VID:PID`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsbFilter {
    pub vendor_id: u16,
    pub product_id: u16,
}

impl UsbFilter {
    /// Parse `VID:PID` (hex, optional `0x` prefix on either half), e.g. `0781:5567`.
    pub fn parse(s: &str) -> Result<Self, String> {
        let (v, p) = s
            .trim()
            .split_once(':')
            .ok_or_else(|| format!("expected VID:PID (hex), got '{s}'"))?;
        let parse_hex = |part: &str| {
            let trimmed = part.trim().trim_start_matches("0x").trim_start_matches("0X");
            u16::from_str_radix(trimmed, 16)
                .map_err(|_| format!("invalid hex USB ID '{part}' in '{s}'"))
        };
        Ok(Self { vendor_id: parse_hex(v)?, product_id: parse_hex(p)? })
    }

    pub fn matches(&self, info: &HostUsbInfo) -> bool {
        info.vendor_id == self.vendor_id && info.product_id == self.product_id
    }
}

impl fmt::Display for UsbFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04x}:{:04x}", self.vendor_id, self.product_id)
    }
}

/// Summary of one USB device currently connected to the host computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostUsbInfo {
    pub bus_id: String,
    pub device_address: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub speed: UsbSpeed,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
    /// Active OS driver name on Windows (e.g. `WinUSB`, `USBSTOR`, `HidUsb`), if reported.
    pub driver: Option<String>,
}

impl HostUsbInfo {
    fn from_nusb(di: &nusb::DeviceInfo) -> Self {
        #[cfg(target_os = "windows")]
        let driver = di.driver().map(str::to_owned);
        #[cfg(not(target_os = "windows"))]
        let driver = None;

        Self {
            bus_id: di.bus_id().to_owned(),
            device_address: di.device_address(),
            vendor_id: di.vendor_id(),
            product_id: di.product_id(),
            speed: map_speed(di.speed()),
            class: di.class(),
            subclass: di.subclass(),
            protocol: di.protocol(),
            manufacturer: di.manufacturer_string().map(str::to_owned),
            product: di.product_string().map(str::to_owned),
            serial: di.serial_number().map(str::to_owned),
            driver,
        }
    }
}

fn map_speed(speed: Option<Speed>) -> UsbSpeed {
    match speed {
        Some(Speed::Low) => UsbSpeed::Low,
        Some(Speed::Full) => UsbSpeed::Full,
        Some(Speed::High) => UsbSpeed::High,
        Some(Speed::Super | Speed::SuperPlus) => UsbSpeed::Super,
        _ => UsbSpeed::High,
    }
}

/// Enumerate all USB devices currently visible to the host OS.
pub fn list_host_devices() -> io::Result<Vec<HostUsbInfo>> {
    let iter = nusb::list_devices()
        .wait()
        .map_err(|e| io::Error::other(format!("USB enumeration failed: {e}")))?;
    let mut list: Vec<HostUsbInfo> = iter.map(|di| HostUsbInfo::from_nusb(&di)).collect();
    list.sort_by(|a, b| {
        a.bus_id
            .cmp(&b.bus_id)
            .then(a.device_address.cmp(&b.device_address))
            .then(a.vendor_id.cmp(&b.vendor_id))
            .then(a.product_id.cmp(&b.product_id))
    });
    Ok(list)
}

enum WorkerMsg {
    Control {
        setup: SetupPacket,
        data_out: Vec<u8>,
    },
    TransferIn {
        endpoint: u8,
        ep_type: EndpointType,
        max_len: usize,
    },
    TransferOut {
        endpoint: u8,
        ep_type: EndpointType,
        data: Vec<u8>,
    },
    Shutdown,
}

#[derive(Default)]
struct PendingState {
    control_in_flight: bool,
    control_result: Option<ControlResult>,
    /// Keyed by `(endpoint_num, is_in)`.
    in_flight: HashMap<(u8, bool), bool>,
    in_results: HashMap<u8, TransferInResult>,
    out_results: HashMap<u8, TransferOutResult>,
    notify: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Non-blocking host USB passthrough device backed by `nusb` on a dedicated
/// background I/O worker thread.
pub struct HostUsbDevice {
    info: HostUsbInfo,
    device_desc: Vec<u8>,
    config_descs: Vec<Vec<u8>>,
    shared: Arc<Mutex<PendingState>>,
    tx: Mutex<Option<Sender<WorkerMsg>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl HostUsbDevice {
    /// Open the first host USB device matching `filter` and claim its interfaces.
    /// On Windows, the target device must be bound to the `WinUSB` driver
    /// (for example using Zadig).
    pub fn open(filter: UsbFilter) -> io::Result<Arc<Self>> {
        let iter = nusb::list_devices()
            .wait()
            .map_err(|e| io::Error::other(format!("USB enumeration failed: {e}")))?;
        let found = iter
            .into_iter()
            .find(|di| di.vendor_id() == filter.vendor_id && di.product_id() == filter.product_id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("host USB device {filter} not found (run `myvm usb list` to see connected devices)"),
                )
            })?;

        let info = HostUsbInfo::from_nusb(&found);
        let device = found.open().wait().map_err(|e| {
            let hint = if cfg!(windows) {
                " (on Windows, host USB passthrough requires binding the device to WinUSB, e.g. via Zadig)"
            } else {
                ""
            };
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("cannot open host USB device {filter}: {e}{hint}"),
            )
        })?;

        // Snapshot cached descriptors for zero-latency guest enumeration.
        let device_desc = device.device_descriptor().as_bytes().to_vec();
        let config_descs: Vec<Vec<u8>> = device
            .configurations()
            .map(|c| c.descriptors().flat_map(|d| d.as_bytes().to_vec()).collect())
            .collect();

        // Eagerly claim interfaces from the active configuration.
        let mut interfaces: HashMap<u8, Interface> = HashMap::new();
        let mut ep_to_iface: HashMap<u8, u8> = HashMap::new();
        if let Ok(cfg) = device.active_configuration() {
            for group in cfg.interfaces() {
                let iface_num = group.interface_number();
                match device.claim_interface(iface_num).wait() {
                    Ok(iface) => {
                        for alt in group.alt_settings() {
                            for ep in alt.endpoints() {
                                ep_to_iface.insert(ep.address(), iface_num);
                            }
                        }
                        interfaces.insert(iface_num, iface);
                    }
                    Err(e) => {
                        log::warn!("usb host {filter}: could not claim interface {iface_num}: {e}");
                    }
                }
            }
        }
        if interfaces.is_empty() {
            let hint = if cfg!(windows) {
                " (bind the device to WinUSB via Zadig to allow passthrough)"
            } else {
                ""
            };
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("host USB device {filter}: no claimable interfaces{hint}"),
            ));
        }

        let shared = Arc::new(Mutex::new(PendingState::default()));
        let (tx, rx) = mpsc::channel::<WorkerMsg>();
        let worker_shared = Arc::clone(&shared);
        let thread_name = format!("myvm-usb-{filter}");
        let worker = thread::Builder::new()
            .name(thread_name)
            .spawn(move || run_worker(device, interfaces, ep_to_iface, worker_shared, rx))
            .map_err(|e| io::Error::other(format!("spawn USB worker thread: {e}")))?;

        Ok(Arc::new(Self {
            info,
            device_desc,
            config_descs,
            shared,
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(worker)),
        }))
    }

    pub fn info(&self) -> &HostUsbInfo {
        &self.info
    }

    fn lock_shared(&self) -> std::sync::MutexGuard<'_, PendingState> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send_worker(&self, msg: WorkerMsg) -> bool {
        let tx = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
        tx.as_ref().is_some_and(|s| s.send(msg).is_ok())
    }
}

impl Drop for HostUsbDevice {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = tx.send(WorkerMsg::Shutdown);
        }
        if let Some(h) = self.worker.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = h.join();
        }
    }
}

impl UsbDevice for HostUsbDevice {
    fn speed(&self) -> UsbSpeed {
        self.info.speed
    }

    fn reset(&self) {
        let mut st = self.lock_shared();
        st.control_in_flight = false;
        st.control_result = None;
        st.in_flight.clear();
        st.in_results.clear();
        st.out_results.clear();
    }

    fn control_transfer(&self, setup: SetupPacket, data_out: &[u8]) -> ControlResult {
        // Fast path: serve cached Device & Configuration descriptors synchronously.
        if setup.kind() == 0 && setup.request == 0x06 && setup.is_in() {
            let dtype = (setup.value >> 8) as u8;
            let dindex = (setup.value & 0xFF) as usize;
            if dtype == 0x01 && dindex == 0 {
                let mut d = self.device_desc.clone();
                d.truncate(usize::from(setup.length));
                return ControlResult::Data(d);
            }
            if dtype == 0x02
                && let Some(cfg) = self.config_descs.get(dindex)
            {
                let mut c = cfg.clone();
                c.truncate(usize::from(setup.length));
                return ControlResult::Data(c);
            }
        }
        // Standard SET_ADDRESS is handled by the xHCI controller.
        if setup.kind() == 0 && setup.request == 0x05 {
            return ControlResult::Ack;
        }
        // On Windows, SET_CONFIGURATION is managed by the OS; acknowledge cleanly.
        if setup.kind() == 0 && setup.request == 0x09 {
            return ControlResult::Ack;
        }

        let mut st = self.lock_shared();
        if let Some(res) = st.control_result.take() {
            st.control_in_flight = false;
            return res;
        }
        if st.control_in_flight {
            return ControlResult::Pending;
        }
        st.control_in_flight = true;
        drop(st);

        if self.send_worker(WorkerMsg::Control { setup, data_out: data_out.to_vec() }) {
            ControlResult::Pending
        } else {
            ControlResult::Stall
        }
    }

    fn transfer_in(&self, endpoint: u8, ep_type: EndpointType, max_len: usize) -> TransferInResult {
        let mut st = self.lock_shared();
        if let Some(res) = st.in_results.remove(&endpoint) {
            st.in_flight.remove(&(endpoint, true));
            return res;
        }
        if st.in_flight.get(&(endpoint, true)).copied().unwrap_or(false) {
            return TransferInResult::Pending;
        }
        st.in_flight.insert((endpoint, true), true);
        drop(st);

        if self.send_worker(WorkerMsg::TransferIn { endpoint, ep_type, max_len }) {
            TransferInResult::Pending
        } else {
            TransferInResult::Stall
        }
    }

    fn transfer_out(&self, endpoint: u8, ep_type: EndpointType, data: &[u8]) -> TransferOutResult {
        let mut st = self.lock_shared();
        if let Some(res) = st.out_results.remove(&endpoint) {
            st.in_flight.remove(&(endpoint, false));
            return res;
        }
        if st.in_flight.get(&(endpoint, false)).copied().unwrap_or(false) {
            return TransferOutResult::Pending;
        }
        st.in_flight.insert((endpoint, false), true);
        drop(st);

        if self.send_worker(WorkerMsg::TransferOut { endpoint, ep_type, data: data.to_vec() }) {
            TransferOutResult::Pending
        } else {
            TransferOutResult::Stall
        }
    }

    fn set_notify(&self, notify: Arc<dyn Fn() + Send + Sync>) {
        self.lock_shared().notify = Some(notify);
    }
}

fn run_worker(
    device: Device,
    interfaces: HashMap<u8, Interface>,
    ep_to_iface: HashMap<u8, u8>,
    shared: Arc<Mutex<PendingState>>,
    rx: mpsc::Receiver<WorkerMsg>,
) {
    let default_iface = interfaces.values().next().cloned();
    while let Ok(msg) = rx.recv() {
        match msg {
            WorkerMsg::Shutdown => break,
            WorkerMsg::Control { setup, data_out } => {
                let res = exec_control(&device, &interfaces, default_iface.as_ref(), setup, &data_out);
                let notify = {
                    let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    st.control_result = Some(res);
                    st.notify.clone()
                };
                if let Some(cb) = notify {
                    cb();
                }
            }
            WorkerMsg::TransferIn { endpoint, ep_type, max_len } => {
                let addr = 0x80 | (endpoint & 0x0F);
                let res = exec_in(&interfaces, &ep_to_iface, addr, ep_type, max_len);
                let notify = {
                    let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    st.in_results.insert(endpoint, res);
                    st.notify.clone()
                };
                if let Some(cb) = notify {
                    cb();
                }
            }
            WorkerMsg::TransferOut { endpoint, ep_type, data } => {
                let addr = endpoint & 0x0F;
                let res = exec_out(&interfaces, &ep_to_iface, addr, ep_type, data);
                let notify = {
                    let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    st.out_results.insert(endpoint, res);
                    st.notify.clone()
                };
                if let Some(cb) = notify {
                    cb();
                }
            }
        }
    }
}

fn exec_control(
    device: &Device,
    interfaces: &HashMap<u8, Interface>,
    default_iface: Option<&Interface>,
    setup: SetupPacket,
    data_out: &[u8],
) -> ControlResult {
    // Handle GET_DESCRIPTOR via `device.get_descriptor` (works on Windows without WinUSB control quirks).
    if setup.kind() == 0 && setup.request == 0x06 && setup.is_in() {
        let dtype = (setup.value >> 8) as u8;
        let dindex = (setup.value & 0xFF) as u8;
        return match device.get_descriptor(dtype, dindex, setup.index, CONTROL_TIMEOUT).wait() {
            Ok(mut bytes) => {
                bytes.truncate(usize::from(setup.length));
                ControlResult::Data(bytes)
            }
            Err(_) => ControlResult::Stall,
        };
    }

    // Handle SET_INTERFACE via `Interface::set_alt_setting`.
    if setup.kind() == 0 && setup.request == 0x0B && !setup.is_in() {
        let iface_num = (setup.index & 0xFF) as u8;
        let alt = (setup.value & 0xFF) as u8;
        if let Some(iface) = interfaces.get(&iface_num) {
            return match iface.set_alt_setting(alt).wait() {
                Ok(()) => ControlResult::Ack,
                Err(_) => ControlResult::Stall,
            };
        }
    }

    let control_type = match setup.kind() {
        0 => ControlType::Standard,
        1 => ControlType::Class,
        2 => ControlType::Vendor,
        _ => return ControlResult::Stall,
    };
    let recipient = match setup.recipient() {
        0 => Recipient::Device,
        1 => Recipient::Interface,
        2 => Recipient::Endpoint,
        _ => Recipient::Other,
    };

    let target_iface = if recipient == Recipient::Interface {
        interfaces.get(&((setup.index & 0xFF) as u8)).or(default_iface)
    } else {
        default_iface
    };
    let Some(iface) = target_iface else {
        return ControlResult::Stall;
    };

    if setup.is_in() {
        let req = ControlIn {
            control_type,
            recipient,
            request: setup.request,
            value: setup.value,
            index: setup.index,
            length: setup.length,
        };
        match iface.control_in(req, CONTROL_TIMEOUT).wait() {
            Ok(bytes) => ControlResult::Data(bytes),
            Err(_) => ControlResult::Stall,
        }
    } else {
        let req = ControlOut {
            control_type,
            recipient,
            request: setup.request,
            value: setup.value,
            index: setup.index,
            data: data_out,
        };
        match iface.control_out(req, CONTROL_TIMEOUT).wait() {
            Ok(()) => ControlResult::Ack,
            Err(_) => ControlResult::Stall,
        }
    }
}

fn exec_in(
    interfaces: &HashMap<u8, Interface>,
    ep_to_iface: &HashMap<u8, u8>,
    addr: u8,
    ep_type: EndpointType,
    max_len: usize,
) -> TransferInResult {
    let Some(&iface_num) = ep_to_iface.get(&addr) else {
        return TransferInResult::Stall;
    };
    let Some(iface) = interfaces.get(&iface_num) else {
        return TransferInResult::Stall;
    };
    let req_len = max_len.max(1);
    match ep_type {
        EndpointType::Bulk => {
            let Ok(mut ep) = iface.endpoint::<Bulk, In>(addr) else {
                return TransferInResult::Stall;
            };
            let aligned = req_len.next_multiple_of(ep.max_packet_size().max(1));
            ep.submit(Buffer::new(aligned));
            match ep.wait_next_complete(TRANSFER_TIMEOUT) {
                Some(c) if c.status.is_ok() => {
                    let mut out = c.buffer.into_vec();
                    out.truncate(max_len);
                    TransferInResult::Data(out)
                }
                _ => TransferInResult::Stall,
            }
        }
        EndpointType::Interrupt => {
            let Ok(mut ep) = iface.endpoint::<Interrupt, In>(addr) else {
                return TransferInResult::Stall;
            };
            let aligned = req_len.next_multiple_of(ep.max_packet_size().max(1));
            ep.submit(Buffer::new(aligned));
            match ep.wait_next_complete(TRANSFER_TIMEOUT) {
                Some(c) if c.status.is_ok() => {
                    let mut out = c.buffer.into_vec();
                    out.truncate(max_len);
                    TransferInResult::Data(out)
                }
                _ => TransferInResult::Stall,
            }
        }
        _ => TransferInResult::Stall,
    }
}

fn exec_out(
    interfaces: &HashMap<u8, Interface>,
    ep_to_iface: &HashMap<u8, u8>,
    addr: u8,
    ep_type: EndpointType,
    data: Vec<u8>,
) -> TransferOutResult {
    let Some(&iface_num) = ep_to_iface.get(&addr) else {
        return TransferOutResult::Stall;
    };
    let Some(iface) = interfaces.get(&iface_num) else {
        return TransferOutResult::Stall;
    };
    let len = data.len();
    match ep_type {
        EndpointType::Bulk => {
            let Ok(mut ep) = iface.endpoint::<Bulk, Out>(addr) else {
                return TransferOutResult::Stall;
            };
            ep.submit(data.into());
            match ep.wait_next_complete(TRANSFER_TIMEOUT) {
                Some(c) if c.status.is_ok() => TransferOutResult::Ack(len),
                _ => TransferOutResult::Stall,
            }
        }
        EndpointType::Interrupt => {
            let Ok(mut ep) = iface.endpoint::<Interrupt, Out>(addr) else {
                return TransferOutResult::Stall;
            };
            ep.submit(data.into());
            match ep.wait_next_complete(TRANSFER_TIMEOUT) {
                Some(c) if c.status.is_ok() => TransferOutResult::Ack(len),
                _ => TransferOutResult::Stall,
            }
        }
        _ => TransferOutResult::Stall,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_filter_parses_vid_pid_variants() {
        assert_eq!(
            UsbFilter::parse("0781:5567").unwrap(),
            UsbFilter { vendor_id: 0x0781, product_id: 0x5567 }
        );
        assert_eq!(
            UsbFilter::parse("0x046D:0xC52B").unwrap(),
            UsbFilter { vendor_id: 0x046D, product_id: 0xC52B }
        );
        assert!(UsbFilter::parse("0781").is_err());
        assert!(UsbFilter::parse("ZZZZ:0001").is_err());
    }

    #[test]
    fn list_host_devices_succeeds_without_elevation() {
        let devs = list_host_devices().expect("nusb host enumeration must succeed");
        println!("Enumerated {} host USB device(s)", devs.len());
        for d in &devs {
            println!(
                "  {:04x}:{:04x} {:?} bus={} addr={} product={:?} driver={:?}",
                d.vendor_id, d.product_id, d.speed, d.bus_id, d.device_address, d.product, d.driver
            );
        }
    }
}
