//! `myvm-dock`: the Docker manager that runs on the Linux desktop inside the engine VM (doc section 3.9).
//!
//! It is a Wayland client (egui on glow) that talks to the engine on `127.0.0.1:<port>` and shares its
//! Docker UI with the Windows manager through `dockui`. Linux builds it inside Alpine
//! (`apps/myvm/assets/dock/Dockerfile.build`), and the `myvm/dock` image runs it.
//!
//! Environment:
//! - `MYVM_DOCKER_PORT`: the engine's API port on `127.0.0.1` (default 2375).
//! - `MYVM_LOCALE`: `en-US` or `zh-TW` (default en-US). A language saved in the settings wins over it.
//! - `MYVM_AGENT_PORT`: the desktop agent's port on `127.0.0.1` (default 0: the agent is off, and the Desktop popover
//!   is not shown). The dock reads the agent's token from the engine (see `desktop_read`).
//!
//! The dock's own settings (UI scale, theme, language) are in `/data/settings.json` (see `dockerkit::dock_settings`).

mod app;
mod desktop_read;
mod host;
mod logic;
mod sound;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use dockerkit::dock_settings::SETTINGS_PATH;
use dockui::host::HostActions;
use dockui::i18n;
use eframe::egui;

fn main() -> ExitCode {
    let port = env::var("MYVM_DOCKER_PORT").ok();
    let locale = env::var("MYVM_LOCALE").ok();
    let agent_port = env::var("MYVM_AGENT_PORT").ok();
    let config = match logic::parse_config(port.as_deref(), locale.as_deref(), agent_port.as_deref()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("myvm-dock: {error}");
            return ExitCode::from(2);
        }
    };
    host::set_engine_port(config.port);
    // The shared UI opens links and terminals through the host, so install ours before the first frame.
    // The dock runs on the desktop, so the desktop is already up and its window is the one it is in.
    dockui::host::install(HostActions {
        open_url: host::open_url,
        open_shell: host::open_shell,
        prepare_desktop: |_| Ok(()),
        show_desktop: || {},
        desktop_available: || true,
    });

    let cache_dir = logic::cache_dir(env::var("XDG_CACHE_HOME").ok().as_deref());
    let cache_file = dockerkit::hub::cache_file_in(&cache_dir);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            // The Wayland app id: the desktop's labwc window rule (apps/myvm/assets/desktop/dock-rule.sh) matches it
            // to place the window at the center of the screen.
            .with_app_id(logic::APP_ID)
            .with_title(logic::WINDOW_TITLE)
            .with_inner_size([1000.0, 700.0])
            .with_min_inner_size([640.0, 420.0])
            .with_icon(Arc::new(logic::window_icon())),
        ..Default::default()
    };
    let result = eframe::run_native(
        logic::WINDOW_TITLE,
        options,
        Box::new(move |cc| {
            i18n::install_cjk_fonts(&cc.egui_ctx);
            Ok(Box::new(app::DockApp::new(cc.egui_ctx.clone(), config, cache_file, PathBuf::from(SETTINGS_PATH))))
        }),
    );
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("myvm-dock: the window failed: {error}");
            ExitCode::FAILURE
        }
    }
}
