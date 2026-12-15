//! End-to-end CLI test for `myvm boot --interactive` over piped stdin/stdout.
//!
//! Run with:
//! `cargo test -p myvm --test boot_cli -- --ignored --nocapture`

#[cfg(windows)]
mod cli {
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    fn firmware_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../firmware/ovmf")
    }

    #[test]
    #[ignore = "requires WHPX and firmware/ovmf"]
    fn interactive_boot_drives_ovmf_menu_to_uefi_shell() {
        if hv::whpx::Whpx::new().is_err() {
            eprintln!("WHPX not available; skipped");
            return;
        }
        let fw_dir = firmware_dir();
        if !fw_dir.join("code.fd").is_file() || !fw_dir.join("vars.fd").is_file() {
            eprintln!("{} not found; skipped", fw_dir.display());
            return;
        }

        let mut child = Command::new(env!("CARGO_BIN_EXE_myvm"))
            .arg("boot")
            .arg("--firmware")
            .arg(&fw_dir)
            .arg("--ram")
            .arg("512M")
            .arg("--interactive")
            .arg("--timeout")
            .arg("30")
            .arg("--until")
            .arg("Shell>")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn myvm boot");

        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = child.stdout.take().expect("piped stdout");

        let mut steps: Vec<(&[u8], &[u8])> = vec![
            (b"Press ESC in", b"\x1b"),
            (b"EFI Internal Shell", b"\x1b[B\r"),
            (b"Boot Manager Menu.", b"\r"),
        ];

        let mut output = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            let n = stdout.read(&mut buf).expect("read child stdout");
            if n == 0 {
                break;
            }
            output.extend_from_slice(&buf[..n]);
            while let Some(&(pattern, keys)) = steps.last() {
                if output.windows(pattern.len()).any(|w| w == pattern) {
                    steps.pop();
                    stdin.write_all(keys).expect("write child stdin");
                    stdin.flush().expect("flush child stdin");
                } else {
                    break;
                }
            }
        }

        drop(stdin);
        let status = child.wait().expect("wait for myvm boot");
        let text = String::from_utf8_lossy(&output);
        assert!(status.success(), "myvm exited with {status}; stdout:\n{text}");
        assert!(text.contains("Shell>"), "missing Shell> prompt in stdout:\n{text}");
    }
}
