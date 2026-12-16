//! `myvm-img`: virtual disk image utility (create / convert / resize / info)
//! supporting `raw`, `qcow2` (v3), and `vhdx` (1.0 dynamic).

use std::path::Path;
use std::process::ExitCode;

use storage::{DiskFormat, convert_disk, create_disk, disk_info, resize_disk};

const USAGE: &str = "usage:
  myvm-img create [-f raw|qcow2|vhdx] <path> <size>    create a virtual disk (e.g. 20G)
  myvm-img info <path>                                 inspect format, virtual & host size
  myvm-img convert [-O raw|qcow2|vhdx] <src> <dst>     convert between raw, qcow2, and vhdx
  myvm-img resize <path> <new-size>                    grow a virtual disk image";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run(&args) {
        Ok(msg) => {
            println!("{msg}");
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("myvm-img: {msg}");
            ExitCode::from(2)
        }
    }
}

fn run(args: &[String]) -> Result<String, String> {
    match args[0].as_str() {
        "create" => cmd_create(&args[1..]),
        "info" => cmd_info(&args[1..]),
        "convert" => cmd_convert(&args[1..]),
        "resize" => cmd_resize(&args[1..]),
        other => Err(format!("unknown subcommand '{other}'\n{USAGE}")),
    }
}

fn cmd_create(args: &[String]) -> Result<String, String> {
    let mut format: Option<DiskFormat> = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-f" | "--format" => {
                let v = args.get(i + 1).ok_or("-f needs a format (raw|qcow2|vhdx)")?;
                format = Some(DiskFormat::parse(v).ok_or_else(|| format!("unknown format '{v}'"))?);
                i += 2;
            }
            s if s.starts_with('-') => return Err(format!("unknown option '{s}'")),
            s => {
                positional.push(s);
                i += 1;
            }
        }
    }
    if positional.len() != 2 {
        return Err("usage: myvm-img create [-f raw|qcow2|vhdx] <path> <size>".to_owned());
    }
    let path = Path::new(positional[0]);
    let fmt = format.unwrap_or_else(|| DiskFormat::from_extension(path));
    let size = parse_size(positional[1])?;
    let disk = create_disk(path, fmt, size).map_err(|e| format!("{}: {e}", path.display()))?;
    let host_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    Ok(format!(
        "created {fmt} disk {} (virtual: {}, host: {})",
        path.display(),
        human_bytes(disk.size_bytes()),
        human_bytes(host_size),
    ))
}

fn cmd_info(args: &[String]) -> Result<String, String> {
    if args.len() != 1 {
        return Err("usage: myvm-img info <path>".to_owned());
    }
    let path = Path::new(&args[0]);
    let info = disk_info(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = format!(
        "image: {}\nformat: {} ({})\nvirtual size: {} ({} bytes)\nhost size: {} ({} bytes)\nsector size: {} bytes",
        path.display(),
        info.format,
        info.detail,
        human_bytes(info.virtual_size),
        info.virtual_size,
        human_bytes(info.host_size),
        info.host_size,
        info.sector_size,
    );
    if let Some(bs) = info.block_size {
        out.push_str(&format!("\ncluster/block size: {} ({bs} bytes)", human_bytes(bs)));
    }
    Ok(out)
}

fn cmd_convert(args: &[String]) -> Result<String, String> {
    let mut out_format: Option<DiskFormat> = None;
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-O" | "--output-format" => {
                let v = args.get(i + 1).ok_or("-O needs a format (raw|qcow2|vhdx)")?;
                out_format = Some(DiskFormat::parse(v).ok_or_else(|| format!("unknown format '{v}'"))?);
                i += 2;
            }
            s if s.starts_with('-') => return Err(format!("unknown option '{s}'")),
            s => {
                positional.push(s);
                i += 1;
            }
        }
    }
    if positional.len() != 2 {
        return Err("usage: myvm-img convert [-O raw|qcow2|vhdx] <src> <dst>".to_owned());
    }
    let src = Path::new(positional[0]);
    let dst = Path::new(positional[1]);
    let fmt = out_format.unwrap_or_else(|| DiskFormat::from_extension(dst));
    let info = convert_disk(src, dst, fmt)
        .map_err(|e| format!("{} -> {}: {e}", src.display(), dst.display()))?;
    Ok(format!(
        "converted {} -> {} ({}, virtual: {}, host: {})",
        src.display(),
        dst.display(),
        info.format,
        human_bytes(info.virtual_size),
        human_bytes(info.host_size),
    ))
}

fn cmd_resize(args: &[String]) -> Result<String, String> {
    if args.len() != 2 {
        return Err("usage: myvm-img resize <path> <new-size>".to_owned());
    }
    let path = Path::new(&args[0]);
    let new_size = parse_size(&args[1])?;
    let final_size = resize_disk(path, new_size).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(format!(
        "resized {} to {} ({final_size} bytes)",
        path.display(),
        human_bytes(final_size),
    ))
}

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (digits, shift) = match s.as_bytes().last().copied() {
        Some(b'k' | b'K') => (&s[..s.len() - 1], 10u32),
        Some(b'm' | b'M') => (&s[..s.len() - 1], 20),
        Some(b'g' | b'G') => (&s[..s.len() - 1], 30),
        Some(b't' | b'T') => (&s[..s.len() - 1], 40),
        _ => (s, 0),
    };
    let n: u64 = digits
        .parse()
        .map_err(|_| format!("invalid size '{s}' (examples: 512M, 20G, 1T)"))?;
    n.checked_shl(shift)
        .filter(|&v| v > 0)
        .ok_or_else(|| format!("size '{s}' out of range"))
}

fn human_bytes(n: u64) -> String {
    const GIB: f64 = (1u64 << 30) as f64;
    const MIB: f64 = (1u64 << 20) as f64;
    const KIB: f64 = (1u64 << 10) as f64;
    if n >= 1 << 30 {
        format!("{:.2} GiB", n as f64 / GIB)
    } else if n >= 1 << 20 {
        format!("{:.2} MiB", n as f64 / MIB)
    } else if n >= 1 << 10 {
        format!("{:.1} KiB", n as f64 / KIB)
    } else {
        format!("{n} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(list: &[&str]) -> Vec<String> {
        list.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn cli_create_info_convert_resize_end_to_end() {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let qcow = dir.join(format!("myvm_img_cli_{pid}.qcow2"));
        let vhdx = dir.join(format!("myvm_img_cli_{pid}.vhdx"));
        let _ = std::fs::remove_file(&qcow);
        let _ = std::fs::remove_file(&vhdx);

        let qcow_s = qcow.to_string_lossy().into_owned();
        let vhdx_s = vhdx.to_string_lossy().into_owned();

        let out = run(&s(&["create", &qcow_s, "32M"])).unwrap();
        assert!(out.contains("qcow2"));
        let info = run(&s(&["info", &qcow_s])).unwrap();
        assert!(info.contains("format: qcow2 (qcow2 v3)"));
        assert!(info.contains("32.00 MiB"));

        let conv = run(&s(&["convert", &qcow_s, &vhdx_s])).unwrap();
        assert!(conv.contains("vhdx"));
        let vinfo = run(&s(&["info", &vhdx_s])).unwrap();
        assert!(vinfo.contains("vhdx 1.0 dynamic"));

        let res = run(&s(&["resize", &vhdx_s, "64M"])).unwrap();
        assert!(res.contains("64.00 MiB"));
        assert!(run(&s(&["info", &vhdx_s])).unwrap().contains("64.00 MiB"));

        let _ = std::fs::remove_file(&qcow);
        let _ = std::fs::remove_file(&vhdx);
    }
}
