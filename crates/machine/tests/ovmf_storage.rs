//! End-to-end OVMF storage integration test: verifies unmodified OVMF discovers
//! both the NVMe disk (`00:03.0`) and the ICH9 AHCI ATAPI CD-ROM (`00:1F.2`),
//! mounts a FAT16 filesystem on NVMe (`FS0:`), and persists guest writes to the
//! underlying [`storage::BlockBackend`].
//!
//! Ignored by default because it requires WHPX and `firmware/ovmf`.
//! Run with:
//! `cargo test -p machine --test ovmf_storage -- --ignored --nocapture`

#[cfg(windows)]
mod ovmf_storage {
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, Weak, mpsc};
    use std::time::Duration;

    use machine::pc::{Firmware, PcConfig, PcIo, PcMachine, PcStorage, StopHandle, StopReason, stop_channel};
    use storage::{BlockBackend, MemDisk};

    const TIMEOUT: Duration = Duration::from_secs(60);
    static VM_LOCK: Mutex<()> = Mutex::new(());

    fn firmware_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../firmware/ovmf")
    }

    struct SerialWatcher {
        log: Arc<Mutex<Vec<u8>>>,
        done_marker: &'static [u8],
        stop: StopHandle,
        tx: mpsc::Sender<Vec<u8>>,
    }

    impl Write for SerialWatcher {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut log = self.log.lock().unwrap();
            log.extend_from_slice(buf);
            let _ = self.tx.send(buf.to_vec());
            if log.windows(self.done_marker.len()).any(|w| w == self.done_marker) {
                self.stop.request(StopReason::Requested);
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Build a minimal valid 8 MiB FAT16 superfloppy image with a marker file
    /// `HELLO.TXT` so OVMF's FAT driver mounts it automatically as `FS0:`.
    fn make_fat16_image() -> Vec<u8> {
        const TOTAL_SECTORS: usize = 16384; // 8 MiB
        const RESERVED: usize = 1;
        const FATS: usize = 2;
        const ROOT_ENTRIES: usize = 512; // 32 sectors
        const SECTORS_PER_CLUSTER: usize = 4; // 2 KiB clusters
        const SECTORS_PER_FAT: usize = 16;

        let mut img = vec![0u8; TOTAL_SECTORS * 512];

        // BPB (sector 0)
        img[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
        img[3..11].copy_from_slice(b"MYVMFAT ");
        img[11..13].copy_from_slice(&512u16.to_le_bytes()); // bytes/sector
        img[13] = SECTORS_PER_CLUSTER as u8;
        img[14..16].copy_from_slice(&(RESERVED as u16).to_le_bytes());
        img[16] = FATS as u8;
        img[17..19].copy_from_slice(&(ROOT_ENTRIES as u16).to_le_bytes());
        img[19..21].copy_from_slice(&(TOTAL_SECTORS as u16).to_le_bytes());
        img[21] = 0xF8; // fixed disk media descriptor
        img[22..24].copy_from_slice(&(SECTORS_PER_FAT as u16).to_le_bytes());
        img[24..26].copy_from_slice(&63u16.to_le_bytes());
        img[26..28].copy_from_slice(&16u16.to_le_bytes());
        img[38] = 0x29; // extended boot signature
        img[39..43].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        img[43..54].copy_from_slice(b"MYVM_NVME  ");
        img[54..62].copy_from_slice(b"FAT16   ");
        img[510] = 0x55;
        img[511] = 0xAA;

        // FAT1 and FAT2: mark media + EOC for cluster 2 (`HELLO.TXT`).
        for fat_idx in 0..FATS {
            let fat_off = (RESERVED + fat_idx * SECTORS_PER_FAT) * 512;
            img[fat_off..fat_off + 2].copy_from_slice(&0xFFF8u16.to_le_bytes());
            img[fat_off + 2..fat_off + 4].copy_from_slice(&0xFFFFu16.to_le_bytes());
            img[fat_off + 4..fat_off + 6].copy_from_slice(&0xFFFFu16.to_le_bytes()); // cluster 2 EOF
        }

        // Root directory: entry 0 = `HELLO.TXT` at cluster 2.
        let root_off = (RESERVED + FATS * SECTORS_PER_FAT) * 512;
        let payload = b"NVME_READ_OK_FROM_OVMF\r\n";
        let entry = &mut img[root_off..root_off + 32];
        entry[0..11].copy_from_slice(b"HELLO   TXT");
        entry[11] = 0x20; // archive
        entry[26..28].copy_from_slice(&2u16.to_le_bytes()); // first cluster = 2
        entry[28..32].copy_from_slice(&(payload.len() as u32).to_le_bytes());

        // Data area (cluster 2 starts immediately after root directory).
        let root_sectors = (ROOT_ENTRIES * 32) / 512;
        let data_off = (RESERVED + FATS * SECTORS_PER_FAT + root_sectors) * 512;
        img[data_off..data_off + payload.len()].copy_from_slice(payload);

        img
    }

    #[test]
    #[ignore = "requires WHPX and firmware/ovmf"]
    fn ovmf_discovers_nvme_and_ahci_cdrom_and_reads_writes_nvme_fs() {
        let _guard = VM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(hv) = hv::whpx::Whpx::new() else {
            eprintln!("WHPX not available; skipped");
            return;
        };
        let fw_dir = firmware_dir();
        let Ok(fw) = Firmware::load(&fw_dir) else {
            eprintln!("{} not found; skipped", fw_dir.display());
            return;
        };

        let disk = Arc::new(MemDisk::from_bytes(make_fat16_image(), 512, false));
        // Minimal 1 MiB synthetic ISO-9660 volume (with PVD signature at sector 16).
        let mut iso = vec![0u8; 512 * 2048];
        iso[16 * 2048] = 1; // Primary Volume Descriptor
        iso[16 * 2048 + 1..16 * 2048 + 6].copy_from_slice(b"CD001");
        iso[16 * 2048 + 6] = 1;
        let cdrom: Arc<dyn BlockBackend> = Arc::new(MemDisk::from_bytes(iso, 2048, true));

        let (stop, events) = stop_channel();
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let log = Arc::new(Mutex::new(Vec::new()));
        let serial = SerialWatcher {
            log: Arc::clone(&log),
            done_marker: b"MYVM_STORAGE_DONE",
            stop: stop.clone(),
            tx,
        };
        let io = PcIo { serial: Box::new(serial), debugcon: Box::new(io::sink()) };
        let storage = PcStorage {
            disk: Some(disk.clone()),
            cdrom: Some(cdrom),
            ..PcStorage::default()
        };
        let cfg = PcConfig { ram_bytes: 512 << 20, vcpus: 1, large_pages: true, hyperv: true, tpm: true };
        let mut pc = PcMachine::new_with_storage(&hv, cfg, &fw, io, storage, stop, events).unwrap();

        let uart = Arc::downgrade(pc.serial());
        let driver = std::thread::spawn(move || {
            // Drive OVMF BDS -> UEFI Shell -> `map -r` -> read HELLO.TXT -> write OUT.TXT -> marker.
            let mut steps: Vec<(&[u8], &[u8])> = vec![
                (b"NVME_READ_OK_FROM_OVMF", b"echo MYVM_WRITE_PERSIST > FS0:\\OUT.TXT\r\necho MYVM_STORAGE_DONE\r\n"),
                (b"Shell>", b"map -r\r\ntype -a FS0:\\HELLO.TXT\r\n"),
                (b"startup.nsh", b"\x1b"),
                (b"EFI Internal Shell", b"\x1b[B\x1b[B\x1b[B\r"),
                (b"Boot Manager Menu.", b"\r"),
            ];
            let mut buf = Vec::new();
            while let Ok(chunk) = rx.recv() {
                buf.extend_from_slice(&chunk);
                while let Some(&(pattern, keys)) = steps.last() {
                    if buf.windows(pattern.len()).any(|w| w == pattern) {
                        steps.pop();
                        if let Some(u) = Weak::upgrade(&uart) {
                            u.push_rx(keys);
                        }
                    } else {
                        break;
                    }
                }
            }
        });

        let outcome = pc.run(Some(TIMEOUT)).unwrap();
        drop(pc);
        let _ = driver.join();

        let output = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
        eprintln!("=== OVMF Storage Serial Log ===\n{output}");

        assert_eq!(outcome.reason, StopReason::Requested);
        assert!(output.contains("NVMe("), "expected OVMF to enumerate NVMe device:\n{output}");
        assert!(output.contains("Sata("), "expected OVMF to enumerate AHCI SATA device:\n{output}");
        assert!(output.contains("NVME_READ_OK_FROM_OVMF"));

        // Verify the UEFI Shell write landed in the MemDisk NVMe backing store!
        // Note: UEFI Shell `echo` writes UTF-16LE by default, or ASCII with `-a`.
        let disk_snap = disk.snapshot();
        let needle_utf16: Vec<u8> = b"MYVM_WRITE_PERSIST"
            .iter()
            .flat_map(|&b| [b, 0])
            .collect();
        let has_write = disk_snap
            .windows(needle_utf16.len())
            .any(|w| w == needle_utf16.as_slice())
            || disk_snap
                .windows(b"MYVM_WRITE_PERSIST".len())
                .any(|w| w == b"MYVM_WRITE_PERSIST");
        assert!(has_write, "expected guest write MYVM_WRITE_PERSIST in NVMe backing store");
    }
}
