//! Portable Docker Engine code for MyVM: the engine's HTTP API, the curated app catalogue and the
//! Docker Hub client. Nothing here touches Windows, so a Linux binary can reuse it.

pub mod agent;
pub mod api;
pub mod audio;
pub mod appimage;
pub mod clipboard_sync;
pub mod commit_flow;
pub mod commit_window_state;
pub mod common;
pub mod compose;
pub mod compose_window_state;
pub mod desktop_access;
pub mod desktop_status;
pub mod desktop_view_state;
pub mod desktop_ui_state;
pub mod display;
pub mod dock_settings;
pub mod dockerfile;
pub mod dockerfile_window_state;
pub mod drop_copy;
pub mod edit;
pub mod editor_state;
pub mod file_editor_state;
pub mod files;
pub mod hub;
pub mod image_cleanup;
pub mod log_buffer;
pub mod open_link;
pub mod pkgmgr;
pub mod publish;
pub mod recreate;
pub mod run;
pub mod shares;
pub mod state;
pub mod templates;
pub mod tar;
pub mod terminal;
pub mod ui_state;

/// Re-exported so the UI crate can build engine JSON in its tests without a dependency of its own.
#[doc(hidden)]
pub use serde_json;
