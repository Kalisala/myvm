//! Host `winit` window event loop wired to the dedicated `wgpu` render thread,
//! immediate input routing, and Windows keyboard grab.

use std::collections::HashSet;
use std::sync::Arc;

use devices::input::{KeyCode, MouseButtons};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{
    DeviceEvent, DeviceId, ElementState, MouseButton, MouseScrollDelta, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode as WinitKey, PhysicalKey};
use winit::window::{Icon, Window, WindowId};

use crate::grab::KeyboardGrab;
use crate::keymap::from_winit;
use crate::renderer::{RenderShared, RenderThread};
use crate::viewport::window_to_tablet;
use crate::{DisplaySource, FrontendError, InputSink, StatsProvider};

/// Configuration for the host VM display window.
#[derive(Clone, Debug)]
pub struct WindowConfig {
    pub title: String,
    pub initial_width: u32,
    pub initial_height: u32,
    pub start_grabbed: bool,
    pub show_hud: bool,
    /// Optional window icon as `(unpremultiplied RGBA pixels, width, height)`.
    pub window_icon: Option<(Vec<u8>, u32, u32)>,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            title: "MyVM".to_string(),
            initial_width: 1280,
            initial_height: 800,
            start_grabbed: true,
            show_hud: false,
            window_icon: None,
        }
    }
}

#[derive(Debug)]
enum UserEvent {
    GrabReleased,
}

/// Open the host VM window and run the `winit` event loop on the calling thread
/// until the user closes the window.
///
/// The GPU presentation loop runs on a dedicated render thread; input events
/// are injected immediately into `input` without waiting for a frame tick.
pub fn run_window(
    config: WindowConfig,
    display: Arc<dyn DisplaySource>,
    input: Arc<dyn InputSink>,
    stats: Arc<dyn StatsProvider>,
    on_close: Box<dyn FnOnce() + Send>,
) -> Result<(), FrontendError> {
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|e| FrontendError::EventLoop(format!("EventLoop::build: {e}")))?;
    let proxy = event_loop.create_proxy();
    let mut app = VmApp {
        config,
        display,
        input,
        stats,
        proxy,
        on_close: Some(on_close),
        window: None,
        render: None,
        grab: None,
        buttons: MouseButtons::default(),
        pressed_keys: HashSet::new(),
        last_tablet_pos: (16_384, 16_384),
        init_error: None,
    };

    event_loop
        .run_app(&mut app)
        .map_err(|e| FrontendError::EventLoop(format!("EventLoop::run_app: {e}")))?;

    if let Some(err) = app.init_error.take() {
        return Err(err);
    }
    Ok(())
}

struct VmApp {
    config: WindowConfig,
    display: Arc<dyn DisplaySource>,
    input: Arc<dyn InputSink>,
    stats: Arc<dyn StatsProvider>,
    proxy: EventLoopProxy<UserEvent>,
    on_close: Option<Box<dyn FnOnce() + Send>>,
    window: Option<Arc<Window>>,
    render: Option<RenderThread>,
    grab: Option<KeyboardGrab>,
    buttons: MouseButtons,
    pressed_keys: HashSet<KeyCode>,
    last_tablet_pos: (u16, u16),
    init_error: Option<FrontendError>,
}

impl VmApp {
    fn update_title(&self) {
        let Some(win) = &self.window else {
            return;
        };
        let grabbed = self.grab.as_ref().is_some_and(KeyboardGrab::is_grabbed);
        let suffix = if grabbed {
            " [Keyboard Grabbed - Right-Ctrl to release | F12: HUD]"
        } else {
            " [Click to grab keyboard | F12: HUD]"
        };
        win.set_title(&format!("{}{}", self.config.title, suffix));
    }

    fn release_all_keys(&mut self) {
        for key in self.pressed_keys.drain() {
            self.input.send_key(key, false);
        }
    }

    fn wake_renderer(&self) {
        if let Some(r) = &self.render {
            r.shared().notify();
        }
    }

    fn shutdown(&mut self) {
        // Drop grab and render thread before invoking `on_close`.
        self.grab.take();
        self.render.take();
        self.window.take();
        if let Some(cb) = self.on_close.take() {
            cb();
        }
    }
}

impl ApplicationHandler<UserEvent> for VmApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let mut attrs = Window::default_attributes()
            .with_title(&self.config.title)
            .with_inner_size(LogicalSize::new(
                f64::from(self.config.initial_width),
                f64::from(self.config.initial_height),
            ));
        if let Some((rgba, width, height)) = &self.config.window_icon {
            match Icon::from_rgba(rgba.clone(), *width, *height) {
                Ok(icon) => attrs = attrs.with_window_icon(Some(icon)),
                Err(e) => log::warn!("ignoring invalid window icon: {e}"),
            }
        }

        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.init_error = Some(FrontendError::WindowCreate(e.to_string()));
                event_loop.exit();
                return;
            }
        };

        let size = window.inner_size();
        self.display
            .set_preferred_size(size.width.max(1), size.height.max(1));

        let shared = RenderShared::new(
            size.width,
            size.height,
            self.config.show_hud,
            self.config.start_grabbed,
        );
        let render = match RenderThread::spawn(
            Arc::clone(&window),
            Arc::clone(&shared),
            Arc::clone(&self.display),
            Arc::clone(&self.input),
            Arc::clone(&self.stats),
        ) {
            Ok(r) => r,
            Err(e) => {
                self.init_error = Some(e);
                event_loop.exit();
                return;
            }
        };

        let proxy_for_hook = self.proxy.clone();
        let shared_for_release = Arc::clone(&shared);
        let shared_for_input = Arc::clone(&shared);
        let grab = KeyboardGrab::new(
            self.config.start_grabbed,
            Arc::clone(&self.input),
            move || {
                shared_for_release.set_grabbed(false);
                // Post asynchronously so the WH_KEYBOARD_LL hook never blocks
                // on a synchronous cross-thread SetWindowTextW call.
                let _ = proxy_for_hook.send_event(UserEvent::GrabReleased);
            },
            move || {
                shared_for_input.notify();
            },
        );
        grab.set_focused(true);

        self.window = Some(window);
        self.render = Some(render);
        self.grab = Some(grab);
        self.update_title();
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::GrabReleased => {
                self.release_all_keys();
                self.update_title();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.shutdown();
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    if let Some(r) = &self.render {
                        r.shared().resize(size.width, size.height);
                    }
                    self.display.set_preferred_size(size.width, size.height);
                }
            }
            WindowEvent::Focused(focused) => {
                if !focused {
                    self.release_all_keys();
                }
                if let Some(g) = &self.grab {
                    g.set_focused(focused);
                    if focused {
                        // Automatically re-grab keyboard when switching back into the VM window
                        // so Win / Alt+Tab are never split between host and guest.
                        g.set_grabbed(true);
                        if let Some(r) = &self.render {
                            r.shared().set_grabbed(true);
                        }
                    }
                }
                self.update_title();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let pressed = event.state == ElementState::Pressed;
                let PhysicalKey::Code(winit_code) = event.physical_key else {
                    return;
                };

                // F12 toggles the live stats overlay.
                if winit_code == WinitKey::F12 {
                    if pressed && let Some(r) = &self.render {
                        r.shared().toggle_hud();
                    }
                    return;
                }

                // Right-Ctrl releases keyboard grab (fallback if LL hook wasn't active).
                if winit_code == WinitKey::ControlRight
                    && let Some(g) = &self.grab
                    && g.is_grabbed()
                {
                    if pressed {
                        g.set_grabbed(false);
                        if let Some(r) = &self.render {
                            r.shared().set_grabbed(false);
                        }
                        self.release_all_keys();
                        self.update_title();
                    }
                    return;
                }

                // When keyboard grab is released (after Right-Ctrl), do not also
                // forward the Windows/Super key to the guest while the host OS handles it.
                if matches!(winit_code, WinitKey::SuperLeft | WinitKey::SuperRight)
                    && self.grab.as_ref().is_some_and(|g| !g.is_grabbed())
                {
                    return;
                }

                if let Some(key) = from_winit(winit_code) {
                    if pressed {
                        self.pressed_keys.insert(key);
                    } else {
                        self.pressed_keys.remove(&key);
                    }
                    self.input.send_key(key, pressed);
                    self.wake_renderer();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let Some(win) = &self.window else {
                    return;
                };
                let size = win.inner_size();
                let (gw, gh) = self
                    .render
                    .as_ref()
                    .map(|r| r.shared().guest_size())
                    .unwrap_or((size.width, size.height));
                let (gw, gh) = if gw > 0 && gh > 0 {
                    (gw, gh)
                } else {
                    (size.width, size.height)
                };
                if let Some((tx, ty)) =
                    window_to_tablet(position.x, position.y, size.width, size.height, gw, gh)
                {
                    self.last_tablet_pos = (tx, ty);
                    self.input.send_mouse_abs(tx, ty, self.buttons, 0);
                    self.wake_renderer();
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == ElementState::Pressed;
                match button {
                    MouseButton::Left => {
                        self.buttons.left = pressed;
                        if pressed
                            && let Some(g) = &self.grab
                            && !g.is_grabbed()
                        {
                            g.set_grabbed(true);
                            if let Some(r) = &self.render {
                                r.shared().set_grabbed(true);
                            }
                            self.update_title();
                        }
                    }
                    MouseButton::Right => self.buttons.right = pressed,
                    MouseButton::Middle => self.buttons.middle = pressed,
                    _ => return,
                }
                let (tx, ty) = self.last_tablet_pos;
                self.input.send_mouse_abs(tx, ty, self.buttons, 0);
                self.input.send_mouse_rel(0, 0, 0, self.buttons);
                self.wake_renderer();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y.round().clamp(-127.0, 127.0) as i8,
                    MouseScrollDelta::PixelDelta(pos) => {
                        (pos.y / 30.0).round().clamp(-127.0, 127.0) as i8
                    }
                };
                if dy != 0 {
                    let (tx, ty) = self.last_tablet_pos;
                    self.input.send_mouse_abs(tx, ty, self.buttons, dy);
                    self.input.send_mouse_rel(0, 0, dy, self.buttons);
                    self.wake_renderer();
                }
            }
            _ => {}
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event
            && let Some(g) = &self.grab
            && g.is_focused()
            && g.is_grabbed()
        {
            let dx = dx.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            let dy = dy.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            if dx != 0 || dy != 0 {
                self.input.send_mouse_rel(dx, dy, 0, self.buttons);
                self.wake_renderer();
            }
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.shutdown();
    }
}
