//! Host COM / serial port enumeration and non-blocking passthrough bridge
//! for attaching a host serial port, TCP stream, or loopback wire to a guest
//! [`Serial16550`] UART (typically COM2 at `0x2F8`, IRQ 3).
//!
//! All blocking host I/O runs on dedicated TX and RX worker threads so guest
//! vCPU threads never stall on serial hardware.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::irq::IrqLine;
use crate::uart::{Serial16550, SerialLineConfig, SerialParity};

const DEFAULT_BAUD: u32 = 115_200;
const RX_POLL_TIMEOUT: Duration = Duration::from_millis(50);

/// Summary of one host serial port returned by [`list_host_serial_ports`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSerialInfo {
    pub name: String,
    pub port_type: String,
    pub detail: Option<String>,
}

/// Enumerate host COM / serial ports via `serialport`.
pub fn list_host_serial_ports() -> io::Result<Vec<HostSerialInfo>> {
    let ports = serialport::available_ports().map_err(|e| io::Error::other(e.to_string()))?;
    let mut out = Vec::with_capacity(ports.len());
    for p in ports {
        let (port_type, detail) = match p.port_type {
            serialport::SerialPortType::UsbPort(u) => {
                let mut parts = Vec::new();
                parts.push(format!("{:04x}:{:04x}", u.vid, u.pid));
                if let Some(prod) = u.product {
                    parts.push(prod);
                } else if let Some(mfr) = u.manufacturer {
                    parts.push(mfr);
                }
                ("USB".to_owned(), Some(parts.join(" ")))
            }
            serialport::SerialPortType::PciPort => ("PCI".to_owned(), None),
            serialport::SerialPortType::BluetoothPort => ("Bluetooth".to_owned(), None),
            serialport::SerialPortType::Unknown => ("Native".to_owned(), None),
        };
        out.push(HostSerialInfo { name: p.port_name, port_type, detail });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Target backend for a guest serial port (e.g. `--com2`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SerialSpec {
    /// Physical or USB-to-serial host COM port (`COM3`, `COM3:115200`, `/dev/ttyUSB0:9600`).
    HostPort { name: String, baud_rate: u32 },
    /// Async internal loopback wire (TX feeds back into RX via a background thread).
    Loopback,
    /// Connect to a TCP endpoint (`tcp:127.0.0.1:4444`).
    TcpConnect(String),
}

impl SerialSpec {
    /// Parse a CLI `--com2` argument.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        if s.is_empty() {
            return Err("serial target cannot be empty".to_owned());
        }
        if s.eq_ignore_ascii_case("loopback") {
            return Ok(Self::Loopback);
        }
        if let Some(addr) = s.strip_prefix("tcp:") {
            if addr.is_empty() {
                return Err("tcp serial target needs host:port (e.g. tcp:127.0.0.1:4444)".to_owned());
            }
            return Ok(Self::TcpConnect(addr.to_owned()));
        }
        // Optional `:baud` suffix, e.g. `COM3:115200` or `/dev/ttyUSB0:57600`.
        if let Some((name, baud_str)) = s.rsplit_once(':')
            && !name.is_empty()
            && baud_str.chars().all(|c| c.is_ascii_digit())
            && !baud_str.is_empty()
        {
            let baud_rate: u32 = baud_str
                .parse()
                .ok()
                .filter(|&b| b > 0)
                .ok_or_else(|| format!("invalid baud rate '{baud_str}' in '{raw}'"))?;
            return Ok(Self::HostPort { name: name.to_owned(), baud_rate });
        }
        Ok(Self::HostPort { name: s.to_owned(), baud_rate: DEFAULT_BAUD })
    }
}

impl fmt::Display for SerialSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HostPort { name, baud_rate } => write!(f, "{name}:{baud_rate}"),
            Self::Loopback => write!(f, "loopback"),
            Self::TcpConnect(addr) => write!(f, "tcp:{addr}"),
        }
    }
}

enum TxMsg {
    Bytes(Vec<u8>),
    LineConfig(SerialLineConfig),
    Shutdown,
}

struct ChannelSink(Sender<TxMsg>);

impl Write for ChannelSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !buf.is_empty() {
            let _ = self.0.send(TxMsg::Bytes(buf.to_vec()));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Owns the background TX/RX threads for a passthrough UART and shuts them down
/// cleanly on drop.
pub struct SerialBridge {
    stop: Arc<AtomicBool>,
    tx: Sender<TxMsg>,
    threads: Vec<JoinHandle<()>>,
}

impl SerialBridge {
    /// Create a [`Serial16550`] wired to `irq` and backed by `spec`.
    pub fn open(spec: &SerialSpec, irq: Arc<dyn IrqLine>) -> io::Result<(Arc<Serial16550>, Self)> {
        let (tx, rx) = mpsc::channel::<TxMsg>();
        let uart = Arc::new(Serial16550::new_with_irq(Box::new(ChannelSink(tx.clone())), irq));
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();

        match spec {
            SerialSpec::Loopback => {
                let uart_rx = Arc::clone(&uart);
                let handle = thread::Builder::new()
                    .name("myvm-com2-loop".into())
                    .spawn(move || {
                        while let Ok(msg) = rx.recv() {
                            match msg {
                                TxMsg::Bytes(bytes) => uart_rx.push_rx(&bytes),
                                TxMsg::LineConfig(_) => {}
                                TxMsg::Shutdown => break,
                            }
                        }
                    })?;
                threads.push(handle);
            }
            SerialSpec::HostPort { name, baud_rate } => {
                let mut tx_port = serialport::new(name, *baud_rate)
                    .timeout(RX_POLL_TIMEOUT)
                    .open()
                    .map_err(|e| io::Error::other(format!("open serial port {name}: {e}")))?;
                let mut rx_port = tx_port
                    .try_clone()
                    .map_err(|e| io::Error::other(format!("clone serial port {name}: {e}")))?;

                let tx_cfg = tx.clone();
                uart.set_line_config_callback(Box::new(move |cfg| {
                    let _ = tx_cfg.send(TxMsg::LineConfig(cfg));
                }));

                let tx_name = name.clone();
                let tx_handle = thread::Builder::new()
                    .name(format!("myvm-com-tx-{name}"))
                    .spawn(move || {
                        while let Ok(msg) = rx.recv() {
                            match msg {
                                TxMsg::Bytes(bytes) => {
                                    if let Err(e) = tx_port.write_all(&bytes) {
                                        log::warn!("serial TX {tx_name}: {e}");
                                    }
                                }
                                TxMsg::LineConfig(cfg) => {
                                    apply_serial_config(&mut *tx_port, &tx_name, cfg);
                                }
                                TxMsg::Shutdown => break,
                            }
                        }
                    })?;
                threads.push(tx_handle);

                let stop_rx = Arc::clone(&stop);
                let uart_rx = Arc::clone(&uart);
                let rx_name = name.clone();
                let rx_handle = thread::Builder::new()
                    .name(format!("myvm-com-rx-{name}"))
                    .spawn(move || {
                        let mut buf = [0u8; 256];
                        while !stop_rx.load(Ordering::Acquire) {
                            match rx_port.read(&mut buf) {
                                Ok(0) => {}
                                Ok(n) => uart_rx.push_rx(&buf[..n]),
                                Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
                                Err(e) => {
                                    log::warn!("serial RX {rx_name}: {e}");
                                    thread::sleep(RX_POLL_TIMEOUT);
                                }
                            }
                        }
                    })?;
                threads.push(rx_handle);
            }
            SerialSpec::TcpConnect(addr) => {
                let mut tx_stream = TcpStream::connect(addr)?;
                tx_stream.set_nodelay(true).ok();
                let mut rx_stream = tx_stream.try_clone()?;
                rx_stream.set_read_timeout(Some(RX_POLL_TIMEOUT))?;

                let tx_addr = addr.clone();
                let tx_handle = thread::Builder::new()
                    .name("myvm-com-tcp-tx".into())
                    .spawn(move || {
                        while let Ok(msg) = rx.recv() {
                            match msg {
                                TxMsg::Bytes(bytes) => {
                                    if let Err(e) = tx_stream.write_all(&bytes) {
                                        log::warn!("serial TCP TX {tx_addr}: {e}");
                                        break;
                                    }
                                }
                                TxMsg::LineConfig(_) => {}
                                TxMsg::Shutdown => break,
                            }
                        }
                    })?;
                threads.push(tx_handle);

                let stop_rx = Arc::clone(&stop);
                let uart_rx = Arc::clone(&uart);
                let rx_handle = thread::Builder::new()
                    .name("myvm-com-tcp-rx".into())
                    .spawn(move || {
                        let mut buf = [0u8; 256];
                        while !stop_rx.load(Ordering::Acquire) {
                            match rx_stream.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => uart_rx.push_rx(&buf[..n]),
                                Err(e)
                                    if e.kind() == io::ErrorKind::TimedOut
                                        || e.kind() == io::ErrorKind::WouldBlock => {}
                                Err(_) => break,
                            }
                        }
                    })?;
                threads.push(rx_handle);
            }
        }

        Ok((uart, Self { stop, tx, threads }))
    }
}

impl Drop for SerialBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.tx.send(TxMsg::Shutdown);
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

fn apply_serial_config(port: &mut dyn serialport::SerialPort, name: &str, cfg: SerialLineConfig) {
    if let Err(e) = port.set_baud_rate(cfg.baud_rate) {
        log::debug!("serial {name}: set_baud_rate({}) failed: {e}", cfg.baud_rate);
    }
    let data_bits = match cfg.data_bits {
        5 => serialport::DataBits::Five,
        6 => serialport::DataBits::Six,
        7 => serialport::DataBits::Seven,
        _ => serialport::DataBits::Eight,
    };
    let _ = port.set_data_bits(data_bits);
    let stop_bits = if cfg.stop_bits >= 2 {
        serialport::StopBits::Two
    } else {
        serialport::StopBits::One
    };
    let _ = port.set_stop_bits(stop_bits);
    let parity = match cfg.parity {
        SerialParity::None => serialport::Parity::None,
        SerialParity::Odd => serialport::Parity::Odd,
        SerialParity::Even => serialport::Parity::Even,
        SerialParity::Mark | SerialParity::Space => serialport::Parity::None,
    };
    let _ = port.set_parity(parity);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PioDevice;
    use crate::irq::NullLine;

    #[test]
    fn serial_spec_parses_host_loopback_and_tcp() {
        assert_eq!(SerialSpec::parse("loopback").unwrap(), SerialSpec::Loopback);
        assert_eq!(
            SerialSpec::parse("COM3").unwrap(),
            SerialSpec::HostPort { name: "COM3".into(), baud_rate: 115_200 }
        );
        assert_eq!(
            SerialSpec::parse("COM4:9600").unwrap(),
            SerialSpec::HostPort { name: "COM4".into(), baud_rate: 9600 }
        );
        assert_eq!(
            SerialSpec::parse("tcp:127.0.0.1:4444").unwrap(),
            SerialSpec::TcpConnect("127.0.0.1:4444".into())
        );
        assert!(SerialSpec::parse("").is_err());
        assert!(SerialSpec::parse("tcp:").is_err());
        assert!(SerialSpec::parse("COM3:0").is_err());
    }

    #[test]
    fn loopback_bridge_echoes_tx_bytes_into_rx_fifo() {
        let (uart, _bridge) = SerialBridge::open(&SerialSpec::Loopback, Arc::new(NullLine)).unwrap();
        for &b in b"hello" {
            uart.write(0, &[b]);
        }

        let mut got = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while got.len() < 5 && std::time::Instant::now() < deadline {
            let mut lsr = [0u8];
            uart.read(5, &mut lsr);
            if lsr[0] & 0x01 != 0 {
                let mut b = [0u8];
                uart.read(0, &mut b);
                got.push(b[0]);
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(got, b"hello");
    }

    #[test]
    fn list_host_serial_ports_succeeds_without_elevation() {
        let ports = list_host_serial_ports().expect("list_host_serial_ports");
        eprintln!("Found {} host serial port(s): {ports:?}", ports.len());
    }
}
