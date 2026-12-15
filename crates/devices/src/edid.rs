//! EDID 1.4 generator for the virtual display.
//!
//! Produces a valid 128-byte EDID block advertising a preferred timing mode at
//! 60 Hz for the requested resolution, exposed through Bochs display BAR2
//! (`+0x000..+0x400`) so OVMF, Linux `bochs-drm`, and guest OSes know the
//! window's preferred resolution.

/// Standard EDID base block size in bytes.
pub const EDID_LEN: usize = 128;

const MIN_WIDTH: u16 = 320;
const MAX_WIDTH: u16 = 4095;
const MIN_HEIGHT: u16 = 200;
const MAX_HEIGHT: u16 = 4095;

/// Generate a 128-byte EDID 1.4 block whose preferred detailed timing matches
/// `width x height` at 60 Hz.
pub fn generate_edid(width: u16, height: u16) -> [u8; EDID_LEN] {
    let w = width.clamp(MIN_WIDTH, MAX_WIDTH);
    let h = height.clamp(MIN_HEIGHT, MAX_HEIGHT);

    let mut edid = [0u8; EDID_LEN];

    // 0..8: Fixed header.
    edid[0..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);

    // 8..10: Manufacturer ID "MYV" (5-bit ASCII-64, big endian).
    let mfg: u16 = (((b'M' - 64) as u16) << 10) | (((b'Y' - 64) as u16) << 5) | ((b'V' - 64) as u16);
    edid[8..10].copy_from_slice(&mfg.to_be_bytes());
    // 10..12: Product code.
    edid[10..12].copy_from_slice(&0x0001u16.to_le_bytes());
    // 12..16: Serial number.
    edid[12..16].copy_from_slice(&1u32.to_le_bytes());
    // 16..18: Week 1, year 2026 (1990 + 36).
    edid[16] = 1;
    edid[17] = 36;
    // 18..20: EDID version 1.4.
    edid[18] = 1;
    edid[19] = 4;

    // 20..25: Basic display parameters: digital input (8-bit color), physical size in cm, gamma 2.2.
    edid[20] = 0xA0; // digital, 8 bits per primary
    let h_cm = (w / 38).clamp(10, 255) as u8;
    let v_cm = (h / 38).clamp(10, 255) as u8;
    edid[21] = h_cm;
    edid[22] = v_cm;
    edid[23] = 120; // gamma = (120 + 100) / 100 = 2.20
    edid[24] = 0x02; // RGB color, preferred timing mode in DTD 0

    // 25..35: Standard sRGB chromaticity coordinates.
    edid[25..35].copy_from_slice(&[0xEE, 0x91, 0xA3, 0x54, 0x4C, 0x99, 0x26, 0x0F, 0x50, 0x54]);

    // 35..38: Established timings (640x480@60, 800x600@60, 1024x768@60).
    edid[35] = 0x21;
    edid[36] = 0x08;
    edid[37] = 0x00;

    // 38..54: Standard timings (unused = 0x01, 0x01).
    for pair in edid[38..54].as_chunks_mut::<2>().0 {
        pair[0] = 0x01;
        pair[1] = 0x01;
    }

    // 54..72: Detailed Timing Descriptor 0 (preferred mode).
    write_dtd(&mut edid[54..72], w, h, u16::from(h_cm) * 10, u16::from(v_cm) * 10);

    // 72..90: Display Range Limits descriptor (50-75 Hz V, 30-160 kHz H, 300 MHz pixel clock).
    let range = &mut edid[72..90];
    range[3] = 0xFD;
    range[5] = 50;  // min V rate Hz
    range[6] = 75;  // max V rate Hz
    range[7] = 30;  // min H rate kHz
    range[8] = 160; // max H rate kHz
    range[9] = 30;  // max pixel clock / 10 MHz = 300 MHz
    range[10] = 0x00;
    range[11] = 0x0A;
    range[12..18].fill(0x20);

    // 90..108: Monitor Name descriptor.
    let name = &mut edid[90..108];
    name[3] = 0xFC;
    let label = b"MyVM Display\n";
    name[5..5 + label.len()].copy_from_slice(label);

    // 108..126: Dummy descriptor.
    edid[111] = 0x10;

    // 126: Extension block count = 0.
    edid[126] = 0;

    // 127: Checksum so sum of all 128 bytes mod 256 == 0.
    let sum: u8 = edid[..127].iter().copied().fold(0u8, u8::wrapping_add);
    edid[127] = 0u8.wrapping_sub(sum);

    edid
}

fn write_dtd(dtd: &mut [u8], width: u16, height: u16, h_mm: u16, v_mm: u16) {
    let h_blank: u16 = 160;
    let v_blank: u16 = 30;
    let h_sync_off: u16 = 48;
    let h_sync_pw: u16 = 32;
    let v_sync_off: u16 = 3;
    let v_sync_pw: u16 = 5;

    let h_total = u32::from(width) + u32::from(h_blank);
    let v_total = u32::from(height) + u32::from(v_blank);
    let pclk_10khz = ((h_total * v_total * 60) / 10_000).clamp(1, u32::from(u16::MAX)) as u16;

    dtd[0..2].copy_from_slice(&pclk_10khz.to_le_bytes());
    dtd[2] = (width & 0xFF) as u8;
    dtd[3] = (h_blank & 0xFF) as u8;
    dtd[4] = (((width >> 8) & 0x0F) << 4 | ((h_blank >> 8) & 0x0F)) as u8;
    dtd[5] = (height & 0xFF) as u8;
    dtd[6] = (v_blank & 0xFF) as u8;
    dtd[7] = (((height >> 8) & 0x0F) << 4 | ((v_blank >> 8) & 0x0F)) as u8;
    dtd[8] = (h_sync_off & 0xFF) as u8;
    dtd[9] = (h_sync_pw & 0xFF) as u8;
    dtd[10] = (((v_sync_off & 0x0F) << 4) | (v_sync_pw & 0x0F)) as u8;
    dtd[11] = ((((h_sync_off >> 8) & 0x03) << 6)
        | (((h_sync_pw >> 8) & 0x03) << 4)
        | (((v_sync_off >> 4) & 0x03) << 2)
        | ((v_sync_pw >> 4) & 0x03)) as u8;
    dtd[12] = (h_mm & 0xFF) as u8;
    dtd[13] = (v_mm & 0xFF) as u8;
    dtd[14] = ((((h_mm >> 8) & 0x0F) << 4) | ((v_mm >> 8) & 0x0F)) as u8;
    dtd[15] = 0; // H border
    dtd[16] = 0; // V border
    dtd[17] = 0x1E; // digital separate sync, +H +V
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_dtd_size(edid: &[u8; EDID_LEN]) -> (u16, u16) {
        let dtd = &edid[54..72];
        let w = u16::from(dtd[2]) | (u16::from(dtd[4] >> 4) << 8);
        let h = u16::from(dtd[5]) | (u16::from(dtd[7] >> 4) << 8);
        (w, h)
    }

    #[test]
    fn edid_has_valid_header_checksum_and_preferred_resolutions() {
        for (w, h) in [(800, 600), (1024, 768), (1280, 800), (1920, 1080)] {
            let edid = generate_edid(w, h);
            assert_eq!(&edid[0..8], &[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
            assert_eq!((edid[18], edid[19]), (1, 4), "EDID 1.4");
            let sum: u8 = edid.iter().copied().fold(0u8, u8::wrapping_add);
            assert_eq!(sum, 0, "checksum must sum to 0 mod 256 for {w}x{h}");
            assert_eq!(decode_dtd_size(&edid), (w, h));
        }
    }
}
