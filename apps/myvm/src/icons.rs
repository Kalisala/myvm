//! The MyVM icon set and the small widgets built on it.
//!
//! The SVGs in `assets/icons/` are authored in white. Each `(icon, physical pixel size)`
//! pair is rasterized once with `resvg`, uploaded as an egui texture, cached in the
//! `Context`'s temp data, and tinted when it is painted. Icons are snapped to whole
//! physical pixels so they stay sharp at any DPI scale.

use eframe::egui::{
    self, Align2, Color32, ColorImage, Context, Id, IconData, Rect, Response, Sense, Stroke,
    StrokeKind, TextStyle, TextureHandle, TextureOptions, Ui, Vec2, pos2, vec2,
};
use resvg::{tiny_skia, usvg};

use crate::i18n;
use crate::theme;

/// Colors shared by the logo and the UI chrome (dark defaults; prefer `theme::palette(ui)` for
/// theme-adaptive colors).
#[allow(dead_code)]
pub mod palette {
    use eframe::egui::Color32;

    pub const ACCENT: Color32 = Color32::from_rgb(0x7a, 0xa2, 0xf7);
    pub const GREEN: Color32 = Color32::from_rgb(0x9e, 0xce, 0x6a);
    pub const RED: Color32 = Color32::from_rgb(0xf7, 0x76, 0x8e);
    pub const AMBER: Color32 = Color32::from_rgb(0xe0, 0xaf, 0x68);
    pub const MUTED: Color32 = Color32::from_rgb(0x9a, 0xa5, 0xce);
}

/// One UI glyph from `assets/icons/`.
///
/// The whole asset set is kept even where the UI does not use every glyph yet.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Icon {
    Audio,
    Camera,
    Check,
    Chip,
    Close,
    Container,
    Cpu,
    Disc,
    Disk,
    Eject,
    File,
    FolderOpen,
    Info,
    Layers,
    Memory,
    Monitor,
    Moon,
    Network,
    Pin,
    Play,
    Plug,
    Plus,
    Power,
    Refresh,
    Reset,
    Restore,
    Save,
    Serial,
    Shield,
    Sliders,
    Stop,
    Sun,
    Trash,
    Unpin,
    Unplug,
    Usb,
    Warning,
    Code,
    Database,
    Download,
    External,
    Globe,
    Image,
    Search,
    Terminal,
    Wrench,
}

impl Icon {
    /// Every glyph, for exhaustive checks (the rasterization test walks it).
    #[allow(dead_code)]
    pub const ALL: &'static [Icon] = &[
        Icon::Audio,
        Icon::Camera,
        Icon::Check,
        Icon::Chip,
        Icon::Close,
        Icon::Container,
        Icon::Cpu,
        Icon::Disc,
        Icon::Disk,
        Icon::Eject,
        Icon::File,
        Icon::FolderOpen,
        Icon::Info,
        Icon::Layers,
        Icon::Memory,
        Icon::Monitor,
        Icon::Moon,
        Icon::Network,
        Icon::Pin,
        Icon::Play,
        Icon::Plug,
        Icon::Plus,
        Icon::Power,
        Icon::Refresh,
        Icon::Reset,
        Icon::Restore,
        Icon::Save,
        Icon::Serial,
        Icon::Shield,
        Icon::Sliders,
        Icon::Stop,
        Icon::Sun,
        Icon::Trash,
        Icon::Unpin,
        Icon::Unplug,
        Icon::Usb,
        Icon::Warning,
        Icon::Code,
        Icon::Database,
        Icon::Download,
        Icon::External,
        Icon::Globe,
        Icon::Image,
        Icon::Search,
        Icon::Terminal,
        Icon::Wrench,
    ];

    fn svg(self) -> &'static str {
        match self {
            Icon::Audio => include_str!("../../../assets/icons/audio.svg"),
            Icon::Camera => include_str!("../../../assets/icons/camera.svg"),
            Icon::Check => include_str!("../../../assets/icons/check.svg"),
            Icon::Chip => include_str!("../../../assets/icons/chip.svg"),
            Icon::Close => include_str!("../../../assets/icons/close.svg"),
            Icon::Container => include_str!("../../../assets/icons/container.svg"),
            Icon::Cpu => include_str!("../../../assets/icons/cpu.svg"),
            Icon::Disc => include_str!("../../../assets/icons/disc.svg"),
            Icon::Disk => include_str!("../../../assets/icons/disk.svg"),
            Icon::Eject => include_str!("../../../assets/icons/eject.svg"),
            Icon::File => include_str!("../../../assets/icons/file.svg"),
            Icon::FolderOpen => include_str!("../../../assets/icons/folder-open.svg"),
            Icon::Info => include_str!("../../../assets/icons/info.svg"),
            Icon::Layers => include_str!("../../../assets/icons/layers.svg"),
            Icon::Memory => include_str!("../../../assets/icons/memory.svg"),
            Icon::Monitor => include_str!("../../../assets/icons/monitor.svg"),
            Icon::Moon => include_str!("../../../assets/icons/moon.svg"),
            Icon::Network => include_str!("../../../assets/icons/network.svg"),
            Icon::Pin => include_str!("../../../assets/icons/pin.svg"),
            Icon::Play => include_str!("../../../assets/icons/play.svg"),
            Icon::Plug => include_str!("../../../assets/icons/plug.svg"),
            Icon::Plus => include_str!("../../../assets/icons/plus.svg"),
            Icon::Power => include_str!("../../../assets/icons/power.svg"),
            Icon::Refresh => include_str!("../../../assets/icons/refresh.svg"),
            Icon::Reset => include_str!("../../../assets/icons/reset.svg"),
            Icon::Restore => include_str!("../../../assets/icons/restore.svg"),
            Icon::Save => include_str!("../../../assets/icons/save.svg"),
            Icon::Serial => include_str!("../../../assets/icons/serial.svg"),
            Icon::Shield => include_str!("../../../assets/icons/shield.svg"),
            Icon::Sliders => include_str!("../../../assets/icons/sliders.svg"),
            Icon::Stop => include_str!("../../../assets/icons/stop.svg"),
            Icon::Sun => include_str!("../../../assets/icons/sun.svg"),
            Icon::Trash => include_str!("../../../assets/icons/trash.svg"),
            Icon::Unpin => include_str!("../../../assets/icons/unpin.svg"),
            Icon::Unplug => include_str!("../../../assets/icons/unplug.svg"),
            Icon::Usb => include_str!("../../../assets/icons/usb.svg"),
            Icon::Warning => include_str!("../../../assets/icons/warning.svg"),
            Icon::Code => include_str!("../../../assets/icons/code.svg"),
            Icon::Database => include_str!("../../../assets/icons/database.svg"),
            Icon::Download => include_str!("../../../assets/icons/download.svg"),
            Icon::External => include_str!("../../../assets/icons/external.svg"),
            Icon::Globe => include_str!("../../../assets/icons/globe.svg"),
            Icon::Image => include_str!("../../../assets/icons/image.svg"),
            Icon::Search => include_str!("../../../assets/icons/search.svg"),
            Icon::Terminal => include_str!("../../../assets/icons/terminal.svg"),
            Icon::Wrench => include_str!("../../../assets/icons/wrench.svg"),
        }
    }
}

/// The app logo, rendered from `assets/icon.svg`.
const LOGO_SVG: &str = include_str!("../../../assets/icon.svg");

/// Rasterize an SVG into a `px` x `px` image, scaling its intrinsic size to fit.
fn rasterize_svg(svg: &str, px: u32) -> Option<ColorImage> {
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).ok()?;
    let mut pixmap = tiny_skia::Pixmap::new(px, px)?;
    let scale = px as f32 / tree.size().width();
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Some(ColorImage::from_rgba_premultiplied(
        [px as usize, px as usize],
        pixmap.data(),
    ))
}

/// Rasterize one UI icon at `px` x `px` physical pixels.
pub fn rasterize(icon: Icon, px: u32) -> Option<ColorImage> {
    rasterize_svg(icon.svg(), px)
}

/// Return the cached texture for `id`, rasterizing it with `make` on first use.
fn cached_texture(
    ctx: &Context,
    id: Id,
    make: impl FnOnce() -> Option<ColorImage>,
) -> Option<TextureHandle> {
    if let Some(handle) = ctx.data(|d| d.get_temp::<TextureHandle>(id)) {
        return Some(handle);
    }
    let handle = ctx.load_texture("myvm_icon", make()?, TextureOptions::LINEAR);
    ctx.data_mut(|d| d.insert_temp(id, handle.clone()));
    Some(handle)
}

fn icon_texture(ctx: &Context, icon: Icon, px: u32) -> Option<TextureHandle> {
    cached_texture(ctx, Id::new(("myvm_icon", icon, px)), || rasterize(icon, px))
}

/// Physical pixel count for a logical `size`, rounded to whole pixels.
fn physical_px(ui: &Ui, size: f32) -> u32 {
    (size * ui.ctx().pixels_per_point()).round().max(1.0) as u32
}

/// Paint an already-cached texture centered at `center`, snapped to physical pixels.
fn paint_texture(ui: &Ui, tex: &TextureHandle, center: egui::Pos2, size: f32, tint: Color32) {
    let ppp = ui.ctx().pixels_per_point();
    let side = (size * ppp).round().max(1.0) / ppp;
    let min = center - vec2(side, side) * 0.5;
    let min = pos2((min.x * ppp).round() / ppp, (min.y * ppp).round() / ppp);
    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    ui.painter()
        .image(tex.id(), Rect::from_min_size(min, vec2(side, side)), uv, tint);
}

/// Paint `icon` centered at `center`, `size` points square, tinted with `tint`.
pub fn paint(ui: &Ui, icon: Icon, center: egui::Pos2, size: f32, tint: Color32) {
    let px = physical_px(ui, size);
    if let Some(tex) = icon_texture(ui.ctx(), icon, px) {
        paint_texture(ui, &tex, center, size, tint);
    }
}

/// Allocate a `size` x `size` slot and paint `icon` into it.
pub fn inline(ui: &mut Ui, icon: Icon, size: f32, tint: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    if ui.is_rect_visible(rect) {
        paint(ui, icon, rect.center(), size, tint);
    }
    response
}

/// Logo texture at `px` x `px` physical pixels, rasterized from `assets/icon.svg`.
pub fn logo_texture(ctx: &Context, px: u32) -> Option<TextureHandle> {
    cached_texture(ctx, Id::new(("myvm_logo", px)), || rasterize_svg(LOGO_SVG, px))
}

/// Paint the app logo, `size` points square.
pub fn logo(ui: &mut Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let px = physical_px(ui, size);
    if let Some(tex) = logo_texture(ui.ctx(), px) {
        paint_texture(ui, &tex, rect.center(), size, Color32::WHITE);
    }
}

/// Window icon data (unpremultiplied RGBA) for the logo at `px` x `px`.
pub fn app_icon_data(px: u32) -> IconData {
    let image = rasterize_svg(LOGO_SVG, px).expect("the MyVM logo SVG rasterizes");
    let rgba = image
        .pixels
        .iter()
        .flat_map(|c| c.to_srgba_unmultiplied())
        .collect();
    IconData {
        rgba,
        width: px,
        height: px,
    }
}

/// How a labelled button is drawn.
#[derive(Clone, Copy)]
enum Look {
    /// A regular button that follows the egui widget visuals.
    Button,
    /// A flat, tab-style button. Selected tabs get an accent wash.
    Tab { selected: bool },
}

/// Icon and text sizing for a labelled button.
#[derive(Clone, Copy)]
struct Metrics {
    icon: f32,
    small: bool,
}

fn labelled(
    ui: &mut Ui,
    text: &str,
    icon: Icon,
    tint: Color32,
    metrics: Metrics,
    look: Look,
) -> Response {
    let button_font = TextStyle::Button.resolve(ui.style());
    let font = if metrics.small {
        // `TextStyle::Small` (~9pt) is too faint for action labels; stay just under body size.
        egui::FontId::new(button_font.size - 1.5, button_font.family)
    } else {
        button_font
    };
    let pad = if metrics.small {
        vec2(6.0, 1.0)
    } else {
        vec2(8.0, 3.0)
    };
    let gap = 6.0;

    let text_size = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font.clone(), Color32::WHITE)
        .size();
    let height = ui
        .spacing()
        .interact_size
        .y
        .max(text_size.y + pad.y * 2.0)
        .max(metrics.icon + pad.y * 2.0);
    let width = pad.x * 2.0 + metrics.icon + gap + text_size.x;

    let enabled = ui.is_enabled();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), sense);
    if !ui.is_rect_visible(rect) {
        return response;
    }

    let style = ui.style().clone();
    let pal = theme::palette(ui);
    let (fill, stroke, text_color, icon_tint, rounding) = match look {
        Look::Tab { selected } => {
            let hovered = enabled && response.hovered();
            let (fill, stroke, text) = if selected {
                (
                    pal.accent_wash,
                    Stroke::new(1.0_f32, pal.accent.gamma_multiply(0.55)),
                    pal.accent,
                )
            } else if hovered {
                (
                    style.visuals.widgets.hovered.weak_bg_fill,
                    Stroke::NONE,
                    style.visuals.text_color(),
                )
            } else {
                (Color32::TRANSPARENT, Stroke::NONE, pal.secondary)
            };
            (fill, stroke, text, text, egui::CornerRadius::same(6))
        }
        Look::Button => {
            let visuals = if enabled {
                style.interact(&response)
            } else {
                &style.visuals.widgets.inactive
            };
            let icon_tint = if enabled {
                tint
            } else {
                tint.gamma_multiply(0.45)
            };
            (
                visuals.weak_bg_fill,
                visuals.bg_stroke,
                visuals.fg_stroke.color,
                icon_tint,
                visuals.corner_radius,
            )
        }
    };

    let painter = ui.painter();
    if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
        painter.rect(rect, rounding, fill, stroke, StrokeKind::Inside);
    }
    let mid_y = rect.center().y;
    let icon_left = rect.left() + pad.x;
    paint(
        ui,
        icon,
        pos2(icon_left + metrics.icon * 0.5, mid_y),
        metrics.icon,
        icon_tint,
    );
    let text_color = if enabled {
        text_color
    } else {
        text_color.gamma_multiply(0.5)
    };
    painter.text(
        pos2(icon_left + metrics.icon + gap, mid_y),
        Align2::LEFT_CENTER,
        text,
        font,
        text_color,
    );
    response
}

/// A regular button: a 16px tinted icon followed by `text`, styled like `ui.button`.
pub fn icon_button(ui: &mut Ui, icon: Icon, text: &str, tint: Color32) -> Response {
    labelled(
        ui,
        text,
        icon,
        tint,
        Metrics {
            icon: 16.0,
            small: false,
        },
        Look::Button,
    )
}

/// Like [`icon_button`] at 14px with small text, for places that used `small_button`.
pub fn small_icon_button(ui: &mut Ui, icon: Icon, text: &str, tint: Color32) -> Response {
    labelled(
        ui,
        text,
        icon,
        tint,
        Metrics {
            icon: 14.0,
            small: true,
        },
        Look::Button,
    )
}

/// A selectable tab with an icon and text. The selected tab gets an accent wash.
pub fn tab_button(ui: &mut Ui, icon: Icon, text: &str, selected: bool) -> Response {
    let muted = theme::palette(ui).muted;
    labelled(
        ui,
        text,
        icon,
        muted,
        Metrics {
            icon: 16.0,
            small: false,
        },
        Look::Tab { selected },
    )
}

/// Icon-only button, transparent until hovered. `size` is the icon size in points.
pub fn ghost_button(ui: &mut Ui, icon: Icon, size: f32, tooltip: &str) -> Response {
    let hit = size + 8.0;
    let enabled = ui.is_enabled();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(hit), sense);
    if ui.is_rect_visible(rect) {
        let style = ui.style().clone();
        let pal = theme::palette(ui);
        let (fill, stroke, tint) = if !enabled {
            (
                Color32::TRANSPARENT,
                Stroke::NONE,
                pal.muted.gamma_multiply(0.45),
            )
        } else if response.is_pointer_button_down_on() {
            (
                style.visuals.widgets.active.weak_bg_fill,
                style.visuals.widgets.active.bg_stroke,
                style.visuals.text_color(),
            )
        } else if response.hovered() {
            (
                style.visuals.widgets.hovered.weak_bg_fill,
                Stroke::NONE,
                style.visuals.text_color(),
            )
        } else {
            (Color32::TRANSPARENT, Stroke::NONE, pal.muted)
        };
        if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
            ui.painter()
                .rect(rect, egui::CornerRadius::same(4), fill, stroke, StrokeKind::Inside);
        }
        paint(ui, icon, rect.center(), size, tint);
    }
    response.on_hover_text(tooltip)
}

/// A filled status dot: green with a soft halo when running, a hollow gray ring when stopped.
pub fn status_dot(ui: &mut Ui, running: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let center = rect.center();
        let painter = ui.painter();
        let pal = theme::palette(ui);
        if running {
            painter.circle_filled(center, 6.0, pal.green.gamma_multiply(0.22));
            painter.circle_filled(center, 4.0, pal.green);
        } else {
            painter.circle_stroke(
                center,
                3.5,
                Stroke::new(1.5_f32, pal.muted.gamma_multiply(0.65)),
            );
        }
    }
    let l = i18n::locale(ui);
    response.on_hover_text(if running {
        l.pick("Running", "執行中")
    } else {
        l.pick("Stopped", "已停止")
    })
}

/// A filled dot of `color` with a soft halo, for state indicators (sidebar entries, the Docker
/// panel's status line).
pub fn dot(ui: &mut Ui, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.circle_filled(rect.center(), 6.0, color.gamma_multiply(0.22));
        painter.circle_filled(rect.center(), 4.0, color);
    }
    response
}

/// A row with an accent icon followed by bold `text`.
pub fn section_header(ui: &mut Ui, icon: Icon, text: &str) {
    let accent = theme::palette(ui).accent;
    ui.horizontal(|ui| {
        inline(ui, icon, 16.0, accent);
        ui.strong(text);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_non_blank(img: &ColorImage) -> bool {
        img.pixels.iter().any(|p| p.a() > 0)
    }

    #[test]
    fn every_icon_rasterizes_to_a_non_blank_image() {
        for &icon in Icon::ALL {
            let img = rasterize(icon, 24)
                .unwrap_or_else(|| panic!("SVG failed to rasterize for {icon:?}"));
            assert_eq!(img.size, [24, 24]);
            assert!(is_non_blank(&img), "SVG for {icon:?} produced a blank image");
        }
    }

    #[test]
    fn logo_rasterizes_to_a_non_blank_image() {
        let img = rasterize_svg(LOGO_SVG, 64).expect("logo rasterizes");
        assert_eq!(img.size, [64, 64]);
        assert!(is_non_blank(&img));
    }

    #[test]
    fn app_icon_data_is_rgba_at_requested_size() {
        let icon = app_icon_data(64);
        assert_eq!(icon.width, 64);
        assert_eq!(icon.height, 64);
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
    }

    #[test]
    fn widgets_paint_inside_a_frame_without_panicking() {
        let ctx = Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = icon_button(ui, Icon::Plus, "New VM", palette::ACCENT);
                let _ = small_icon_button(ui, Icon::Refresh, "Refresh USB", palette::MUTED);
                let _ = tab_button(ui, Icon::Info, "Overview", true);
                let _ = ghost_button(ui, Icon::Refresh, 16.0, "Refresh VMs");
                let _ = status_dot(ui, true);
                let _ = status_dot(ui, false);
                section_header(ui, Icon::Usb, "Host USB Devices");
                logo(ui, 28.0);
            });
        });
        assert!(logo_texture(&ctx, 28).is_some());
    }
}
