//! The dock's own settings (doc section 3.9): the UI scale, the theme and the language. The dock keeps them in
//! `/data/settings.json` on its data volume (`myvm-dock-data`), so they survive a recreate of the dock.
//!
//! The parser is tolerant on purpose: an unknown key is ignored, a bad value takes its default, and text that is
//! not a JSON object gives the defaults. Nothing here is platform code. [`read_file`] and [`write_atomic`] are the
//! only file access, and they are the only places that can fail.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// Where the dock keeps its settings, inside the container.
pub const SETTINGS_PATH: &str = "/data/settings.json";
/// The UI scales the settings offer, in percent of the host's own scale.
pub const UI_SCALE_CHOICES: [u32; 4] = [100, 125, 150, 200];
/// The scale a new dock starts with.
pub const DEFAULT_UI_SCALE_PERCENT: u32 = 100;

/// The dock's colour theme. Dark is the default, as in the Windows manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Theme {
    #[default]
    Dark,
    Light,
}

impl Theme {
    /// Both themes, in the order the settings list them.
    pub const ALL: [Theme; 2] = [Theme::Dark, Theme::Light];

    /// The name the settings file uses.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    /// The theme with this name, or `None` for any other text.
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }
}

/// The dock's settings. [`Default`] is the state of a dock that has never been configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockSettings {
    /// One of [`UI_SCALE_CHOICES`].
    pub ui_scale_percent: u32,
    pub theme: Theme,
    /// A language tag such as `zh-TW`, or `None` to use the dock's start-up default.
    pub language: Option<String>,
}

impl Default for DockSettings {
    fn default() -> Self {
        Self { ui_scale_percent: DEFAULT_UI_SCALE_PERCENT, theme: Theme::Dark, language: None }
    }
}

impl DockSettings {
    /// Read the settings from JSON text. Never fails: see the module notes.
    pub fn load(text: &str) -> Self {
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) else {
            return Self::default();
        };
        Self {
            ui_scale_percent: map
                .get("ui_scale_percent")
                .and_then(Value::as_u64)
                .and_then(|percent| u32::try_from(percent).ok())
                .filter(|percent| UI_SCALE_CHOICES.contains(percent))
                .unwrap_or(DEFAULT_UI_SCALE_PERCENT),
            theme: map.get("theme").and_then(Value::as_str).and_then(Theme::from_key).unwrap_or_default(),
            language: map.get("language").and_then(Value::as_str).and_then(valid_language),
        }
    }

    /// The settings as JSON text, with a final newline. Loading the text gives the same settings back.
    pub fn to_text(&self) -> String {
        let value = json!({
            "ui_scale_percent": self.ui_scale_percent,
            "theme": self.theme.key(),
            "language": self.language,
        });
        let mut text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned());
        text.push('\n');
        text
    }
}

/// A language tag is short and made of letters, digits and hyphens. Anything else is dropped, so a hand-edited file
/// cannot put odd text into the UI's locale.
fn valid_language(tag: &str) -> Option<String> {
    let tag = tag.trim();
    let well_formed = !tag.is_empty()
        && tag.len() <= 16
        && tag.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    well_formed.then(|| tag.to_owned())
}

/// The physical-to-logical pixel ratio for a dock: the host's own ratio times the chosen scale. `native` is what the
/// host reports (1.0 when it reports nothing). The result is never below 0.5, so a bad host value cannot shrink the UI
/// to nothing.
pub fn pixels_per_point(native: f32, percent: u32) -> f32 {
    let native = if native.is_finite() && native > 0.0 { native } else { 1.0 };
    (native * percent as f32 / 100.0).max(0.5)
}

/// The file that is written beside `path` before it replaces `path`. It is in the same folder, so the rename does not
/// cross a file system.
pub fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|name| name.to_os_string()).unwrap_or_default();
    name.push(".tmp");
    path.with_file_name(name)
}

/// The text of the file at `path`, or `None` when there is no such file. Any other error is returned.
pub fn read_file(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Write `text` to `path` through a temporary file and a rename, so a crash leaves either the old file or the new one,
/// never a half-written one. The temporary file is removed when the write fails.
pub fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let temp = temp_path(path);
    let written = (|| -> io::Result<()> {
        let mut file = File::create(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_unconfigured_dock() {
        let settings = DockSettings::default();
        assert_eq!(settings.ui_scale_percent, 100);
        assert_eq!(settings.theme, Theme::Dark);
        assert_eq!(settings.language, None);
        assert_eq!(DockSettings::load(""), settings, "empty text is the default");
    }

    #[test]
    fn the_scale_choices_are_the_four_offered_percentages() {
        assert_eq!(UI_SCALE_CHOICES, [100, 125, 150, 200]);
        for percent in UI_SCALE_CHOICES {
            let text = format!(r#"{{"ui_scale_percent": {percent}}}"#);
            assert_eq!(DockSettings::load(&text).ui_scale_percent, percent);
        }
    }

    #[test]
    fn a_scale_that_is_not_offered_falls_back_to_the_default() {
        for text in [
            r#"{"ui_scale_percent": 110}"#,
            r#"{"ui_scale_percent": 0}"#,
            r#"{"ui_scale_percent": -125}"#,
            r#"{"ui_scale_percent": 125.0}"#,
            r#"{"ui_scale_percent": "150"}"#,
            r#"{"ui_scale_percent": null}"#,
            r#"{"ui_scale_percent": 4294967396}"#,
        ] {
            assert_eq!(DockSettings::load(text).ui_scale_percent, 100, "{text}");
        }
    }

    #[test]
    fn a_theme_is_dark_or_light_and_anything_else_is_dark() {
        assert_eq!(DockSettings::load(r#"{"theme": "light"}"#).theme, Theme::Light);
        assert_eq!(DockSettings::load(r#"{"theme": "dark"}"#).theme, Theme::Dark);
        assert_eq!(DockSettings::load(r#"{"theme": "Light"}"#).theme, Theme::Dark, "the names are lower case");
        assert_eq!(DockSettings::load(r#"{"theme": "neon"}"#).theme, Theme::Dark);
        assert_eq!(DockSettings::load(r#"{"theme": 1}"#).theme, Theme::Dark);
    }

    #[test]
    fn a_language_must_be_a_short_plain_tag() {
        assert_eq!(DockSettings::load(r#"{"language": "zh-TW"}"#).language.as_deref(), Some("zh-TW"));
        assert_eq!(DockSettings::load(r#"{"language": "  en-US "}"#).language.as_deref(), Some("en-US"));
        for bad in [r#""""#, r#""zh TW""#, r#""<script>""#, r#""zh-TW-with-a-very-long-tail""#, "5", "null"] {
            let text = format!(r#"{{"language": {bad}}}"#);
            assert_eq!(DockSettings::load(&text).language, None, "{text}");
        }
    }

    #[test]
    fn unknown_keys_are_ignored_and_a_broken_file_gives_the_defaults() {
        let text = r#"{"ui_scale_percent": 150, "theme": "light", "future": {"x": [1, 2]}}"#;
        let settings = DockSettings::load(text);
        assert_eq!((settings.ui_scale_percent, settings.theme), (150, Theme::Light));
        for broken in ["{", "not json", "[1, 2]", "42", "null", r#"{"ui_scale_percent": 150"#] {
            assert_eq!(DockSettings::load(broken), DockSettings::default(), "{broken}");
        }
    }

    #[test]
    fn to_text_reads_back_to_the_same_settings() {
        let settings = DockSettings { ui_scale_percent: 200, theme: Theme::Light, language: Some("zh-TW".to_owned()) };
        let text = settings.to_text();
        assert!(text.ends_with('\n'), "a file ends with a newline");
        assert_eq!(DockSettings::load(&text), settings);
        let none = DockSettings::default();
        assert_eq!(DockSettings::load(&none.to_text()), none, "an unset language round-trips as null");
    }

    #[test]
    fn the_pixel_ratio_is_the_host_ratio_times_the_scale() {
        assert_eq!(pixels_per_point(1.0, 100), 1.0);
        assert_eq!(pixels_per_point(1.0, 125), 1.25);
        assert_eq!(pixels_per_point(1.25, 200), 2.5);
        assert_eq!(pixels_per_point(2.0, 150), 3.0);
    }

    #[test]
    fn a_missing_or_bad_host_ratio_counts_as_one() {
        assert_eq!(pixels_per_point(0.0, 150), 1.5);
        assert_eq!(pixels_per_point(f32::NAN, 100), 1.0);
        assert_eq!(pixels_per_point(-2.0, 100), 1.0);
        assert!(pixels_per_point(0.1, 100) >= 0.5, "never below half a point");
    }

    #[test]
    fn the_temporary_file_sits_beside_the_settings_file() {
        assert_eq!(temp_path(Path::new("/data/settings.json")), Path::new("/data/settings.json.tmp"));
    }

    /// A folder under the system temporary folder, unique to this test run and this test.
    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("myvm-dock-settings-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create the scratch folder");
        dir
    }

    #[test]
    fn write_then_read_round_trips_and_leaves_no_temporary_file() {
        let dir = scratch("round-trip");
        let path = dir.join("settings.json");
        let settings = DockSettings { ui_scale_percent: 125, theme: Theme::Light, language: None };
        write_atomic(&path, &settings.to_text()).expect("write");
        let text = read_file(&path).expect("read").expect("the file exists");
        assert_eq!(DockSettings::load(&text), settings);
        assert!(!temp_path(&path).exists(), "the temporary file was renamed away");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_write_replaces_the_first() {
        let dir = scratch("replace");
        let path = dir.join("settings.json");
        write_atomic(&path, "first\n").expect("first write");
        write_atomic(&path, "second\n").expect("second write");
        assert_eq!(read_file(&path).expect("read").as_deref(), Some("second\n"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_file_reads_as_none_and_a_failed_write_is_an_error() {
        let dir = scratch("missing");
        assert_eq!(read_file(&dir.join("absent.json")).expect("not an error"), None);
        // A folder that does not exist cannot take the temporary file, so the write fails and nothing is left behind.
        let nowhere = dir.join("no-such-folder").join("settings.json");
        assert!(write_atomic(&nowhere, "{}").is_err());
        assert!(!temp_path(&nowhere).exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
