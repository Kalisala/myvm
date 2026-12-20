//! The dock's Desktop popover (phase 4c, part 2): a button in the top bar that lists the windows open on the desktop
//! and shows a small, current picture of it.
//!
//! The popover only draws what `DesktopView` holds and reports whether it is open. The dock reads the desktop on a
//! worker thread and decides when (`dockerkit::desktop_view_state`). The picture is a PNG from the agent; it is decoded
//! here, once for each new picture, into an egui texture. The button is shown only when the agent is on (the dock
//! checks `agent_port` before it calls [`show`]).

use dockerkit::desktop_view_state::{DesktopView, THUMBNAIL_WIDTH};
use eframe::egui::{self, ColorImage, Id, RichText, TextureHandle, TextureOptions};

use crate::i18n::{self, DockLabel, Locale};
use crate::icons::{self, Icon};
use crate::theme;

/// The picture as an egui texture, with the version it was decoded from. The dock keeps one for the whole run.
#[derive(Default)]
pub struct Picture {
    texture: Option<TextureHandle>,
    /// The `thumbnail_version` of the picture in `texture`, or the one that failed to decode.
    version: Option<u64>,
    /// The last picture did not decode, so the popover says so.
    bad: bool,
}

/// The id of the popover, so the button and the tests use the same one.
pub fn popover_id() -> Id {
    Id::new("myvm_dock_desktop_popover")
}

/// Decode a PNG of 8-bit RGB or RGBA into an egui image. Other formats are refused: the agent's screenshots are RGB or
/// RGBA, and a refusal here only means the picture is not shown.
pub fn decode_png(bytes: &[u8]) -> Result<ColorImage, String> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().map_err(|e| e.to_string())?;
    let (color, depth) = reader.output_color_type();
    if depth != png::BitDepth::Eight {
        return Err(format!("the picture has {depth:?} samples, not 8 bits"));
    }
    let size = reader.output_buffer_size().ok_or("the picture is too large")?;
    let mut buffer = vec![0; size];
    let frame = reader.next_frame(&mut buffer).map_err(|e| e.to_string())?;
    let data = &buffer[..frame.buffer_size()];
    let rgba: Vec<u8> = match color {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => data.as_chunks::<3>().0.iter().flat_map(|px| [px[0], px[1], px[2], 255]).collect(),
        other => return Err(format!("the picture is {other:?}, not RGB or RGBA")),
    };
    let size = [frame.width as usize, frame.height as usize];
    if rgba.len() != size[0] * size[1] * 4 {
        return Err("the picture's size does not match its pixels".to_owned());
    }
    Ok(ColorImage::from_rgba_unmultiplied(size, &rgba))
}

/// Keep the texture in step with `view`: decode the picture again when the read brought a new one.
fn refresh_picture(ctx: &egui::Context, view: &DesktopView, picture: &mut Picture) {
    if picture.version == Some(view.thumbnail_version) || view.thumbnail_version == 0 {
        return;
    }
    picture.version = Some(view.thumbnail_version);
    let Some(png) = view.thumbnail.as_deref() else {
        picture.texture = None;
        picture.bad = false;
        return;
    };
    match decode_png(png) {
        Ok(image) => {
            picture.texture = Some(ctx.load_texture("myvm-desktop-picture", image, TextureOptions::LINEAR));
            picture.bad = false;
        }
        Err(_) => {
            picture.texture = None;
            picture.bad = true;
        }
    }
}

/// The button and its popover, which opens below it. Returns nothing: the dock reads `view.is_open()` for the reads.
pub fn show(ui: &mut egui::Ui, l: Locale, view: &mut DesktopView, picture: &mut Picture) {
    let pal = theme::palette(ui);
    let id = popover_id();
    let button = icons::small_icon_button(ui, Icon::Monitor, i18n::dock_label(l, DockLabel::DesktopButton), pal.accent);
    if button.clicked() {
        ui.memory_mut(|memory| memory.toggle_popup(id));
    }
    let open = ui.memory(|memory| memory.is_popup_open(id));
    view.set_open(open);
    if !open {
        return;
    }
    refresh_picture(ui.ctx(), view, picture);
    egui::popup_below_widget(ui, id, &button, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
        ui.set_min_width(340.0);
        ui.label(RichText::new(i18n::dock_label(l, DockLabel::DesktopWindows)).strong());
        if !view.loaded {
            ui.label(RichText::new(i18n::dock_label(l, DockLabel::DesktopLoading)).color(pal.secondary));
        } else if view.windows.is_empty() {
            // An error is shown below; without one, the list is empty because nothing is open.
            if view.error.is_none() {
                ui.label(RichText::new(i18n::dock_label(l, DockLabel::DesktopNoWindows)).color(pal.secondary));
            }
        } else {
            for window in &view.windows {
                ui.label(&window.title);
                ui.label(RichText::new(&window.app_id).small().color(pal.muted));
            }
        }
        if let Some(texture) = &picture.texture {
            ui.add_space(6.0);
            ui.label(RichText::new(i18n::dock_label(l, DockLabel::DesktopPicture)).strong());
            let size = texture.size_vec2();
            let scale = THUMBNAIL_WIDTH as f32 / size.x.max(1.0);
            ui.add(egui::Image::new(texture).fit_to_exact_size(size * scale));
        } else if picture.bad {
            ui.label(RichText::new(i18n::dock_label(l, DockLabel::DesktopPictureBad)).color(pal.amber));
        }
        if let Some(error) = view.error {
            ui.add_space(4.0);
            ui.label(RichText::new(i18n::desktop_error_text(l, error)).color(pal.amber));
        }
        ui.add_space(4.0);
        ui.label(RichText::new(i18n::dock_label(l, DockLabel::DesktopRefreshHint)).small().color(pal.secondary));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use dockerkit::desktop_view_state::{Reading, ViewError, WindowRow};
    use eframe::egui::Context;

    /// A PNG of `width` x `height` pixels, made with the same crate that decodes it.
    fn png_bytes(width: u32, height: u32, color: png::ColorType) -> Vec<u8> {
        let channels = match color {
            png::ColorType::Grayscale => 1,
            png::ColorType::Rgba => 4,
            _ => 3,
        };
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            let pixels: Vec<u8> = (0..(width * height) as usize * channels).map(|i| (i % 251) as u8).collect();
            writer.write_image_data(&pixels).unwrap();
        }
        out
    }

    #[test]
    fn an_rgb_and_an_rgba_picture_decode_to_the_same_size_with_opaque_or_stored_alpha() {
        let rgb = decode_png(&png_bytes(4, 3, png::ColorType::Rgb)).unwrap();
        assert_eq!(rgb.size, [4, 3]);
        assert!(rgb.pixels.iter().all(|px| px.a() == 255), "RGB has no alpha: it is opaque");
        let rgba = decode_png(&png_bytes(2, 2, png::ColorType::Rgba)).unwrap();
        assert_eq!(rgba.size, [2, 2]);
    }

    #[test]
    fn a_grey_picture_and_bad_bytes_are_refused_not_shown() {
        assert!(decode_png(&png_bytes(2, 2, png::ColorType::Grayscale)).is_err());
        assert!(decode_png(b"not a png").is_err());
    }

    /// Run one frame with the popover drawn, with the given view and open or closed.
    fn render(l: Locale, dark: bool, open: bool, view: &mut DesktopView, picture: &mut Picture) {
        let ctx = Context::default();
        theme::apply(&ctx, if dark { theme::Theme::Dark } else { theme::Theme::Light });
        i18n::set_locale(&ctx, l);
        if open {
            ctx.memory_mut(|memory| memory.open_popup(popover_id()));
        }
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show(ui, l, view, picture);
            });
        });
    }

    fn loaded_view() -> DesktopView {
        let mut view = DesktopView::new();
        view.finish_read(Reading {
            windows: Ok(vec![WindowRow { title: "Terminal".into(), app_id: "foot".into() }]),
            thumbnail: Ok(png_bytes(320, 200, png::ColorType::Rgb)),
        });
        view
    }

    #[test]
    fn the_button_and_the_popover_draw_in_both_languages_and_themes_in_every_state() {
        for l in [Locale::EnUs, Locale::ZhTw] {
            for dark in [true, false] {
                // Closed, before any read, with windows and a picture, with an error, and with an empty desktop.
                render(l, dark, false, &mut DesktopView::new(), &mut Picture::default());
                render(l, dark, true, &mut DesktopView::new(), &mut Picture::default());
                render(l, dark, true, &mut loaded_view(), &mut Picture::default());
                let mut failed = DesktopView::new();
                let down = Reading { windows: Err(ViewError::NotRunning), thumbnail: Err(ViewError::NotRunning) };
                failed.finish_read(down);
                render(l, dark, true, &mut failed, &mut Picture::default());
                let mut empty = DesktopView::new();
                empty.finish_read(Reading { windows: Ok(vec![]), thumbnail: Ok(vec![0x89]) });
                render(l, dark, true, &mut empty, &mut Picture::default());
            }
        }
    }

    #[test]
    fn a_new_picture_is_decoded_into_the_texture_and_a_bad_one_is_flagged() {
        let ctx = Context::default();
        let mut view = loaded_view();
        let mut picture = Picture::default();
        refresh_picture(&ctx, &view, &mut picture);
        assert!(picture.texture.is_some());
        assert!(!picture.bad);

        view.finish_read(Reading { windows: Ok(vec![]), thumbnail: Ok(b"garbage".to_vec()) });
        refresh_picture(&ctx, &view, &mut picture);
        assert!(picture.texture.is_none(), "a picture that does not decode is not shown");
        assert!(picture.bad, "and the popover says so");
    }

    #[test]
    fn the_popover_state_and_the_button_follow_the_open_flag() {
        let ctx = Context::default();
        let mut view = DesktopView::new();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                show(ui, Locale::EnUs, &mut view, &mut Picture::default());
            });
        });
        assert!(!view.is_open(), "closed until the button is clicked");
    }
}
