//! A minimal USTAR archive writer for the build context of `POST /build`. It holds regular files
//! only, each with a name of at most 100 bytes, and writes them into memory.

const BLOCK: usize = 512;
const NAME_MAX: usize = 100;

/// Builds a USTAR archive one regular file at a time. [`TarBuilder::finish`] returns the bytes.
#[derive(Debug, Default)]
pub struct TarBuilder {
    out: Vec<u8>,
}

impl TarBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a regular file called `name` (relative, `/`-separated) with Unix permission bits `mode`.
    pub fn add_file(&mut self, name: &str, mode: u32, data: &[u8]) -> Result<(), String> {
        if name.is_empty() || name.len() > NAME_MAX {
            return Err(format!("tar entry name '{name}' must be 1 to {NAME_MAX} bytes"));
        }
        let mut header = [0u8; BLOCK];
        header[..name.len()].copy_from_slice(name.as_bytes());
        write_octal(&mut header[100..108], u64::from(mode), 7);
        write_octal(&mut header[108..116], 0, 7); // uid
        write_octal(&mut header[116..124], 0, 7); // gid
        write_octal(&mut header[124..136], data.len() as u64, 11);
        write_octal(&mut header[136..148], 0, 11); // mtime
        header[156] = b'0'; // regular file
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        // The checksum is the sum of every header byte, with the checksum field read as spaces.
        header[148..156].fill(b' ');
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        write_octal(&mut header[148..155], u64::from(sum), 6);
        header[155] = b' ';

        self.out.extend_from_slice(&header);
        self.out.extend_from_slice(data);
        let padding = (BLOCK - data.len() % BLOCK) % BLOCK;
        self.out.resize(self.out.len() + padding, 0);
        Ok(())
    }

    /// The finished archive: every file, then two zero blocks.
    pub fn finish(mut self) -> Vec<u8> {
        self.out.resize(self.out.len() + 2 * BLOCK, 0);
        self.out
    }
}

/// Write `value` as zero-padded octal digits of width `digits`, followed by a NUL.
fn write_octal(field: &mut [u8], value: u64, digits: usize) {
    let text = format!("{value:0digits$o}");
    field[..digits].copy_from_slice(text.as_bytes());
    field[digits] = 0;
}

/// Read every entry of an archive back by hand: `(name, mode, data)`. Checks each header's checksum
/// and that the archive ends with exactly the two zero blocks. Used by tests only (the app's tests too, through the `test-support` feature).
#[cfg(any(test, feature = "test-support"))]
pub fn read_back(archive: &[u8]) -> Vec<(String, u32, Vec<u8>)> {
    assert_eq!(archive.len() % BLOCK, 0, "archives are whole blocks");
    let mut entries = Vec::new();
    let mut at = 0;
    loop {
        let header = &archive[at..at + BLOCK];
        if header.iter().all(|&b| b == 0) {
            assert_eq!(archive.len(), at + 2 * BLOCK, "exactly two zero blocks end the archive");
            return entries;
        }
        let mut check = [0u8; BLOCK];
        check.copy_from_slice(header);
        check[148..156].fill(b' ');
        let sum: u32 = check.iter().map(|&b| u32::from(b)).sum();
        assert_eq!(u64::from(sum), parse_octal(&header[148..155]), "checksum of an entry");
        assert_eq!(header[156], b'0');
        assert_eq!(&header[257..263], b"ustar\0");

        let name_end = header[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = String::from_utf8(header[..name_end].to_vec()).unwrap();
        let mode = parse_octal(&header[100..107]) as u32;
        let size = parse_octal(&header[124..135]) as usize;
        let data = archive[at + BLOCK..at + BLOCK + size].to_vec();
        entries.push((name, mode, data));
        at += BLOCK + size.div_ceil(BLOCK) * BLOCK;
    }
}

#[cfg(any(test, feature = "test-support"))]
fn parse_octal(field: &[u8]) -> u64 {
    let text: String = field.iter().take_while(|&&b| b != 0 && b != b' ').map(|&b| char::from(b)).collect();
    u64::from_str_radix(&text, 8).expect("octal field")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_round_trip_with_names_modes_and_data() {
        let mut tar = TarBuilder::new();
        tar.add_file("Dockerfile", 0o644, b"FROM alpine:3.25\n").unwrap();
        tar.add_file("entry.sh", 0o755, b"#!/bin/sh\nexit 0\n").unwrap();
        let archive = tar.finish();
        assert_eq!(
            read_back(&archive),
            vec![
                ("Dockerfile".to_owned(), 0o644, b"FROM alpine:3.25\n".to_vec()),
                ("entry.sh".to_owned(), 0o755, b"#!/bin/sh\nexit 0\n".to_vec()),
            ]
        );
    }

    #[test]
    fn data_sizes_around_block_boundaries_are_padded_correctly() {
        let sizes = [0usize, 1, 511, 512, 513, 1024, 1500];
        let mut tar = TarBuilder::new();
        for (i, &size) in sizes.iter().enumerate() {
            let data: Vec<u8> = (0..size).map(|b| (b % 251) as u8 + 1).collect();
            tar.add_file(&format!("f{i}"), 0o600, &data).unwrap();
        }
        let archive = tar.finish();
        let entries = read_back(&archive);
        assert_eq!(entries.len(), sizes.len());
        for (i, &size) in sizes.iter().enumerate() {
            assert_eq!(entries[i].0, format!("f{i}"));
            assert_eq!(entries[i].2.len(), size);
            assert!(entries[i].2.iter().enumerate().all(|(b, &v)| v == (b % 251) as u8 + 1));
        }
    }

    #[test]
    fn an_empty_archive_is_just_the_two_end_blocks() {
        let archive = TarBuilder::new().finish();
        assert_eq!(archive.len(), 2 * BLOCK);
        assert!(read_back(&archive).is_empty());
    }

    #[test]
    fn names_must_fit_the_header_field() {
        let mut tar = TarBuilder::new();
        assert!(tar.add_file("", 0o644, b"").is_err());
        assert!(tar.add_file(&"n".repeat(NAME_MAX), 0o644, b"x").is_ok());
        assert!(tar.add_file(&"n".repeat(NAME_MAX + 1), 0o644, b"x").is_err());
    }
}
