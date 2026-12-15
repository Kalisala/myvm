//! The QEMU BIOS linker/loader script (`etc/table-loader`).
//!
//! Each entry is 128 bytes, as in QEMU's `hw/acpi/bios-linker-loader.c` and
//! OVMF's `QemuLoader.h`. All fields are little endian:
//!
//! | command        | bytes 0..4 | 4..60 | 60..64 | 64..68 | 68..72 | 116..120 | 120 |
//! |----------------|------------|-------|--------|--------|--------|----------|-----|
//! | ALLOCATE (1)   | type       | file  | align  | zone   |        |          |     |
//! | ADD_POINTER (2)| type       | ptr file (4..60), pointee file (60..116) | | | | offset | size |
//! | ADD_CHECKSUM (3)| type      | file  | result offset | start | length |      |     |
//!
//! File names are NUL-padded to 56 bytes. Each entry is padded to 128 bytes.

/// Size of one loader entry.
pub const ENTRY_LEN: usize = 128;
/// Size of a file-name field, including the NUL terminator.
pub const FILE_NAME_LEN: usize = 56;

const CMD_ALLOCATE: u32 = 1;
const CMD_ADD_POINTER: u32 = 2;
const CMD_ADD_CHECKSUM: u32 = 3;

/// Memory zone an allocation asks for. OVMF does not use it, but QEMU sends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    /// Anywhere, the usual choice for tables.
    High = 1,
    /// The F-segment, below 1 MiB, where legacy BIOS scans for the RSDP.
    FSeg = 2,
}

/// One linker command. Names refer to fw_cfg files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command<'a> {
    /// Give `file` a host allocation with `alignment` (a power of two, at most 4096 for OVMF).
    Allocate { file: &'a str, alignment: u32, zone: Zone },
    /// Write the absolute address of `pointee_file` into `pointer_file` at
    /// `pointer_offset`. The field must already hold the target's offset within
    /// `pointee_file`. `pointer_size` is 1, 2, 4 or 8 bytes.
    AddPointer { pointer_file: &'a str, pointee_file: &'a str, pointer_offset: u32, pointer_size: u8 },
    /// Store into `file[result_offset]` the byte that makes the sum of
    /// `file[start..start + length]` zero. The result byte must be zero beforehand.
    AddChecksum { file: &'a str, result_offset: u32, start: u32, length: u32 },
}

/// Why a loader script cannot be encoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoaderError {
    #[error("fw_cfg file name {0:?} does not fit in 55 bytes")]
    NameTooLong(String),
    #[error("ADD_POINTER size must be 1, 2, 4 or 8, not {0}")]
    BadPointerSize(u8),
}

/// Encode `commands` as an `etc/table-loader` blob.
pub fn encode(commands: &[Command<'_>]) -> Result<Vec<u8>, LoaderError> {
    let mut out = Vec::with_capacity(commands.len() * ENTRY_LEN);
    for command in commands {
        let mut entry = [0u8; ENTRY_LEN];
        match *command {
            Command::Allocate { file, alignment, zone } => {
                put_u32(&mut entry, 0, CMD_ALLOCATE);
                put_name(&mut entry, 4, file)?;
                put_u32(&mut entry, 60, alignment);
                entry[64] = zone as u8;
            }
            Command::AddPointer { pointer_file, pointee_file, pointer_offset, pointer_size } => {
                if !matches!(pointer_size, 1 | 2 | 4 | 8) {
                    return Err(LoaderError::BadPointerSize(pointer_size));
                }
                put_u32(&mut entry, 0, CMD_ADD_POINTER);
                put_name(&mut entry, 4, pointer_file)?;
                put_name(&mut entry, 60, pointee_file)?;
                put_u32(&mut entry, 116, pointer_offset);
                entry[120] = pointer_size;
            }
            Command::AddChecksum { file, result_offset, start, length } => {
                put_u32(&mut entry, 0, CMD_ADD_CHECKSUM);
                put_name(&mut entry, 4, file)?;
                put_u32(&mut entry, 60, result_offset);
                put_u32(&mut entry, 64, start);
                put_u32(&mut entry, 68, length);
            }
        }
        out.extend_from_slice(&entry);
    }
    Ok(out)
}

fn put_u32(entry: &mut [u8], at: usize, value: u32) {
    entry[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// NUL-padded name in a 56-byte field at `at`. A name of exactly 56 bytes has no room for the NUL.
fn put_name(entry: &mut [u8], at: usize, name: &str) -> Result<(), LoaderError> {
    if name.len() >= FILE_NAME_LEN {
        return Err(LoaderError::NameTooLong(name.to_owned()));
    }
    entry[at..at + FILE_NAME_LEN].fill(0);
    entry[at..at + name.len()].copy_from_slice(name.as_bytes());
    Ok(())
}
