//! Fuzz-style robustness: random byte buffers, random well-framed garbage and
//! truncated or corrupted valid messages are fed to `serve_connection`. The
//! test passes if nothing panics and every session returns.

mod common;

use std::io::{self, Cursor, Read, Write};
use std::sync::Arc;

use common::*;
use p9::{Config, serve_connection};

/// In-memory stream: reads the prepared input, collects writes.
struct Feed {
    input: Cursor<Vec<u8>>,
    output: Vec<u8>,
}

impl Read for Feed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.input.read(buf)
    }
}

impl Write for Feed {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.output.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn run(config: &Arc<Config>, input: Vec<u8>) {
    let feed = Feed {
        input: Cursor::new(input),
        output: Vec::new(),
    };
    // Any Ok or Err is acceptable; a panic would fail the test.
    let _ = serve_connection(Arc::clone(config), feed);
}

/// xorshift64* with a fixed seed, so failures reproduce.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next_u64() as u8).collect()
    }
}

const KNOWN_TYPES: &[u8] = &[
    8, 12, 14, 16, 18, 22, 24, 26, 30, 32, 40, 50, 52, 54, 70, 72, 74, 76, 100, 102, 104, 108,
    110, 116, 118, 120, 122,
];

const NAMES: &[&str] = &[
    "", ".", "..", "a", "f000", "sub", "dir/x", "CON", "a\u{0}b", "x", "zzzz", "..", "\u{e9}t\u{e9}",
];

/// A body built from random pieces, biased towards plausible field values.
fn structured_body(rng: &mut Rng) -> Vec<u8> {
    let mut b = B::new();
    for _ in 0..1 + rng.below(8) {
        b = match rng.below(6) {
            0 => b.u32(rng.below(6) as u32),
            1 => b.u64(rng.below(6)),
            2 => b.u8(rng.below(256) as u8),
            3 => b.u16(rng.below(20) as u16),
            4 => b.s(NAMES[rng.below(NAMES.len() as u64) as usize]),
            _ => {
                let n = rng.below(12) as usize;
                b.raw(&rng.bytes(n))
            }
        };
    }
    b.0
}

fn random_message(rng: &mut Rng) -> Vec<u8> {
    let ty = if rng.below(4) == 0 {
        rng.below(256) as u8
    } else {
        KNOWN_TYPES[rng.below(KNOWN_TYPES.len() as u64) as usize]
    };
    let body = if rng.below(2) == 0 {
        let n = rng.below(64) as usize;
        rng.bytes(n)
    } else {
        structured_body(rng)
    };
    let tag = rng.next_u64() as u16;
    let mut msg = frame(ty, tag, &body);
    match rng.below(10) {
        // Lying headers: too small, too large or random.
        0 => msg[0..4].copy_from_slice(&(rng.below(7) as u32).to_le_bytes()),
        1 => msg[0..4].copy_from_slice(&(rng.next_u64() as u32).to_le_bytes()),
        2 => {
            let len = msg.len() as u32 + rng.below(40) as u32;
            msg[0..4].copy_from_slice(&len.to_le_bytes());
        }
        _ => {}
    }
    msg
}

fn version_and_attach() -> Vec<u8> {
    let mut v = frame(TVERSION, 0, &B::new().u32(8192).s("9P2000.L").0);
    v.extend(frame(TATTACH, 1, &B::new().u32(0).u32(NOFID).s("u").s(TOKEN).u32(0).0));
    v
}

#[test]
fn two_thousand_random_buffers_never_panic() {
    let dir = TestDir::new("fuzz-random");
    std::fs::write(dir.path.join("f000"), b"seed data").unwrap();
    std::fs::create_dir(dir.path.join("sub")).unwrap();
    let config = config(&dir.path);
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);

    for i in 0..2000 {
        let input = if i % 5 == 0 {
            // Raw noise.
            let n = rng.below(300) as usize;
            rng.bytes(n)
        } else {
            // Mostly a valid session prefix, then random messages.
            let mut stream = if i % 2 == 0 {
                version_and_attach()
            } else {
                Vec::new()
            };
            for _ in 0..1 + rng.below(4) {
                stream.extend(random_message(&mut rng));
            }
            stream
        };
        run(&config, input);
    }
}

#[test]
fn truncated_and_corrupted_valid_messages_never_panic() {
    let dir = TestDir::new("fuzz-trunc");
    std::fs::write(dir.path.join("f000"), b"seed data").unwrap();
    std::fs::create_dir(dir.path.join("sub")).unwrap();
    let config = config(&dir.path);
    let prefix = version_and_attach();

    let valid: Vec<Vec<u8>> = vec![
        frame(TWALK, 2, &B::new().u32(0).u32(1).u16(2).s("sub").s("f000").0),
        frame(TLOPEN, 3, &B::new().u32(1).u32(0).0),
        frame(TLCREATE, 4, &B::new().u32(0).s("new").u32(O_RDWR | O_CREAT).u32(0o644).u32(0).0),
        frame(TWRITE, 5, &B::new().u32(1).u64(0).u32(3).raw(b"abc").0),
        frame(TREAD, 6, &B::new().u32(1).u64(0).u32(10).0),
        frame(TREADDIR, 7, &B::new().u32(0).u64(0).u32(256).0),
        frame(TSETATTR, 8, &B::new().u32(1).u32(0x08).u32(0).u32(0).u32(0).u64(1).u64(0).u64(0).u64(0).u64(0).0),
        frame(TRENAMEAT, 9, &B::new().u32(0).s("f000").u32(0).s("g").0),
        frame(TUNLINKAT, 10, &B::new().u32(0).s("g").u32(0).0),
        frame(TMKDIR, 11, &B::new().u32(0).s("d").u32(0o755).u32(0).0),
        frame(TGETATTR, 12, &B::new().u32(0).u64(0x7ff).0),
        frame(TSTATFS, 13, &B::new().u32(0).0),
        frame(TLOCK, 14, &B::new().u32(0).u8(0).u32(0).u64(0).u64(0).u32(0).s("c").0),
        frame(TGETLOCK, 15, &B::new().u32(0).u8(0).u64(0).u64(0).u32(0).s("c").0),
        frame(TCLUNK, 16, &B::new().u32(1).0),
        frame(TREMOVE, 17, &B::new().u32(1).0),
        frame(TFSYNC, 18, &B::new().u32(0).u32(0).0),
        frame(TFLUSH, 19, &B::new().u16(2).0),
    ];

    for msg in &valid {
        // Every truncation, as the peer's stream ending early.
        for cut in 0..msg.len() {
            let mut stream = prefix.clone();
            stream.extend_from_slice(&msg[..cut]);
            run(&config, stream);
        }
        // Every truncation with a header that matches the cut: a short body.
        for cut in 7..msg.len() {
            let mut m = msg[..cut].to_vec();
            m[0..4].copy_from_slice(&(cut as u32).to_le_bytes());
            let mut stream = prefix.clone();
            stream.extend(m);
            run(&config, stream);
        }
        // Each body byte forced to 0xFF, which blows up length prefixes and counts.
        for at in 7..msg.len() {
            let mut m = msg.clone();
            m[at] = 0xFF;
            let mut stream = prefix.clone();
            stream.extend(m);
            run(&config, stream);
        }
    }
}
