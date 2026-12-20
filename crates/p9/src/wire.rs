//! 9P2000.L wire format: message numbers, framing, the request reader and the
//! reply builder. All integers are little endian; strings are `len[2] bytes`.

use std::io::{self, Read};

use crate::errno::{EINVAL, errno_for};

/// Message type numbers (see the 9P2000.L protocol reference).
pub(crate) mod msg {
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
    pub const TATTACH: u8 = 104;
    pub const TFLUSH: u8 = 108;
    pub const TWALK: u8 = 110;
    pub const TREAD: u8 = 116;
    pub const TWRITE: u8 = 118;
    pub const TCLUNK: u8 = 120;
    pub const TREMOVE: u8 = 122;

    pub const RLERROR: u8 = 7;
    pub const RSTATFS: u8 = 9;
    pub const RLOPEN: u8 = 13;
    pub const RLCREATE: u8 = 15;
    pub const RGETATTR: u8 = 25;
    pub const RSETATTR: u8 = 27;
    pub const RREADDIR: u8 = 41;
    pub const RFSYNC: u8 = 51;
    pub const RLOCK: u8 = 53;
    pub const RGETLOCK: u8 = 55;
    pub const RMKDIR: u8 = 73;
    pub const RRENAMEAT: u8 = 75;
    pub const RUNLINKAT: u8 = 77;
    pub const RVERSION: u8 = 101;
    pub const RATTACH: u8 = 105;
    pub const RFLUSH: u8 = 109;
    pub const RWALK: u8 = 111;
    pub const RREAD: u8 = 117;
    pub const RWRITE: u8 = 119;
    pub const RCLUNK: u8 = 121;
    pub const RREMOVE: u8 = 123;
}

/// Size of the `size[4] type[1] tag[2]` header.
pub(crate) const HEADER_LEN: usize = 7;

/// Why a request could not be answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fail {
    /// Reply with `Rlerror` carrying this Linux errno; the session continues.
    Errno(u32),
    /// The request body is malformed; the connection is closed.
    Malformed,
}

impl From<io::Error> for Fail {
    fn from(err: io::Error) -> Self {
        Fail::Errno(errno_for(&err))
    }
}

/// A QID: `type[1] version[4] path[8]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Qid {
    pub typ: u8,
    pub version: u32,
    pub path: u64,
}

/// Body builder for replies.
#[derive(Default)]
pub(crate) struct Out(Vec<u8>);

impl Out {
    pub fn new() -> Self {
        Out(Vec::new())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    pub fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    pub fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    pub fn bytes(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }

    /// Writes `len[2] bytes`. Callers keep the length within `u16`.
    pub fn string(&mut self, s: &str) {
        self.bytes_field(s.as_bytes());
    }

    pub fn bytes_field(&mut self, b: &[u8]) {
        self.u16(b.len() as u16);
        self.bytes(b);
    }

    pub fn qid(&mut self, q: Qid) {
        self.u8(q.typ);
        self.u32(q.version);
        self.u64(q.path);
    }
}

/// Prepends the header to a reply body.
pub(crate) fn frame(ty: u8, tag: u16, body: &Out) -> Vec<u8> {
    let total = HEADER_LEN + body.len();
    let mut v = Vec::with_capacity(total);
    v.extend_from_slice(&(total as u32).to_le_bytes());
    v.push(ty);
    v.extend_from_slice(&tag.to_le_bytes());
    v.extend_from_slice(body.as_slice());
    v
}

/// The `Rlerror` reply for an errno.
pub(crate) fn error_frame(tag: u16, errno: u32) -> Vec<u8> {
    let mut body = Out::new();
    body.u32(errno);
    frame(msg::RLERROR, tag, &body)
}

/// Splits a complete frame (as returned by [`Framer`]) into type, tag and body.
pub(crate) fn split(frame: &[u8]) -> (u8, u16, &[u8]) {
    let ty = frame[4];
    let tag = u16::from_le_bytes([frame[5], frame[6]]);
    (ty, tag, &frame[HEADER_LEN..])
}

/// Cursor over a request body. Every read is bounds-checked; running off the
/// end means the message is malformed.
pub(crate) struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data }
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Fail> {
        if n > self.data.len() {
            return Err(Fail::Malformed);
        }
        let (head, tail) = self.data.split_at(n);
        self.data = tail;
        Ok(head)
    }

    pub fn u8(&mut self) -> Result<u8, Fail> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Result<u16, Fail> {
        let b: [u8; 2] = self.take(2)?.try_into().map_err(|_| Fail::Malformed)?;
        Ok(u16::from_le_bytes(b))
    }

    pub fn u32(&mut self) -> Result<u32, Fail> {
        let b: [u8; 4] = self.take(4)?.try_into().map_err(|_| Fail::Malformed)?;
        Ok(u32::from_le_bytes(b))
    }

    pub fn u64(&mut self) -> Result<u64, Fail> {
        let b: [u8; 8] = self.take(8)?.try_into().map_err(|_| Fail::Malformed)?;
        Ok(u64::from_le_bytes(b))
    }

    /// `len[2] bytes`, returned raw.
    pub fn bytes_field(&mut self) -> Result<&'a [u8], Fail> {
        let n = self.u16()? as usize;
        self.take(n)
    }

    /// `len[2] bytes` that must be UTF-8; invalid UTF-8 is an ordinary `EINVAL`.
    pub fn str_field(&mut self) -> Result<&'a str, Fail> {
        let b = self.bytes_field()?;
        std::str::from_utf8(b).map_err(|_| Fail::Errno(EINVAL))
    }
}

/// Reassembles length-prefixed frames from a byte stream.
///
/// The declared size is checked against `limit` before any further bytes are
/// read, so a hostile header cannot force a large allocation. A clean EOF
/// between frames and an EOF in the middle of a frame both end the stream
/// with `Ok(None)`.
#[derive(Default)]
pub(crate) struct Framer {
    pending: Vec<u8>,
}

impl Framer {
    pub fn next_frame(&mut self, stream: &mut impl Read, limit: u32) -> io::Result<Option<Vec<u8>>> {
        let mut chunk = [0u8; 8192];
        loop {
            if self.pending.len() >= 4 {
                let p = &self.pending;
                let size = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
                if size < HEADER_LEN as u32 || size > limit {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("9P message size {size} outside {HEADER_LEN}..={limit}"),
                    ));
                }
                let size = size as usize;
                if self.pending.len() >= size {
                    let tail = self.pending.split_off(size);
                    let frame = std::mem::replace(&mut self.pending, tail);
                    return Ok(Some(frame));
                }
            }
            match stream.read(&mut chunk) {
                Ok(0) => return Ok(None),
                Ok(n) => self.pending.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn raw_frame(ty: u8, tag: u16, body: &[u8]) -> Vec<u8> {
        let mut out = Out::new();
        out.bytes(body);
        frame(ty, tag, &out)
    }

    #[test]
    fn reader_is_bounds_checked() {
        let data = [1u8, 2, 3];
        let mut r = Reader::new(&data);
        assert_eq!(r.u16(), Ok(0x0201));
        assert_eq!(r.u32(), Err(Fail::Malformed));
        assert_eq!(r.u8(), Ok(3));
        assert_eq!(r.u8(), Err(Fail::Malformed));
    }

    #[test]
    fn string_length_past_end_is_malformed() {
        let data = [9u8, 0, b'a'];
        let mut r = Reader::new(&data);
        assert_eq!(r.str_field(), Err(Fail::Malformed));
    }

    #[test]
    fn invalid_utf8_string_is_einval_not_malformed() {
        let data = [1u8, 0, 0xFF];
        let mut r = Reader::new(&data);
        assert_eq!(r.str_field(), Err(Fail::Errno(EINVAL)));
    }

    #[test]
    fn framer_splits_back_to_back_frames() {
        let mut bytes = raw_frame(msg::TVERSION, 1, b"abc");
        bytes.extend(raw_frame(msg::TCLUNK, 2, &[7, 0, 0, 0]));
        let mut cursor = Cursor::new(bytes);
        let mut framer = Framer::default();
        let first = framer.next_frame(&mut cursor, 1024).unwrap().unwrap();
        let (ty, tag, body) = split(&first);
        assert_eq!((ty, tag, body), (msg::TVERSION, 1, &b"abc"[..]));
        let second = framer.next_frame(&mut cursor, 1024).unwrap().unwrap();
        let (ty, tag, body) = split(&second);
        assert_eq!((ty, tag, body), (msg::TCLUNK, 2, &[7u8, 0, 0, 0][..]));
        assert_eq!(framer.next_frame(&mut cursor, 1024).unwrap(), None);
    }

    #[test]
    fn framer_rejects_size_above_limit_and_below_header() {
        let mut framer = Framer::default();
        let mut too_big = Cursor::new(1000u32.to_le_bytes().to_vec());
        let err = framer.next_frame(&mut too_big, 512).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let mut too_small = Cursor::new(6u32.to_le_bytes().to_vec());
        let err = Framer::default().next_frame(&mut too_small, 512).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn framer_treats_eof_mid_frame_as_end_of_stream() {
        let mut bytes = raw_frame(msg::TVERSION, 1, b"abcdef");
        bytes.truncate(10);
        let mut cursor = Cursor::new(bytes);
        assert_eq!(Framer::default().next_frame(&mut cursor, 1024).unwrap(), None);
    }

    #[test]
    fn error_frame_carries_errno() {
        let f = error_frame(5, 2);
        assert_eq!(f, vec![11, 0, 0, 0, msg::RLERROR, 5, 0, 2, 0, 0, 0]);
    }
}
