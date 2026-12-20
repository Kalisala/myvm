//! The dock's settings button and its popover (doc section 3.9): the UI scale, the theme, and a hint for F11. The
//! dock shows it in its top bar, beside the language button. The Windows manager does not use it.
//!
//! The popover only shows the settings and reports what the user picked. The dock applies the change and saves it
//! (`dockerkit::dock_settings`), so nothing here touches a file.

use dockerkit::dock_settings::{DockSettings, Theme, UI_SCALE_CHOICES};
use eframe::egui::{self, Id, RichText};

use crate::i18n::{self, DockLabel, Locale};
use crate::icons::{self, Icon};
use crate::theme;

/// One choice the user made in the popover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsChange {
    /// A UI scale from [`UI_SCALE_CHOICES`].
    Scale(u32),
    Theme(Theme),
}

/// Apply `change` to `settings`. Returns whether a value changed, so the caller saves only real changes.
pub fn apply_change(settings: &mut DockSettings, change: SettingsChange) -> bool {
    match change {
        SettingsChange::Scale(percent) if UI_SCALE_CHOICES.contains(&percent) && settings.ui_scale_percent != percent => {
            settings.ui_scale_percent = percent;
            true
        }
        SettingsChange::Theme(theme) if settings.theme != theme => {
            settings.theme = theme;
            true
        }
        _ => false,
    }
}

/// The id of the popover, so the button and the tests use the same one.
pub fn popover_id() -> Id {
    Id::new("myvm_dock_settings_popover")
}

/// The settings button, and the popover it opens below itself. Returns the choice the user made this frame, if any.
pub fn show(ui: &mut egui::Ui, l: Locale, settings: &DockSettings) -> Option<SettingsChange> {
    let pal = theme::palette(ui);
    let id = popover_id();
    let button = icons::small_icon_button(ui, Icon::Sliders, i18n::dock_label(l, DockLabel::Settings), pal.accent);
    if button.clicked() {
        ui.memory_mut(|memory| memory.toggle_popup(id));
    }
    egui::popup_below_widget(ui, id, &button, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
        ui.set_min_width(220.0);
        let mut change = None;
        ui.label(RichText::new(i18n::dock_label(l, DockLabel::Scale)).strong());
        ui.horizontal(|ui| {
            for percent in UI_SCALE_CHOICES {
                let selected = settings.ui_scale_percent == percent;
                if ui.selectable_label(selected, i18n::scale_choice_text(percent)).clicked() && !selected {
                    change = Some(SettingsChange::Scale(percent));
                }
            }
        });
        ui.add_space(6.0);
        ui.label(RichText::new(i18n::dock_label(l, DockLabel::Theme)).strong());
        ui.horizontal(|ui| {
            for (theme, text) in [
                (Theme::Dark, i18n::dock_label(l, DockLabel::ThemeDark)),
                (Theme::Light, i18n::dock_label(l, DockLabel::ThemeLight)),
            ] {
                let selected = settings.theme == theme;
                if ui.selectable_label(selected, text).clicked() && !selected {
                    change = Some(SettingsChange::Theme(theme));
                }
            }
        });
        ui.add_space(6.0);
        ui.label(RichText::new(i18n::dock_label(l, DockLabel::FullscreenHint)).small().color(pal.secondary));
        change
    })
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Context;

    #[test]
    fn a_scale_choice_changes_the_settings_once() {
        let mut settings = DockSettings::default();
        assert!(apply_change(&mut settings, SettingsChange::Scale(150)));
        assert_eq!(settings.ui_scale_percent, 150);
        assert!(!apply_change(&mut settings, SettingsChange::Scale(150)), "the same choice is no change");
    }

    #[test]
    fn a_scale_that_is_not_offered_is_refused() {
        let mut settings = DockSettings::default();
        assert!(!apply_change(&mut settings, SettingsChange::Scale(110)));
        assert_eq!(settings.ui_scale_percent, 100);
    }

    #[test]
    fn a_theme_choice_changes_the_settings_once() {
        let mut settings = DockSettings::default();
        assert!(apply_change(&mut settings, SettingsChange::Theme(Theme::Light)));
        assert_eq!(settings.theme, Theme::Light);
        assert!(!apply_change(&mut settings, SettingsChange::Theme(Theme::Light)));
    }

    /// Run one frame with the popover open and check it draws; the button is drawn in both themes and both languages.
    fn render(l: Locale, saved: Theme, open: bool) -> Option<SettingsChange> {
        let ctx = Context::default();
        theme::apply(&ctx, theme::Theme::from(saved));
        i18n::set_locale(&ctx, l);
        if open {
            ctx.memory_mut(|memory| memory.open_popup(popover_id()));
        }
        let settings = DockSettings { theme: saved, ..DockSettings::default() };
        let mut change = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                change = show(ui, l, &settings);
            });
        });
        change
    }

    #[test]
    fn the_settings_button_draws_in_both_languages_and_themes() {
        for l in [Locale::EnUs, Locale::ZhTw] {
            for theme in Theme::ALL {
                assert_eq!(render(l, theme, false), None, "closed: nothing picked");
            }
        }
    }

    #[test]
    fn the_open_popover_draws_in_both_languages_and_themes_without_a_choice() {
        for l in [Locale::EnUs, Locale::ZhTw] {
            for theme in Theme::ALL {
                assert_eq!(render(l, theme, true), None, "open, but nothing clicked");
            }
        }
    }
}
