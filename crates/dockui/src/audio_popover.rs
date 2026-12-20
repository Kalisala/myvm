//! The dock's sound button and its popover (doc section 5a): a mute switch and a volume slider for the desktop's
//! default output. The top bar shows it only when the desktop has sound. Like the settings popover, it only shows the
//! state and reports what the user picked. The dock runs the change in the desktop container (`dockerkit::audio`).

use dockerkit::audio::{AudioChange, MAX_VOLUME, SinkState};
use eframe::egui::{self, Id, RichText};

use crate::i18n::{self, DockLabel, Locale};
use crate::icons::{self, Icon};
use crate::theme;

/// The id of the popover, so the button and the tests use the same one.
pub fn popover_id() -> Id {
    Id::new("myvm_dock_audio_popover")
}

/// The sound button, and the popover it opens below itself. `state` is the last state read from the desktop (`None`
/// until the first read). `draft` is the volume the user is moving the slider to: it is kept until the caller clears it
/// when a new state arrives, so the slider does not jump back while the change runs. Returns the change the user made
/// this frame, if any.
pub fn show(ui: &mut egui::Ui, l: Locale, state: Option<SinkState>, draft: &mut Option<u8>) -> Option<AudioChange> {
    let pal = theme::palette(ui);
    let id = popover_id();
    let tint = match state {
        Some(SinkState { muted: true, .. }) => pal.muted,
        _ => pal.accent,
    };
    let button = icons::small_icon_button(ui, Icon::Audio, i18n::dock_label(l, DockLabel::Sound), tint);
    if button.clicked() {
        ui.memory_mut(|memory| memory.toggle_popup(id));
    }
    egui::popup_below_widget(ui, id, &button, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
        ui.set_min_width(220.0);
        let Some(state) = state else {
            ui.label(RichText::new(i18n::dock_label(l, DockLabel::SoundReading)).color(pal.secondary));
            return None;
        };
        let mut change = None;
        let mute_text = if state.muted { DockLabel::Unmute } else { DockLabel::Mute };
        if ui.button(i18n::dock_label(l, mute_text)).clicked() {
            change = Some(AudioChange::Mute(!state.muted));
        }
        ui.add_space(6.0);
        ui.label(RichText::new(i18n::dock_label(l, DockLabel::Volume)).strong());
        let mut value = draft.unwrap_or(state.volume);
        let slider = ui.add(egui::Slider::new(&mut value, 0..=MAX_VOLUME).suffix("%"));
        if slider.changed() {
            *draft = Some(value);
        }
        // A drag is one change, made when the drag ends. A click or a key press is a change at once.
        if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
            change = Some(AudioChange::Volume(value));
        }
        change
    })
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Context;

    /// Run one frame with the popover open, and report what it returned.
    fn render(l: Locale, state: Option<SinkState>, open: bool) -> Option<AudioChange> {
        let ctx = Context::default();
        theme::apply(&ctx, theme::Theme::Dark);
        i18n::set_locale(&ctx, l);
        if open {
            ctx.memory_mut(|memory| memory.open_popup(popover_id()));
        }
        let mut change = None;
        let mut draft = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                change = show(ui, l, state, &mut draft);
            });
        });
        change
    }

    #[test]
    fn the_button_draws_closed_and_open_in_both_languages_with_and_without_a_state() {
        let states = [None, Some(SinkState { muted: false, volume: 40 }), Some(SinkState { muted: true, volume: 0 })];
        for l in [Locale::EnUs, Locale::ZhTw] {
            for state in states {
                assert_eq!(render(l, state, false), None, "closed: nothing picked");
                assert_eq!(render(l, state, true), None, "open, but nothing clicked");
            }
        }
    }
}
