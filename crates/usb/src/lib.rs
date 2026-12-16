//! USB device abstraction and emulated USB devices (HID tablet in P2;
//! passthrough and more device classes in P6).

pub mod host;
pub mod mass_storage;
pub mod tablet;

pub use host::{HostUsbDevice, HostUsbInfo, UsbFilter, list_host_devices};
pub use mass_storage::UsbMassStorage;
pub use tablet::{HID_REPORT_DESCRIPTOR, TABLET_MAX_COORD, TabletDiag, UsbTablet};

use std::sync::Arc;

/// Link speed advertised to the host controller's root hub port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbSpeed {
    Low,
    Full,
    High,
    Super,
}

impl UsbSpeed {
    /// Port Speed ID per xHCI 1.1 Table 7-13 (default PSI values before
    /// custom protocol speed IDs).
    pub const fn xhci_port_speed_id(self) -> u8 {
        match self {
            UsbSpeed::Full => 1,
            UsbSpeed::Low => 2,
            UsbSpeed::High => 3,
            UsbSpeed::Super => 4,
        }
    }
}

/// Standard 8-byte USB control setup packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupPacket {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl SetupPacket {
    /// Decode a little-endian 8-byte USB setup packet.
    pub fn from_le_bytes(b: [u8; 8]) -> Self {
        Self {
            request_type: b[0],
            request: b[1],
            value: u16::from_le_bytes([b[2], b[3]]),
            index: u16::from_le_bytes([b[4], b[5]]),
            length: u16::from_le_bytes([b[6], b[7]]),
        }
    }

    /// True if data phase (if any) flows Device-to-Host (IN).
    pub const fn is_in(self) -> bool {
        self.request_type & 0x80 != 0
    }

    /// Request type (0 = Standard, 1 = Class, 2 = Vendor, 3 = Reserved).
    pub const fn kind(self) -> u8 {
        (self.request_type >> 5) & 0x03
    }

    /// Recipient (0 = Device, 1 = Interface, 2 = Endpoint, 3 = Other).
    pub const fn recipient(self) -> u8 {
        self.request_type & 0x1F
    }
}

/// USB endpoint transfer type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointType {
    Control,
    Isoch,
    Bulk,
    Interrupt,
}

/// Result of handling a control transfer on endpoint 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlResult {
    Data(Vec<u8>),
    Ack,
    /// Asynchronous control transfer is in flight; xHCI leaves the TD parked
    /// and re-polls when the device calls its notify callback.
    Pending,
    Stall,
}

/// Result of an IN transfer (Bulk, Interrupt, or Isoch) on endpoint `1..=15`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferInResult {
    Data(Vec<u8>),
    Pending,
    Stall,
}

/// Result of an OUT transfer (Bulk, Interrupt, or Isoch) on endpoint `1..=15`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferOutResult {
    /// Bytes consumed from the host buffer.
    Ack(usize),
    Pending,
    Stall,
}

/// A USB device attached to an emulated root hub port.
pub trait UsbDevice: Send + Sync {
    fn speed(&self) -> UsbSpeed;
    fn reset(&self);
    fn control_transfer(&self, setup: SetupPacket, data_out: &[u8]) -> ControlResult;

    /// Legacy convenience method for polling an Interrupt IN endpoint.
    fn interrupt_in(&self, _endpoint: u8, _max_len: usize) -> Option<Vec<u8>> {
        None
    }

    /// Perform a non-blocking IN transfer on `endpoint` (`1..=15`).
    fn transfer_in(&self, endpoint: u8, ep_type: EndpointType, max_len: usize) -> TransferInResult {
        match ep_type {
            EndpointType::Interrupt => match self.interrupt_in(endpoint, max_len) {
                Some(bytes) => TransferInResult::Data(bytes),
                None => TransferInResult::Pending,
            },
            _ => TransferInResult::Stall,
        }
    }

    /// Perform a non-blocking OUT transfer on `endpoint` (`1..=15`).
    fn transfer_out(&self, _endpoint: u8, _ep_type: EndpointType, _data: &[u8]) -> TransferOutResult {
        TransferOutResult::Stall
    }

    fn set_notify(&self, notify: Arc<dyn Fn() + Send + Sync>);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_packet_decodes_le_fields_and_flags() {
        // GET_DESCRIPTOR (IN, Standard, Device), wValue=0x0100, wIndex=0, wLength=18
        let setup = SetupPacket::from_le_bytes([0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 0x12, 0x00]);
        assert_eq!(setup.request_type, 0x80);
        assert_eq!(setup.request, 0x06);
        assert_eq!(setup.value, 0x0100);
        assert_eq!(setup.index, 0);
        assert_eq!(setup.length, 18);
        assert!(setup.is_in());
        assert_eq!(setup.kind(), 0);
        assert_eq!(setup.recipient(), 0);

        // HID SET_IDLE (OUT, Class, Interface)
        let hid = SetupPacket::from_le_bytes([0x21, 0x0A, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00]);
        assert!(!hid.is_in());
        assert_eq!(hid.kind(), 1);
        assert_eq!(hid.recipient(), 1);
    }

    #[test]
    fn speed_maps_to_xhci_psi() {
        assert_eq!(UsbSpeed::Full.xhci_port_speed_id(), 1);
        assert_eq!(UsbSpeed::Low.xhci_port_speed_id(), 2);
        assert_eq!(UsbSpeed::High.xhci_port_speed_id(), 3);
        assert_eq!(UsbSpeed::Super.xhci_port_speed_id(), 4);
    }
}
