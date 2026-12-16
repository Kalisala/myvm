//! Low-level keyboard grab for capturing host system keys (`Win`, `Alt+Tab`,
//! `Ctrl+Esc`, `Alt+Esc`) while the VM window is focused and grabbed.
//!
//! Pressing **Right-Ctrl** releases the grab immediately.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::InputSink;

#[cfg(windows)]
use std::sync::Mutex;

/// Shared grab/focus state accessible from both the window loop and the
/// platform keyboard hook.
pub struct KeyboardGrab {
    shared: Arc<GrabShared>,
    #[cfg(windows)]
    hook_thread: Option<WinHookThread>,
}

struct GrabShared {
    grabbed: AtomicBool,
    focused: AtomicBool,
    #[cfg(windows)]
    swallow_rctrl_up: AtomicBool,
    #[cfg(windows)]
    swallow_tab_up: AtomicBool,
    #[cfg(windows)]
    swallow_esc_up: AtomicBool,
    #[cfg(windows)]
    sink: Arc<dyn InputSink>,
    #[cfg(windows)]
    on_release: Box<dyn Fn() + Send + Sync>,
    #[cfg(windows)]
    on_input: Box<dyn Fn() + Send + Sync>,
}

impl GrabShared {
    #[cfg(windows)]
    fn sync_global_active(&self) {
        let active = self.grabbed.load(Ordering::Relaxed) && self.focused.load(Ordering::Relaxed);
        HOOK_ACTIVE.store(active, Ordering::Release);
    }
}

impl KeyboardGrab {
    /// Install a keyboard grab controller (and the Windows `WH_KEYBOARD_LL`
    /// hook on Windows hosts).
    pub fn new(
        start_grabbed: bool,
        sink: Arc<dyn InputSink>,
        on_release: impl Fn() + Send + Sync + 'static,
        on_input: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        #[cfg(not(windows))]
        let _ = (&sink, &on_release, &on_input);

        let shared = Arc::new(GrabShared {
            grabbed: AtomicBool::new(start_grabbed),
            focused: AtomicBool::new(false),
            #[cfg(windows)]
            swallow_rctrl_up: AtomicBool::new(false),
            #[cfg(windows)]
            swallow_tab_up: AtomicBool::new(false),
            #[cfg(windows)]
            swallow_esc_up: AtomicBool::new(false),
            #[cfg(windows)]
            sink,
            #[cfg(windows)]
            on_release: Box::new(on_release),
            #[cfg(windows)]
            on_input: Box::new(on_input),
        });

        #[cfg(windows)]
        let hook_thread = WinHookThread::spawn(Arc::clone(&shared));

        Self {
            shared,
            #[cfg(windows)]
            hook_thread,
        }
    }

    pub fn is_grabbed(&self) -> bool {
        self.shared.grabbed.load(Ordering::Acquire)
    }

    pub fn is_focused(&self) -> bool {
        self.shared.focused.load(Ordering::Acquire)
    }

    pub fn set_grabbed(&self, grabbed: bool) {
        self.shared.grabbed.store(grabbed, Ordering::Release);
        #[cfg(windows)]
        self.shared.sync_global_active();
    }

    pub fn set_focused(&self, focused: bool) {
        self.shared.focused.store(focused, Ordering::Release);
        #[cfg(windows)]
        self.shared.sync_global_active();
    }
}

impl Drop for KeyboardGrab {
    fn drop(&mut self) {
        self.shared.grabbed.store(false, Ordering::Release);
        self.shared.focused.store(false, Ordering::Release);
        #[cfg(windows)]
        {
            HOOK_ACTIVE.store(false, Ordering::Release);
            if let Some(t) = self.hook_thread.take() {
                t.stop();
            }
            if let Ok(mut slot) = HOOK_STATE.lock() {
                *slot = None;
            }
        }
    }
}

#[cfg(windows)]
static HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static HOOK_STATE: Mutex<Option<Arc<GrabShared>>> = Mutex::new(None);

#[cfg(windows)]
struct WinHookThread {
    thread_id: u32,
    join: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl WinHookThread {
    fn spawn(shared: Arc<GrabShared>) -> Option<Self> {
        use std::sync::mpsc;
        use windows::Win32::Foundation::HINSTANCE;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, MSG, SetWindowsHookExW, TranslateMessage,
            UnhookWindowsHookEx, WH_KEYBOARD_LL,
        };
        use windows::core::PCWSTR;

        if let Ok(mut slot) = HOOK_STATE.lock() {
            *slot = Some(shared);
        }

        let (tx, rx) = mpsc::channel::<Option<u32>>();
        let join = std::thread::Builder::new()
            .name("myvm-kbd-hook".into())
            .spawn(move || {
                // SAFETY: `GetCurrentThreadId` and `GetModuleHandleW(NULL)` have no preconditions.
                let tid = unsafe { GetCurrentThreadId() };
                let hmod: Option<HINSTANCE> =
                    unsafe { GetModuleHandleW(PCWSTR::null()) }.ok().map(HINSTANCE::from);
                // SAFETY: `ll_keyboard_proc` matches `HOOKPROC`, and the hook
                // is removed before this thread exits.
                let hook =
                    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0) };
                let Ok(hook) = hook else {
                    log::warn!("failed to install WH_KEYBOARD_LL hook: {:?}", hook.err());
                    let _ = tx.send(None);
                    return;
                };
                let _ = tx.send(Some(tid));

                let mut msg = MSG::default();
                // SAFETY: Standard Win32 message loop for a WH_KEYBOARD_LL thread.
                unsafe {
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = UnhookWindowsHookEx(hook);
                }
            })
            .ok()?;

        match rx.recv().ok().flatten() {
            Some(thread_id) => Some(Self {
                thread_id,
                join: Some(join),
            }),
            None => {
                let _ = join.join();
                None
            }
        }
    }

    fn stop(mut self) {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

        // SAFETY: Posting `WM_QUIT` to our own hook thread wakes `GetMessageW`
        // so it unhooks and exits cleanly.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn ll_keyboard_proc(
    code: i32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_RCONTROL, VK_RWIN, VK_TAB,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_EXTENDED, WM_KEYDOWN,
        WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    if code != HC_ACTION as i32 || !HOOK_ACTIVE.load(Ordering::Acquire) {
        // SAFETY: Pass through to the next hook in the chain.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let msg = wparam.0 as u32;
    let pressed = match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return unsafe { CallNextHookEx(None, code, wparam, lparam) },
    };

    // SAFETY: For `HC_ACTION`, `lparam` points to a valid `KBDLLHOOKSTRUCT`.
    let kbd = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    let vk = kbd.vkCode;
    let alt_down = (kbd.flags.0 & LLKHF_ALTDOWN.0) != 0;
    let extended = (kbd.flags.0 & LLKHF_EXTENDED.0) != 0;

    let shared = HOOK_STATE.lock().ok().and_then(|g| g.clone());
    let Some(shared) = shared else {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    };

    // Right-Ctrl releases grab immediately.
    if vk == u32::from(VK_RCONTROL.0) {
        if pressed {
            shared.grabbed.store(false, Ordering::Release);
            shared.swallow_rctrl_up.store(true, Ordering::Release);
            shared.sync_global_active();
            (shared.on_release)();
            return LRESULT(1);
        } else if shared.swallow_rctrl_up.swap(false, Ordering::AcqRel) {
            return LRESULT(1);
        }
    }

    let is_win = vk == u32::from(VK_LWIN.0) || vk == u32::from(VK_RWIN.0);
    let is_alt_tab = vk == u32::from(VK_TAB.0)
        && (alt_down || (!pressed && shared.swallow_tab_up.swap(false, Ordering::AcqRel)));
    let is_sys_esc = vk == u32::from(VK_ESCAPE.0)
        && (alt_down
            || unsafe { (GetAsyncKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0 }
            || (!pressed && shared.swallow_esc_up.swap(false, Ordering::AcqRel)));

    if (is_win || is_alt_tab || is_sys_esc)
        && shared.grabbed.load(Ordering::Acquire)
        && shared.focused.load(Ordering::Acquire)
        && let Some(key) = crate::keymap::from_windows_vk(vk, extended)
    {
        if pressed {
            if vk == u32::from(VK_TAB.0) {
                shared.swallow_tab_up.store(true, Ordering::Release);
            } else if vk == u32::from(VK_ESCAPE.0) {
                shared.swallow_esc_up.store(true, Ordering::Release);
            }
        }
        shared.sink.send_key(key, pressed);
        (shared.on_input)();
        return LRESULT(1);
    }

    // SAFETY: Pass unintercepted events through to the window's event loop.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::time::Instant;
    use devices::input::{KeyCode, MouseButtons};

    struct DummySink;
    impl InputSink for DummySink {
        fn send_key(&self, _key: KeyCode, _pressed: bool) {}
        fn send_mouse_abs(&self, _x: u16, _y: u16, _buttons: MouseButtons, _wheel: i8) {}
        fn send_mouse_rel(&self, _dx: i16, _dy: i16, _dz: i8, _buttons: MouseButtons) {}
        fn last_input_at(&self) -> Option<Instant> { None }
    }

    #[test]
    fn ll_keyboard_hook_installs_cleanly() {
        let grab = KeyboardGrab::new(true, Arc::new(DummySink), || {}, || {});
        assert!(grab.hook_thread.is_some(), "SetWindowsHookExW(WH_KEYBOARD_LL) failed!");
    }
}
