//! Shared test helpers: an in-memory duplex pipe, a small 9P2000.L client and
//! a temporary directory guard. Each integration-test binary uses a subset, so
//! dead-code warnings are allowed here.
#![allow(dead_code)]

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use p9::{Config, serve_connection};

pub const TOKEN: &str = "test-token";
pub const NOFID: u32 = u32::MAX;

// Message numbers used by the tests.
pub const TLERROR_R: u8 = 7;
pub const TSTATFS: u8 = 8;
pub const TLOPEN: u8 = 12;
pub const TLCREATE: u8 = 14;
pub const TSYMLINK: u8 = 16;
pub const TMKNOD: u8 = 18;
pub const TREADLINK: u8 = 22;
pub const TGETATTR: u8 = 24;
pub const TSETATTR: u8 = 26;
pub const TXATTRWALK: u8 = 30;
pub const TXATTRCREATE: u8 = 32;
pub const TREADDIR: u8 = 40;
pub const TFSYNC: u8 = 50;
pub const TLOCK: u8 = 52;
pub const TGETLOCK: u8 = 54;
pub const TLINK: u8 = 70;
pub const TMKDIR: u8 = 72;
pub const TRENAMEAT: u8 = 74;
pub const TUNLINKAT: u8 = 76;
pub const TVERSION: u8 = 100;
pub const TAUTH: u8 = 102;
pub const TATTACH: u8 = 104;
pub const TFLUSH: u8 = 108;
pub const TWALK: u8 = 110;
pub const TREAD: u8 = 116;
pub const TWRITE: u8 = 118;
pub const TCLUNK: u8 = 120;
pub const TREMOVE: u8 = 122;

// Linux open flags.
pub const O_RDONLY: u32 = 0;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_CREAT: u32 = 0o100;
pub const O_EXCL: u32 = 0o200;
pub const O_TRUNC: u32 = 0o1000;
pub const AT_REMOVEDIR: u32 = 0x200;

// Errno values, as on Linux.
pub const EPERM: u32 = 1;
pub const ENOENT: u32 = 2;
pub const EBADF: u32 = 9;
pub const EACCES: u32 = 13;
pub const EEXIST: u32 = 17;
pub const ENOTDIR: u32 = 20;
pub const EISDIR: u32 = 21;
pub const EINVAL: u32 = 22;
pub const EMFILE: u32 = 24;
pub const EFBIG: u32 = 27;
pub const EROFS: u32 = 30;
pub const ENAMETOOLONG: u32 = 36;
pub const ENOSYS: u32 = 38;
pub const ENOTEMPTY: u32 = 39;
pub const ENOTSUP: u32 = 95;

/// Bidirectional in-memory pipe end. Reads return EOF once the peer drops.
pub struct Pipe {
    rx: Receiver<Vec<u8>>,
    tx: Sender<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for Pipe {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Write for Pipe {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if !data.is_empty() {
            self.tx
                .send(data.to_vec())
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn pipe(rx: Receiver<Vec<u8>>, tx: Sender<Vec<u8>>) -> Pipe {
    Pipe {
        rx,
        tx,
        buf: Vec::new(),
        pos: 0,
    }
}

/// Returns (client end, server end).
pub fn pipe_pair() -> (Pipe, Pipe) {
    let (c2s_tx, c2s_rx) = channel();
    let (s2c_tx, s2c_rx) = channel();
    (pipe(s2c_rx, c2s_tx), pipe(c2s_rx, s2c_tx))
}

/// Little-endian body builder.
#[derive(Default, Clone)]
pub struct B(pub Vec<u8>);

impl B {
    pub fn new() -> Self {
        B(Vec::new())
    }
    pub fn u8(mut self, v: u8) -> Self {
        self.0.push(v);
        self
    }
    pub fn u16(mut self, v: u16) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u32(mut self, v: u32) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(mut self, v: u64) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn s(mut self, v: &str) -> Self {
        self.0.extend_from_slice(&(v.len() as u16).to_le_bytes());
        self.0.extend_from_slice(v.as_bytes());
        self
    }
    pub fn raw(mut self, v: &[u8]) -> Self {
        self.0.extend_from_slice(v);
        self
    }
}

/// Builds a complete frame.
pub fn frame(ty: u8, tag: u16, body: &[u8]) -> Vec<u8> {
    let total = 7 + body.len();
    let mut v = Vec::with_capacity(total);
    v.extend_from_slice(&(total as u32).to_le_bytes());
    v.push(ty);
    v.extend_from_slice(&tag.to_le_bytes());
    v.extend_from_slice(body);
    v
}

/// QID as received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Qid {
    pub typ: u8,
    pub version: u32,
    pub path: u64,
}

/// Sequential reader over a reply body.
pub struct Cur<'a> {
    pub b: &'a [u8],
    pub p: usize,
}

impl<'a> Cur<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Cur { b, p: 0 }
    }
    fn take(&mut self, n: usize) -> &'a [u8] {
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        s
    }
    pub fn u8(&mut self) -> u8 {
        self.take(1)[0]
    }
    pub fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.take(2).try_into().unwrap())
    }
    pub fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take(4).try_into().unwrap())
    }
    pub fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take(8).try_into().unwrap())
    }
    pub fn s(&mut self) -> String {
        let n = self.u16() as usize;
        String::from_utf8(self.take(n).to_vec()).unwrap()
    }
    pub fn qid(&mut self) -> Qid {
        Qid {
            typ: self.u8(),
            version: self.u32(),
            path: self.u64(),
        }
    }
    pub fn rest(&mut self) -> &'a [u8] {
        let s = &self.b[self.p..];
        self.p = self.b.len();
        s
    }
}

/// Decoded `Rgetattr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr {
    pub valid: u64,
    pub qid: Qid,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u64,
    pub size: u64,
    pub blksize: u64,
    pub blocks: u64,
    pub atime: (u64, u64),
    pub mtime: (u64, u64),
    pub ctime: (u64, u64),
}

/// Decoded `Rreaddir` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirItem {
    pub qid: Qid,
    pub offset: u64,
    pub typ: u8,
    pub name: String,
}

/// A 9P2000.L client talking to `serve_connection` on another thread.
pub struct Client {
    pipe: Pipe,
    server: JoinHandle<io::Result<()>>,
    tag: u16,
    inbuf: Vec<u8>,
}

impl Client {
    /// Starts a session with the given configuration.
    pub fn connect(config: Arc<Config>) -> Client {
        let (client_end, server_end) = pipe_pair();
        let server = thread::spawn(move || serve_connection(config, server_end));
        Client {
            pipe: client_end,
            server,
            tag: 0,
            inbuf: Vec::new(),
        }
    }

    pub fn send_raw(&mut self, bytes: &[u8]) {
        self.pipe.write_all(bytes).unwrap();
    }

    /// Reads one reply frame. Errors when the server has closed the stream.
    pub fn recv_frame(&mut self) -> io::Result<(u8, u16, Vec<u8>)> {
        loop {
            if self.inbuf.len() >= 4 {
                let size = u32::from_le_bytes(self.inbuf[0..4].try_into().unwrap()) as usize;
                if self.inbuf.len() >= size {
                    let rest = self.inbuf.split_off(size);
                    let frame = std::mem::replace(&mut self.inbuf, rest);
                    let ty = frame[4];
                    let tag = u16::from_le_bytes([frame[5], frame[6]]);
                    return Ok((ty, tag, frame[7..].to_vec()));
                }
            }
            let mut chunk = [0u8; 4096];
            let n = self.pipe.read(&mut chunk)?;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }
            self.inbuf.extend_from_slice(&chunk[..n]);
        }
    }

    /// Sends one T-message and returns the R-message body, or the errno from `Rlerror`.
    pub fn call(&mut self, ty: u8, body: &B) -> Result<Vec<u8>, u32> {
        self.tag = self.tag.wrapping_add(1);
        let tag = self.tag;
        self.pipe.write_all(&frame(ty, tag, &body.0)).unwrap();
        let (rty, rtag, rbody) = self.recv_frame().expect("server closed the connection");
        assert_eq!(rtag, tag, "reply tag");
        if rty == TLERROR_R {
            return Err(Cur::new(&rbody).u32());
        }
        assert_eq!(rty, ty + 1, "reply type for request {ty}");
        Ok(rbody)
    }

    pub fn version(&mut self, msize: u32) -> Result<(u32, String), u32> {
        let r = self.call(TVERSION, &B::new().u32(msize).s("9P2000.L"))?;
        let mut c = Cur::new(&r);
        let m = c.u32();
        Ok((m, c.s()))
    }

    pub fn attach(&mut self, fid: u32, token: &str) -> Result<Qid, u32> {
        let r = self.call(
            TATTACH,
            &B::new().u32(fid).u32(NOFID).s("tester").s(token).u32(0),
        )?;
        Ok(Cur::new(&r).qid())
    }

    /// Walks `names` from `fid` into `newfid`; returns one qid per walked element.
    pub fn walk(&mut self, fid: u32, newfid: u32, names: &[&str]) -> Result<Vec<Qid>, u32> {
        let mut b = B::new().u32(fid).u32(newfid).u16(names.len() as u16);
        for n in names {
            b = b.s(n);
        }
        let r = self.call(TWALK, &b)?;
        let mut c = Cur::new(&r);
        let n = c.u16();
        Ok((0..n).map(|_| c.qid()).collect())
    }

    pub fn lopen(&mut self, fid: u32, flags: u32) -> Result<(Qid, u32), u32> {
        let r = self.call(TLOPEN, &B::new().u32(fid).u32(flags))?;
        let mut c = Cur::new(&r);
        Ok((c.qid(), c.u32()))
    }

    pub fn lcreate(&mut self, fid: u32, name: &str, flags: u32) -> Result<(Qid, u32), u32> {
        let r = self.call(
            TLCREATE,
            &B::new().u32(fid).s(name).u32(flags).u32(0o644).u32(0),
        )?;
        let mut c = Cur::new(&r);
        Ok((c.qid(), c.u32()))
    }

    pub fn read(&mut self, fid: u32, offset: u64, count: u32) -> Result<Vec<u8>, u32> {
        let r = self.call(TREAD, &B::new().u32(fid).u64(offset).u32(count))?;
        let mut c = Cur::new(&r);
        let n = c.u32() as usize;
        Ok(c.b[c.p..c.p + n].to_vec())
    }

    pub fn write(&mut self, fid: u32, offset: u64, data: &[u8]) -> Result<u32, u32> {
        let body = B::new()
            .u32(fid)
            .u64(offset)
            .u32(data.len() as u32)
            .raw(data);
        let r = self.call(TWRITE, &body)?;
        Ok(Cur::new(&r).u32())
    }

    pub fn clunk(&mut self, fid: u32) -> Result<(), u32> {
        self.call(TCLUNK, &B::new().u32(fid)).map(|_| ())
    }

    pub fn remove(&mut self, fid: u32) -> Result<(), u32> {
        self.call(TREMOVE, &B::new().u32(fid)).map(|_| ())
    }

    pub fn getattr(&mut self, fid: u32, mask: u64) -> Result<Attr, u32> {
        let r = self.call(TGETATTR, &B::new().u32(fid).u64(mask))?;
        let mut c = Cur::new(&r);
        let valid = c.u64();
        let qid = c.qid();
        let mode = c.u32();
        let uid = c.u32();
        let gid = c.u32();
        let nlink = c.u64();
        let _rdev = c.u64();
        let size = c.u64();
        let blksize = c.u64();
        let blocks = c.u64();
        let atime = (c.u64(), c.u64());
        let mtime = (c.u64(), c.u64());
        let ctime = (c.u64(), c.u64());
        let _btime = (c.u64(), c.u64());
        let _gen = c.u64();
        let _data_version = c.u64();
        Ok(Attr {
            valid,
            qid,
            mode,
            uid,
            gid,
            nlink,
            size,
            blksize,
            blocks,
            atime,
            mtime,
            ctime,
        })
    }

    /// `Tsetattr` with only the fields named by `valid` meaningful.
    pub fn setattr(
        &mut self,
        fid: u32,
        valid: u32,
        size: u64,
        mtime_sec: u64,
        mtime_nsec: u64,
    ) -> Result<(), u32> {
        let body = B::new()
            .u32(fid)
            .u32(valid)
            .u32(0)
            .u32(0)
            .u32(0)
            .u64(size)
            .u64(0)
            .u64(0)
            .u64(mtime_sec)
            .u64(mtime_nsec);
        self.call(TSETATTR, &body).map(|_| ())
    }

    pub fn readdir(&mut self, fid: u32, offset: u64, count: u32) -> Result<Vec<DirItem>, u32> {
        let r = self.call(TREADDIR, &B::new().u32(fid).u64(offset).u32(count))?;
        let mut c = Cur::new(&r);
        let n = c.u32() as usize;
        let end = c.p + n;
        let mut out = Vec::new();
        while c.p < end {
            let qid = c.qid();
            let offset = c.u64();
            let typ = c.u8();
            let name = c.s();
            out.push(DirItem {
                qid,
                offset,
                typ,
                name,
            });
        }
        Ok(out)
    }

    pub fn mkdir(&mut self, dfid: u32, name: &str) -> Result<Qid, u32> {
        let r = self.call(TMKDIR, &B::new().u32(dfid).s(name).u32(0o755).u32(0))?;
        Ok(Cur::new(&r).qid())
    }

    pub fn unlinkat(&mut self, dfid: u32, name: &str, flags: u32) -> Result<(), u32> {
        self.call(TUNLINKAT, &B::new().u32(dfid).s(name).u32(flags))
            .map(|_| ())
    }

    pub fn renameat(&mut self, odfid: u32, oname: &str, ndfid: u32, nname: &str) -> Result<(), u32> {
        let body = B::new().u32(odfid).s(oname).u32(ndfid).s(nname);
        self.call(TRENAMEAT, &body).map(|_| ())
    }

    /// Ends the session: closes the client end and waits for the server thread.
    pub fn finish(self) -> thread::Result<io::Result<()>> {
        let Client { pipe, server, .. } = self;
        drop(pipe);
        server.join()
    }
}

/// Temporary directory, canonicalized and removed on drop.
pub struct TestDir {
    pub path: PathBuf,
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);

impl TestDir {
    pub fn new(label: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let path = std::env::temp_dir().join(format!(
            "p9-{label}-{}-{n}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        let path = fs::canonicalize(&path).unwrap();
        TestDir { path }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Configuration for a read-write share at `root`.
pub fn config(root: &Path) -> Arc<Config> {
    Arc::new(Config::new(root, TOKEN))
}

/// Starts a session, negotiates `msize` and attaches fid 0 with the right token.
pub fn attached(config: Arc<Config>, msize: u32) -> Client {
    let mut c = Client::connect(config);
    let (negotiated, version) = c.version(msize).unwrap();
    assert_eq!(version, "9P2000.L");
    assert!(negotiated <= msize);
    c.attach(0, TOKEN).unwrap();
    c
}

/// Deterministic test bytes.
pub fn pattern(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x & 0xFF) as u8
        })
        .collect()
}
