//! Settings the manager GUI keeps between runs, in `manager.toml`.
//!
//! The file sits in the MyVM home, next to the VM folder (`~/.myvm/manager.toml` by default). A
//! missing or unreadable file means the defaults, so the manager always opens.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::i18n::Locale;
use crate::theme::Theme;

const FILE_NAME: &str = "manager.toml";

/// What closing the Manager window does while the Docker engine is running (when `ask_on_close`
/// is turned off).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseAction {
    /// Hide the Manager window to the system tray and keep the Docker engine running.
    #[default]
    MinimizeToTray,
    /// Cleanly stop the Docker engine VM, then exit MyVM.
    StopAndQuit,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ManagerSettings {
    /// Start the Docker engine when the manager opens.
    pub start_docker_on_open: bool,
    /// Visual theme (`dark` or `light`).
    pub theme: Theme,
    /// UI language (`en-US` or `zh-TW`).
    pub locale: Locale,
    /// Prompt before closing the window while the Docker engine is running.
    #[serde(default = "default_true")]
    pub ask_on_close: bool,
    /// Action taken automatically when `ask_on_close` is `false`.
    pub close_action: CloseAction,
}

impl Default for ManagerSettings {
    fn default() -> Self {
        Self {
            start_docker_on_open: false,
            theme: Theme::default(),
            locale: Locale::default(),
            ask_on_close: true,
            close_action: CloseAction::default(),
        }
    }
}

/// Where `manager.toml` lives for a VM folder: its parent, which is the MyVM home for the default
/// `<home>/vms` layout.
pub fn settings_path(vms_dir: &Path) -> PathBuf {
    vms_dir.parent().unwrap_or(vms_dir).join(FILE_NAME)
}

impl ManagerSettings {
    /// Read the settings at `path`. A missing or unreadable file gives the defaults.
    pub fn load(path: &Path) -> Self {
        Self::try_load(path).unwrap_or_default()
    }

    /// Read the settings at `path`. A missing file is not an error (it gives the defaults).
    pub fn try_load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    }

    /// Write the settings to `path`, creating its folder if needed.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        }
        let text = toml::to_string_pretty(self).map_err(|e| format!("encode settings: {e}"))?;
        fs::write(path, text).map_err(|e| format!("write {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("myvm-manager-settings-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join(FILE_NAME)
    }

    #[test]
    fn settings_round_trip_through_manager_toml() {
        let path = temp_file("round-trip");
        let settings = ManagerSettings {
            start_docker_on_open: true,
            theme: Theme::Light,
            locale: Locale::ZhTw,
            ask_on_close: false,
            close_action: CloseAction::StopAndQuit,
        };
        settings.save(&path).unwrap();
        assert_eq!(ManagerSettings::try_load(&path).unwrap(), settings);
        assert_eq!(ManagerSettings::load(&path), settings);

        ManagerSettings::default().save(&path).unwrap();
        let loaded = ManagerSettings::load(&path);
        assert!(!loaded.start_docker_on_open);
        assert_eq!(loaded.theme, Theme::Dark);
        assert_eq!(loaded.locale, Locale::EnUs);
        assert!(loaded.ask_on_close);
        assert_eq!(loaded.close_action, CloseAction::MinimizeToTray);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn older_manager_toml_without_new_fields_loads_with_defaults() {
        let path = temp_file("legacy");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "start_docker_on_open = true\n").unwrap();
        let loaded = ManagerSettings::try_load(&path).unwrap();
        assert!(loaded.start_docker_on_open);
        assert_eq!(loaded.theme, Theme::Dark);
        assert_eq!(loaded.locale, Locale::EnUs);
        assert!(loaded.ask_on_close);
        assert_eq!(loaded.close_action, CloseAction::MinimizeToTray);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn missing_or_broken_files_give_the_defaults() {
        let path = temp_file("defaults");
        assert_eq!(ManagerSettings::try_load(&path), Ok(ManagerSettings::default()));
        assert_eq!(ManagerSettings::load(&path), ManagerSettings::default());

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "start_docker_on_open = [not valid").unwrap();
        assert!(ManagerSettings::try_load(&path).is_err());
        assert_eq!(ManagerSettings::load(&path), ManagerSettings::default());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn settings_live_next_to_the_vm_folder() {
        assert_eq!(
            settings_path(Path::new("C:/Users/me/.myvm/vms")),
            Path::new("C:/Users/me/.myvm").join(FILE_NAME)
        );
    }
}
