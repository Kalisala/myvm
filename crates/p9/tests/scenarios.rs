//! Protocol scenarios run through the in-memory client against a real temp directory.

mod common;

use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use common::*;
use p9::Config;

const ROOT_MSIZE: u32 = 65536;

fn std_write(path: &Path, data: &[u8]) {
    fs::write(path, data).unwrap();
}

#[test]
fn version_and_attach_accept_good_token_and_refuse_bad() {
    let dir = TestDir::new("attach");
    let mut c = Client::connect(config(&dir.path));
    let (msize, version) = c.version(ROOT_MSIZE).unwrap();
    assert_eq!(version, "9P2000.L");
    assert_eq!(msize, ROOT_MSIZE);

    assert_eq!(c.attach(0, "wrong-token"), Err(EACCES));
    assert_eq!(c.attach(0, ""), Err(EACCES));
    let root = c.attach(0, TOKEN).unwrap();
    assert_eq!(root.typ, 0x80, "root is a directory");

    // Attaching the same fid twice is refused.
    assert_eq!(c.attach(0, TOKEN), Err(EINVAL));
    c.finish().unwrap().unwrap();
}

#[test]
fn version_negotiates_msize_down_and_rejects_other_dialects() {
    let dir = TestDir::new("version");
    let mut cfg = Config::new(&dir.path, TOKEN);
    cfg.max_msize = 4096;
    let mut c = Client::connect(Arc::new(cfg));
    let (msize, version) = c.version(ROOT_MSIZE).unwrap();
    assert_eq!((msize, version.as_str()), (4096, "9P2000.L"));
    c.finish().unwrap().unwrap();

    let mut c = Client::connect(config(&dir.path));
    let reply = c
        .call(TVERSION, &B::new().u32(8192).s("9P2000.u"))
        .unwrap();
    let mut r = Cur::new(&reply);
    let _msize = r.u32();
    assert_eq!(r.s(), "unknown");
    // Without a negotiated version nothing else is served.
    assert_eq!(c.attach(0, TOKEN), Err(EINVAL));
    c.finish().unwrap().unwrap();
}

#[test]
fn attach_with_an_afid_is_refused() {
    let dir = TestDir::new("afid");
    let mut c = attached_without_attach(&dir.path);
    let body = B::new().u32(1).u32(5).s("u").s(TOKEN).u32(0);
    assert_eq!(c.call(TATTACH, &body), Err(EINVAL));
    c.finish().unwrap().unwrap();
}

fn attached_without_attach(root: &Path) -> Client {
    let mut c = Client::connect(config(root));
    c.version(ROOT_MSIZE).unwrap();
    c
}

#[test]
fn walk_lopen_and_read_a_file() {
    let dir = TestDir::new("read");
    std_write(&dir.path.join("hello.txt"), b"hello world");
    let mut c = attached(config(&dir.path), ROOT_MSIZE);

    let qids = c.walk(0, 1, &["hello.txt"]).unwrap();
    assert_eq!(qids.len(), 1);
    assert_eq!(qids[0].typ, 0, "regular file");
    let (qid, iounit) = c.lopen(1, O_RDONLY).unwrap();
    assert_eq!(qid, qids[0]);
    assert_eq!(iounit, ROOT_MSIZE - 24);
    assert_eq!(c.read(1, 0, 100).unwrap(), b"hello world");
    assert_eq!(c.read(1, 6, 100).unwrap(), b"world");
    assert!(c.read(1, 100, 10).unwrap().is_empty());
    c.finish().unwrap().unwrap();
}

#[test]
fn create_write_and_read_back() {
    let dir = TestDir::new("create");
    let mut c = attached(config(&dir.path), ROOT_MSIZE);
    c.walk(0, 1, &[]).unwrap();
    c.lcreate(1, "new.bin", O_RDWR | O_CREAT).unwrap();
    let data = pattern(5000, 3);
    assert_eq!(c.write(1, 0, &data).unwrap(), 5000);
    c.clunk(1).unwrap();

    c.walk(0, 2, &["new.bin"]).unwrap();
    c.lopen(2, O_RDONLY).unwrap();
    let mut back = Vec::new();
    loop {
        let chunk = c.read(2, back.len() as u64, 1000).unwrap();
        if chunk.is_empty() {
            break;
        }
        back.extend(chunk);
    }
    assert_eq!(back, data);

    // O_EXCL on an existing name is EEXIST; O_TRUNC empties it.
    c.walk(0, 3, &[]).unwrap();
    assert_eq!(c.lcreate(3, "new.bin", O_RDWR | O_CREAT | O_EXCL), Err(EEXIST));
    c.walk(0, 4, &[]).unwrap();
    c.lcreate(4, "new.bin", O_WRONLY | O_TRUNC).unwrap();
    c.clunk(4).unwrap();
    assert_eq!(fs::metadata(dir.path.join("new.bin")).unwrap().len(), 0);
    c.finish().unwrap().unwrap();
}

#[test]
fn large_io_in_chunks_above_and_below_msize() {
    let dir = TestDir::new("chunks");
    let msize = 8192;
    let mut c = attached(config(&dir.path), msize);
    let data = pattern(300_000, 11);

    // Writes sized to the largest payload that fits in one Twrite.
    c.walk(0, 1, &[]).unwrap();
    c.lcreate(1, "big.bin", O_RDWR | O_CREAT).unwrap();
    let chunk = (msize - 23) as usize;
    for (i, piece) in data.chunks(chunk).enumerate() {
        let off = (i * chunk) as u64;
        assert_eq!(c.write(1, off, piece).unwrap() as usize, piece.len());
    }
    c.clunk(1).unwrap();

    // Reads asked for far more than msize come back clamped to the reply limit.
    c.walk(0, 2, &["big.bin"]).unwrap();
    c.lopen(2, O_RDONLY).unwrap();
    let first = c.read(2, 0, u32::MAX).unwrap();
    assert!(!first.is_empty() && first.len() <= (msize - 11) as usize);

    let mut back = first.clone();
    loop {
        let piece = c.read(2, back.len() as u64, 1_000_000).unwrap();
        if piece.is_empty() {
            break;
        }
        back.extend(piece);
    }
    assert_eq!(back, data);

    // Small writes below msize through a second fid.
    c.walk(0, 3, &["big.bin"]).unwrap();
    c.lopen(3, O_RDWR).unwrap();
    assert_eq!(c.write(3, 0, b"ABC").unwrap(), 3);
    assert_eq!(c.read(2, 0, 3).unwrap(), b"ABC");
    c.finish().unwrap().unwrap();
}

#[test]
fn readdir_paginates_hundreds_of_entries_with_stable_cookies() {
    let dir = TestDir::new("readdir");
    for i in 0..300 {
        std_write(&dir.path.join(format!("f{i:03}")), b"");
    }
    fs::create_dir(dir.path.join("zdir")).unwrap();
    let mut c = attached(config(&dir.path), ROOT_MSIZE);
    c.walk(0, 1, &[]).unwrap();
    c.lopen(1, O_RDONLY).unwrap();

    let mut all: Vec<DirItem> = Vec::new();
    let mut pages = 0;
    loop {
        let page = c.readdir(1, all.last().map_or(0, |e| e.offset), 512).unwrap();
        if page.is_empty() {
            break;
        }
        pages += 1;
        all.extend(page);
    }
    assert!(pages > 1, "a 512-byte budget must need several pages");

    let mut expected: Vec<String> = vec![".".into(), "..".into()];
    expected.extend((0..300).map(|i| format!("f{i:03}")));
    expected.push("zdir".into());
    let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, expected.iter().map(String::as_str).collect::<Vec<_>>());

    for (k, e) in all.iter().enumerate() {
        assert_eq!(e.offset, (k + 1) as u64, "cookie for entry {k}");
    }
    let zdir = all.last().unwrap();
    assert_eq!(zdir.typ, 4, "DT_DIR");
    assert_eq!(all[2].typ, 8, "DT_REG");

    // A cookie remembered from an earlier page still lands on the same entry.
    let mid = c.readdir(1, 100, 512).unwrap();
    assert_eq!(mid[0].name, all[100].name);

    // Offset 0 rewinds to the start.
    let rewound = c.readdir(1, 0, 512).unwrap();
    assert_eq!(rewound[0].name, ".");
    c.finish().unwrap().unwrap();
}

#[test]
fn mkdir_rename_unlink_and_rmdir_semantics() {
    let dir = TestDir::new("tree-ops");
    let mut c = attached(config(&dir.path), ROOT_MSIZE);
    let d = c.mkdir(0, "d").unwrap();
    assert_eq!(d.typ, 0x80);
    assert_eq!(c.mkdir(0, "d"), Err(EEXIST));

    c.walk(0, 1, &["d"]).unwrap();
    c.lcreate(1, "f", O_RDWR | O_CREAT).unwrap();
    c.clunk(1).unwrap();

    c.walk(0, 2, &["d"]).unwrap();
    c.renameat(2, "f", 2, "g").unwrap();
    assert!(dir.path.join("d").join("g").exists());
    assert!(!dir.path.join("d").join("f").exists());

    c.mkdir(2, "sub").unwrap();
    assert_eq!(c.unlinkat(0, "d", 0), Err(EISDIR), "unlink of a directory");
    assert_eq!(c.unlinkat(0, "d", AT_REMOVEDIR), Err(ENOTEMPTY));
    assert_eq!(c.unlinkat(2, "g", AT_REMOVEDIR), Err(ENOTDIR));
    c.unlinkat(2, "sub", AT_REMOVEDIR).unwrap();
    c.unlinkat(2, "g", 0).unwrap();
    assert_eq!(c.unlinkat(2, "missing", 0), Err(ENOENT));
    c.unlinkat(0, "d", AT_REMOVEDIR).unwrap();
    assert!(!dir.path.join("d").exists());
    c.finish().unwrap().unwrap();
}

#[test]
fn read_only_share_refuses_every_mutation() {
    let dir = TestDir::new("ro");
    std_write(&dir.path.join("ro.txt"), b"data");
    let mut cfg = Config::new(&dir.path, TOKEN);
    cfg.read_only = true;
    let mut c = attached(Arc::new(cfg), ROOT_MSIZE);

    c.walk(0, 1, &[]).unwrap();
    assert_eq!(c.lcreate(1, "x", O_RDWR | O_CREAT), Err(EROFS));
    assert_eq!(c.mkdir(0, "d"), Err(EROFS));
    assert_eq!(c.unlinkat(0, "ro.txt", 0), Err(EROFS));
    assert_eq!(c.renameat(0, "ro.txt", 0, "x"), Err(EROFS));

    c.walk(0, 2, &["ro.txt"]).unwrap();
    assert_eq!(c.lopen(2, O_WRONLY), Err(EROFS));
    assert_eq!(c.lopen(2, O_RDWR | O_TRUNC), Err(EROFS));
    assert_eq!(c.setattr(2, 0x08, 0, 0, 0), Err(EROFS));
    c.lopen(2, O_RDONLY).unwrap();
    assert_eq!(c.read(2, 0, 10).unwrap(), b"data");
    assert!(c.write(2, 0, b"x").is_err());

    let attr = c.getattr(2, 0x7ff).unwrap();
    assert_eq!(attr.mode & 0o777, 0o444, "write bits stripped");
    assert_eq!(c.remove(2), Err(EROFS));
    assert_eq!(fs::read(dir.path.join("ro.txt")).unwrap(), b"data");
    c.finish().unwrap().unwrap();
}

#[test]
fn path_traversal_stays_inside_the_root() {
    let dir = TestDir::new("traverse");
    std_write(&dir.path.join("top.txt"), b"t");
    fs::create_dir(dir.path.join("sub")).unwrap();
    std_write(&dir.path.join("sub").join("inner.txt"), b"i");
    let mut c = attached(config(&dir.path), ROOT_MSIZE);

    let root_qid = c.walk(0, 9, &["."]).unwrap()[0];
    assert_eq!(c.walk(0, 1, &[".."]).unwrap()[0], root_qid, ".. at root stays at root");
    assert_eq!(c.walk(0, 2, &["..", ".."]).unwrap()[1], root_qid);

    let top = c.walk(0, 3, &["top.txt"]).unwrap()[0];
    let via_up = c
        .walk(0, 4, &["sub", "..", "..", "..", "top.txt"])
        .unwrap();
    assert_eq!(via_up.len(), 5);
    assert_eq!(via_up[4], top, "escaping attempts land on the root's file");

    assert_eq!(c.walk(0, 5, &["/etc"]), Err(EINVAL));
    assert_eq!(c.walk(0, 5, &["a/b"]), Err(EINVAL));
    assert_eq!(c.walk(0, 5, &["\\x"]), Err(EINVAL));
    assert_eq!(c.walk(0, 5, &["C:"]), Err(EINVAL));
    assert_eq!(c.walk(0, 5, &[""]), Err(EINVAL));

    // A failing later element gives a partial walk; the new fid is not created.
    assert_eq!(c.walk(0, 6, &["..", "/x"]).unwrap().len(), 1);
    assert_eq!(c.walk(0, 7, &["top.txt", "x"]).unwrap().len(), 1, "file is not a directory");
    assert_eq!(c.walk(0, 8, &["nope"]), Err(ENOENT));
    assert_eq!(c.walk(8, 10, &[]), Err(EBADF), "failed walk leaves no fid");

    assert_eq!(c.walk(0, 11, &["sub", "inner.txt"]).unwrap().len(), 2);
    assert_eq!(c.walk(0, 1, &[]), Err(EINVAL), "newfid already in use");
    c.finish().unwrap().unwrap();
}

#[test]
fn name_validation_applies_on_every_platform() {
    let dir = TestDir::new("names");
    let mut c = attached(config(&dir.path), ROOT_MSIZE);
    let long = "x".repeat(256);
    let bad: Vec<(&str, u32)> = vec![
        ("a/b", EINVAL),
        ("a\\b", EINVAL),
        ("a:b", EINVAL),
        ("a*b", EINVAL),
        ("a?b", EINVAL),
        ("a\"b", EINVAL),
        ("a<b", EINVAL),
        ("a>b", EINVAL),
        ("a|b", EINVAL),
        ("CON", EINVAL),
        ("nul.txt", EINVAL),
        ("COM1", EINVAL),
        ("lpt9.log", EINVAL),
        ("trailing.", EINVAL),
        ("trailing ", EINVAL),
        ("", EINVAL),
        ("a\u{1}b", EINVAL),
        (long.as_str(), ENAMETOOLONG),
    ];
    let mut fid = 10;
    for (name, errno) in &bad {
        fid += 1;
        c.walk(0, fid, &[]).unwrap();
        assert_eq!(c.lcreate(fid, name, O_RDWR | O_CREAT), Err(*errno), "lcreate {name:?}");
        assert_eq!(c.mkdir(0, name), Err(*errno), "mkdir {name:?}");
        fid += 1;
        // Walking a bad name returns its errno; "." and ".." are handled separately.
        assert_eq!(c.walk(0, fid, &[*name]), Err(*errno), "walk {name:?}");
    }
    assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 0, "nothing was created");

    // "." and ".." are valid walk elements, not names to create.
    assert_eq!(c.walk(0, 100, &["."]).unwrap().len(), 1);
    assert_eq!(c.walk(0, 101, &[".."]).unwrap().len(), 1);

    // Names that merely resemble reserved ones are fine.
    let goods: Vec<String> = [
        "normal.txt",
        "CONSOLE",
        "com10",
        "name with space",
        "a.b.c",
        ".hidden",
        "unicode-\u{e9}",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain(std::iter::once("y".repeat(255)))
    .collect();
    for good in &goods {
        fid += 1;
        c.walk(0, fid, &[]).unwrap();
        c.lcreate(fid, good, O_RDWR | O_CREAT)
            .unwrap_or_else(|e| panic!("create {good:?} failed with {e}"));
        c.clunk(fid).unwrap();
        assert!(dir.path.join(good).is_file(), "{good:?}");
    }
    c.finish().unwrap().unwrap();
}

#[test]
fn getattr_reports_policy_fields() {
    let dir = TestDir::new("getattr");
    std_write(&dir.path.join("g.txt"), b"hello");
    fs::create_dir(dir.path.join("gd")).unwrap();
    let mut c = attached(config(&dir.path), ROOT_MSIZE);

    c.walk(0, 1, &["g.txt"]).unwrap();
    let a = c.getattr(1, 0x7ff).unwrap();
    assert_eq!(a.valid, 0x7ff);
    assert_eq!(a.mode, 0o100644);
    assert_eq!((a.uid, a.gid, a.nlink), (0, 0, 1));
    assert_eq!(a.size, 5);
    assert_eq!(a.blksize, 4096);
    assert_eq!(a.blocks, 8);
    assert_eq!(a.qid.typ, 0);
    assert!(a.mtime.0 > 1_000_000_000);
    assert!(a.atime.0 > 0 && a.ctime.0 > 0);

    let root = c.getattr(0, 0x7ff).unwrap();
    assert_eq!(root.mode, 0o040755);
    assert_eq!(root.qid.typ, 0x80);

    c.walk(0, 2, &["gd"]).unwrap();
    assert_eq!(c.getattr(2, 0x7ff).unwrap().mode, 0o040755);

    assert_eq!(c.getattr(1, 0x1).unwrap().valid, 0x1, "valid echoes the requested bits");
    c.finish().unwrap().unwrap();
}

#[test]
fn setattr_truncates_sets_mtime_and_checks_ranges() {
    let dir = TestDir::new("setattr");
    std_write(&dir.path.join("s.txt"), b"0123456789");
    fs::create_dir(dir.path.join("d")).unwrap();
    let mut c = attached(config(&dir.path), ROOT_MSIZE);

    c.walk(0, 1, &["s.txt"]).unwrap();
    c.setattr(1, 0x08, 3, 0, 0).unwrap();
    assert_eq!(c.getattr(1, 0x7ff).unwrap().size, 3);
    c.lopen(1, O_RDONLY).unwrap();
    assert_eq!(c.read(1, 0, 100).unwrap(), b"012");

    // SIZE | MTIME | MTIME_SET
    c.setattr(1, 0x08 | 0x20 | 0x100, 3, 1_000_000_000, 0).unwrap();
    assert_eq!(c.getattr(1, 0x7ff).unwrap().mtime.0, 1_000_000_000);

    // mode, uid and gid are accepted and ignored.
    c.setattr(1, 0x01 | 0x02 | 0x04, 0, 0, 0).unwrap();

    c.walk(0, 2, &["d"]).unwrap();
    assert_eq!(c.setattr(2, 0x08, 0, 0, 0), Err(EISDIR));
    assert_eq!(c.setattr(1, 0x08, 1 << 40, 0, 0), Err(EFBIG));
    assert_eq!(
        c.setattr(1, 0x20 | 0x100, 0, 1, 2_000_000_000),
        Err(EINVAL),
        "nanoseconds out of range"
    );
    c.finish().unwrap().unwrap();
}

#[test]
fn statfs_reports_fixed_geometry() {
    let dir = TestDir::new("statfs");
    let mut c = attached(config(&dir.path), ROOT_MSIZE);
    let body = c.call(TSTATFS, &B::new().u32(0)).unwrap();
    assert_eq!(body.len(), 60);
    let mut r = Cur::new(&body);
    assert_eq!(r.u32(), 0x0102_1997, "V9FS_MAGIC");
    assert_eq!(r.u32(), 4096, "block size");
    let _blocks = r.u64();
    let bfree = r.u64();
    let bavail = r.u64();
    assert!(bfree > 0 && bavail > 0);
    let _files = r.u64();
    let _ffree = r.u64();
    let _fsid = r.u64();
    assert_eq!(r.u32(), 255, "name length");
    assert_eq!(c.call(TSTATFS, &B::new().u32(99)), Err(EBADF));
    c.finish().unwrap().unwrap();
}

#[test]
fn clunked_fid_is_dead() {
    let dir = TestDir::new("dead");
    std_write(&dir.path.join("dead.txt"), b"x");
    let mut c = attached(config(&dir.path), ROOT_MSIZE);
    c.walk(0, 1, &["dead.txt"]).unwrap();
    c.clunk(1).unwrap();
    assert_eq!(c.getattr(1, 0x7ff), Err(EBADF));
    assert_eq!(c.walk(1, 2, &[]), Err(EBADF));
    assert_eq!(c.lopen(1, O_RDONLY), Err(EBADF));
    assert_eq!(c.clunk(1), Err(EBADF));
    c.finish().unwrap().unwrap();
}

#[test]
fn malformed_and_oversized_frames_close_the_connection_cleanly() {
    let dir = TestDir::new("malformed");

    // Declared size above msize: rejected before any body is read.
    let mut c = attached(config(&dir.path), 8192);
    c.send_raw(&8193u32.to_le_bytes());
    assert!(c.recv_frame().is_err(), "server must close");
    let err = c.finish().unwrap().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);

    // Declared size below the 7-byte header.
    let mut c = attached(config(&dir.path), 8192);
    c.send_raw(&6u32.to_le_bytes());
    assert!(c.recv_frame().is_err());
    assert_eq!(c.finish().unwrap().unwrap_err().kind(), io::ErrorKind::InvalidData);

    // Twalk claiming three names with one present.
    let mut c = attached(config(&dir.path), 8192);
    let body = B::new().u32(0).u32(1).u16(3).s("a");
    c.send_raw(&frame(TWALK, 7, &body.0));
    assert!(c.recv_frame().is_err());
    assert_eq!(c.finish().unwrap().unwrap_err().kind(), io::ErrorKind::InvalidData);

    // Tlcreate whose name length runs past the body.
    let mut c = attached(config(&dir.path), 8192);
    let body = B::new().u32(0).u16(9999).raw(b"ab");
    c.send_raw(&frame(TLCREATE, 8, &body.0));
    assert!(c.recv_frame().is_err());
    assert_eq!(c.finish().unwrap().unwrap_err().kind(), io::ErrorKind::InvalidData);

    // Frame cut off by end of stream: a clean close, not an error.
    let mut c = attached(config(&dir.path), 8192);
    c.send_raw(&100u32.to_le_bytes());
    c.send_raw(&[TGETATTR, 0, 0]);
    c.finish().unwrap().unwrap();
}

#[test]
fn unknown_message_type_is_enosys_and_the_session_continues() {
    let dir = TestDir::new("unknown");
    let mut c = attached(config(&dir.path), ROOT_MSIZE);
    assert_eq!(c.call(99, &B::new()), Err(ENOSYS));
    assert_eq!(c.call(TAUTH, &B::new().u32(0).u32(0)), Err(ENOSYS));
    assert_eq!(c.walk(0, 1, &[]).unwrap().len(), 0);
    c.finish().unwrap().unwrap();
}

#[test]
fn fid_table_is_capped_at_4096() {
    let dir = TestDir::new("fidcap");
    let mut c = attached(config(&dir.path), 8192);
    // fid 0 plus 4095 clones fills the table.
    for n in 1..4096u32 {
        c.walk(0, n, &[]).unwrap_or_else(|e| panic!("clone {n} failed with {e}"));
    }
    assert_eq!(c.walk(0, 4096, &[]), Err(EMFILE));
    c.clunk(1).unwrap();
    c.walk(0, 4096, &[]).unwrap();
    c.finish().unwrap().unwrap();
}

#[test]
fn fids_cannot_be_opened_as_devices_and_open_modes_are_enforced() {
    let dir = TestDir::new("modes");
    std_write(&dir.path.join("m.txt"), b"abc");
    fs::create_dir(dir.path.join("dd")).unwrap();
    let mut c = attached(config(&dir.path), ROOT_MSIZE);

    c.walk(0, 1, &["dd"]).unwrap();
    assert_eq!(c.lopen(1, O_WRONLY), Err(EISDIR));
    assert_eq!(c.lopen(1, O_RDWR), Err(EISDIR));
    c.lopen(1, O_RDONLY).unwrap();
    assert_eq!(c.read(1, 0, 10), Err(EISDIR));
    assert_eq!(c.lopen(1, O_RDONLY), Err(EINVAL), "already open");

    c.walk(0, 2, &["m.txt"]).unwrap();
    c.lopen(2, O_RDONLY).unwrap();
    assert_eq!(c.write(2, 0, b"x"), Err(EBADF), "read-only open");
    assert_eq!(c.readdir(2, 0, 100), Err(ENOTDIR));

    c.walk(0, 3, &["m.txt"]).unwrap();
    c.lopen(3, O_WRONLY).unwrap();
    assert_eq!(c.read(3, 0, 10), Err(EBADF), "write-only open");
    assert_eq!(c.write(3, 0, b"Z").unwrap(), 1);

    c.walk(0, 4, &["m.txt"]).unwrap();
    assert_eq!(c.lopen(4, 3), Err(EINVAL), "access mode 3 is invalid");

    c.walk(0, 5, &["m.txt"]).unwrap();
    c.lopen(5, O_WRONLY | O_TRUNC).unwrap();
    assert_eq!(c.getattr(5, 0x7ff).unwrap().size, 0);

    c.walk(0, 6, &["m.txt"]).unwrap();
    assert_eq!(c.read(6, 0, 10), Err(EBADF), "walked but not opened");
    c.finish().unwrap().unwrap();
}

#[test]
fn unsupported_operations_return_their_errnos() {
    let dir = TestDir::new("unsupported");
    let mut c = attached(config(&dir.path), ROOT_MSIZE);
    assert_eq!(c.call(TSYMLINK, &B::new().u32(0).s("n").s("t").u32(0)), Err(EPERM));
    assert_eq!(c.call(TMKNOD, &B::new().u32(0).s("n").u32(0).u32(0).u32(0).u32(0)), Err(EPERM));
    assert_eq!(c.call(TLINK, &B::new().u32(0).u32(0).s("n")), Err(EPERM));
    assert_eq!(c.call(TREADLINK, &B::new().u32(0)), Err(ENOSYS));
    assert_eq!(c.call(TXATTRWALK, &B::new().u32(0).u32(1).s("user.x")), Err(ENOTSUP));
    assert_eq!(
        c.call(TXATTRCREATE, &B::new().u32(0).s("user.x").u64(1).u32(0)),
        Err(ENOTSUP)
    );
    c.finish().unwrap().unwrap();
}

#[test]
fn flush_lock_getlock_and_fsync() {
    let dir = TestDir::new("misc");
    std_write(&dir.path.join("l.txt"), b"x");
    let mut c = attached(config(&dir.path), ROOT_MSIZE);

    c.call(TFLUSH, &B::new().u16(3)).unwrap();

    c.walk(0, 1, &["l.txt"]).unwrap();
    let lock = c
        .call(
            TLOCK,
            &B::new().u32(1).u8(0).u32(0).u64(0).u64(0).u32(7).s("client"),
        )
        .unwrap();
    assert_eq!(lock, vec![0], "P9_LOCK_SUCCESS");

    let got = c
        .call(
            TGETLOCK,
            &B::new().u32(1).u8(0).u64(0).u64(10).u32(7).s("client"),
        )
        .unwrap();
    assert_eq!(got[0], 2, "F_UNLCK");

    assert_eq!(c.call(TLOCK, &B::new().u32(99).u8(0).u32(0).u64(0).u64(0).u32(0).s("")), Err(EBADF));

    // fsync needs an open fid.
    assert_eq!(c.call(TFSYNC, &B::new().u32(1).u32(0)), Err(EBADF));
    c.lopen(1, O_RDWR).unwrap();
    c.call(TFSYNC, &B::new().u32(1).u32(0)).unwrap();
    c.finish().unwrap().unwrap();
}

#[cfg(unix)]
fn make_dir_link(link: &Path, target: &Path) -> Option<&'static str> {
    std::os::unix::fs::symlink(target, link).ok().map(|_| "symlink")
}

#[cfg(windows)]
fn make_dir_link(link: &Path, target: &Path) -> Option<&'static str> {
    if std::os::windows::fs::symlink_dir(target, link).is_ok() {
        return Some("symlink");
    }
    // Junctions need no special privilege.
    let status = std::process::Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(target)
        .output()
        .ok()?;
    status.status.success().then_some("junction")
}

#[cfg(unix)]
fn make_file_link(link: &Path, target: &Path) -> Option<&'static str> {
    std::os::unix::fs::symlink(target, link).ok().map(|_| "symlink")
}

#[cfg(windows)]
fn make_file_link(link: &Path, target: &Path) -> Option<&'static str> {
    std::os::windows::fs::symlink_file(target, link)
        .ok()
        .map(|_| "symlink")
}

#[test]
fn symlinks_and_junctions_cannot_be_walked_or_opened() {
    let dir = TestDir::new("escape");
    let outside = TestDir::new("outside");
    std_write(&outside.path.join("secret.txt"), b"classified");
    fs::create_dir(dir.path.join("sub")).unwrap();

    let dir_link = make_dir_link(&dir.path.join("escape"), &outside.path);
    let Some(kind) = dir_link else {
        println!("SKIP symlink_escape: this OS denied creating a directory link");
        return;
    };
    println!("symlink_escape: directory link created as {kind}");
    let file_link = make_file_link(&dir.path.join("flink"), &outside.path.join("secret.txt"));
    let sub_link = make_dir_link(&dir.path.join("sub").join("up"), &outside.path);
    if file_link.is_none() {
        println!("note: file symlink not created; file-link checks skipped");
    }

    let mut c = attached(config(&dir.path), ROOT_MSIZE);
    assert_eq!(c.walk(0, 1, &["escape"]), Err(EACCES));
    assert_eq!(c.walk(0, 2, &["escape", "secret.txt"]), Err(EACCES));
    assert_eq!(c.walk(0, 3, &["escape", ".."]), Err(EACCES));

    if file_link.is_some() {
        assert_eq!(c.walk(0, 4, &["flink"]), Err(EACCES));
    }
    if sub_link.is_some() {
        // The walk stops at the link and returns a partial result.
        assert_eq!(c.walk(0, 5, &["sub", "up"]).unwrap().len(), 1);
        assert_eq!(c.walk(0, 6, &["sub", "up", "secret.txt"]).unwrap().len(), 1);
        assert_eq!(c.walk(6, 7, &[]), Err(EBADF), "partial walk made no fid");
    }

    // Links are not listed, and cannot be removed through the share.
    let names: Vec<String> = {
        c.walk(0, 8, &[]).unwrap();
        c.lopen(8, O_RDONLY).unwrap();
        c.readdir(8, 0, ROOT_MSIZE - 11)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect()
    };
    assert!(!names.iter().any(|n| n == "escape"), "{names:?}");
    assert_eq!(c.unlinkat(0, "escape", AT_REMOVEDIR), Err(EACCES));

    // Nothing outside was touched.
    assert_eq!(fs::read(outside.path.join("secret.txt")).unwrap(), b"classified");
    c.finish().unwrap().unwrap();
}
