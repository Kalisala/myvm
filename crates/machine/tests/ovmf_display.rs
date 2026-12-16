//! End-to-end OVMF graphical display, PS/2 keyboard, USB tablet/xHCI, and
//! input-to-framebuffer latency integration test.
//!
//! Ignored by default because it requires WHPX and `firmware/ovmf`.
//! Run with:
//! `cargo test -p machine --test ovmf_display -- --ignored --nocapture`

#[cfg(windows)]
mod ovmf_display {
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, Weak, mpsc};
    use std::time::{Duration, Instant};

    use devices::input::KeyCode;
    use devices::DirtyUpdate;
    use machine::pc::{Firmware, PcConfig, PcIo, PcMachine, StopHandle, StopReason, stop_channel};

    const TIMEOUT: Duration = Duration::from_secs(60);
    static VM_LOCK: Mutex<()> = Mutex::new(());

    fn firmware_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../firmware/ovmf")
    }

    struct SerialTap {
        log: Arc<Mutex<Vec<u8>>>,
        tx: mpsc::Sender<Vec<u8>>,
    }

    impl Write for SerialTap {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.log.lock().unwrap().extend_from_slice(buf);
            let _ = self.tx.send(buf.to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    #[ignore = "requires WHPX and firmware/ovmf"]
    fn ovmf_renders_bochs_gop_and_responds_to_ps2_keyboard_within_25ms() {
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
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let log = Arc::new(Mutex::new(Vec::new()));
        let io = PcIo {
            serial: Box::new(SerialTap { log: Arc::clone(&log), tx }),
            debugcon: Box::new(io::sink()),
        };
        let cfg = PcConfig { ram_bytes: 512 << 20, vcpus: 1, large_pages: true, hyperv: true, tpm: true };
        let mut pc = PcMachine::new(&hv, cfg, &fw, io, stop.clone(), events).unwrap();

        let display_w = Arc::downgrade(pc.display());
        let ps2_w = Arc::downgrade(pc.ps2());
        let tablet_w = Arc::downgrade(pc.tablet());
        let stop_driver: StopHandle = stop;

        #[derive(Debug)]
        struct Report {
            bar0_gpa: Option<u64>,
            mode: Option<devices::DisplayMode>,
            non_black_pixels: usize,
            tablet_configured: bool,
            menu_dirty_rows: usize,
            nav_latencies_ms: Vec<f64>,
            failure: Option<String>,
        }

        let driver = std::thread::spawn(move || -> Report {
            let mut report = Report {
                bar0_gpa: None,
                mode: None,
                non_black_pixels: 0,
                tablet_configured: false,
                menu_dirty_rows: 0,
                nav_latencies_ms: Vec::new(),
                failure: None,
            };

            // 1. Wait until OVMF reaches the BDS prompt on COM1.
            let mut buf = Vec::new();
            let prompt = b"Boot Manager Menu.";
            let wait_deadline = Instant::now() + Duration::from_secs(30);
            let mut reached_prompt = false;
            while Instant::now() < wait_deadline {
                match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(chunk) => {
                        buf.extend_from_slice(&chunk);
                        if buf.windows(prompt.len()).any(|w| w == prompt) {
                            reached_prompt = true;
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            if !reached_prompt {
                report.failure = Some("timed out waiting for OVMF BDS prompt".into());
                stop_driver.request(StopReason::Requested);
                return report;
            }

            // Give OVMF a brief moment to finish drawing the splash / console text.
            std::thread::sleep(Duration::from_millis(100));

            let (Some(display), Some(ps2), Some(tablet)) = (
                Weak::upgrade(&display_w),
                Weak::upgrade(&ps2_w),
                Weak::upgrade(&tablet_w),
            ) else {
                report.failure = Some("devices dropped early".into());
                return report;
            };

            report.bar0_gpa = display.bar0_gpa();
            report.mode = display.mode();
            report.tablet_configured = tablet.is_configured();

            // Exercise the live USB HID tablet Interrupt IN pipeline as well.
            tablet.inject_abs(16_384, 16_384, 0, 0);
            tablet.inject_abs(24_576, 12_288, 0, 0);

            // 2. Poll the initial framebuffer and verify non-black pixels exist.
            let mut non_black = 0usize;
            display.poll_frame(|upd| match upd {
                DirtyUpdate::Full { pixels, .. } | DirtyUpdate::DirtyRows { pixels, .. } => {
                    non_black = pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
                        .count();
                }
                _ => {}
            });
            report.non_black_pixels = non_black;

            // Drain any remaining dirty bits so we cleanly detect the menu redraw.
            display.poll_frame(|_| {});

            // 3. Inject PS/2 Enter to open the graphical Boot Manager Menu!
            ps2.inject_key(KeyCode::Enter, true);
            ps2.inject_key(KeyCode::Enter, false);

            let menu_deadline = Instant::now() + Duration::from_secs(5);
            let mut menu_rows = 0usize;
            while Instant::now() < menu_deadline {
                display.poll_frame(|upd| match upd {
                    DirtyUpdate::DirtyRows { rows, .. } => {
                        menu_rows += rows.iter().map(|r| (r.end - r.start) as usize).sum::<usize>();
                    }
                    DirtyUpdate::Full { mode, .. } => {
                        menu_rows += mode.height as usize;
                    }
                    _ => {}
                });
                if menu_rows > 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            report.menu_dirty_rows = menu_rows;

            // Wait briefly for menu to finish initial paint, then drain dirty bits.
            std::thread::sleep(Duration::from_millis(150));
            display.poll_frame(|_| {});

            // 4. Measure PS/2 ArrowDown / ArrowUp -> VRAM dirty-page latency
            // inside the live OVMF graphical menu (5 samples).
            let nav_keys = [
                (KeyCode::ArrowDown, 17u64),
                (KeyCode::ArrowUp, 33u64),
                (KeyCode::ArrowDown, 61u64),
                (KeyCode::ArrowUp, 83u64),
                (KeyCode::ArrowDown, 29u64),
            ];
            let base = Instant::now();
            for &(key, sleep_ms) in &nav_keys {
                display.poll_frame(|_| {});
                let t0 = Instant::now();
                let inj_ms = t0.duration_since(base).as_secs_f64() * 1_000.0;
                ps2.inject_key(key, true);
                ps2.inject_key(key, false);

                let key_deadline = t0 + Duration::from_secs(2);
                let mut seen = None;
                let mut rows_seen = Vec::new();
                while Instant::now() < key_deadline {
                    display.poll_frame(|upd| match upd {
                        DirtyUpdate::DirtyRows { rows, .. } => {
                            rows_seen.extend_from_slice(rows);
                        }
                        DirtyUpdate::Full { mode, .. } => {
                            rows_seen.push(0..mode.height);
                        }
                        _ => {}
                    });
                    if !rows_seen.is_empty() {
                        seen = Some(t0.elapsed().as_secs_f64() * 1_000.0);
                        break;
                    }
                    std::thread::sleep(Duration::from_micros(500));
                }
                let done_ms = base.elapsed().as_secs_f64() * 1_000.0;
                eprintln!("  key {key:?} @ {inj_ms:.1}ms -> +{seen:?}ms (at {done_ms:.1}ms) rows={rows_seen:?}");
                match seen {
                    Some(ms) => report.nav_latencies_ms.push(ms),
                    None => {
                        report.failure = Some(format!("no VRAM dirty update after PS/2 {key:?}"));
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(sleep_ms));
            }

            stop_driver.request(StopReason::Requested);
            report
        });

        let outcome = pc.run(Some(TIMEOUT)).unwrap();
        let stats = pc.stats().snapshot();
        drop(pc);
        let report = driver.join().unwrap();
        let serial_text = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();

        eprintln!("=== OVMF Display & Input Report ===");
        eprintln!("BAR0 GPA:          {:x?}", report.bar0_gpa);
        eprintln!("Display mode:      {:?}", report.mode);
        eprintln!("Non-black pixels:  {}", report.non_black_pixels);
        eprintln!("USB tablet config: {}", report.tablet_configured);
        eprintln!("Menu dirty rows:   {}", report.menu_dirty_rows);
        eprintln!("PS/2 -> VRAM ms:   {:?}", report.nav_latencies_ms);
        eprintln!("VM exit stats:\n{stats}");

        assert_eq!(outcome.reason, StopReason::Requested, "serial:\n{serial_text}");
        assert!(
            report.failure.is_none(),
            "driver failure: {:?}\nserial:\n{serial_text}",
            report.failure
        );
        assert!(report.bar0_gpa.is_some(), "OVMF should map Bochs display BAR0");
        let mode = report.mode.expect("OVMF QemuVideoDxe should enable Bochs DISPI mode");
        assert!(mode.width >= 640 && mode.height >= 480 && mode.bpp == 32, "unexpected mode {mode:?}");
        assert!(
            report.non_black_pixels > 1_000,
            "expected OVMF to render visible pixels, got {}",
            report.non_black_pixels
        );
        assert!(
            report.tablet_configured,
            "OVMF XhciDxe + UsbBusDxe should enumerate and configure the USB HID tablet"
        );
        assert!(
            report.menu_dirty_rows > 0,
            "expected PS/2 Enter to trigger Boot Manager Menu redraw"
        );
        assert_eq!(report.nav_latencies_ms.len(), 5);
        let mut sorted = report.nav_latencies_ms.clone();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let median = sorted[sorted.len() / 2];
        assert!(
            median < 25.0,
            "expected median PS/2 -> VRAM latency < 25 ms, got {median:.2} ms (samples: {:?})",
            report.nav_latencies_ms
        );
    }
}
