//! Renders the MyVM brand artwork from its SVG sources.
//!
//! ```text
//! cargo run -p myvm --example render_assets
//! ```
//!
//! Writes, relative to the workspace root:
//! - `assets/icon_64.png`: the 64 px logo.
//! - `assets/icon.ico`: a multi-size icon (16, 24, 32, 48, 64, 128, 256 px) with PNG entries.
//!   `build.rs` embeds it into `myvm.exe`.
//! - `wix/banner.bmp` (493x58) and `wix/dialog.bmp` (493x312): installer artwork.
//!   Both are 24-bit bottom-up BMPs, composited over white.

use std::fs;
use std::path::{Path, PathBuf};

use resvg::{tiny_skia, usvg};

/// Sizes stored in `icon.ico`.
const ICO_SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];

/// Installer banner size expected by WiX's `WixUIBannerBmp`.
const BANNER_SIZE: (u32, u32) = (493, 58);
/// Installer dialog size expected by WiX's `WixUIDialogBmp`.
const DIALOG_SIZE: (u32, u32) = (493, 312);

type AnyError = Box<dyn std::error::Error>;

fn main() -> Result<(), AnyError> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let assets = root.join("assets");
    let wix = root.join("wix");

    // Load system fonts so the `<text>` in the installer artwork renders.
    let mut opts = usvg::Options::default();
    opts.fontdb_mut().load_system_fonts();

    let logo = load_tree(&assets.join("icon.svg"), &opts)?;

    let icon_64 = render(&logo, 64, 64)?;
    save_png(&icon_64, &assets.join("icon_64.png"))?;
    report("assets/icon_64.png", &assets.join("icon_64.png"));

    let mut frames = Vec::new();
    for size in ICO_SIZES {
        frames.push((size, encode_png(&render(&logo, size, size)?)?));
    }
    let ico_path = assets.join("icon.ico");
    write_ico(&ico_path, &frames)?;
    report("assets/icon.ico", &ico_path);

    let banner = load_tree(&wix.join("banner.svg"), &opts)?;
    let banner_px = render(&banner, BANNER_SIZE.0, BANNER_SIZE.1)?;
    let banner_path = wix.join("banner.bmp");
    write_bmp_over_white(&banner_path, &banner_px)?;
    report("wix/banner.bmp", &banner_path);

    let dialog = load_tree(&wix.join("dialog.svg"), &opts)?;
    let dialog_px = render(&dialog, DIALOG_SIZE.0, DIALOG_SIZE.1)?;
    let dialog_path = wix.join("dialog.bmp");
    write_bmp_over_white(&dialog_path, &dialog_px)?;
    report("wix/dialog.bmp", &dialog_path);

    Ok(())
}

fn load_tree(path: &Path, opts: &usvg::Options) -> Result<usvg::Tree, AnyError> {
    let text = fs::read_to_string(path)?;
    Ok(usvg::Tree::from_str(&text, opts)?)
}

/// Render `tree` into a `width` x `height` pixmap, stretching its intrinsic size to fit.
fn render(tree: &usvg::Tree, width: u32, height: u32) -> Result<tiny_skia::Pixmap, String> {
    let mut pixmap = tiny_skia::Pixmap::new(width, height)
        .ok_or_else(|| format!("cannot allocate a {width}x{height} pixmap"))?;
    let size = tree.size();
    let transform = tiny_skia::Transform::from_scale(
        width as f32 / size.width(),
        height as f32 / size.height(),
    );
    resvg::render(tree, transform, &mut pixmap.as_mut());
    Ok(pixmap)
}

fn encode_png(pixmap: &tiny_skia::Pixmap) -> Result<Vec<u8>, String> {
    pixmap.encode_png().map_err(|e| e.to_string())
}

fn save_png(pixmap: &tiny_skia::Pixmap, path: &Path) -> Result<(), String> {
    pixmap.save_png(path).map_err(|e| e.to_string())
}

/// Write an ICO container with one PNG-encoded entry per `(size, png)` frame.
///
/// Layout: ICONDIR (6 bytes), one ICONDIRENTRY (16 bytes) per frame, then the PNG payloads.
/// A width or height byte of 0 means 256.
fn write_ico(path: &Path, frames: &[(u32, Vec<u8>)]) -> std::io::Result<()> {
    let count = u16::try_from(frames.len()).expect("ICO frame count fits in u16");
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type 1 = icon
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = 6 + 16 * u32::from(count);
    for (size, png) in frames {
        let dim = if *size >= 256 { 0 } else { *size as u8 };
        out.push(dim); // width
        out.push(dim); // height
        out.push(0); // palette size (none)
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // color planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for (_, png) in frames {
        out.extend_from_slice(png);
    }
    fs::write(path, out)
}

/// Write `pixmap` as a 24-bit bottom-up BMP, source-over composited on opaque white.
///
/// The pixmap is premultiplied RGBA. Over white, each channel is `premultiplied + (255 - alpha)`.
/// Rows are padded to 4-byte boundaries.
fn write_bmp_over_white(path: &Path, pixmap: &tiny_skia::Pixmap) -> std::io::Result<()> {
    const FILE_HEADER: u32 = 14;
    const INFO_HEADER: u32 = 40;
    const DATA_OFFSET: u32 = FILE_HEADER + INFO_HEADER;

    let (w, h) = (pixmap.width(), pixmap.height());
    let row_len = (w * 3 + 3) & !3;
    let pixel_bytes = row_len * h;
    let file_size = DATA_OFFSET + pixel_bytes;

    let mut out = Vec::with_capacity(file_size as usize);
    // BITMAPFILEHEADER
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved
    out.extend_from_slice(&DATA_OFFSET.to_le_bytes());
    // BITMAPINFOHEADER
    out.extend_from_slice(&INFO_HEADER.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes()); // positive: rows stored bottom-up
    out.extend_from_slice(&1u16.to_le_bytes()); // color planes
    out.extend_from_slice(&24u16.to_le_bytes()); // bits per pixel
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB (uncompressed)
    out.extend_from_slice(&pixel_bytes.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes()); // 72 dpi
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // palette colors
    out.extend_from_slice(&0u32.to_le_bytes()); // important colors

    let data = pixmap.data();
    for y in (0..h).rev() {
        let row_start = out.len();
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let alpha = data[i + 3];
            let over_white = |premultiplied: u8| -> u8 {
                (u16::from(premultiplied) + u16::from(255 - alpha)).min(255) as u8
            };
            // BMP stores pixels as B, G, R.
            out.push(over_white(data[i + 2]));
            out.push(over_white(data[i + 1]));
            out.push(over_white(data[i]));
        }
        while (out.len() - row_start) % 4 != 0 {
            out.push(0);
        }
    }
    fs::write(path, out)
}

fn report(label: &str, path: &Path) {
    let bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    println!("wrote {label} ({bytes} bytes)");
}
