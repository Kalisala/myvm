//! `serve` over a real loopback TCP socket: a session works end to end and the
//! stop flag ends the accept loop.

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use common::*;

fn read_frame(stream: &mut TcpStream) -> (u8, u16, Vec<u8>) {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).unwrap();
    let size = u32::from_le_bytes(header) as usize;
    let mut rest = vec![0u8; size - 4];
    stream.read_exact(&mut rest).unwrap();
    (rest[0], u16::from_le_bytes([rest[1], rest[2]]), rest[3..].to_vec())
}

#[test]
fn loopback_session_works_and_stop_flag_ends_the_server() {
    let dir = TestDir::new("tcp");
    std::fs::write(dir.path.join("net.txt"), b"over tcp").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let cfg = config(&dir.path);
    let server = {
        let stop = Arc::clone(&stop);
        thread::spawn(move || p9::serve(listener, cfg, stop))
    };

    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(&frame(TVERSION, 1, &B::new().u32(8192).s("9P2000.L").0))
        .unwrap();
    let (ty, tag, body) = read_frame(&mut s);
    assert_eq!((ty, tag), (101, 1));
    // Body: msize[4] version[s]; the string starts after its 2-byte length.
    assert_eq!(&body[6..6 + 8], b"9P2000.L");

    s.write_all(&frame(
        TATTACH,
        2,
        &B::new().u32(0).u32(NOFID).s("u").s(TOKEN).u32(0).0,
    ))
    .unwrap();
    assert_eq!(read_frame(&mut s).0, 105, "Rattach");

    s.write_all(&frame(
        TWALK,
        3,
        &B::new().u32(0).u32(1).u16(1).s("net.txt").0,
    ))
    .unwrap();
    assert_eq!(read_frame(&mut s).0, 111, "Rwalk");
    s.write_all(&frame(TLOPEN, 4, &B::new().u32(1).u32(0).0))
        .unwrap();
    assert_eq!(read_frame(&mut s).0, 13, "Rlopen");
    s.write_all(&frame(TREAD, 5, &B::new().u32(1).u64(0).u32(100).0))
        .unwrap();
    let (ty, _, body) = read_frame(&mut s);
    assert_eq!(ty, 117, "Rread");
    assert_eq!(&body[4..], b"over tcp");
    drop(s);

    let started = Instant::now();
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "stop must be honoured within the accept poll interval"
    );
}
