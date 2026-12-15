//! QEMU `fw_cfg`: the firmware configuration device that OVMF reads at boot.
//!
//! Follows QEMU's `hw/nvram/fw_cfg.c` and `docs/specs/fw_cfg.rst` for the parts
//! OVMF's QemuFwCfgLib uses:
//!
//! - The selector at [`FW_CFG_BASE`] + 0 (16-bit write) picks a key and rewinds
//!   the data offset to 0.
//! - The data port at +1 returns the selected item one byte per read and
//!   advances the offset. Reads past the end of an item return 0, as do reads
//!   of an unknown key.
//! - The DMA address register at +4..+12 holds a big-endian 64-bit guest
//!   address. Reads return the DMA signature `"QEMU CFG"`. A write that covers
//!   the low 32 bits (+8..+12) starts a transfer. The address points to a
//!   16-byte big-endian block `{control, length, address}`. When the transfer
//!   ends, the control field is rewritten to 0, or to `ERROR` on failure.
//!
//! Keys: `0x0000` is the signature `"QEMU"`, `0x0001` the interface ID (3:
//! traditional plus DMA), `0x0019` the file directory. Files are selected from
//! `0x0020` upwards in insertion order. Other keys are added with
//! [`FwCfgBuilder::add_bytes`].
//!
//! The device is read-only. A DMA write request fails, whereas reading or
//! skipping an unknown key (or past the end of an item) yields zeros and
//! clears the DMA control word to 0, matching QEMU's `hw/nvram/fw_cfg.c`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::{GuestRam, PioDevice};

/// First I/O port of the device: selector at +0, data at +1, DMA address at +4..+12.
pub const FW_CFG_BASE: u16 = 0x510;
/// Number of ports the device claims, `FW_CFG_BASE..FW_CFG_BASE + FW_CFG_LEN`.
pub const FW_CFG_LEN: u16 = 12;

/// Key of the file directory.
pub const KEY_FILE_DIR: u16 = 0x0019;
/// First file selector. Files take `FILE_FIRST_KEY`, `FILE_FIRST_KEY + 1`, ...
pub const FILE_FIRST_KEY: u16 = 0x0020;

const SELECTOR: u64 = 0;
const DATA: u64 = 1;
const DMA_REG: u64 = 4;
const DMA_REG_END: u64 = DMA_REG + 8;
/// Offset of the low 32 bits of the DMA address register; writing here starts a transfer.
const DMA_LOW: u64 = 8;

const KEY_SIGNATURE: u16 = 0x0000;
const KEY_ID: u16 = 0x0001;
/// Keys from here up to (not including) `0x8000` belong to files.
const FILE_KEY_END: u16 = 0x8000;
/// Interface ID: bit 0 traditional interface, bit 1 DMA interface.
const ID_VALUE: u32 = 0x3;
const DMA_SIGNATURE: &[u8; 8] = b"QEMU CFG";

const FILE_NAME_LEN: usize = 56;
const FILE_ENTRY_LEN: usize = 4 + 2 + 2 + FILE_NAME_LEN;
const DMA_BLOCK_LEN: usize = 16;
const DMA_CTL_ERROR: u32 = 1 << 0;
const DMA_CTL_READ: u32 = 1 << 1;
const DMA_CTL_SKIP: u32 = 1 << 2;
const DMA_CTL_SELECT: u32 = 1 << 3;
const DMA_CTL_WRITE: u32 = 1 << 4;
/// Largest copy made in one step, so that a long read never allocates a long buffer.
const COPY_CHUNK: usize = 4096;

/// Why an item could not be added to a [`FwCfgBuilder`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FwCfgError {
    #[error("fw_cfg key {0:#06x} is reserved for the device")]
    ReservedKey(u16),
    #[error("fw_cfg key {0:#06x} is already set")]
    DuplicateKey(u16),
    #[error("fw_cfg file name {0:?} must be 1 to 55 ASCII bytes with no NUL")]
    BadFileName(String),
    #[error("fw_cfg file {0:?} already exists")]
    DuplicateFile(String),
    #[error("fw_cfg item of {0} bytes is too large (at most 4 GiB - 1)")]
    TooLarge(usize),
    #[error("too many fw_cfg files")]
    TooManyFiles,
}

/// Collects the items and files the firmware will see. Turn it into a device
/// with [`FwCfgBuilder::build`].
pub struct FwCfgBuilder {
    items: BTreeMap<u16, Vec<u8>>,
    files: Vec<FileEntry>,
}

struct FileEntry {
    name: String,
    select: u16,
    data: Vec<u8>,
}

impl FwCfgBuilder {
    /// A builder holding the signature and interface ID items.
    pub fn new() -> Self {
        let mut items = BTreeMap::new();
        items.insert(KEY_SIGNATURE, b"QEMU".to_vec());
        items.insert(KEY_ID, ID_VALUE.to_le_bytes().to_vec());
        Self { items, files: Vec::new() }
    }

    /// Add an item under `key`. Multi-byte values are the caller's to encode
    /// (QEMU stores fixed-size integers little endian).
    ///
    /// Fails for the signature, ID and directory keys, for keys in the file
    /// range (`0x0020..0x8000`), and for a key already set.
    pub fn add_bytes(&mut self, key: u16, data: Vec<u8>) -> Result<(), FwCfgError> {
        let reserved = matches!(key, KEY_SIGNATURE | KEY_ID | KEY_FILE_DIR)
            || (FILE_FIRST_KEY..FILE_KEY_END).contains(&key);
        if reserved {
            return Err(FwCfgError::ReservedKey(key));
        }
        check_len(data.len())?;
        if self.items.contains_key(&key) {
            return Err(FwCfgError::DuplicateKey(key));
        }
        self.items.insert(key, data);
        Ok(())
    }

    /// Add a named file. Returns the selector the file is read through.
    ///
    /// Names are ASCII, 1 to 55 bytes, with no NUL, and unique.
    pub fn add_file(&mut self, name: &str, data: Vec<u8>) -> Result<u16, FwCfgError> {
        let valid = !name.is_empty() && name.len() < FILE_NAME_LEN && name.is_ascii() && !name.contains('\0');
        if !valid {
            return Err(FwCfgError::BadFileName(name.to_owned()));
        }
        if self.files.iter().any(|f| f.name == name) {
            return Err(FwCfgError::DuplicateFile(name.to_owned()));
        }
        check_len(data.len())?;
        let select = u16::try_from(self.files.len())
            .ok()
            .and_then(|n| FILE_FIRST_KEY.checked_add(n))
            .filter(|&key| key < FILE_KEY_END)
            .ok_or(FwCfgError::TooManyFiles)?;
        self.files.push(FileEntry { name: name.to_owned(), select, data });
        Ok(select)
    }

    /// Build the device. The file directory is generated here: entries sorted
    /// by name, as QEMU does.
    pub fn build(self, ram: Arc<dyn GuestRam>) -> FwCfg {
        let Self { mut items, mut files } = self;

        files.sort_by(|a, b| a.name.cmp(&b.name));
        let mut dir = Vec::with_capacity(4 + files.len() * FILE_ENTRY_LEN);
        // Lossless: `add_file` caps the count far below u32::MAX.
        dir.extend_from_slice(&(files.len() as u32).to_be_bytes());
        for file in &files {
            // Lossless: `check_len` bounds every item to u32.
            dir.extend_from_slice(&(file.data.len() as u32).to_be_bytes());
            dir.extend_from_slice(&file.select.to_be_bytes());
            dir.extend_from_slice(&[0, 0]);
            let mut name = [0u8; FILE_NAME_LEN];
            name[..file.name.len()].copy_from_slice(file.name.as_bytes());
            dir.extend_from_slice(&name);
        }
        items.insert(KEY_FILE_DIR, dir);

        for file in files {
            items.insert(file.select, file.data);
        }
        FwCfg { items, ram, state: Mutex::new(State::default()) }
    }
}

impl Default for FwCfgBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Items must fit the 32-bit length fields of the DMA and directory formats.
fn check_len(len: usize) -> Result<(), FwCfgError> {
    u32::try_from(len).map(|_| ()).map_err(|_| FwCfgError::TooLarge(len))
}

/// The fw_cfg device. Shared by the vCPUs; all mutable state is behind one lock.
pub struct FwCfg {
    /// Immutable after build, so reads need no lock.
    items: BTreeMap<u16, Vec<u8>>,
    ram: Arc<dyn GuestRam>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Selected key. Keys not in `items` read as empty.
    key: u16,
    /// Byte offset of the next data-port read within the selected item.
    offset: usize,
    /// DMA address register, as the guest wrote it (big endian).
    dma: [u8; 8],
}

impl FwCfg {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn select(st: &mut State, key: u16) {
        st.key = key;
        st.offset = 0;
    }

    fn next_byte(&self, st: &mut State) -> u8 {
        let byte = self.items.get(&st.key).and_then(|item| item.get(st.offset)).copied().unwrap_or(0);
        st.offset = st.offset.saturating_add(1);
        byte
    }

    /// Run the DMA transfer whose control block the DMA register points at.
    fn run_dma(&self, st: &mut State) {
        let block_gpa = u64::from_be_bytes(st.dma);
        st.dma = [0; 8];
        let mut block = [0u8; DMA_BLOCK_LEN];
        if !self.ram.read(block_gpa, &mut block) {
            log::warn!("fw_cfg DMA: control block at {block_gpa:#x} is outside guest RAM");
            return;
        }
        let control = be_u32(&block[0..4]);
        let length = be_u32(&block[4..8]);
        let target = u64::from_be_bytes([
            block[8], block[9], block[10], block[11], block[12], block[13], block[14], block[15],
        ]);

        let status = if self.transfer(st, control, length, target) { 0 } else { DMA_CTL_ERROR };
        // Only the control word is written back.
        if !self.ram.write(block_gpa, &status.to_be_bytes()) {
            log::warn!("fw_cfg DMA: cannot write status to {block_gpa:#x}");
        }
    }

    /// Carry out one control block. Returns `false` for a failed request.
    fn transfer(&self, st: &mut State, control: u32, length: u32, target: u64) -> bool {
        if control & DMA_CTL_SELECT != 0 {
            let key = (control >> 16) as u16;
            Self::select(st, key);
        }
        if control & DMA_CTL_WRITE != 0 {
            // No item is writable.
            return false;
        }
        if control & DMA_CTL_READ != 0 {
            let mut remaining = length as usize;
            let mut dst = target;
            let mut chunk = [0u8; COPY_CHUNK];
            while remaining > 0 {
                let n = remaining.min(COPY_CHUNK);
                for byte in &mut chunk[..n] {
                    *byte = self.next_byte(st);
                }
                if !self.ram.write(dst, &chunk[..n]) {
                    return false;
                }
                remaining -= n;
                dst = dst.saturating_add(n as u64);
            }
        } else if control & DMA_CTL_SKIP != 0 {
            st.offset = st.offset.saturating_add(length as usize);
        }
        true
    }
}

fn be_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

impl PioDevice for FwCfg {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let mut st = self.lock();
        // Dispatch on the access's first port. A multi-byte data-port read
        // returns consecutive item bytes.
        match offset {
            DATA => {
                for byte in data.iter_mut() {
                    *byte = self.next_byte(&mut st);
                }
            }
            DMA_REG..DMA_REG_END => {
                let start = (offset - DMA_REG) as usize;
                for (i, byte) in data.iter_mut().enumerate() {
                    *byte = DMA_SIGNATURE.get(start + i).copied().unwrap_or(0);
                }
            }
            // The selector is write-only.
            _ => data.fill(0),
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let mut st = self.lock();
        match offset {
            SELECTOR => {
                // The key is 16 bits, little endian. A one-byte write sets the low byte.
                let mut key = [0u8; 2];
                for (k, b) in key.iter_mut().zip(data) {
                    *k = *b;
                }
                Self::select(&mut st, u16::from_le_bytes(key));
            }
            DMA_REG..DMA_REG_END => {
                for (i, byte) in data.iter().enumerate() {
                    let pos = offset + i as u64;
                    if (DMA_REG..DMA_REG_END).contains(&pos) {
                        st.dma[(pos - DMA_REG) as usize] = *byte;
                    }
                }
                let covers_low = offset <= DMA_LOW && DMA_LOW < offset + data.len() as u64;
                if covers_low {
                    self.run_dma(&mut st);
                }
            }
            // The data port is read-only. The other ports are unused.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Guest RAM backed by a Vec, with the same bounds rule as the machine.
    struct VecRam(Mutex<Vec<u8>>);

    impl VecRam {
        fn new(len: usize) -> Arc<Self> {
            Arc::new(Self(Mutex::new(vec![0; len])))
        }
        fn bytes(&self, gpa: u64, len: usize) -> Vec<u8> {
            self.0.lock().unwrap()[gpa as usize..gpa as usize + len].to_vec()
        }
    }

    impl GuestRam for VecRam {
        fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
            let ram = self.0.lock().unwrap();
            let Some(src) = ram.get(gpa as usize..).and_then(|s| s.get(..buf.len())) else {
                return false;
            };
            buf.copy_from_slice(src);
            true
        }
        fn write(&self, gpa: u64, buf: &[u8]) -> bool {
            let mut ram = self.0.lock().unwrap();
            let Some(dst) = ram.get_mut(gpa as usize..).and_then(|s| s.get_mut(..buf.len())) else {
                return false;
            };
            dst.copy_from_slice(buf);
            true
        }
    }

    /// Port-level helpers: each read or write goes through the PioDevice path.
    fn select(dev: &FwCfg, key: u16) {
        dev.write(SELECTOR, &key.to_le_bytes());
    }
    fn read_item(dev: &FwCfg, len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        for byte in &mut out {
            dev.read(DATA, std::slice::from_mut(byte));
        }
        out
    }
    fn write_dma_address(dev: &FwCfg, gpa: u64) {
        let bytes = gpa.to_be_bytes();
        dev.write(DMA_REG, &bytes[..4]); // high half at +4: no transfer
        dev.write(DMA_LOW, &bytes[4..]); // low half at +8: starts the transfer
    }
    /// Write a control block at `block` and start the transfer.
    fn run(dev: &FwCfg, block: u64, control: u32, length: u32, target: u64) {
        let ram = &dev.ram;
        let mut bytes = Vec::with_capacity(DMA_BLOCK_LEN);
        bytes.extend_from_slice(&control.to_be_bytes());
        bytes.extend_from_slice(&length.to_be_bytes());
        bytes.extend_from_slice(&target.to_be_bytes());
        assert!(ram.write(block, &bytes));
        write_dma_address(dev, block);
    }
    fn control_at(ram: &VecRam, block: u64) -> u32 {
        be_u32(&ram.bytes(block, 4))
    }

    fn device(builder: FwCfgBuilder, ram: Arc<VecRam>) -> FwCfg {
        builder.build(ram)
    }

    #[test]
    fn signature_and_id_read_back() {
        let dev = device(FwCfgBuilder::new(), VecRam::new(4096));
        select(&dev, KEY_SIGNATURE);
        assert_eq!(read_item(&dev, 4), b"QEMU");
        select(&dev, KEY_ID);
        assert_eq!(read_item(&dev, 4), [3, 0, 0, 0]);
    }

    #[test]
    fn data_reads_past_the_end_are_zero_and_selecting_rewinds() {
        let mut b = FwCfgBuilder::new();
        b.add_bytes(0x0005, vec![2, 0]).unwrap();
        let dev = device(b, VecRam::new(4096));
        select(&dev, 0x0005);
        assert_eq!(read_item(&dev, 4), [2, 0, 0, 0]);
        // Rewinds on selection.
        select(&dev, 0x0005);
        assert_eq!(read_item(&dev, 1), [2]);
    }

    #[test]
    fn unknown_key_reads_zero() {
        let dev = device(FwCfgBuilder::new(), VecRam::new(4096));
        select(&dev, 0x7777);
        assert_eq!(read_item(&dev, 3), [0, 0, 0]);
    }

    #[test]
    fn multi_byte_data_read_returns_consecutive_bytes() {
        let dev = device(FwCfgBuilder::new(), VecRam::new(4096));
        select(&dev, KEY_SIGNATURE);
        let mut two = [0u8; 2];
        dev.read(DATA, &mut two);
        assert_eq!(&two, b"QE");
        assert_eq!(read_item(&dev, 2), b"MU");
    }

    #[test]
    fn dma_signature_reads_qemu_cfg() {
        let dev = device(FwCfgBuilder::new(), VecRam::new(4096));
        let mut all = [0u8; 8];
        dev.read(DMA_REG, &mut all);
        assert_eq!(&all, b"QEMU CFG");
        let mut tail = [0u8; 4];
        dev.read(DMA_REG + 4, &mut tail);
        assert_eq!(&tail, b" CFG");
    }

    #[test]
    fn file_directory_is_big_endian_sorted_and_selects_files() {
        let mut b = FwCfgBuilder::new();
        let sel_b = b.add_file("etc/b", vec![7; 3]).unwrap();
        let sel_a = b.add_file("etc/a", vec![9; 5]).unwrap();
        assert_eq!((sel_b, sel_a), (0x20, 0x21));
        let dev = device(b, VecRam::new(4096));

        select(&dev, KEY_FILE_DIR);
        let dir = read_item(&dev, 4 + 2 * FILE_ENTRY_LEN);
        assert_eq!(be_u32(&dir[0..4]), 2);
        // Entry 0 is "etc/a" (sorted), with size 5 and selector 0x21.
        let first = &dir[4..4 + FILE_ENTRY_LEN];
        assert_eq!(be_u32(&first[0..4]), 5);
        assert_eq!(u16::from_be_bytes([first[4], first[5]]), 0x21);
        assert_eq!(&first[8..8 + 5], b"etc/a");
        assert!(first[8 + 5..8 + FILE_NAME_LEN].iter().all(|&b| b == 0));
        let second = &dir[4 + FILE_ENTRY_LEN..];
        assert_eq!(be_u32(&second[0..4]), 3);
        assert_eq!(u16::from_be_bytes([second[4], second[5]]), 0x20);
        assert_eq!(&second[8..8 + 5], b"etc/b");

        select(&dev, 0x21);
        assert_eq!(read_item(&dev, 5), [9; 5]);
    }

    #[test]
    fn builder_rejects_reserved_and_duplicate_keys() {
        let mut b = FwCfgBuilder::new();
        assert_eq!(b.add_bytes(KEY_SIGNATURE, vec![]), Err(FwCfgError::ReservedKey(0)));
        assert_eq!(b.add_bytes(KEY_ID, vec![]), Err(FwCfgError::ReservedKey(1)));
        assert_eq!(b.add_bytes(KEY_FILE_DIR, vec![]), Err(FwCfgError::ReservedKey(0x19)));
        assert_eq!(b.add_bytes(0x20, vec![]), Err(FwCfgError::ReservedKey(0x20)));
        assert_eq!(b.add_bytes(0x7FFF, vec![]), Err(FwCfgError::ReservedKey(0x7FFF)));
        b.add_bytes(0x8000, vec![1]).unwrap();
        assert_eq!(b.add_bytes(0x8000, vec![2]), Err(FwCfgError::DuplicateKey(0x8000)));
    }

    #[test]
    fn builder_rejects_bad_and_duplicate_file_names() {
        let mut b = FwCfgBuilder::new();
        assert!(matches!(b.add_file("", vec![]), Err(FwCfgError::BadFileName(_))));
        assert!(matches!(b.add_file(&"x".repeat(56), vec![]), Err(FwCfgError::BadFileName(_))));
        assert!(matches!(b.add_file("a\0b", vec![]), Err(FwCfgError::BadFileName(_))));
        assert_eq!(b.add_file(&"x".repeat(55), vec![]), Ok(0x20));
        assert!(matches!(b.add_file("etc/a", vec![]), Ok(0x21)));
        assert!(matches!(b.add_file("etc/a", vec![]), Err(FwCfgError::DuplicateFile(_))));
    }

    #[test]
    fn dma_read_copies_the_item_into_guest_ram() {
        let mut b = FwCfgBuilder::new();
        let payload: Vec<u8> = (0..300u32).map(|i| (i % 251) as u8).collect();
        let sel = b.add_file("etc/payload", payload.clone()).unwrap();
        let ram = VecRam::new(1 << 16);
        let dev = device(b, ram.clone());

        run(&dev, 0x100, DMA_CTL_SELECT | DMA_CTL_READ | (u32::from(sel) << 16), payload.len() as u32, 0x2000);
        assert_eq!(control_at(&ram, 0x100), 0, "successful transfer clears control");
        assert_eq!(ram.bytes(0x2000, payload.len()), payload);
    }

    #[test]
    fn dma_read_spanning_several_chunks() {
        let mut b = FwCfgBuilder::new();
        let payload: Vec<u8> = (0..(COPY_CHUNK * 2 + 17)).map(|i| (i * 7) as u8).collect();
        let sel = b.add_file("etc/big", payload.clone()).unwrap();
        let ram = VecRam::new(1 << 20);
        let dev = device(b, ram.clone());
        run(&dev, 0x100, DMA_CTL_SELECT | DMA_CTL_READ | (u32::from(sel) << 16), payload.len() as u32, 0x1000);
        assert_eq!(control_at(&ram, 0x100), 0);
        assert_eq!(ram.bytes(0x1000, payload.len()), payload);
    }

    #[test]
    fn dma_read_continues_from_the_current_offset() {
        let mut b = FwCfgBuilder::new();
        b.add_bytes(0x0010, (0u8..16).collect()).unwrap();
        let ram = VecRam::new(1 << 16);
        let dev = device(b, ram.clone());
        // Select, skip 4 bytes, then read 4 bytes: the copy is bytes 4..8.
        run(&dev, 0x100, DMA_CTL_SELECT | DMA_CTL_SKIP | (0x0010 << 16), 4, 0);
        assert_eq!(control_at(&ram, 0x100), 0);
        run(&dev, 0x100, DMA_CTL_READ, 4, 0x3000);
        assert_eq!(ram.bytes(0x3000, 4), [4, 5, 6, 7]);
    }

    #[test]
    fn dma_write_request_fails_with_error_status() {
        let ram = VecRam::new(1 << 16);
        let dev = device(FwCfgBuilder::new(), ram.clone());
        run(&dev, 0x100, DMA_CTL_SELECT | DMA_CTL_WRITE, 4, 0x2000);
        assert_eq!(control_at(&ram, 0x100), DMA_CTL_ERROR);
    }

    #[test]
    fn dma_unknown_key_reads_zeros_and_succeeds() {
        let ram = VecRam::new(1 << 16);
        ram.write(0x2000, &[0xAA; 4]);
        let dev = device(FwCfgBuilder::new(), ram.clone());
        run(&dev, 0x100, DMA_CTL_SELECT | DMA_CTL_READ | (0x4242 << 16), 4, 0x2000);
        assert_eq!(control_at(&ram, 0x100), 0);
        assert_eq!(ram.bytes(0x2000, 4), [0; 4], "unknown key reads as zeros");

        // Also when the unknown key is selected via the I/O port before DMA read.
        ram.write(0x2000, &[0xBB; 4]);
        select(&dev, 0x000e);
        run(&dev, 0x100, DMA_CTL_READ, 4, 0x2000);
        assert_eq!(control_at(&ram, 0x100), 0);
        assert_eq!(ram.bytes(0x2000, 4), [0; 4]);
    }

    #[test]
    fn dma_target_outside_ram_fails_and_reports_error() {
        let mut b = FwCfgBuilder::new();
        let sel = b.add_file("etc/x", vec![1; 64]).unwrap();
        let ram = VecRam::new(1 << 16);
        let dev = device(b, ram.clone());
        run(&dev, 0x100, DMA_CTL_SELECT | DMA_CTL_READ | (u32::from(sel) << 16), 64, 0x1_0000 - 8);
        assert_eq!(control_at(&ram, 0x100), DMA_CTL_ERROR);
    }

    #[test]
    fn dma_control_block_outside_ram_is_ignored() {
        let dev = device(FwCfgBuilder::new(), VecRam::new(4096));
        // The block is at 0x10000, past the end of the 4 KiB RAM. Nothing to write back, and no panic.
        write_dma_address(&dev, 0x1_0000);
    }

    #[test]
    fn writing_only_the_high_dword_does_not_start_a_transfer() {
        let ram = VecRam::new(1 << 16);
        let dev = device(FwCfgBuilder::new(), ram.clone());
        ram.write(0x100, &[0xEE; 16]);
        dev.write(DMA_REG, &0x100u64.to_be_bytes()[..4]);
        assert_eq!(control_at(&ram, 0x100), 0xEEEE_EEEE, "control block is untouched");
    }

    #[test]
    fn writing_the_low_dword_starts_the_transfer() {
        let ram = VecRam::new(1 << 16);
        let mut b = FwCfgBuilder::new();
        b.add_bytes(0x0010, vec![0xAA]).unwrap();
        let dev = device(b, ram.clone());
        // Control block: read one byte of key 0x0010 into 0x2000.
        let control = DMA_CTL_SELECT | DMA_CTL_READ | (0x0010 << 16);
        let mut block = Vec::new();
        block.extend_from_slice(&control.to_be_bytes());
        block.extend_from_slice(&1u32.to_be_bytes());
        block.extend_from_slice(&0x2000u64.to_be_bytes());
        ram.write(0x100, &block);
        write_dma_address(&dev, 0x100);
        assert_eq!(ram.bytes(0x2000, 1), [0xAA]);
        assert_eq!(control_at(&ram, 0x100), 0);
    }

    #[test]
    fn dma_address_register_is_cleared_after_transfer() {
        let ram = VecRam::new(1 << 16);
        let mut b = FwCfgBuilder::new();
        b.add_bytes(0x0010, vec![0x5A]).unwrap();
        let dev = device(b, ram.clone());

        // First write a 64-bit address with non-zero high dword; this transfer
        // targets outside RAM and is ignored, but must still clear `st.dma`.
        write_dma_address(&dev, 0x0001_0000_0000_0100);

        // Now write only the low dword (32-bit guest path at offset 8).
        // If the high dword were stale, the block at 0x100 would not be found.
        let control = DMA_CTL_SELECT | DMA_CTL_READ | (0x0010 << 16);
        let mut block = Vec::new();
        block.extend_from_slice(&control.to_be_bytes());
        block.extend_from_slice(&1u32.to_be_bytes());
        block.extend_from_slice(&0x2000u64.to_be_bytes());
        ram.write(0x100, &block);
        dev.write(DMA_LOW, &0x100u32.to_be_bytes());
        assert_eq!(control_at(&ram, 0x100), 0);
        assert_eq!(ram.bytes(0x2000, 1), [0x5A]);
    }

    #[test]
    fn builder_stores_file_contents_in_the_device_not_the_host() {
        // A file's bytes are copied into the device; mutating the builder's inputs later has no effect.
        let data = vec![1u8, 2, 3];
        let mut b = FwCfgBuilder::new();
        b.add_file("etc/f", data.clone()).unwrap();
        let dev = device(b, VecRam::new(4096));
        select(&dev, FILE_FIRST_KEY);
        assert_eq!(read_item(&dev, 3), data);
    }
}
