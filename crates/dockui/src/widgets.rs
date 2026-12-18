//! Small widgets and text helpers shared by the Docker panels: the status line and the cleaner for
//! terminal output that the setup log and the container logs both pass through.

use eframe::egui;

use crate::icons::{self, Icon};
use crate::theme;

/// A status line: a green tick for success, a red warning for a failure.
pub fn notice_line(ui: &mut egui::Ui, ok: bool, text: &str) {
    let pal = theme::palette(ui);
    let (icon, color) = if ok {
        (Icon::Check, pal.green)
    } else {
        (Icon::Warning, pal.red)
    };
    ui.horizontal_wrapped(|ui| {
        icons::inline(ui, icon, 16.0, color);
        ui.colored_label(color, text);
    });
}

/// Remove ANSI escape sequences and other control characters, keeping newlines and tabs.
pub fn strip_terminal_codes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    for d in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&d) {
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_codes_are_stripped_from_the_setup_log() {
        let raw = "\u{1b}[1m\u{1b}[32m*\u{1b}[m service docker added\u{1b}[K\r\n\u{1b}7 42%\u{1b}8 ok\tdone";
        assert_eq!(strip_terminal_codes(raw), "* service docker added\n 42% ok\tdone");
        assert_eq!(strip_terminal_codes("plain\nlines"), "plain\nlines");
    }
}
