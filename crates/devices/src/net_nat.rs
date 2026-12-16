//! Pure-Rust user-mode NAT network backend (QEMU slirp-style `10.0.2.0/24`).
//!
//! Runs completely in user space with zero host privileges or TAP drivers on a
//! dedicated background thread so guest vCPU threads never block on host
//! sockets (`PLAN.md` §2):
//! - Guest IP (DHCPv4): `10.0.2.15/24`
//! - Virtual gateway:   `10.0.2.2` (MAC `52:54:00:12:35:02`; TCP/UDP connections
//!   to `10.0.2.2:<port>` map to host `127.0.0.1:<port>`, just like QEMU slirp)
//! - Virtual DNS:       `10.0.2.3:53` (forwards UDP DNS queries to upstream DNS)
//! - ARP responder + ICMPv4 Echo responder for `10.0.2.2` and `10.0.2.3`
//! - UDP NAT over non-blocking host `UdpSocket`s
//! - TCP NAT via `smoltcp` (`Medium::Ip` + `any_ip`) proxied to non-blocking
//!   host `TcpStream`s

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{Socket as SmolTcpSocket, SocketBuffer as SmolTcpBuffer, State as TcpState};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint, IpListenEndpoint, Ipv4Address};

/// Default guest MAC address (QEMU locally-administered OUI `52:54:00`).
pub const DEFAULT_GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
/// Virtual gateway / router MAC address.
pub const GATEWAY_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x35, 0x02];
/// Guest IPv4 address handed out by built-in DHCPv4.
pub const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
/// Virtual gateway IPv4 address (also maps TCP/UDP to host `127.0.0.1`).
pub const GATEWAY_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
/// Virtual DNS server IPv4 address.
pub const DNS_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
/// Default subnet mask (`/24`).
pub const SUBNET_MASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);

const ETH_HLEN: usize = 14;
const ETH_TYPE_IPV4: u16 = 0x0800;
const ETH_TYPE_ARP: u16 = 0x0806;
const IP_PROTO_ICMP: u8 = 1;
const IP_PROTO_TCP: u8 = 6;
const IP_PROTO_UDP: u8 = 17;

const DHCP_SERVER_PORT: u16 = 67;
const DHCP_CLIENT_PORT: u16 = 68;
const DHCP_MAGIC: [u8; 4] = [99, 130, 83, 99];

const TCP_BUF_SIZE: usize = 65_536;
const UDP_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const WORKER_TICK: Duration = Duration::from_millis(2);
const UPSTREAM_DNS: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), 53);

/// Callback invoked whenever the NAT backend produces an Ethernet frame for the
/// guest NIC to receive.
pub type FrameRxCallback = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

enum NetMsg {
    GuestFrame(Vec<u8>),
    Shutdown,
}

/// Handle to the running pure-Rust user-mode NAT engine.
pub struct UserNet {
    tx: Sender<NetMsg>,
    thread: Option<JoinHandle<()>>,
}

impl UserNet {
    /// Start the user-mode NAT worker thread. Inbound Ethernet frames destined
    /// for the guest are delivered via `on_rx`.
    pub fn start(guest_mac: [u8; 6], on_rx: FrameRxCallback) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel::<NetMsg>();
        let handle = thread::Builder::new()
            .name("myvm-net-nat".into())
            .spawn(move || run_worker(guest_mac, rx, on_rx))?;
        Ok(Self { tx, thread: Some(handle) })
    }

    /// Enqueue an Ethernet frame transmitted by the guest NIC (never blocks).
    pub fn send_guest_frame(&self, frame: Vec<u8>) {
        let _ = self.tx.send(NetMsg::GuestFrame(frame));
    }
}

impl Drop for UserNet {
    fn drop(&mut self) {
        let _ = self.tx.send(NetMsg::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct FlowKey {
    guest_ip: Ipv4Addr,
    guest_port: u16,
    remote_ip: Ipv4Addr,
    remote_port: u16,
}

struct UdpFlow {
    socket: UdpSocket,
    last_active: Instant,
}

enum TcpConnectResult {
    Connected { key: FlowKey, syn_ip_packet: Vec<u8>, stream: TcpStream },
    Failed { key: FlowKey, syn_seq: u32 },
}

struct ActiveTcpFlow {
    handle: SocketHandle,
    stream: TcpStream,
    host_eof: bool,
    guest_eof: bool,
    pending_to_host: VecDeque<u8>,
    pending_to_guest: VecDeque<u8>,
}

/// In-memory `smoltcp` IP-layer device bridged to the guest's Ethernet NIC.
struct VirtualIpDevice {
    rx_queue: VecDeque<Vec<u8>>,
    guest_mac: [u8; 6],
    on_rx: FrameRxCallback,
}

struct VirtRxToken(Vec<u8>);

impl RxToken for VirtRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

struct VirtTxToken<'a> {
    guest_mac: [u8; 6],
    on_rx: &'a FrameRxCallback,
}

impl TxToken for VirtTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut frame = vec![0u8; ETH_HLEN + len];
        frame[0..6].copy_from_slice(&self.guest_mac);
        frame[6..12].copy_from_slice(&GATEWAY_MAC);
        frame[12..14].copy_from_slice(&ETH_TYPE_IPV4.to_be_bytes());
        let res = f(&mut frame[ETH_HLEN..]);
        (self.on_rx)(frame);
        res
    }
}

impl Device for VirtualIpDevice {
    type RxToken<'a>
        = VirtRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = VirtTxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, _timestamp: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let pkt = self.rx_queue.pop_front()?;
        Some((VirtRxToken(pkt), VirtTxToken { guest_mac: self.guest_mac, on_rx: &self.on_rx }))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(VirtTxToken { guest_mac: self.guest_mac, on_rx: &self.on_rx })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = 1500;
        caps
    }
}

struct NatEngine {
    guest_mac: [u8; 6],
    on_rx: FrameRxCallback,
    start: Instant,
    ip_id: u16,
    udp_flows: HashMap<FlowKey, UdpFlow>,
    tcp_flows: HashMap<FlowKey, ActiveTcpFlow>,
    tcp_connecting: HashMap<FlowKey, Instant>,
    connect_tx: Sender<TcpConnectResult>,
    connect_rx: Receiver<TcpConnectResult>,
    smol_dev: VirtualIpDevice,
    smol_iface: Interface,
    smol_sockets: SocketSet<'static>,
}

impl NatEngine {
    fn new(guest_mac: [u8; 6], on_rx: FrameRxCallback) -> Self {
        let start = Instant::now();
        let mut smol_dev = VirtualIpDevice {
            rx_queue: VecDeque::new(),
            guest_mac,
            on_rx: Arc::clone(&on_rx),
        };
        let cfg = IfaceConfig::new(HardwareAddress::Ip);
        let mut smol_iface = Interface::new(cfg, &mut smol_dev, SmolInstant::from_millis(0));
        smol_iface.set_any_ip(true);
        smol_iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(IpAddress::Ipv4(Ipv4Address::new(10, 0, 2, 2)), 24));
        });
        let _ = smol_iface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Address::new(10, 0, 2, 2));

        let (connect_tx, connect_rx) = mpsc::channel();
        Self {
            guest_mac,
            on_rx,
            start,
            ip_id: 1,
            udp_flows: HashMap::new(),
            tcp_flows: HashMap::new(),
            tcp_connecting: HashMap::new(),
            connect_tx,
            connect_rx,
            smol_dev,
            smol_iface,
            smol_sockets: SocketSet::new(Vec::new()),
        }
    }

    fn now_smol(&self) -> SmolInstant {
        SmolInstant::from_millis(self.start.elapsed().as_millis() as i64)
    }

    fn next_ip_id(&mut self) -> u16 {
        let id = self.ip_id;
        self.ip_id = self.ip_id.wrapping_add(1);
        id
    }

    fn emit_eth(&self, ethertype: u16, payload: &[u8]) {
        let mut frame = Vec::with_capacity(ETH_HLEN + payload.len());
        frame.extend_from_slice(&self.guest_mac);
        frame.extend_from_slice(&GATEWAY_MAC);
        frame.extend_from_slice(&ethertype.to_be_bytes());
        frame.extend_from_slice(payload);
        (self.on_rx)(frame);
    }

    fn emit_ipv4(&mut self, proto: u8, src: Ipv4Addr, dst: Ipv4Addr, payload: &[u8]) {
        let total_len = 20 + payload.len();
        if total_len > u16::MAX as usize {
            return;
        }
        let mut ip = Vec::with_capacity(total_len);
        ip.push(0x45); // IPv4, IHL=5
        ip.push(0); // DSCP/ECN
        ip.extend_from_slice(&(total_len as u16).to_be_bytes());
        ip.extend_from_slice(&self.next_ip_id().to_be_bytes());
        ip.extend_from_slice(&[0x40, 0x00]); // Don't Fragment
        ip.push(64); // TTL
        ip.push(proto);
        ip.extend_from_slice(&[0, 0]); // checksum placeholder
        ip.extend_from_slice(&src.octets());
        ip.extend_from_slice(&dst.octets());
        let csum = internet_checksum(&ip[..20]);
        ip[10..12].copy_from_slice(&csum.to_be_bytes());
        ip.extend_from_slice(payload);
        self.emit_eth(ETH_TYPE_IPV4, &ip);
    }

    fn handle_guest_frame(&mut self, frame: &[u8]) {
        if frame.len() < ETH_HLEN {
            return;
        }
        // Learn guest MAC dynamically if the guest changed it.
        let src_mac = &frame[6..12];
        if src_mac != [0; 6] && src_mac[0] & 1 == 0 {
            self.guest_mac.copy_from_slice(src_mac);
            self.smol_dev.guest_mac.copy_from_slice(src_mac);
        }
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        log::debug!("net_nat: guest TX frame len={} ethertype={ethertype:#06x}", frame.len());
        let payload = &frame[ETH_HLEN..];
        match ethertype {
            ETH_TYPE_ARP => self.handle_arp(payload),
            ETH_TYPE_IPV4 => self.handle_ipv4(payload),
            _ => {}
        }
    }

    fn handle_arp(&self, arp: &[u8]) {
        if arp.len() < 28 {
            return;
        }
        let htype = u16::from_be_bytes([arp[0], arp[1]]);
        let ptype = u16::from_be_bytes([arp[2], arp[3]]);
        let hlen = arp[4];
        let plen = arp[5];
        let oper = u16::from_be_bytes([arp[6], arp[7]]);
        if htype != 1 || ptype != ETH_TYPE_IPV4 || hlen != 6 || plen != 4 || oper != 1 {
            return;
        }
        let sender_mac = &arp[8..14];
        let sender_ip = &arp[14..18];
        let target_ip = Ipv4Addr::new(arp[24], arp[25], arp[26], arp[27]);

        // Answer ARP for our virtual gateway and virtual DNS server.
        if target_ip != GATEWAY_IP && target_ip != DNS_IP {
            return;
        }

        let mut reply = [0u8; 28];
        reply[0..2].copy_from_slice(&1u16.to_be_bytes());
        reply[2..4].copy_from_slice(&ETH_TYPE_IPV4.to_be_bytes());
        reply[4] = 6;
        reply[5] = 4;
        reply[6..8].copy_from_slice(&2u16.to_be_bytes()); // ARP Reply
        reply[8..14].copy_from_slice(&GATEWAY_MAC);
        reply[14..18].copy_from_slice(&target_ip.octets());
        reply[18..24].copy_from_slice(sender_mac);
        reply[24..28].copy_from_slice(sender_ip);
        self.emit_eth(ETH_TYPE_ARP, &reply);
    }

    fn handle_ipv4(&mut self, ip: &[u8]) {
        if ip.len() < 20 || (ip[0] >> 4) != 4 {
            return;
        }
        let ihl = ((ip[0] & 0x0F) as usize) * 4;
        let total_len = u16::from_be_bytes([ip[2], ip[3]]) as usize;
        if ihl < 20 || total_len < ihl || total_len > ip.len() {
            return;
        }
        let proto = ip[9];
        let src_ip = Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]);
        let dst_ip = Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]);
        let payload = &ip[ihl..total_len];

        match proto {
            IP_PROTO_ICMP => self.handle_icmp(src_ip, dst_ip, payload),
            IP_PROTO_UDP => self.handle_udp(src_ip, dst_ip, payload),
            IP_PROTO_TCP => self.handle_tcp(src_ip, dst_ip, &ip[..total_len], payload),
            _ => {}
        }
    }

    fn handle_icmp(&mut self, src_ip: Ipv4Addr, dst_ip: Ipv4Addr, icmp: &[u8]) {
        if icmp.len() < 8 || icmp[0] != 8 || icmp[1] != 0 {
            return;
        }
        // Answer ping to the virtual gateway or DNS server immediately.
        if dst_ip != GATEWAY_IP && dst_ip != DNS_IP {
            return;
        }
        let mut reply = icmp.to_vec();
        reply[0] = 0; // Echo Reply
        reply[2] = 0;
        reply[3] = 0;
        let csum = internet_checksum(&reply);
        reply[2..4].copy_from_slice(&csum.to_be_bytes());
        self.emit_ipv4(IP_PROTO_ICMP, dst_ip, src_ip, &reply);
    }

    fn handle_udp(&mut self, src_ip: Ipv4Addr, dst_ip: Ipv4Addr, udp: &[u8]) {
        if udp.len() < 8 {
            return;
        }
        let src_port = u16::from_be_bytes([udp[0], udp[1]]);
        let dst_port = u16::from_be_bytes([udp[2], udp[3]]);
        let udp_len = u16::from_be_bytes([udp[4], udp[5]]) as usize;
        if udp_len < 8 || udp_len > udp.len() {
            return;
        }
        let data = &udp[8..udp_len];

        // Built-in DHCPv4 server (UDP 68 -> 67).
        if src_port == DHCP_CLIENT_PORT && dst_port == DHCP_SERVER_PORT {
            self.handle_dhcp(data);
            return;
        }
        // Don't forward broadcast/multicast traffic onto the host network.
        if dst_ip.is_broadcast() || dst_ip.is_multicast() {
            return;
        }

        let target = map_host_udp_target(dst_ip, dst_port);
        let key = FlowKey {
            guest_ip: if src_ip.is_unspecified() { GUEST_IP } else { src_ip },
            guest_port: src_port,
            remote_ip: dst_ip,
            remote_port: dst_port,
        };
        let now = Instant::now();
        if let Some(flow) = self.udp_flows.get_mut(&key) {
            flow.last_active = now;
            let _ = flow.socket.send_to(data, target);
            return;
        }
        match UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)) {
            Ok(sock) => {
                if sock.set_nonblocking(true).is_ok() {
                    let _ = sock.send_to(data, target);
                    self.udp_flows.insert(key, UdpFlow { socket: sock, last_active: now });
                }
            }
            Err(e) => log::debug!("net_nat: bind UDP socket failed: {e}"),
        }
    }

    fn handle_dhcp(&mut self, dhcp: &[u8]) {
        if dhcp.len() < 240 || dhcp[0] != 1 || dhcp[236..240] != DHCP_MAGIC {
            return;
        }
        let xid = &dhcp[4..8];
        let flags = &dhcp[10..12];
        let chaddr = &dhcp[28..44];

        // Find DHCP Message Type (option 53).
        let mut msg_type = None;
        let mut i = 240;
        while i < dhcp.len() {
            let opt = dhcp[i];
            if opt == 255 {
                break;
            }
            if opt == 0 {
                i += 1;
                continue;
            }
            if i + 1 >= dhcp.len() {
                break;
            }
            let len = dhcp[i + 1] as usize;
            if i + 2 + len > dhcp.len() {
                break;
            }
            if opt == 53 && len == 1 {
                msg_type = Some(dhcp[i + 2]);
            }
            i += 2 + len;
        }

        let reply_type = match msg_type {
            Some(1) => 2u8, // DHCPDISCOVER -> DHCPOFFER
            Some(3) => 5u8, // DHCPREQUEST  -> DHCPACK
            _ => return,
        };

        let mut resp = vec![0u8; 240];
        resp[0] = 2; // BOOTREPLY
        resp[1] = 1; // Ethernet
        resp[2] = 6; // MAC len
        resp[4..8].copy_from_slice(xid);
        resp[10..12].copy_from_slice(flags);
        resp[16..20].copy_from_slice(&GUEST_IP.octets()); // yiaddr
        resp[20..24].copy_from_slice(&GATEWAY_IP.octets()); // siaddr
        resp[28..44].copy_from_slice(chaddr);
        resp[236..240].copy_from_slice(&DHCP_MAGIC);

        // Options: 53 (Msg Type), 54 (Server ID), 51 (Lease Time), 1 (Mask), 3 (Router), 6 (DNS), 255 (End).
        resp.extend_from_slice(&[53, 1, reply_type]);
        resp.extend_from_slice(&[54, 4]);
        resp.extend_from_slice(&GATEWAY_IP.octets());
        resp.extend_from_slice(&[51, 4]);
        resp.extend_from_slice(&86_400u32.to_be_bytes());
        resp.extend_from_slice(&[1, 4]);
        resp.extend_from_slice(&SUBNET_MASK.octets());
        resp.extend_from_slice(&[3, 4]);
        resp.extend_from_slice(&GATEWAY_IP.octets());
        resp.extend_from_slice(&[6, 4]);
        resp.extend_from_slice(&DNS_IP.octets());
        resp.push(255);

        let dst_ip = if (u16::from_be_bytes([flags[0], flags[1]]) & 0x8000) != 0 {
            Ipv4Addr::BROADCAST
        } else {
            GUEST_IP
        };
        log::debug!("net_nat: DHCP reply type={reply_type} dst_ip={dst_ip} len={}", resp.len());
        self.emit_udp(GATEWAY_IP, DHCP_SERVER_PORT, dst_ip, DHCP_CLIENT_PORT, &resp);
    }

    fn emit_udp(&mut self, src_ip: Ipv4Addr, src_port: u16, dst_ip: Ipv4Addr, dst_port: u16, data: &[u8]) {
        let udp_len = 8 + data.len();
        if udp_len > u16::MAX as usize {
            return;
        }
        let mut udp = Vec::with_capacity(udp_len);
        udp.extend_from_slice(&src_port.to_be_bytes());
        udp.extend_from_slice(&dst_port.to_be_bytes());
        udp.extend_from_slice(&(udp_len as u16).to_be_bytes());
        udp.extend_from_slice(&[0, 0]);
        udp.extend_from_slice(data);
        let csum = udp_tcp_checksum(src_ip, dst_ip, IP_PROTO_UDP, &udp);
        let csum = if csum == 0 { 0xFFFF } else { csum };
        udp[6..8].copy_from_slice(&csum.to_be_bytes());
        self.emit_ipv4(IP_PROTO_UDP, src_ip, dst_ip, &udp);
    }

    fn emit_tcp_rst(&mut self, key: FlowKey, ack_num: u32) {
        let mut tcp = [0u8; 20];
        tcp[0..2].copy_from_slice(&key.remote_port.to_be_bytes());
        tcp[2..4].copy_from_slice(&key.guest_port.to_be_bytes());
        tcp[4..8].copy_from_slice(&0u32.to_be_bytes());
        tcp[8..12].copy_from_slice(&ack_num.to_be_bytes());
        tcp[12] = 0x50; // data offset = 5 (20 bytes)
        tcp[13] = 0x14; // RST | ACK
        let csum = udp_tcp_checksum(key.remote_ip, key.guest_ip, IP_PROTO_TCP, &tcp);
        tcp[16..18].copy_from_slice(&csum.to_be_bytes());
        self.emit_ipv4(IP_PROTO_TCP, key.remote_ip, key.guest_ip, &tcp);
    }

    fn handle_tcp(&mut self, src_ip: Ipv4Addr, dst_ip: Ipv4Addr, full_ip: &[u8], tcp: &[u8]) {
        if tcp.len() < 20 {
            return;
        }
        let src_port = u16::from_be_bytes([tcp[0], tcp[1]]);
        let dst_port = u16::from_be_bytes([tcp[2], tcp[3]]);
        let seq = u32::from_be_bytes([tcp[4], tcp[5], tcp[6], tcp[7]]);
        let flags = tcp[13];
        let is_syn = (flags & 0x02) != 0 && (flags & 0x10) == 0;

        let key = FlowKey {
            guest_ip: src_ip,
            guest_port: src_port,
            remote_ip: dst_ip,
            remote_port: dst_port,
        };

        if self.tcp_flows.contains_key(&key) {
            self.smol_dev.rx_queue.push_back(full_ip.to_vec());
            return;
        }

        if is_syn {
            if self.tcp_connecting.contains_key(&key) {
                // Retransmitted SYN while host connect is in flight; ignore duplicate.
                return;
            }
            self.tcp_connecting.insert(key, Instant::now());
            let target = map_host_tcp_target(dst_ip, dst_port);
            let tx = self.connect_tx.clone();
            let syn_ip_packet = full_ip.to_vec();
            let _ = thread::Builder::new().name("myvm-net-dial".into()).spawn(move || {
                match TcpStream::connect_timeout(&SocketAddr::V4(target), TCP_CONNECT_TIMEOUT) {
                    Ok(stream) => {
                        let _ = stream.set_nonblocking(true);
                        let _ = stream.set_nodelay(true);
                        let _ = tx.send(TcpConnectResult::Connected { key, syn_ip_packet, stream });
                    }
                    Err(e) => {
                        log::debug!("net_nat: TCP connect to {target} failed: {e}");
                        let _ = tx.send(TcpConnectResult::Failed { key, syn_seq: seq });
                    }
                }
            });
        } else if (flags & 0x04) == 0 {
            // Non-SYN packet for an unknown/closed flow: reply with RST.
            self.emit_tcp_rst(key, seq.wrapping_add(1));
        }
    }

    fn poll_io(&mut self) {
        // 1. Drain completed async host TCP connects.
        while let Ok(res) = self.connect_rx.try_recv() {
            match res {
                TcpConnectResult::Connected { key, syn_ip_packet, stream } => {
                    self.tcp_connecting.remove(&key);
                    let mut sock = SmolTcpSocket::new(
                        SmolTcpBuffer::new(vec![0u8; TCP_BUF_SIZE]),
                        SmolTcpBuffer::new(vec![0u8; TCP_BUF_SIZE]),
                    );
                    let listen_ep = IpListenEndpoint {
                        addr: Some(IpAddress::Ipv4(key.remote_ip)),
                        port: key.remote_port,
                    };
                    if sock.listen(listen_ep).is_ok() {
                        let handle = self.smol_sockets.add(sock);
                        self.tcp_flows.insert(
                            key,
                            ActiveTcpFlow {
                                handle,
                                stream,
                                host_eof: false,
                                guest_eof: false,
                                pending_to_host: VecDeque::new(),
                                pending_to_guest: VecDeque::new(),
                            },
                        );
                        self.smol_dev.rx_queue.push_back(syn_ip_packet);
                    }
                }
                TcpConnectResult::Failed { key, syn_seq } => {
                    self.tcp_connecting.remove(&key);
                    self.emit_tcp_rst(key, syn_seq.wrapping_add(1));
                }
            }
        }

        // 2. Poll smoltcp ingress/egress for any queued IP packets.
        let now = self.now_smol();
        self.smol_iface
            .poll(now, &mut self.smol_dev, &mut self.smol_sockets);

        // 3. Pump bytes between smoltcp sockets and non-blocking host TcpStreams.
        let mut to_remove = Vec::new();
        let mut scratch = [0u8; 16_384];
        for (&key, flow) in &mut self.tcp_flows {
            let sock = self.smol_sockets.get_mut::<SmolTcpSocket>(flow.handle);

            // Guest -> Host.
            if sock.can_recv() && flow.pending_to_host.len() < TCP_BUF_SIZE {
                let _ = sock.recv(|buf| {
                    flow.pending_to_host.extend(buf.iter().copied());
                    (buf.len(), ())
                });
            }
            while !flow.pending_to_host.is_empty() {
                let (head, _) = flow.pending_to_host.as_slices();
                match flow.stream.write(head) {
                    Ok(0) => break,
                    Ok(n) => {
                        flow.pending_to_host.drain(..n);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        flow.pending_to_host.clear();
                        sock.abort();
                        break;
                    }
                }
            }
            if !flow.guest_eof
                && matches!(sock.state(), TcpState::CloseWait | TcpState::LastAck | TcpState::Closed)
                && flow.pending_to_host.is_empty()
            {
                flow.guest_eof = true;
                let _ = flow.stream.shutdown(Shutdown::Write);
            }

            // Host -> Guest.
            if !flow.host_eof && flow.pending_to_guest.len() < TCP_BUF_SIZE {
                match flow.stream.read(&mut scratch) {
                    Ok(0) => {
                        flow.host_eof = true;
                    }
                    Ok(n) => {
                        flow.pending_to_guest.extend(&scratch[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => {
                        flow.host_eof = true;
                        sock.abort();
                    }
                }
            }
            while !flow.pending_to_guest.is_empty() && sock.can_send() {
                let (head, _) = flow.pending_to_guest.as_slices();
                match sock.send_slice(head) {
                    Ok(0) => break,
                    Ok(n) => {
                        flow.pending_to_guest.drain(..n);
                    }
                    Err(_) => break,
                }
            }
            if flow.host_eof && flow.pending_to_guest.is_empty() && sock.is_active() {
                sock.close();
            }

            if sock.state() == TcpState::Closed && !sock.is_listening() {
                to_remove.push((key, flow.handle));
            }
        }
        for (key, handle) in to_remove {
            self.tcp_flows.remove(&key);
            self.smol_sockets.remove(handle);
        }

        // Poll again so any newly queued guest-bound TCP segments emit immediately.
        let now = self.now_smol();
        self.smol_iface
            .poll(now, &mut self.smol_dev, &mut self.smol_sockets);

        // 4. Poll non-blocking host UDP sockets for responses.
        let now_inst = Instant::now();
        let mut udp_replies = Vec::new();
        let mut expired = Vec::new();
        for (&key, flow) in &mut self.udp_flows {
            loop {
                match flow.socket.recv_from(&mut scratch) {
                    Ok((n, _from)) => {
                        flow.last_active = now_inst;
                        udp_replies.push((key, scratch[..n].to_vec()));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
            if now_inst.duration_since(flow.last_active) > UDP_IDLE_TIMEOUT {
                expired.push(key);
            }
        }
        for key in expired {
            self.udp_flows.remove(&key);
        }
        for (key, data) in udp_replies {
            self.emit_udp(key.remote_ip, key.remote_port, key.guest_ip, key.guest_port, &data);
        }
    }
}

fn map_host_udp_target(dst_ip: Ipv4Addr, dst_port: u16) -> SocketAddrV4 {
    if dst_ip == DNS_IP && dst_port == 53 {
        UPSTREAM_DNS
    } else if dst_ip == GATEWAY_IP {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, dst_port)
    } else {
        SocketAddrV4::new(dst_ip, dst_port)
    }
}

fn map_host_tcp_target(dst_ip: Ipv4Addr, dst_port: u16) -> SocketAddrV4 {
    if dst_ip == DNS_IP && dst_port == 53 {
        UPSTREAM_DNS
    } else if dst_ip == GATEWAY_IP {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, dst_port)
    } else {
        SocketAddrV4::new(dst_ip, dst_port)
    }
}

fn run_worker(guest_mac: [u8; 6], rx: Receiver<NetMsg>, on_rx: FrameRxCallback) {
    let mut engine = NatEngine::new(guest_mac, on_rx);
    loop {
        let timeout = if engine.tcp_flows.is_empty()
            && engine.udp_flows.is_empty()
            && engine.tcp_connecting.is_empty()
        {
            Duration::from_millis(20)
        } else {
            WORKER_TICK
        };
        match rx.recv_timeout(timeout) {
            Ok(NetMsg::GuestFrame(frame)) => {
                engine.handle_guest_frame(&frame);
                while let Ok(msg) = rx.try_recv() {
                    match msg {
                        NetMsg::GuestFrame(f) => engine.handle_guest_frame(&f),
                        NetMsg::Shutdown => return,
                    }
                }
            }
            Ok(NetMsg::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
        engine.poll_io();
    }
}

/// Standard RFC 1071 one's-complement checksum.
pub(crate) fn internet_checksum(data: &[u8]) -> u16 {
    let mut sum = checksum_acc(data);
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

pub(crate) fn udp_tcp_checksum(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, segment: &[u8]) -> u16 {
    let mut pseudo = [0u8; 12];
    pseudo[0..4].copy_from_slice(&src.octets());
    pseudo[4..8].copy_from_slice(&dst.octets());
    pseudo[9] = proto;
    pseudo[10..12].copy_from_slice(&(segment.len() as u16).to_be_bytes());
    let mut sum = checksum_acc(&pseudo) + checksum_acc(segment);
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

fn checksum_acc(data: &[u8]) -> u32 {
    let mut sum: u32 = 0;
    let (chunks, rem) = data.as_chunks::<2>();
    for &[hi, lo] in chunks {
        sum += u32::from(u16::from_be_bytes([hi, lo]));
    }
    if let Some(&last) = rem.first() {
        sum += u32::from(last) << 8;
    }
    sum
}

/// Helper for building a dummy endpoint check in tests.
#[allow(dead_code)]
fn _assert_endpoint_type(_: IpEndpoint) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn build_eth_ipv4(src_mac: [u8; 6], dst_mac: [u8; 6], proto: u8, src: Ipv4Addr, dst: Ipv4Addr, payload: &[u8]) -> Vec<u8> {
        let total_len = (20 + payload.len()) as u16;
        let mut ip = vec![0x45, 0];
        ip.extend_from_slice(&total_len.to_be_bytes());
        ip.extend_from_slice(&1u16.to_be_bytes());
        ip.extend_from_slice(&[0x40, 0x00, 64, proto, 0, 0]);
        ip.extend_from_slice(&src.octets());
        ip.extend_from_slice(&dst.octets());
        let csum = internet_checksum(&ip[..20]);
        ip[10..12].copy_from_slice(&csum.to_be_bytes());
        ip.extend_from_slice(payload);

        let mut frame = Vec::with_capacity(ETH_HLEN + ip.len());
        frame.extend_from_slice(&dst_mac);
        frame.extend_from_slice(&src_mac);
        frame.extend_from_slice(&ETH_TYPE_IPV4.to_be_bytes());
        frame.extend_from_slice(&ip);
        frame
    }

    fn build_udp_frame(src: Ipv4Addr, sp: u16, dst: Ipv4Addr, dp: u16, data: &[u8]) -> Vec<u8> {
        let len = (8 + data.len()) as u16;
        let mut udp = Vec::with_capacity(len as usize);
        udp.extend_from_slice(&sp.to_be_bytes());
        udp.extend_from_slice(&dp.to_be_bytes());
        udp.extend_from_slice(&len.to_be_bytes());
        udp.extend_from_slice(&[0, 0]);
        udp.extend_from_slice(data);
        let csum = udp_tcp_checksum(src, dst, IP_PROTO_UDP, &udp);
        udp[6..8].copy_from_slice(&csum.to_be_bytes());
        build_eth_ipv4(DEFAULT_GUEST_MAC, GATEWAY_MAC, IP_PROTO_UDP, src, dst, &udp)
    }

    #[test]
    fn arp_dhcp_and_icmp_ping_work_offline() {
        let (rx_tx, rx_rx) = mpsc::channel::<Vec<u8>>();
        let nat = UserNet::start(DEFAULT_GUEST_MAC, Arc::new(move |f| { let _ = rx_tx.send(f); })).unwrap();

        // 1. ARP request for 10.0.2.2
        let mut arp = vec![0u8; ETH_HLEN + 28];
        arp[0..6].copy_from_slice(&[0xFF; 6]);
        arp[6..12].copy_from_slice(&DEFAULT_GUEST_MAC);
        arp[12..14].copy_from_slice(&ETH_TYPE_ARP.to_be_bytes());
        let a = &mut arp[ETH_HLEN..];
        a[0..2].copy_from_slice(&1u16.to_be_bytes());
        a[2..4].copy_from_slice(&ETH_TYPE_IPV4.to_be_bytes());
        a[4] = 6;
        a[5] = 4;
        a[6..8].copy_from_slice(&1u16.to_be_bytes());
        a[8..14].copy_from_slice(&DEFAULT_GUEST_MAC);
        a[14..18].copy_from_slice(&GUEST_IP.octets());
        a[24..28].copy_from_slice(&GATEWAY_IP.octets());
        nat.send_guest_frame(arp);

        let reply = rx_rx.recv_timeout(Duration::from_secs(2)).expect("ARP reply");
        assert_eq!(&reply[12..14], &ETH_TYPE_ARP.to_be_bytes());
        assert_eq!(&reply[ETH_HLEN + 6..ETH_HLEN + 8], &2u16.to_be_bytes());
        assert_eq!(&reply[ETH_HLEN + 8..ETH_HLEN + 14], &GATEWAY_MAC);

        // 2. DHCPDISCOVER -> DHCPOFFER (10.0.2.15)
        let mut dhcp = vec![0u8; 244];
        dhcp[0] = 1;
        dhcp[1] = 1;
        dhcp[2] = 6;
        dhcp[4..8].copy_from_slice(&0x1122_3344u32.to_be_bytes());
        dhcp[28..34].copy_from_slice(&DEFAULT_GUEST_MAC);
        dhcp[236..240].copy_from_slice(&DHCP_MAGIC);
        dhcp[240..244].copy_from_slice(&[53, 1, 1, 255]);
        nat.send_guest_frame(build_udp_frame(
            Ipv4Addr::UNSPECIFIED,
            DHCP_CLIENT_PORT,
            Ipv4Addr::BROADCAST,
            DHCP_SERVER_PORT,
            &dhcp,
        ));

        let offer = rx_rx.recv_timeout(Duration::from_secs(2)).expect("DHCP offer");
        let dhcp_off = ETH_HLEN + 20 + 8;
        assert_eq!(offer[dhcp_off], 2); // BOOTREPLY
        assert_eq!(&offer[dhcp_off + 16..dhcp_off + 20], &GUEST_IP.octets());

        // 3. ICMP Echo Request -> Echo Reply
        let mut icmp = vec![8, 0, 0, 0, 0x12, 0x34, 0x00, 0x01, b'p', b'i', b'n', b'g'];
        let csum = internet_checksum(&icmp);
        icmp[2..4].copy_from_slice(&csum.to_be_bytes());
        nat.send_guest_frame(build_eth_ipv4(
            DEFAULT_GUEST_MAC,
            GATEWAY_MAC,
            IP_PROTO_ICMP,
            GUEST_IP,
            GATEWAY_IP,
            &icmp,
        ));

        let pong = rx_rx.recv_timeout(Duration::from_secs(2)).expect("ICMP reply");
        let icmp_off = ETH_HLEN + 20;
        assert_eq!(pong[icmp_off], 0); // Echo Reply
        assert_eq!(&pong[icmp_off + 8..icmp_off + 12], b"ping");
        assert_eq!(internet_checksum(&pong[icmp_off..]), 0);
    }

    #[test]
    fn udp_and_tcp_nat_proxy_round_trip_via_gateway_to_host_localhost() {
        // 1. Local UDP echo server on 127.0.0.1
        let udp_srv = UdpSocket::bind("127.0.0.1:0").unwrap();
        let udp_port = udp_srv.local_addr().unwrap().port();
        let udp_thread = thread::spawn(move || {
            let mut buf = [0u8; 128];
            let (n, peer) = udp_srv.recv_from(&mut buf).unwrap();
            udp_srv.send_to(&buf[..n], peer).unwrap();
        });

        let (rx_tx, rx_rx) = mpsc::channel::<Vec<u8>>();
        let nat = UserNet::start(DEFAULT_GUEST_MAC, Arc::new(move |f| { let _ = rx_tx.send(f); })).unwrap();
        nat.send_guest_frame(build_udp_frame(GUEST_IP, 40000, GATEWAY_IP, udp_port, b"udp-ok"));
        let udp_reply = rx_rx.recv_timeout(Duration::from_secs(2)).expect("UDP NAT reply");
        assert_eq!(&udp_reply[ETH_HLEN + 20 + 8..], b"udp-ok");
        udp_thread.join().unwrap();

        // 2. Local TCP echo server on 127.0.0.1
        let tcp_srv = TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp_port = tcp_srv.local_addr().unwrap().port();
        let tcp_thread = thread::spawn(move || {
            let (mut s, _) = tcp_srv.accept().unwrap();
            let mut buf = [0u8; 64];
            let n = s.read(&mut buf).unwrap();
            s.write_all(&buf[..n]).unwrap();
        });

        // Drive guest-side TCP using a second smoltcp Interface connected to `nat`!
        let mut guest_dev = VirtualIpDevice {
            rx_queue: VecDeque::new(),
            guest_mac: GATEWAY_MAC,
            on_rx: Arc::new(|_| {}),
        };
        let mut guest_iface = Interface::new(
            IfaceConfig::new(HardwareAddress::Ip),
            &mut guest_dev,
            SmolInstant::from_millis(0),
        );
        guest_iface.update_ip_addrs(|a| {
            let _ = a.push(IpCidr::new(IpAddress::Ipv4(GUEST_IP), 24));
        });
        let _ = guest_iface
            .routes_mut()
            .add_default_ipv4_route(GATEWAY_IP);

        let mut guest_sockets = SocketSet::new(Vec::new());
        let gsock = SmolTcpSocket::new(
            SmolTcpBuffer::new(vec![0u8; 4096]),
            SmolTcpBuffer::new(vec![0u8; 4096]),
        );
        let gh = guest_sockets.add(gsock);
        guest_sockets
            .get_mut::<SmolTcpSocket>(gh)
            .connect(
                guest_iface.context(),
                (IpAddress::Ipv4(GATEWAY_IP), tcp_port),
                45000,
            )
            .unwrap();

        // Intercept frames emitted by guest_dev and forward them into `nat`.
        let (gtx, grx) = mpsc::channel::<Vec<u8>>();
        guest_dev.on_rx = Arc::new(move |mut f| {
            // Swap MACs so it looks like guest -> gateway.
            f[0..6].copy_from_slice(&GATEWAY_MAC);
            f[6..12].copy_from_slice(&DEFAULT_GUEST_MAC);
            let _ = gtx.send(f);
        });

        let start = Instant::now();
        let mut sent = false;
        let mut echoed = Vec::new();
        while echoed.len() < 11 && start.elapsed() < Duration::from_secs(3) {
            while let Ok(frame) = rx_rx.try_recv() {
                if frame.len() > ETH_HLEN && u16::from_be_bytes([frame[12], frame[13]]) == ETH_TYPE_IPV4 {
                    guest_dev.rx_queue.push_back(frame[ETH_HLEN..].to_vec());
                }
            }
            let now = SmolInstant::from_millis(start.elapsed().as_millis() as i64);
            guest_iface.poll(now, &mut guest_dev, &mut guest_sockets);
            while let Ok(f) = grx.try_recv() {
                nat.send_guest_frame(f);
            }
            let s = guest_sockets.get_mut::<SmolTcpSocket>(gh);
            if !sent && s.can_send() {
                s.send_slice(b"hello-nat!!").unwrap();
                sent = true;
            }
            if s.can_recv() {
                let _ = s.recv(|b| {
                    echoed.extend_from_slice(b);
                    (b.len(), ())
                });
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(echoed, b"hello-nat!!");
        tcp_thread.join().unwrap();
    }
}
