//! Aspect-preserving viewport geometry and host-to-guest tablet coordinate mapping.

/// Maximum coordinate value accepted by the USB HID absolute tablet (`0..=32767`).
pub const TABLET_MAX_COORD: u16 = 32_767;

/// Aspect-preserving guest display rectangle inside the host window (in physical pixels).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl ViewportRect {
    /// Convert this pixel rectangle into `[x_min_ndc, y_min_ndc, x_max_ndc, y_max_ndc]`
    /// in wgpu normalized device coordinates (`x: -1..+1` left-to-right, `y: -1..+1` bottom-to-top).
    pub fn to_ndc_bounds(self, win_w: u32, win_h: u32) -> [f32; 4] {
        if win_w == 0 || win_h == 0 || self.width <= 0.0 || self.height <= 0.0 {
            return [-1.0, -1.0, 1.0, 1.0];
        }
        let w = win_w as f32;
        let h = win_h as f32;
        let x0 = (self.x / w) * 2.0 - 1.0;
        let x1 = ((self.x + self.width) / w) * 2.0 - 1.0;
        // Window Y grows downward, NDC Y grows upward.
        let y_top = 1.0 - (self.y / h) * 2.0;
        let y_bot = 1.0 - ((self.y + self.height) / h) * 2.0;
        [x0, y_bot, x1, y_top]
    }
}

/// Compute the centered, aspect-preserving rectangle for a `guest_w x guest_h`
/// framebuffer inside a `win_w x win_h` physical-pixel surface.
pub fn compute_viewport(win_w: u32, win_h: u32, guest_w: u32, guest_h: u32) -> ViewportRect {
    if win_w == 0 || win_h == 0 || guest_w == 0 || guest_h == 0 {
        return ViewportRect {
            x: 0.0,
            y: 0.0,
            width: win_w as f32,
            height: win_h as f32,
        };
    }

    let ww = win_w as f32;
    let wh = win_h as f32;
    let gw = guest_w as f32;
    let gh = guest_h as f32;

    let win_aspect = ww / wh;
    let guest_aspect = gw / gh;

    if win_aspect > guest_aspect {
        // Pillarbox (bars on left/right).
        let height = wh;
        let width = height * guest_aspect;
        ViewportRect {
            x: (ww - width) * 0.5,
            y: 0.0,
            width,
            height,
        }
    } else {
        // Letterbox (bars on top/bottom).
        let width = ww;
        let height = width / guest_aspect;
        ViewportRect {
            x: 0.0,
            y: (wh - height) * 0.5,
            width,
            height,
        }
    }
}

/// Map physical window cursor coordinates `(pos_x, pos_y)` into USB HID
/// absolute tablet coordinates `(0..=32767, 0..=32767)` relative to the
/// aspect-preserved guest viewport.
///
/// Returns `None` if either dimension is zero. Points in the letterbox/pillarbox
/// margins are clamped to the nearest guest edge so dragging near the border
/// never loses tracking.
pub fn window_to_tablet(
    pos_x: f64,
    pos_y: f64,
    win_w: u32,
    win_h: u32,
    guest_w: u32,
    guest_h: u32,
) -> Option<(u16, u16)> {
    if win_w == 0 || win_h == 0 || guest_w == 0 || guest_h == 0 {
        return None;
    }
    let vp = compute_viewport(win_w, win_h, guest_w, guest_h);
    if vp.width <= 0.0 || vp.height <= 0.0 {
        return None;
    }

    let u = ((pos_x - vp.x as f64) / vp.width as f64).clamp(0.0, 1.0);
    let v = ((pos_y - vp.y as f64) / vp.height as f64).clamp(0.0, 1.0);

    let max = TABLET_MAX_COORD as f64;
    Some(((u * max).round() as u16, (v * max).round() as u16))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_aspect_fills_entire_window() {
        let vp = compute_viewport(1280, 800, 1280, 800);
        assert_eq!(vp, ViewportRect { x: 0.0, y: 0.0, width: 1280.0, height: 800.0 });
        assert_eq!(vp.to_ndc_bounds(1280, 800), [-1.0, -1.0, 1.0, 1.0]);
    }

    #[test]
    fn pillarbox_centers_4_3_guest_in_widescreen_window() {
        // 1600x900 host, 800x600 (4:3) guest -> height 900, width 1200, x offset 200.
        let vp = compute_viewport(1600, 900, 800, 600);
        assert!((vp.x - 200.0).abs() < 1e-3);
        assert!((vp.y - 0.0).abs() < 1e-3);
        assert!((vp.width - 1200.0).abs() < 1e-3);
        assert!((vp.height - 900.0).abs() < 1e-3);

        // Left margin clamps to x=0, center maps to ~16384, right edge maps to 32767.
        assert_eq!(window_to_tablet(50.0, 450.0, 1600, 900, 800, 600), Some((0, 16384)));
        assert_eq!(window_to_tablet(800.0, 450.0, 1600, 900, 800, 600), Some((16384, 16384)));
        assert_eq!(window_to_tablet(1400.0, 900.0, 1600, 900, 800, 600), Some((32767, 32767)));
    }

    #[test]
    fn letterbox_centers_widescreen_guest_in_tall_window() {
        // 800x800 host, 800x400 (2:1) guest -> width 800, height 400, y offset 200.
        let vp = compute_viewport(800, 800, 800, 400);
        assert!((vp.x - 0.0).abs() < 1e-3);
        assert!((vp.y - 200.0).abs() < 1e-3);
        assert!((vp.width - 800.0).abs() < 1e-3);
        assert!((vp.height - 400.0).abs() < 1e-3);

        assert_eq!(window_to_tablet(0.0, 200.0, 800, 800, 800, 400), Some((0, 0)));
        assert_eq!(window_to_tablet(800.0, 600.0, 800, 800, 800, 400), Some((32767, 32767)));
    }

    #[test]
    fn zero_dimensions_return_none() {
        assert_eq!(window_to_tablet(10.0, 10.0, 0, 800, 800, 600), None);
        assert_eq!(window_to_tablet(10.0, 10.0, 800, 600, 0, 600), None);
    }
}
