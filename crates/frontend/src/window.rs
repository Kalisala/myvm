//! Host `winit` window event loop wired to the dedicated `wgpu` render thread,
//! immediate input routing, and Windows keyboard grab.
//!
//! The window can be shown and hidden while the event loop keeps running.
//! [`DisplayController`] is the thread-safe handle for that. It can be created and
//! used before the loop exists, and it wakes the loop through the event loop proxy.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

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

/// Whether a window is open, as reported by [`DisplayController::state`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayState {
    /// No window is open. The VM keeps running.
    #[default]
    Hidden,
    /// A window with this inner size (logical pixels) is open or is requested.
    Visible { width: u32, height: u32 },
}

/// Receives the files dropped on the window (phase 4c). Each call runs on the event loop's thread, so it must return at
/// once: a copy belongs on another thread. Set it with [`DisplayController::set_file_drop`].
pub trait FileDrop: Send + Sync {
    /// One dropped file or folder. A drop of several items arrives as several calls.
    fn dropped(&self, path: PathBuf);
    /// Files are dragged over the window (`true`), or leave it again without a drop (`false`).
    fn hovered(&self, _on: bool) {}
}

/// What closing the window does.
pub enum CloseAction {
    /// Hide the window: its render thread stops and the VM keeps running. A later
    /// [`DisplayController::show`] opens a new window.
    Hide,
    /// Run the callback (plain `--gui` stops the VM here) and leave the event loop.
    Exit(Box<dyn FnOnce() + Send>),
}

#[derive(Debug)]
enum UserEvent {
    GrabReleased,
    /// The controller changed; the loop must compare its window with the request.
    Reconcile,
}

/// Thread-safe handle that shows, hides and quits the host window.
///
/// Every call takes effect in [`DisplayController::state`] at once, and it wakes the event loop
/// if one is running. Calls made before the loop starts are kept, and the loop opens the window
/// when it starts. Clones share the same state.
#[derive(Clone, Default)]
pub struct DisplayController {
    inner: Arc<ControllerInner>,
}

#[derive(Default)]
struct ControllerInner {
    model: Mutex<DisplayModel>,
    waker: Mutex<Option<Box<dyn LoopWaker>>>,
    drop_sink: Mutex<Option<Arc<dyn FileDrop>>>,
}

/// Wakes the event loop so that it re-checks the requested display state.
trait LoopWaker: Send {
    fn wake(&self);
}

/// Wakes the `winit` loop through its proxy.
struct ProxyWaker(EventLoopProxy<UserEvent>);

impl LoopWaker for ProxyWaker {
    fn wake(&self) {
        // The send fails only after the loop has exited, when there is nothing left to wake.
        let _ = self.0.send_event(UserEvent::Reconcile);
    }
}

impl DisplayController {
    /// A controller with no window requested.
    pub fn new() -> Self {
        Self::default()
    }

    /// Open a window of this inner size (logical pixels), or raise the open one.
    ///
    /// An open window keeps its size. To change the size, hide the window first.
    pub fn show(&self, width: u32, height: u32) {
        self.update(|model| model.show(width, height));
    }

    /// Close the window. The VM keeps running, and the window's render thread stops.
    pub fn hide(&self) {
        self.update(DisplayModel::hide);
    }

    /// Leave the event loop, whether or not a window is open. The VM thread calls this when it
    /// ends, so the process exits with the VM's exit code.
    pub fn quit(&self) {
        self.update(DisplayModel::quit);
    }

    /// Show `notice` after the key hint in the window title, or clear it with `None`. The title is set again at once.
    pub fn set_notice(&self, notice: Option<String>) {
        self.update(|model| model.notice = notice);
    }

    /// The notice the title shows now.
    pub fn notice(&self) -> Option<String> {
        self.inner.model.lock().unwrap().notice.clone()
    }

    /// Send the files dropped on the window to `sink`. Without a sink, drops are ignored.
    pub fn set_file_drop(&self, sink: Arc<dyn FileDrop>) {
        *self.inner.drop_sink.lock().unwrap() = Some(sink);
    }

    fn file_drop(&self) -> Option<Arc<dyn FileDrop>> {
        self.inner.drop_sink.lock().unwrap().clone()
    }

    /// The requested window state.
    pub fn state(&self) -> DisplayState {
        self.inner.model.lock().unwrap().state
    }

    fn update(&self, change: impl FnOnce(&mut DisplayModel)) {
        change(&mut self.inner.model.lock().unwrap());
        if let Some(waker) = self.inner.waker.lock().unwrap().as_ref() {
            waker.wake();
        }
    }

    /// Set the wake-up the loop uses. Called once, before the loop runs.
    fn attach_waker(&self, waker: Box<dyn LoopWaker>) {
        *self.inner.waker.lock().unwrap() = Some(waker);
    }

    /// What the loop must do, given the size the open window was created with (`None` when no
    /// window is open).
    fn plan(&self, open: Option<(u32, u32)>) -> LoopAction {
        self.inner.model.lock().unwrap().plan(open)
    }

    /// Record that the loop has no window because the user closed it, or because it could not
    /// be opened. The loop calls this after it has dropped the window, so it does not wake it.
    fn window_closed(&self) {
        self.inner.model.lock().unwrap().hide();
    }
}

/// The requested display state. It holds no winit types, so it can be tested without an event loop.
#[derive(Debug, Default)]
struct DisplayModel {
    state: DisplayState,
    /// A show was requested since the loop last opened or raised the window.
    raise: bool,
    quit_requested: bool,
    /// The line after the key hint in the title, when there is one.
    notice: Option<String>,
}

/// What the event loop must do to match the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoopAction {
    /// The window already matches the request.
    Idle,
    /// Open a window of this inner size.
    Create { width: u32, height: u32 },
    /// Drop the window and its render thread.
    Destroy,
    /// Bring the open window to the front.
    Raise,
    /// Leave the event loop.
    Exit,
}

impl DisplayModel {
    fn show(&mut self, width: u32, height: u32) {
        if self.state == DisplayState::Hidden {
            self.state = DisplayState::Visible { width, height };
        }
        self.raise = true;
    }

    fn hide(&mut self) {
        self.state = DisplayState::Hidden;
        self.raise = false;
    }

    fn quit(&mut self) {
        self.quit_requested = true;
    }

    fn plan(&mut self, open: Option<(u32, u32)>) -> LoopAction {
        if self.quit_requested {
            return LoopAction::Exit;
        }
        match (self.state, open) {
            (DisplayState::Visible { width, height }, None) => {
                self.raise = false;
                LoopAction::Create { width, height }
            }
            (DisplayState::Hidden, Some(_)) => LoopAction::Destroy,
            (DisplayState::Visible { width, height }, Some(size)) if size != (width, height) => {
                LoopAction::Destroy
            }
            (DisplayState::Visible { .. }, Some(_)) if self.raise => {
                self.raise = false;
                LoopAction::Raise
            }
            _ => LoopAction::Idle,
        }
    }
}

/// Open the host VM window and run the `winit` event loop on the calling thread
/// until the user closes the window.
///
/// The window opens at once, and closing it stops the VM through `on_close`. For a
/// window that can be shown and hidden, use [`run_window_with_controller`].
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
    let controller = DisplayController::new();
    controller.show(config.initial_width, config.initial_height);
    run_window_with_controller(
        config,
        controller,
        display,
        input,
        stats,
        CloseAction::Exit(on_close),
    )
}

/// Run the `winit` event loop on the calling thread until the controller quits, or until
/// the user closes the window with [`CloseAction::Exit`].
///
/// No window exists until the controller asks for one, so the process can run with the
/// display hidden. The window's inner size comes from [`DisplayController::show`]; the
/// `initial_width` and `initial_height` of `config` are not used here. Hiding destroys the
/// window and its render thread. Showing again creates a new window that uses the same
/// display, input and stats sources.
///
/// The loop must run on the main thread on Windows.
pub fn run_window_with_controller(
    config: WindowConfig,
    controller: DisplayController,
    display: Arc<dyn DisplaySource>,
    input: Arc<dyn InputSink>,
    stats: Arc<dyn StatsProvider>,
    close: CloseAction,
) -> Result<(), FrontendError> {
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|e| FrontendError::EventLoop(format!("EventLoop::build: {e}")))?;
    let proxy = event_loop.create_proxy();
    controller.attach_waker(Box::new(ProxyWaker(proxy.clone())));
    let (hide_on_close, on_close) = match close {
        CloseAction::Hide => (true, None),
        CloseAction::Exit(callback) => (false, Some(callback)),
    };
    let mut app = VmApp {
        config,
        display,
        input,
        stats,
        proxy,
        controller,
        hide_on_close,
        on_close,
        window: None,
        window_size: None,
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
    controller: DisplayController,
    /// Closing the window hides it instead of ending the loop.
    hide_on_close: bool,
    on_close: Option<Box<dyn FnOnce() + Send>>,
    window: Option<Arc<Window>>,
    /// Inner size the open window was created with, used to notice a changed request.
    window_size: Option<(u32, u32)>,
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
        let notice = self.controller.notice().map(|text| format!(" — {text}")).unwrap_or_default();
        win.set_title(&format!("{}{suffix}{notice}", self.config.title));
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

    /// Open a window of this inner size, with its render thread and keyboard grab.
    fn open_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        width: u32,
        height: u32,
    ) -> Result<(), FrontendError> {
        let mut attrs = Window::default_attributes()
            .with_title(&self.config.title)
            .with_inner_size(LogicalSize::new(f64::from(width), f64::from(height)));
        if let Some((rgba, icon_width, icon_height)) = &self.config.window_icon {
            match Icon::from_rgba(rgba.clone(), *icon_width, *icon_height) {
                Ok(icon) => attrs = attrs.with_window_icon(Some(icon)),
                Err(e) => log::warn!("ignoring invalid window icon: {e}"),
            }
        }

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .map_err(|e| FrontendError::WindowCreate(e.to_string()))?,
        );

        let size = window.inner_size();
        self.display
            .set_preferred_size(size.width.max(1), size.height.max(1));
        // A new render thread starts with no texture. An idle guest may not draw again,
        // so ask the display for the whole framebuffer before the first poll.
        self.display.request_full_refresh();

        let shared = RenderShared::new(
            size.width,
            size.height,
            self.config.show_hud,
            self.config.start_grabbed,
        );
        let render = RenderThread::spawn(
            Arc::clone(&window),
            Arc::clone(&shared),
            Arc::clone(&self.display),
            Arc::clone(&self.input),
            Arc::clone(&self.stats),
        )?;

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
        self.window_size = Some((width, height));
        self.render = Some(render);
        self.grab = Some(grab);
        self.update_title();
        Ok(())
    }

    /// Drop the window and everything bound to it. Keys and buttons the guest still sees
    /// as held are released first, since the window that held them is going away.
    fn close_window(&mut self) {
        self.release_all_keys();
        if self.buttons != MouseButtons::default() {
            self.buttons = MouseButtons::default();
            let (tx, ty) = self.last_tablet_pos;
            self.input.send_mouse_abs(tx, ty, self.buttons, 0);
            self.wake_renderer();
        }
        // The grab and the render thread refer to the window, so they go first.
        self.grab.take();
        self.render.take();
        self.window.take();
        self.window_size = None;
    }

    /// Bring the window in line with the controller: open, raise, close, or leave the loop.
    fn sync(&mut self, event_loop: &ActiveEventLoop) {
        loop {
            match self.controller.plan(self.window_size) {
                LoopAction::Idle => return,
                LoopAction::Exit => {
                    event_loop.exit();
                    return;
                }
                LoopAction::Raise => {
                    if let Some(window) = &self.window {
                        window.focus_window();
                    }
                }
                LoopAction::Destroy => self.close_window(),
                LoopAction::Create { width, height } => {
                    if let Err(e) = self.open_window(event_loop, width, height) {
                        if self.hide_on_close {
                            // The VM keeps running without a window. The next show retries.
                            log::error!("cannot open the display window: {e}");
                            self.controller.window_closed();
                        } else {
                            self.init_error = Some(e);
                            event_loop.exit();
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Release the window and run the close callback, if there is one.
    fn shutdown(&mut self) {
        self.close_window();
        if let Some(on_close) = self.on_close.take() {
            on_close();
        }
    }
}

impl ApplicationHandler<UserEvent> for VmApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.sync(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Reconcile => {
                self.sync(event_loop);
                // A notice may have changed, and the title shows it.
                self.update_title();
            }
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
                if self.hide_on_close {
                    self.close_window();
                    self.controller.window_closed();
                } else {
                    self.shutdown();
                    event_loop.exit();
                }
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
            WindowEvent::HoveredFile(_) => {
                if let Some(sink) = self.controller.file_drop() {
                    sink.hovered(true);
                }
            }
            WindowEvent::HoveredFileCancelled => {
                if let Some(sink) = self.controller.file_drop() {
                    sink.hovered(false);
                }
            }
            WindowEvent::DroppedFile(path) => {
                if let Some(sink) = self.controller.file_drop() {
                    sink.dropped(path);
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Stands in for the event loop proxy and counts the wake-ups.
    struct CountingWaker(Arc<AtomicUsize>);

    impl LoopWaker for CountingWaker {
        fn wake(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A controller whose loop is "running", with the number of wake-ups it has received.
    fn running_controller() -> (DisplayController, Arc<AtomicUsize>) {
        let controller = DisplayController::new();
        let wakes = Arc::new(AtomicUsize::new(0));
        controller.attach_waker(Box::new(CountingWaker(Arc::clone(&wakes))));
        (controller, wakes)
    }

    #[test]
    fn a_new_controller_is_hidden_and_plans_nothing() {
        let controller = DisplayController::new();
        assert_eq!(controller.state(), DisplayState::Hidden);
        assert_eq!(controller.plan(None), LoopAction::Idle);
    }

    #[test]
    fn a_show_before_the_loop_starts_opens_the_window_on_the_first_plan() {
        let controller = DisplayController::new();
        controller.show(1280, 800);
        assert_eq!(controller.state(), DisplayState::Visible { width: 1280, height: 800 });
        assert_eq!(
            controller.plan(None),
            LoopAction::Create { width: 1280, height: 800 },
            "a show made before the loop runs must not be lost"
        );
    }

    #[test]
    fn hide_destroys_the_open_window_and_then_the_loop_is_idle() {
        let controller = DisplayController::new();
        controller.show(1280, 800);
        assert_eq!(controller.plan(None), LoopAction::Create { width: 1280, height: 800 });

        controller.hide();
        assert_eq!(controller.state(), DisplayState::Hidden);
        assert_eq!(controller.plan(Some((1280, 800))), LoopAction::Destroy);
        assert_eq!(controller.plan(None), LoopAction::Idle);
    }

    #[test]
    fn showing_again_after_the_user_closed_the_window_creates_a_new_one() {
        let controller = DisplayController::new();
        controller.show(1280, 800);
        assert_eq!(controller.plan(None), LoopAction::Create { width: 1280, height: 800 });

        // The loop reports the user's close: the window is dropped and the state is hidden.
        controller.window_closed();
        assert_eq!(controller.state(), DisplayState::Hidden);
        assert_eq!(controller.plan(None), LoopAction::Idle);

        controller.show(1280, 800);
        assert_eq!(controller.plan(None), LoopAction::Create { width: 1280, height: 800 });
    }

    #[test]
    fn showing_while_open_raises_once_and_keeps_the_size() {
        let controller = DisplayController::new();
        controller.show(1280, 800);
        assert_eq!(controller.plan(None), LoopAction::Create { width: 1280, height: 800 });

        controller.show(1920, 1080);
        assert_eq!(
            controller.state(),
            DisplayState::Visible { width: 1280, height: 800 },
            "an open window keeps its size"
        );
        assert_eq!(controller.plan(Some((1280, 800))), LoopAction::Raise);
        assert_eq!(controller.plan(Some((1280, 800))), LoopAction::Idle);
    }

    #[test]
    fn hide_then_show_at_another_size_recreates_the_window() {
        let controller = DisplayController::new();
        controller.show(1280, 800);
        assert_eq!(controller.plan(None), LoopAction::Create { width: 1280, height: 800 });

        controller.hide();
        controller.show(800, 600);
        // The 1280x800 window is still open when the loop looks: it must not be reused.
        assert_eq!(controller.plan(Some((1280, 800))), LoopAction::Destroy);
        assert_eq!(controller.plan(None), LoopAction::Create { width: 800, height: 600 });
    }

    #[test]
    fn hide_then_show_at_the_same_size_before_the_loop_looks_keeps_the_window() {
        let controller = DisplayController::new();
        controller.show(1280, 800);
        assert_eq!(controller.plan(None), LoopAction::Create { width: 1280, height: 800 });

        controller.hide();
        controller.show(1280, 800);
        assert_eq!(controller.plan(Some((1280, 800))), LoopAction::Raise);
    }

    #[test]
    fn quit_exits_whether_or_not_a_window_is_open() {
        let controller = DisplayController::new();
        controller.quit();
        assert_eq!(controller.plan(None), LoopAction::Exit);
        assert_eq!(controller.plan(Some((1280, 800))), LoopAction::Exit);

        let shown = DisplayController::new();
        shown.show(1280, 800);
        shown.quit();
        assert_eq!(shown.plan(Some((1280, 800))), LoopAction::Exit);
    }

    #[test]
    fn calls_wake_the_loop_only_once_it_is_attached() {
        let controller = DisplayController::new();
        controller.show(1280, 800);
        controller.hide();
        controller.quit();

        let (attached, wakes) = running_controller();
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
        attached.show(1280, 800);
        attached.hide();
        attached.quit();
        assert_eq!(wakes.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn clones_share_the_same_state() {
        let controller = DisplayController::new();
        let other = controller.clone();
        other.show(640, 480);
        assert_eq!(controller.state(), DisplayState::Visible { width: 640, height: 480 });
    }

    #[test]
    fn a_notice_is_kept_until_it_is_cleared_and_drops_go_to_the_sink() {
        struct Sink(Mutex<Vec<PathBuf>>);
        impl FileDrop for Sink {
            fn dropped(&self, path: PathBuf) {
                self.0.lock().unwrap().push(path);
            }
        }
        let controller = DisplayController::new();
        assert_eq!(controller.notice(), None);
        controller.set_notice(Some("copying".to_owned()));
        assert_eq!(controller.notice().as_deref(), Some("copying"));
        controller.set_notice(None);
        assert_eq!(controller.notice(), None);

        assert!(controller.file_drop().is_none(), "with no sink, drops are ignored");
        let sink = Arc::new(Sink(Mutex::new(Vec::new())));
        controller.set_file_drop(sink.clone());
        controller.file_drop().unwrap().dropped(PathBuf::from("C:/x.txt"));
        assert_eq!(sink.0.lock().unwrap().as_slice(), [PathBuf::from("C:/x.txt")]);
    }

    #[test]
    fn the_controller_can_be_used_from_other_threads() {
        fn assert_send_sync_clone<T: Send + Sync + Clone>() {}
        assert_send_sync_clone::<DisplayController>();

        let controller = DisplayController::new();
        let worker = controller.clone();
        std::thread::spawn(move || worker.show(1024, 768)).join().unwrap();
        assert_eq!(controller.state(), DisplayState::Visible { width: 1024, height: 768 });
    }
}
