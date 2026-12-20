//! Windowed VM display, input routing, keyboard grab, and live stats overlay.

pub mod grab;
pub mod hud;
pub mod keymap;
pub mod renderer;
pub mod viewport;
pub mod window;

use std::ops::Range;
use std::time::Instant;

use devices::input::{KeyCode, MouseButtons};
use thiserror::Error;

pub use window::{
    CloseAction, DisplayController, DisplayState, FileDrop, WindowConfig, run_window,
    run_window_with_controller,
};

/// Inner size (logical pixels) of a display window when the caller does not pick one.
pub const DEFAULT_DISPLAY_SIZE: (u32, u32) = (1280, 800);

/// Errors produced by the windowed frontend.
#[derive(Debug, Error)]
pub enum FrontendError {
    #[error("event loop error: {0}")]
    EventLoop(String),
    #[error("failed to create host window: {0}")]
    WindowCreate(String),
    #[error("failed to initialize wgpu renderer: {0}")]
    GpuInit(String),
    #[error("failed to spawn render thread: {0}")]
    RenderThread(String),
}

/// Pixel format of a guest linear framebuffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    Bgrx8888,
    Rgbx8888,
}

/// Active guest scanout geometry and pixel layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameMode {
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub format: PixelFormat,
}

/// Framebuffer update handed to the GPU uploader with zero extra CPU copy.
pub enum FrameUpdate<'a> {
    Unchanged,
    Disabled,
    Full {
        mode: FrameMode,
        pixels: &'a [u8],
    },
    DirtyRows {
        mode: FrameMode,
        rows: &'a [Range<u32>],
        pixels: &'a [u8],
    },
}

/// Guest display surface polled by the render thread.
pub trait DisplaySource: Send + Sync {
    /// Inspect dirty pages and invoke `f` with a direct slice of guest VRAM
    /// if the display changed since the previous poll.
    fn poll_frame(&self, f: &mut dyn FnMut(FrameUpdate<'_>));

    /// Inform the display device of the host window's preferred resolution
    /// (e.g. for EDID updates).
    fn set_preferred_size(&self, width: u32, height: u32);

    /// Make the next poll report the whole framebuffer, even if the guest has not drawn
    /// since the last poll. A new window starts with no texture, and an idle guest would
    /// otherwise leave it blank.
    fn request_full_refresh(&self) {}
}

/// Routes host keyboard and pointer events into the guest.
pub trait InputSink: Send + Sync {
    fn send_key(&self, key: KeyCode, pressed: bool);
    fn send_mouse_abs(&self, x: u16, y: u16, buttons: MouseButtons, wheel: i8);
    fn send_mouse_rel(&self, dx: i16, dy: i16, dz: i8, buttons: MouseButtons);
    /// Timestamp of the most recent input event injected into the guest, used
    /// by the renderer to measure end-to-end input-to-photon latency.
    fn last_input_at(&self) -> Option<Instant>;
}

/// Snapshot of VM exit rates and CPU timing for the stats overlay.
#[derive(Clone, Debug, Default)]
pub struct StatsOverlayData {
    pub total_exits_per_sec: f64,
    pub exits_per_sec: Vec<(&'static str, f64)>,
    pub vcpu_run_pct: f64,
    pub handler_ms_per_sec: f64,
}

/// Polled by the HUD renderer to populate the stats overlay.
pub trait StatsProvider: Send + Sync {
    fn snapshot(&self) -> StatsOverlayData;
}
