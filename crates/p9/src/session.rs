//! One 9P2000.L session: the fid table and a handler per request type.
//!
//! Requests are processed strictly in order on one thread, so `Tflush` only
//! has to acknowledge. Each handler returns either a complete reply frame or a
//! [`Fail`]; the connection loop turns the latter into `Rlerror` or a close.

use std::collections::HashMap;
use std::fs::{self, File, FileTimes, Metadata, OpenOptions};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use crate::errno::{
    EACCES, EBADF, EFBIG, EINVAL, EISDIR, EMFILE, ENOSYS, ENOTDIR, ENOTSUP, EPERM, EROFS,
};
use crate::names::validate_name;
use crate::tree::{self, DirEntry};
use crate::wire::{Fail, Out, Qid, Reader, frame, msg};
use crate::Config;

/// Hard cap on fids per session.
pub(crate) const MAX_FIDS: usize = 4096;
/// Maximum components in one `Twalk` (9P `MAXWELEM`).
const MAX_WALK: u16 = 16;
/// Frame size limit before version negotiation.
pub(crate) const PRE_VERSION_LIMIT: u32 = 8192;
/// Smallest negotiated msize that can carry a maximal entry (header + 255-byte name).
pub(crate) const MIN_MSIZE: u32 = 512;
/// Largest msize a configuration may request.
pub(crate) const MAX_MSIZE_LIMIT: u32 = 16 << 20;
/// Files may not be grown beyond this offset; guards the host against sparse
/// allocation abuse. Documented in the results file.
pub(crate) const MAX_FILE_OFFSET: u64 = 1 << 36;

const NOFID: u32 = u32::MAX;
const VERSION_9P2000L: &[u8] = b"9P2000.L";
const O_ACCMODE: u32 = 3;
const O_WRONLY: u32 = 1;
const O_EXCL: u32 = 0o200;
const O_TRUNC: u32 = 0o1000;
const AT_REMOVEDIR: u32 = 0x200;
const P9_SETATTR_SIZE: u32 = 0x08;
const P9_SETATTR_ATIME: u32 = 0x10;
const P9_SETATTR_MTIME: u32 = 0x20;
const P9_SETATTR_ATIME_SET: u32 = 0x80;
const P9_SETATTR_MTIME_SET: u32 = 0x100;
const P9_GETATTR_BASIC: u64 = 0x7ff;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const F_UNLCK: u8 = 2;
const BLOCK_SIZE: u32 = 4096;
const V9FS_MAGIC: u32 = 0x0102_1997;
const STATFS_BLOCKS: u64 = 1 << 26;
const STATFS_FREE: u64 = 1 << 25;
const STATFS_FILES: u64 = 1 << 20;
const STATFS_FFREE: u64 = 1 << 19;
const NAME_MAX_LEN: u32 = 255;
/// Bytes of `Rread`/`Rreaddir` before the payload: size, type, tag, count.
const REPLY_DATA_OVERHEAD: u32 = 11;
/// Bytes of `Rlopen`/`Rlcreate` reserved outside the iounit.
const IOUNIT_OVERHEAD: u32 = 24;

/// Open state of a fid.
enum Open {
    File {
        file: File,
        readable: bool,
        writable: bool,
    },
    Dir {
        entries: Option<Vec<DirEntry>>,
    },
}

/// A fid: the components below the root, plus open state if opened.
struct Fid {
    comps: Vec<String>,
    open: Option<Open>,
}

impl Fid {
    fn new(comps: Vec<String>) -> Self {
        Fid { comps, open: None }
    }
}

/// Per-connection protocol state.
pub(crate) struct Session {
    config: Arc<Config>,
    root: PathBuf,
    /// Negotiated msize; 0 until `Tversion` succeeds.
    msize: u32,
    fids: HashMap<u32, Fid>,
}

/// Checks the configuration and returns the canonical root.
pub(crate) fn validate(config: &Config) -> std::io::Result<PathBuf> {
    use std::io::{Error, ErrorKind};
    if config.token.is_empty() {
        return Err(Error::new(ErrorKind::InvalidInput, "9P token must not be empty"));
    }
    if !(MIN_MSIZE..=MAX_MSIZE_LIMIT).contains(&config.max_msize) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("max_msize must be within {MIN_MSIZE}..={MAX_MSIZE_LIMIT}"),
        ));
    }
    let root = fs::canonicalize(&config.root)?;
    if !root.is_dir() {
        return Err(Error::new(ErrorKind::NotADirectory, "9P root is not a directory"));
    }
    Ok(root)
}

impl Session {
    pub fn new(config: Arc<Config>, root: PathBuf) -> Self {
        Session {
            config,
            root,
            msize: 0,
            fids: HashMap::new(),
        }
    }

    /// Largest frame the connection loop should accept right now.
    pub fn frame_limit(&self) -> u32 {
        if self.msize == 0 {
            PRE_VERSION_LIMIT
        } else {
            self.msize
        }
    }

    /// Answers one request. `body` excludes the 7-byte header.
    pub fn handle(&mut self, ty: u8, tag: u16, body: &[u8]) -> Result<Vec<u8>, Fail> {
        let mut r = Reader::new(body);
        if self.msize == 0 && ty != msg::TVERSION {
            return Err(Fail::Errno(EINVAL));
        }
        match ty {
            msg::TVERSION => self.version(tag, &mut r),
            msg::TATTACH => self.attach(tag, &mut r),
            msg::TWALK => self.walk(tag, &mut r),
            msg::TLOPEN => self.lopen(tag, &mut r),
            msg::TLCREATE => self.lcreate(tag, &mut r),
            msg::TREAD => self.read(tag, &mut r),
            msg::TWRITE => self.write(tag, &mut r),
            msg::TCLUNK => self.clunk(tag, &mut r),
            msg::TREMOVE => self.remove(tag, &mut r),
            msg::TGETATTR => self.getattr(tag, &mut r),
            msg::TSETATTR => self.setattr(tag, &mut r),
            msg::TREADDIR => self.readdir(tag, &mut r),
            msg::TMKDIR => self.mkdir(tag, &mut r),
            msg::TUNLINKAT => self.unlinkat(tag, &mut r),
            msg::TRENAMEAT => self.renameat(tag, &mut r),
            msg::TSTATFS => self.statfs(tag, &mut r),
            msg::TFSYNC => self.fsync(tag, &mut r),
            msg::TLOCK => self.lock(tag, &mut r),
            msg::TGETLOCK => self.getlock(tag, &mut r),
            msg::TFLUSH => {
                let _oldtag = r.u16()?;
                Ok(frame(msg::RFLUSH, tag, &Out::new()))
            }
            msg::TREADLINK => Err(Fail::Errno(ENOSYS)),
            msg::TSYMLINK | msg::TMKNOD | msg::TLINK => Err(Fail::Errno(EPERM)),
            msg::TXATTRWALK | msg::TXATTRCREATE => Err(Fail::Errno(ENOTSUP)),
            _ => Err(Fail::Errno(ENOSYS)),
        }
    }

    fn iounit(&self) -> u32 {
        self.msize.saturating_sub(IOUNIT_OVERHEAD)
    }

    fn mode_of(&self, md: &Metadata) -> u32 {
        let (kind, perm) = if md.is_dir() {
            (S_IFDIR, self.config.dir_mode)
        } else {
            (S_IFREG, self.config.file_mode)
        };
        let mut perm = perm & 0o7777;
        if self.config.read_only || md.permissions().readonly() {
            perm &= !0o222;
        }
        kind | perm
    }

    fn walk_step(&self, comps: &mut Vec<String>, name: &str) -> Result<Qid, Fail> {
        if name == "." {
            let (_, md) = tree::confined(&self.root, comps)?;
            return Ok(tree::qid_for(comps, &md));
        }
        let (_, cur) = tree::confined(&self.root, comps)?;
        if !cur.is_dir() {
            return Err(Fail::Errno(ENOTDIR));
        }
        if name == ".." {
            comps.pop();
        } else {
            validate_name(name).map_err(Fail::Errno)?;
            comps.push(name.to_string());
        }
        let (_, md) = tree::confined(&self.root, comps)?;
        Ok(tree::qid_for(comps, &md))
    }

    fn version(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let client_msize = r.u32()?;
        let version = r.bytes_field()?;
        self.fids.clear();
        self.msize = 0;
        let msize = client_msize.min(self.config.max_msize);
        let mut out = Out::new();
        if version != VERSION_9P2000L || msize < MIN_MSIZE {
            out.u32(msize);
            out.string("unknown");
            return Ok(frame(msg::RVERSION, tag, &out));
        }
        self.msize = msize;
        out.u32(msize);
        out.string("9P2000.L");
        Ok(frame(msg::RVERSION, tag, &out))
    }

    fn attach(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid = r.u32()?;
        let afid = r.u32()?;
        let _uname = r.bytes_field()?;
        let aname = r.bytes_field()?;
        let _n_uname = r.u32()?;
        if afid != NOFID {
            return Err(Fail::Errno(EINVAL));
        }
        if !constant_time_eq(aname, self.config.token.as_bytes()) {
            return Err(Fail::Errno(EACCES));
        }
        if self.fids.contains_key(&fid) {
            return Err(Fail::Errno(EINVAL));
        }
        if self.fids.len() >= MAX_FIDS {
            return Err(Fail::Errno(EMFILE));
        }
        let no_comps: &[String] = &[];
        let (_, md) = tree::confined(&self.root, no_comps)?;
        let qid = tree::qid_for(no_comps, &md);
        self.fids.insert(fid, Fid::new(Vec::new()));
        let mut out = Out::new();
        out.qid(qid);
        Ok(frame(msg::RATTACH, tag, &out))
    }

    fn walk(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid = r.u32()?;
        let newfid = r.u32()?;
        let nwname = r.u16()?;
        let mut names: Vec<&str> = Vec::new();
        for _ in 0..nwname {
            names.push(r.str_field()?);
        }
        if nwname > MAX_WALK {
            return Err(Fail::Errno(EINVAL));
        }
        let start = self
            .fids
            .get(&fid)
            .ok_or(Fail::Errno(EBADF))?
            .comps
            .clone();
        if newfid != fid {
            if self.fids.contains_key(&newfid) {
                return Err(Fail::Errno(EINVAL));
            }
            if self.fids.len() >= MAX_FIDS {
                return Err(Fail::Errno(EMFILE));
            }
        }

        let mut comps = start;
        let mut qids = Vec::with_capacity(names.len());
        for (i, name) in names.iter().enumerate() {
            match self.walk_step(&mut comps, name) {
                Ok(q) => qids.push(q),
                // A failure on the first element is an error; later ones return
                // a partial walk, which the client reads as "not found".
                Err(e) if i == 0 => return Err(e),
                Err(_) => break,
            }
        }
        if qids.len() == names.len() && (newfid != fid || !names.is_empty()) {
            self.fids.insert(newfid, Fid::new(comps));
        }
        let mut out = Out::new();
        out.u16(qids.len() as u16);
        for q in qids {
            out.qid(q);
        }
        Ok(frame(msg::RWALK, tag, &out))
    }

    fn lopen(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid_no = r.u32()?;
        let flags = r.u32()?;
        let acc = flags & O_ACCMODE;
        if acc == O_ACCMODE {
            return Err(Fail::Errno(EINVAL));
        }
        let iounit = self.iounit();
        let read_only = self.config.read_only;
        let root = &self.root;
        let fid = self.fids.get_mut(&fid_no).ok_or(Fail::Errno(EBADF))?;
        if fid.open.is_some() {
            return Err(Fail::Errno(EINVAL));
        }
        let (path, md) = tree::confined(root, &fid.comps)?;
        let qid = tree::qid_for(&fid.comps, &md);
        let want_write = acc != 0;
        let want_read = acc != O_WRONLY;
        let trunc = flags & O_TRUNC != 0;
        if md.is_dir() {
            if want_write {
                return Err(Fail::Errno(EISDIR));
            }
            fid.open = Some(Open::Dir { entries: None });
        } else {
            if !md.is_file() {
                // Devices and FIFOs could block the server thread forever.
                return Err(Fail::Errno(EACCES));
            }
            if want_write && read_only {
                return Err(Fail::Errno(EROFS));
            }
            let file = OpenOptions::new()
                .read(want_read)
                .write(want_write)
                .truncate(trunc && want_write)
                .open(&path)?;
            fid.open = Some(Open::File {
                file,
                readable: want_read,
                writable: want_write,
            });
        }
        let mut out = Out::new();
        out.qid(qid);
        out.u32(iounit);
        Ok(frame(msg::RLOPEN, tag, &out))
    }

    fn lcreate(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid_no = r.u32()?;
        let name = r.str_field()?;
        let flags = r.u32()?;
        let _mode = r.u32()?;
        let _gid = r.u32()?;
        if self.config.read_only {
            return Err(Fail::Errno(EROFS));
        }
        validate_name(name).map_err(Fail::Errno)?;
        let acc = flags & O_ACCMODE;
        if acc == O_ACCMODE {
            return Err(Fail::Errno(EINVAL));
        }
        let iounit = self.iounit();
        let root = &self.root;
        let fid = self.fids.get_mut(&fid_no).ok_or(Fail::Errno(EBADF))?;
        if fid.open.is_some() {
            return Err(Fail::Errno(EINVAL));
        }
        let (parent, _) = tree::confined_dir(root, &fid.comps)?;
        let exclusive = flags & O_EXCL != 0;
        let file = OpenOptions::new()
            .read(acc != O_WRONLY)
            .write(true)
            .create(!exclusive)
            .create_new(exclusive)
            .truncate(flags & O_TRUNC != 0)
            .open(parent.join(name))?;
        let mut next = fid.comps.clone();
        next.push(name.to_string());
        let (_, md) = tree::confined(root, &next)?;
        let qid = tree::qid_for(&next, &md);
        fid.comps = next;
        fid.open = Some(Open::File {
            file,
            readable: acc != O_WRONLY,
            writable: true,
        });
        let mut out = Out::new();
        out.qid(qid);
        out.u32(iounit);
        Ok(frame(msg::RLCREATE, tag, &out))
    }

    fn read(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid_no = r.u32()?;
        let offset = r.u64()?;
        let count = r.u32()?;
        let max = self.msize - REPLY_DATA_OVERHEAD;
        let fid = self.fids.get(&fid_no).ok_or(Fail::Errno(EBADF))?;
        let file = match &fid.open {
            Some(Open::File { file, readable: true, .. }) => file,
            Some(Open::File { .. }) | None => return Err(Fail::Errno(EBADF)),
            Some(Open::Dir { .. }) => return Err(Fail::Errno(EISDIR)),
        };
        let want = count.min(max) as usize;
        let mut buf = vec![0u8; want];
        let n = tree::pread(file, &mut buf, offset)?;
        buf.truncate(n);
        let mut out = Out::new();
        out.u32(n as u32);
        out.bytes(&buf);
        Ok(frame(msg::RREAD, tag, &out))
    }

    fn write(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid_no = r.u32()?;
        let offset = r.u64()?;
        let count = r.u32()?;
        let data = r.take(count as usize)?;
        let fid = self.fids.get(&fid_no).ok_or(Fail::Errno(EBADF))?;
        let file = match &fid.open {
            Some(Open::File { file, writable: true, .. }) => file,
            Some(Open::Dir { .. }) => return Err(Fail::Errno(EISDIR)),
            _ => return Err(Fail::Errno(EBADF)),
        };
        if self.config.read_only {
            return Err(Fail::Errno(EROFS));
        }
        let end = offset.checked_add(u64::from(count)).ok_or(Fail::Errno(EFBIG))?;
        if end > MAX_FILE_OFFSET {
            return Err(Fail::Errno(EFBIG));
        }
        let mut written = 0usize;
        while written < data.len() {
            match tree::pwrite(file, &data[written..], offset + written as u64) {
                Ok(0) => break,
                Ok(n) => written += n,
                Err(e) => {
                    if written == 0 {
                        return Err(Fail::from(e));
                    }
                    break;
                }
            }
        }
        let mut out = Out::new();
        out.u32(written as u32);
        Ok(frame(msg::RWRITE, tag, &out))
    }

    fn clunk(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid = r.u32()?;
        self.fids.remove(&fid).ok_or(Fail::Errno(EBADF))?;
        Ok(frame(msg::RCLUNK, tag, &Out::new()))
    }

    fn remove(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid_no = r.u32()?;
        // The fid is clunked whether or not the removal succeeds.
        let Fid { comps, open } = self.fids.remove(&fid_no).ok_or(Fail::Errno(EBADF))?;
        drop(open); // close our own handle first; Windows refuses to delete open files
        if self.config.read_only {
            return Err(Fail::Errno(EROFS));
        }
        if comps.is_empty() {
            return Err(Fail::Errno(EPERM));
        }
        let (path, md) = tree::confined(&self.root, &comps)?;
        if md.is_dir() {
            fs::remove_dir(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
        Ok(frame(msg::RREMOVE, tag, &Out::new()))
    }

    fn getattr(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid_no = r.u32()?;
        let mask = r.u64()?;
        let fid = self.fids.get(&fid_no).ok_or(Fail::Errno(EBADF))?;
        let (_, md) = tree::confined(&self.root, &fid.comps)?;
        let qid = tree::qid_for(&fid.comps, &md);
        let atime = tree::time_parts(md.accessed());
        let mtime = tree::time_parts(md.modified());
        let ctime = tree::ctime_parts(&md);
        let size = md.len();
        let mut out = Out::new();
        out.u64(mask & P9_GETATTR_BASIC);
        out.qid(qid);
        out.u32(self.mode_of(&md));
        out.u32(self.config.uid);
        out.u32(self.config.gid);
        out.u64(1); // nlink
        out.u64(0); // rdev
        out.u64(size);
        out.u64(u64::from(BLOCK_SIZE));
        out.u64(size.div_ceil(u64::from(BLOCK_SIZE)) * 8); // 512-byte units
        for (sec, nsec) in [atime, mtime, ctime] {
            out.u64(sec as u64);
            out.u64(nsec);
        }
        out.u64(0); // btime_sec
        out.u64(0); // btime_nsec
        out.u64(0); // gen
        out.u64(0); // data_version
        Ok(frame(msg::RGETATTR, tag, &out))
    }

    fn setattr(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid_no = r.u32()?;
        let valid = r.u32()?;
        let _mode = r.u32()?;
        let _uid = r.u32()?;
        let _gid = r.u32()?;
        let size = r.u64()?;
        let atime_sec = r.u64()? as i64;
        let atime_nsec = r.u64()?;
        let mtime_sec = r.u64()? as i64;
        let mtime_nsec = r.u64()?;
        let fid = self.fids.get(&fid_no).ok_or(Fail::Errno(EBADF))?;
        let (path, md) = tree::confined(&self.root, &fid.comps)?;
        let want_size = valid & P9_SETATTR_SIZE != 0;
        let want_times = valid & (P9_SETATTR_ATIME | P9_SETATTR_MTIME) != 0;
        // mode, uid and gid are accepted and ignored: ownership and permission bits
        // come from the policy in Config.
        if (want_size || want_times) && self.config.read_only {
            return Err(Fail::Errno(EROFS));
        }
        if want_size {
            if md.is_dir() {
                return Err(Fail::Errno(EISDIR));
            }
            if size > MAX_FILE_OFFSET {
                return Err(Fail::Errno(EFBIG));
            }
            let file = OpenOptions::new().write(true).open(&path)?;
            file.set_len(size)?;
        }
        // Directory times are ignored: a directory cannot be opened for
        // attribute writes through std on Windows.
        if want_times && !md.is_dir() {
            let now = SystemTime::now();
            let mut times = FileTimes::new();
            if valid & P9_SETATTR_ATIME != 0 {
                let t = if valid & P9_SETATTR_ATIME_SET != 0 {
                    tree::system_time(atime_sec, atime_nsec)?
                } else {
                    now
                };
                times = times.set_accessed(t);
            }
            if valid & P9_SETATTR_MTIME != 0 {
                let t = if valid & P9_SETATTR_MTIME_SET != 0 {
                    tree::system_time(mtime_sec, mtime_nsec)?
                } else {
                    now
                };
                times = times.set_modified(t);
            }
            let file = OpenOptions::new().write(true).open(&path)?;
            file.set_times(times)?;
        }
        Ok(frame(msg::RSETATTR, tag, &Out::new()))
    }

    fn readdir(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid_no = r.u32()?;
        let offset = r.u64()?;
        let count = r.u32()?;
        let budget = count.min(self.msize - REPLY_DATA_OVERHEAD) as usize;
        let root = &self.root;
        let fid = self.fids.get_mut(&fid_no).ok_or(Fail::Errno(EBADF))?;
        let Fid { comps, open } = fid;
        let entries = match open {
            Some(Open::Dir { entries }) => entries,
            Some(Open::File { .. }) => return Err(Fail::Errno(ENOTDIR)),
            None => return Err(Fail::Errno(EBADF)),
        };
        // Offset 0 rewinds and takes a fresh snapshot; later pages reuse it so
        // cookies stay valid while the fid is open.
        if offset == 0 || entries.is_none() {
            *entries = Some(tree::list_dir(root, comps.as_slice())?);
        }
        let list: &[DirEntry] = entries.as_deref().unwrap_or(&[]);
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let mut data = Out::new();
        for (idx, e) in list.iter().enumerate().skip(start) {
            let entry_len = 24 + e.name.len();
            if data.len() + entry_len > budget {
                break;
            }
            data.qid(e.qid);
            data.u64((idx + 1) as u64);
            data.u8(e.typ);
            data.string(&e.name);
        }
        let mut out = Out::new();
        out.u32(data.len() as u32);
        out.bytes(data.as_slice());
        Ok(frame(msg::RREADDIR, tag, &out))
    }

    fn mkdir(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let dfid = r.u32()?;
        let name = r.str_field()?;
        let _mode = r.u32()?;
        let _gid = r.u32()?;
        if self.config.read_only {
            return Err(Fail::Errno(EROFS));
        }
        validate_name(name).map_err(Fail::Errno)?;
        let dir = self.fids.get(&dfid).ok_or(Fail::Errno(EBADF))?;
        let (parent, _) = tree::confined_dir(&self.root, &dir.comps)?;
        fs::create_dir(parent.join(name))?;
        let mut next = dir.comps.clone();
        next.push(name.to_string());
        let (_, md) = tree::confined(&self.root, &next)?;
        let mut out = Out::new();
        out.qid(tree::qid_for(&next, &md));
        Ok(frame(msg::RMKDIR, tag, &out))
    }

    fn unlinkat(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let dfid = r.u32()?;
        let name = r.str_field()?;
        let flags = r.u32()?;
        if self.config.read_only {
            return Err(Fail::Errno(EROFS));
        }
        validate_name(name).map_err(Fail::Errno)?;
        let dir = self.fids.get(&dfid).ok_or(Fail::Errno(EBADF))?;
        let (parent, _) = tree::confined_dir(&self.root, &dir.comps)?;
        let path = parent.join(name);
        let md = fs::symlink_metadata(&path)?;
        if tree::is_link(&md) {
            return Err(Fail::Errno(EACCES));
        }
        if flags & AT_REMOVEDIR != 0 {
            if !md.is_dir() {
                return Err(Fail::Errno(ENOTDIR));
            }
            fs::remove_dir(&path)?;
        } else {
            if md.is_dir() {
                return Err(Fail::Errno(EISDIR));
            }
            fs::remove_file(&path)?;
        }
        Ok(frame(msg::RUNLINKAT, tag, &Out::new()))
    }

    fn renameat(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let old_dfid = r.u32()?;
        let old_name = r.str_field()?;
        let new_dfid = r.u32()?;
        let new_name = r.str_field()?;
        if self.config.read_only {
            return Err(Fail::Errno(EROFS));
        }
        validate_name(old_name).map_err(Fail::Errno)?;
        validate_name(new_name).map_err(Fail::Errno)?;
        let old_dir = self.fids.get(&old_dfid).ok_or(Fail::Errno(EBADF))?;
        let (old_parent, _) = tree::confined_dir(&self.root, &old_dir.comps)?;
        let new_dir = self.fids.get(&new_dfid).ok_or(Fail::Errno(EBADF))?;
        let (new_parent, _) = tree::confined_dir(&self.root, &new_dir.comps)?;
        let src = old_parent.join(old_name);
        let src_md = fs::symlink_metadata(&src)?;
        if tree::is_link(&src_md) {
            return Err(Fail::Errno(EACCES));
        }
        let dst = new_parent.join(new_name);
        if let Ok(dst_md) = fs::symlink_metadata(&dst)
            && tree::is_link(&dst_md)
        {
            return Err(Fail::Errno(EACCES));
        }
        fs::rename(&src, &dst)?;
        Ok(frame(msg::RRENAMEAT, tag, &Out::new()))
    }

    fn statfs(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid = r.u32()?;
        if !self.fids.contains_key(&fid) {
            return Err(Fail::Errno(EBADF));
        }
        // std has no free-space query, so the figures are fixed: 256 GiB of 4 KiB blocks.
        let mut out = Out::new();
        out.u32(V9FS_MAGIC);
        out.u32(BLOCK_SIZE);
        out.u64(STATFS_BLOCKS);
        out.u64(STATFS_FREE);
        out.u64(STATFS_FREE);
        out.u64(STATFS_FILES);
        out.u64(STATFS_FFREE);
        out.u64(0); // fsid
        out.u32(NAME_MAX_LEN);
        Ok(frame(msg::RSTATFS, tag, &out))
    }

    fn fsync(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid_no = r.u32()?;
        let _datasync = r.u32()?;
        let fid = self.fids.get(&fid_no).ok_or(Fail::Errno(EBADF))?;
        match &fid.open {
            None => return Err(Fail::Errno(EBADF)),
            Some(Open::File { file, writable: true, .. }) => file.sync_all()?,
            Some(_) => {}
        }
        Ok(frame(msg::RFSYNC, tag, &Out::new()))
    }

    fn lock(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid_no = r.u32()?;
        let _ty = r.u8()?;
        let _flags = r.u32()?;
        let _start = r.u64()?;
        let _length = r.u64()?;
        let _proc_id = r.u32()?;
        let _client_id = r.bytes_field()?;
        if !self.fids.contains_key(&fid_no) {
            return Err(Fail::Errno(EBADF));
        }
        // Locks are not enforced; every request succeeds.
        let mut out = Out::new();
        out.u8(0); // P9_LOCK_SUCCESS
        Ok(frame(msg::RLOCK, tag, &out))
    }

    fn getlock(&mut self, tag: u16, r: &mut Reader) -> Result<Vec<u8>, Fail> {
        let fid_no = r.u32()?;
        let _ty = r.u8()?;
        let start = r.u64()?;
        let length = r.u64()?;
        let proc_id = r.u32()?;
        let client_id = r.bytes_field()?;
        if !self.fids.contains_key(&fid_no) {
            return Err(Fail::Errno(EBADF));
        }
        // Nothing is locked, so echo the request with F_UNLCK.
        let mut out = Out::new();
        out.u8(F_UNLCK);
        out.u64(start);
        out.u64(length);
        out.u32(proc_id);
        out.bytes_field(client_id);
        Ok(frame(msg::RGETLOCK, tag, &out))
    }
}

/// Compares secrets without an early exit on the first differing byte.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
