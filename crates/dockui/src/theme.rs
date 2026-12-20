//! Light and dark themes for the MyVM manager UI.
//!
//! Keeps both `egui::Visuals` and the semantic colour palette in sync so text, descriptions,
//! accents and badges stay crisp and readable in both light and dark modes.

use eframe::egui::{self, Color32, Stroke, Visuals};
use serde::{Deserialize, Serialize};

/// The visual theme selected by the user and persisted in `manager.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    Dark,
    Light,
}

impl Theme {
    pub fn toggle(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }

    pub fn is_dark(self) -> bool {
        self == Self::Dark
    }
}

/// The dock's saved theme (`dockerkit::dock_settings`) as the shared UI's theme. The two names match one for one.
impl From<dockerkit::dock_settings::Theme> for Theme {
    fn from(saved: dockerkit::dock_settings::Theme) -> Self {
        match saved {
            dockerkit::dock_settings::Theme::Dark => Self::Dark,
            dockerkit::dock_settings::Theme::Light => Self::Light,
        }
    }
}

/// Semantic colours for the active theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub accent: Color32,
    pub accent_wash: Color32,
    pub on_accent: Color32,
    pub green: Color32,
    pub on_green: Color32,
    pub red: Color32,
    pub amber: Color32,
    /// High-contrast body/title text.
    pub text: Color32,
    /// Comfortable, clearly legible secondary/description text.
    pub secondary: Color32,
    /// Metadata, timestamps, subtle labels (still readable).
    pub muted: Color32,
    /// Subtle pill / tag chip background.
    pub chip_bg: Color32,
    /// Subtle row hover background.
    pub row_hover: Color32,
    /// Hairline divider between compact rows.
    pub divider: Color32,
}

pub const DARK: Palette = Palette {
    accent: Color32::from_rgb(0x7a, 0xa2, 0xf7),
    accent_wash: Color32::from_rgba_premultiplied(0x23, 0x31, 0x52, 0x99),
    on_accent: Color32::from_rgb(0x11, 0x13, 0x1c),
    green: Color32::from_rgb(0x9e, 0xce, 0x6a),
    on_green: Color32::from_rgb(0x11, 0x13, 0x1c),
    red: Color32::from_rgb(0xf7, 0x76, 0x8e),
    amber: Color32::from_rgb(0xe0, 0xaf, 0x68),
    text: Color32::from_rgb(0xe4, 0xe9, 0xf5),
    secondary: Color32::from_rgb(0xb8, 0xc3, 0xdb),
    muted: Color32::from_rgb(0x95, 0xa2, 0xc2),
    chip_bg: Color32::from_rgb(0x25, 0x2a, 0x3b),
    row_hover: Color32::from_rgb(0x23, 0x28, 0x38),
    divider: Color32::from_rgb(0x2c, 0x32, 0x46),
};

/// The light palette. The four coloured texts are one step darker than the usual Tailwind tones, so each reads at 4.5:1
/// or more on the secondary surfaces too (`faint_bg_color`, `chip_bg`); the test `the_light_palette_reads_on_every_surface`
/// checks it.
pub const LIGHT: Palette = Palette {
    accent: Color32::from_rgb(0x1d, 0x4e, 0xd8),
    accent_wash: Color32::from_rgba_premultiplied(0x25, 0x63, 0xeb, 0x26),
    on_accent: Color32::WHITE,
    green: Color32::from_rgb(0x16, 0x65, 0x34),
    on_green: Color32::WHITE,
    red: Color32::from_rgb(0xb9, 0x1c, 0x1c),
    amber: Color32::from_rgb(0x98, 0x46, 0x0b),
    text: Color32::from_rgb(0x18, 0x1e, 0x2a),
    secondary: Color32::from_rgb(0x43, 0x4e, 0x63),
    muted: Color32::from_rgb(0x5c, 0x68, 0x80),
    chip_bg: Color32::from_rgb(0xe9, 0xee, 0xf7),
    row_hover: Color32::from_rgb(0xee, 0xf2, 0xf9),
    divider: Color32::from_rgb(0xdc, 0xe2, 0xed),
};

/// Return the semantic palette for `theme`.
pub const fn palette_for(theme: Theme) -> Palette {
    match theme {
        Theme::Dark => DARK,
        Theme::Light => LIGHT,
    }
}

/// Return the semantic palette matching the current `egui::Ui` visuals.
pub fn palette(ui: &egui::Ui) -> Palette {
    if ui.visuals().dark_mode { DARK } else { LIGHT }
}

/// Return the semantic palette matching the `egui::Context` visuals.
pub fn palette_ctx(ctx: &egui::Context) -> Palette {
    if ctx.style().visuals.dark_mode { DARK } else { LIGHT }
}

/// Build crisp, high-contrast `egui::Visuals` for `theme`.
pub fn visuals(theme: Theme) -> Visuals {
    match theme {
        Theme::Dark => {
            let mut v = Visuals::dark();
            let p = DARK;
            v.panel_fill = Color32::from_rgb(0x17, 0x1a, 0x24);
            v.window_fill = Color32::from_rgb(0x1b, 0x1f, 0x2b);
            v.extreme_bg_color = Color32::from_rgb(0x12, 0x15, 0x1e);
            v.faint_bg_color = Color32::from_rgb(0x20, 0x24, 0x33);
            v.code_bg_color = Color32::from_rgb(0x22, 0x27, 0x37);
            v.override_text_color = Some(p.text);
            v.hyperlink_color = p.accent;
            v.warn_fg_color = p.amber;
            v.error_fg_color = p.red;
            v.window_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x32, 0x39, 0x4f));
            v.widgets.noninteractive.bg_fill = Color32::from_rgb(0x1f, 0x23, 0x31);
            v.widgets.noninteractive.weak_bg_fill = Color32::from_rgb(0x1f, 0x23, 0x31);
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x2f, 0x36, 0x4b));
            v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text);
            v.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x25, 0x2a, 0x3b);
            v.widgets.inactive.bg_fill = Color32::from_rgb(0x29, 0x2f, 0x42);
            v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x38, 0x40, 0x59));
            v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text);
            v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x2e, 0x35, 0x4a);
            v.widgets.hovered.bg_fill = Color32::from_rgb(0x33, 0x3b, 0x52);
            v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.accent.gamma_multiply(0.75));
            v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
            v.widgets.active.weak_bg_fill = Color32::from_rgb(0x36, 0x3f, 0x58);
            v.widgets.active.bg_fill = Color32::from_rgb(0x3a, 0x44, 0x60);
            v.widgets.active.bg_stroke = Stroke::new(1.0_f32, p.accent);
            v.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
            v.selection.bg_fill = Color32::from_rgba_unmultiplied(0x7a, 0xa2, 0xf7, 64);
            v.selection.stroke = Stroke::new(1.0_f32, p.accent);
            v
        }
        Theme::Light => {
            let mut v = Visuals::light();
            let p = LIGHT;
            v.panel_fill = Color32::from_rgb(0xf5, 0xf7, 0xfb);
            v.window_fill = Color32::from_rgb(0xff, 0xff, 0xff);
            v.extreme_bg_color = Color32::from_rgb(0xff, 0xff, 0xff);
            v.faint_bg_color = Color32::from_rgb(0xee, 0xf1, 0xf7);
            v.code_bg_color = Color32::from_rgb(0xec, 0xf0, 0xf7);
            v.override_text_color = Some(p.text);
            v.hyperlink_color = p.accent;
            v.warn_fg_color = p.amber;
            v.error_fg_color = p.red;
            v.window_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0xd1, 0xd8, 0xe5));
            v.widgets.noninteractive.bg_fill = Color32::from_rgb(0xff, 0xff, 0xff);
            v.widgets.noninteractive.weak_bg_fill = Color32::from_rgb(0xf8, 0xf9, 0xfc);
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0xd8, 0xde, 0xe9));
            v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text);
            v.widgets.inactive.weak_bg_fill = Color32::from_rgb(0xed, 0xf1, 0xf7);
            v.widgets.inactive.bg_fill = Color32::from_rgb(0xe5, 0xea, 0xf3);
            v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0xcb, 0xd3, 0xe1));
            v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text);
            v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0xe2, 0xe8, 0xf3);
            v.widgets.hovered.bg_fill = Color32::from_rgb(0xd9, 0xe1, 0xf0);
            v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.accent.gamma_multiply(0.8));
            v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x0f, 0x17, 0x2a));
            v.widgets.active.weak_bg_fill = Color32::from_rgb(0xd4, 0xde, 0xef);
            v.widgets.active.bg_fill = Color32::from_rgb(0xc8, 0xd5, 0xeb);
            v.widgets.active.bg_stroke = Stroke::new(1.0_f32, p.accent);
            v.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x0f, 0x17, 0x2a));
            v.selection.bg_fill = Color32::from_rgba_unmultiplied(0x25, 0x63, 0xeb, 38);
            v.selection.stroke = Stroke::new(1.0_f32, p.accent);
            v
        }
    }
}

/// Apply `theme` to `ctx`.
pub fn apply(ctx: &egui::Context, theme: Theme) {
    ctx.set_visuals(visuals(theme));
}

/// The WCAG contrast ratio of two opaque colours: from 1 (no difference) to 21 (black on white). Text is legible at
/// 4.5 or more (WCAG AA for normal text).
pub fn contrast_ratio(a: Color32, b: Color32) -> f64 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (light, dark) = if la >= lb { (la, lb) } else { (lb, la) };
    (light + 0.05) / (dark + 0.05)
}

/// The WCAG relative luminance of an opaque colour, from 0 (black) to 1 (white).
fn relative_luminance(c: Color32) -> f64 {
    let linear = |channel: u8| {
        let s = f64::from(channel) / 255.0;
        if s <= 0.039_28 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * linear(c.r()) + 0.7152 * linear(c.g()) + 0.0722 * linear(c.b())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luma(c: Color32) -> f32 {
        0.2126 * f32::from(c.r()) + 0.7152 * f32::from(c.g()) + 0.0722 * f32::from(c.b())
    }

    /// The window modules: every screen the dock and the Windows manager draw. They take their colours from the
    /// palette and never from a literal, so the two themes stay consistent.
    const WINDOW_MODULES: &[(&str, &str)] = &[
        ("docker_apps_ui.rs", include_str!("docker_apps_ui.rs")),
        ("container_editor.rs", include_str!("container_editor.rs")),
        ("file_editor.rs", include_str!("file_editor.rs")),
        ("compose_window.rs", include_str!("compose_window.rs")),
        ("commit_window.rs", include_str!("commit_window.rs")),
        ("install_window.rs", include_str!("install_window.rs")),
        ("dockerfile_window.rs", include_str!("dockerfile_window.rs")),
        ("widgets.rs", include_str!("widgets.rs")),
    ];

    /// The names after each `Color32::` in `source`, such as `from_rgb` or `WHITE`.
    fn color32_names(source: &str) -> Vec<String> {
        source
            .match_indices("Color32::")
            .map(|(at, marker)| {
                source[at + marker.len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect()
            })
            .collect()
    }

    #[test]
    fn the_literal_scanner_sees_a_hard_coded_colour() {
        assert_eq!(color32_names("let c = Color32::from_rgb(1, 2, 3); let w = egui::Color32::WHITE;"), ["from_rgb", "WHITE"]);
        assert_eq!(color32_names("fill: Color32::TRANSPARENT, stroke: pal.divider"), ["TRANSPARENT"]);
    }

    #[test]
    fn window_modules_take_their_colours_from_the_palette_only() {
        for (file, source) in WINDOW_MODULES {
            for name in color32_names(source) {
                assert_eq!(
                    name, "TRANSPARENT",
                    "{file} uses Color32::{name}: take the colour from a theme::Palette field instead"
                );
            }
        }
    }

    #[test]
    fn contrast_ratio_matches_the_wcag_definition() {
        assert!((contrast_ratio(Color32::BLACK, Color32::WHITE) - 21.0).abs() < 1e-9, "black on white is 21:1");
        assert!((contrast_ratio(Color32::WHITE, Color32::WHITE) - 1.0).abs() < 1e-9, "the same colour is 1:1");
        let mid = Color32::from_rgb(0x76, 0x76, 0x76);
        assert!((contrast_ratio(mid, Color32::WHITE) - contrast_ratio(Color32::WHITE, mid)).abs() < 1e-12, "symmetric");
    }

    /// Every text colour of a palette reads on every surface of its theme, and the two text colours on the accent
    /// and green buttons read on their fills.
    fn check_palette_contrast(theme: Theme) {
        let v = visuals(theme);
        let p = palette_for(theme);
        let surfaces = [("panel", v.panel_fill), ("window", v.window_fill), ("faint", v.faint_bg_color), ("extreme", v.extreme_bg_color), ("chip", p.chip_bg)];
        let texts = [("text", p.text), ("secondary", p.secondary), ("muted", p.muted), ("accent", p.accent), ("green", p.green), ("red", p.red), ("amber", p.amber)];
        let mut failures = Vec::new();
        for (surface_name, surface) in surfaces {
            for (text_name, text) in texts {
                let ratio = contrast_ratio(text, surface);
                if ratio < 4.5 {
                    failures.push(format!("{text_name} on {surface_name} is {ratio:.2}:1"));
                }
            }
        }
        for (label, text, fill) in [("the text on the accent button", p.on_accent, p.accent), ("the text on the green button", p.on_green, p.green)] {
            let ratio = contrast_ratio(text, fill);
            if ratio < 4.5 {
                failures.push(format!("{label} is {ratio:.2}:1"));
            }
        }
        assert!(failures.is_empty(), "{theme:?} palette below 4.5:1: {failures:?}");
    }

    #[test]
    fn the_dark_palette_reads_on_every_surface() {
        check_palette_contrast(Theme::Dark);
    }

    #[test]
    fn the_light_palette_reads_on_every_surface() {
        check_palette_contrast(Theme::Light);
    }

    #[test]
    fn the_saved_theme_names_map_to_the_shared_themes() {
        use dockerkit::dock_settings::Theme as Saved;
        assert_eq!(Theme::from(Saved::Dark), Theme::Dark);
        assert_eq!(Theme::from(Saved::Light), Theme::Light);
    }

    #[test]
    fn the_palette_for_a_theme_is_the_one_the_visuals_match() {
        assert!(visuals(Theme::Dark).dark_mode && palette_for(Theme::Dark) == DARK);
        assert!(!visuals(Theme::Light).dark_mode && palette_for(Theme::Light) == LIGHT);
    }

    #[test]
    fn dark_and_light_secondary_text_have_strong_contrast() {
        let dark_v = visuals(Theme::Dark);
        let light_v = visuals(Theme::Light);
        assert!(dark_v.dark_mode);
        assert!(!light_v.dark_mode);

        // Dark mode: secondary text is much brighter than window background.
        assert!(
            luma(DARK.secondary) - luma(dark_v.window_fill) > 140.0,
            "dark secondary text must be clearly readable"
        );
        // Light mode: secondary text is much darker than window background.
        assert!(
            luma(light_v.window_fill) - luma(LIGHT.secondary) > 150.0,
            "light secondary text must be clearly readable"
        );
    }

    #[test]
    fn toggle_switches_between_dark_and_light() {
        assert_eq!(Theme::Dark.toggle(), Theme::Light);
        assert_eq!(Theme::Light.toggle(), Theme::Dark);
    }
}
