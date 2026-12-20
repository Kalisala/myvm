//! The egui Docker UI shared by the Windows manager (`apps/myvm`) and the Linux dock (`apps/myvm-dock`,
//! planned). One UI means a feature added once appears in both places.
//!
//! The portable Docker logic (the engine API, the app catalogue, the run and state rules) lives in
//! [`dockerkit`]. This crate holds the egui parts: the Docker panel's apps window ([`docker_apps_ui`]),
//! the theme, the icons and the en-US and zh-TW strings. Nothing here may depend on Windows. The two
//! platform actions the UI needs, opening a URL and opening a terminal, come from the host through
//! [`host`].

pub mod audio_popover;
pub mod container_editor;
pub mod desktop_popover;
pub mod cleanup_window;
pub mod commit_window;
pub mod compose_window;
pub mod docker_apps_ui;
pub mod dockerfile_window;
pub mod file_editor;
pub mod host;
pub mod i18n;
pub mod icons;
pub mod install_window;
pub mod settings_popover;
pub mod theme;
pub mod widgets;
