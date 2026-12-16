//! End-to-end OVMF boot tests (ignored by default; require WHPX and `firmware/ovmf`).
//!
//! Run with:
//! `cargo test -p machine --test ovmf_boot -- --ignored --nocapture`

#[cfg(windows)]
mod ovmf {
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, Weak, mpsc};
    use std::time::Duration;

    use machine::pc::{Firmware, PcConfig, PcIo, PcMachine, StopHandle, StopReason, stop_channel};

    const TIMEOUT: Duration = Duration::from_secs(60);
    /// Serialize WHPX VM tests so parallel test threads do not allocate multiple
    /// large guest RAM blocks concurrently.
    static VM_LOCK: Mutex<()> = Mutex::new(());

    fn firmware_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../firmware/ovmf")
    }

    struct SerialWatcher {
        log: Arc<Mutex<Vec<u8>>>,
        done_marker: &'static [u8],
        stop: StopHandle,
        tx: Option<mpsc::Sender<Vec<u8>>>,
    }

    impl SerialWatcher {
        fn new(
            done_marker: &'static [u8],
            stop: StopHandle,
            tx: Option<mpsc::Sender<Vec<u8>>>,
        ) -> (Self, Arc<Mutex<Vec<u8>>>) {
            let log = Arc::new(Mutex::new(Vec::new()));
            let watcher = Self { log: Arc::clone(&log), done_marker, stop, tx };
            (watcher, log)
        }
    }

    impl Write for SerialWatcher {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut log = self.log.lock().unwrap();
            log.extend_from_slice(buf);
            if let Some(tx) = &self.tx {
                let _ = tx.send(buf.to_vec());
            }
            if log.windows(self.done_marker.len()).any(|w| w == self.done_marker) {
                self.stop.request(StopReason::Requested);
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    #[ignore = "requires WHPX and firmware/ovmf"]
    fn ovmf_boots_to_bds_menu_prompt() {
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

        let (stop, events) = stop_channel();
        let marker = b"BdsDxe: Press any key to enter the Boot Manager Menu.";
        let (serial, log) = SerialWatcher::new(marker, stop.clone(), None);
        let io = PcIo { serial: Box::new(serial), debugcon: Box::new(io::sink()) };
        let cfg = PcConfig { ram_bytes: 512 << 20, vcpus: 1, large_pages: true, hyperv: true, tpm: true };
        let mut pc = PcMachine::new(&hv, cfg, &fw, io, stop, events).unwrap();
        let outcome = pc.run(Some(TIMEOUT)).unwrap();
        assert_eq!(
            pc.ecam_span(),
            Some(devices::pci::Span { base: pc.layout().ecam.base, len: pc.layout().ecam.len })
        );
        let output = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
        assert_eq!(outcome.reason, StopReason::Requested, "serial output:\n{output}");
        assert!(output.contains("BdsDxe: No bootable option or device was found."));
    }

    #[test]
    #[ignore = "requires WHPX and firmware/ovmf"]
    fn ovmf_reaches_uefi_shell_via_boot_manager_menu() {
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

        // edk2-stable202611 marks "EFI Internal Shell" as LOAD_OPTION_CATEGORY_APP
        // (edk2 commit 896907b5), so BDS stops at the Boot Manager Menu prompt rather
        // than auto-booting it; drive COM1 RX through the menu to reach "Shell>".
        let (stop, events) = stop_channel();
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let (serial, log) = SerialWatcher::new(b"Shell>", stop.clone(), Some(tx));
        let io = PcIo { serial: Box::new(serial), debugcon: Box::new(io::sink()) };
        let cfg = PcConfig { ram_bytes: 512 << 20, vcpus: 1, large_pages: true, hyperv: true, tpm: true };
        let mut pc = PcMachine::new(&hv, cfg, &fw, io, stop, events).unwrap();

        let uart = Arc::downgrade(pc.serial());
        // Drive from a separate thread with a Weak handle so `uart` does not
        // keep `SerialWatcher`'s `tx` alive after `pc` is dropped.
        let driver = std::thread::spawn(move || {
            let mut steps: Vec<(&[u8], &[u8])> = vec![
                (b"Press ESC in", b"\x1b"),
                (b"EFI Internal Shell", b"\x1b[B\r"),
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
        assert_eq!(outcome.reason, StopReason::Requested, "serial output:\n{output}");
        assert!(output.contains("Shell>"));
    }
}
