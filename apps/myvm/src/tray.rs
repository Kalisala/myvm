//! Windows notification-area (system tray) icon for the MyVM Manager.
//!
//! Runs a tiny hidden top-level Win32 message window on its own thread (`myvm-tray`) so tray
//! clicks, the right-click context menu, Explorer `TaskbarCreated` notifications, and single-
//! instance activation work reliably even when the main `eframe` window is hidden (`SW_HIDE`).

use crate::i18n::Locale;

/// Action requested by the user from the system tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// Restore and focus the Manager window.
    Show,
    /// Start the Docker engine.
    StartDocker,
    /// Stop the Docker engine.
    StopDocker,
    /// Cleanly stop the Docker engine, then quit MyVM.
    StopDockerAndQuit,
    /// Exit the Manager process immediately without stopping running VMs/Docker.
    QuitKeepDocker,
    /// Open the Docker engine's desktop window, starting the engine if needed.
    OpenDesktop,
}

/// Snapshot mirrored into the tray thread for tooltip and localized menu labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayStatus {
    pub locale: Locale,
    pub docker_running: bool,
    pub docker_can_start: bool,
    pub docker_busy: bool,
    pub status_text: String,
    /// The engine's desktop setting is on, so the tray offers "Open desktop".
    pub desktop_on: bool,
    /// "Open desktop" can run now. When false the entry is shown greyed out.
    pub desktop_can_open: bool,
}

impl TrayStatus {
    pub fn tooltip(&self) -> String {
        match self.locale {
            Locale::EnUs => format!("MyVM — Docker: {}", self.status_text),
            Locale::ZhTw => format!("MyVM — Docker：{}", self.status_text),
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::{self, JoinHandle};

    use eframe::egui;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
        DestroyWindow, DispatchMessageW, EnumThreadWindows, FindWindowW, GetCursorPos, GetMessageW, GetWindowLongPtrW,
        HICON, ICONINFO, IMAGE_ICON, IsWindow, IsWindowVisible, LR_DEFAULTCOLOR, LoadImageW, MF_GRAYED, MF_SEPARATOR,
        MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SW_HIDE, SW_RESTORE,
        SW_SHOW, SetForegroundWindow, SetMenuDefaultItem, SetWindowLongPtrW, ShowWindow, TPM_BOTTOMALIGN,
        TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE,
        WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
        WNDCLASSW, WS_OVERLAPPED,
    };
    use windows::core::{BOOL, PCWSTR, w};

    use super::{TrayEvent, TrayStatus};
    use crate::docker::desktop_ui_state::OpenLabel;
    use crate::i18n::{self, Locale};
    use crate::icons;

    const TRAY_ICON_ID: u32 = 1;
    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    const WM_APP_UPDATE_TIP: u32 = WM_APP + 2;
    const WM_APP_ACTIVATE: u32 = WM_APP + 3;

    const CMD_OPEN: u32 = 1001;
    const CMD_STATUS: u32 = 1002;
    const CMD_START_DOCKER: u32 = 1003;
    const CMD_STOP_DOCKER: u32 = 1004;
    const CMD_STOP_AND_QUIT: u32 = 1005;
    const CMD_QUIT_ONLY: u32 = 1006;
    const CMD_OPEN_DESKTOP: u32 = 1007;

    const HOST_CLASS_NAME: PCWSTR = w!("MyVM_TrayHost_Window");

    struct HostContext {
        tx: mpsc::Sender<TrayEvent>,
        egui_ctx: egui::Context,
        main_hwnd: Arc<AtomicIsize>,
        status: Arc<Mutex<TrayStatus>>,
        icon: HICON,
        taskbar_created_msg: u32,
    }

    pub struct TrayHandle {
        rx: mpsc::Receiver<TrayEvent>,
        host_hwnd: Arc<AtomicIsize>,
        main_hwnd: Arc<AtomicIsize>,
        status: Arc<Mutex<TrayStatus>>,
        thread: Option<JoinHandle<()>>,
    }

    impl TrayHandle {
        pub fn spawn(egui_ctx: egui::Context, initial: TrayStatus) -> Option<Self> {
            let (tx, rx) = mpsc::channel();
            let host_hwnd = Arc::new(AtomicIsize::new(0));
            let main_hwnd = Arc::new(AtomicIsize::new(0));
            let status = Arc::new(Mutex::new(initial));

            let host_bg = Arc::clone(&host_hwnd);
            let main_bg = Arc::clone(&main_hwnd);
            let status_bg = Arc::clone(&status);

            let (ready_tx, ready_rx) = mpsc::channel();
            let thread = thread::Builder::new()
                .name("myvm-tray".into())
                .spawn(move || {
                    run_tray_thread(tx, egui_ctx, host_bg, main_bg, status_bg, ready_tx);
                })
                .ok()?;

            if ready_rx.recv().ok() != Some(true) {
                let _ = thread.join();
                return None;
            }
            Some(Self { rx, host_hwnd, main_hwnd, status, thread: Some(thread) })
        }

        pub fn set_main_hwnd(&self, hwnd: isize) {
            if hwnd != 0 {
                self.main_hwnd.store(hwnd, Ordering::Release);
            }
        }

        pub fn has_main_hwnd(&self) -> bool {
            self.main_hwnd.load(Ordering::Acquire) != 0
        }

        pub fn hide_main_window(&self) {
            let raw = self.main_hwnd.load(Ordering::Acquire);
            if raw != 0 {
                unsafe {
                    let hwnd = HWND(raw as *mut _);
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
        }

        pub fn update_status(&self, next: TrayStatus) {
            let changed = {
                let mut guard = self.status.lock().unwrap();
                if *guard == next {
                    false
                } else {
                    *guard = next;
                    true
                }
            };
            if changed {
                let raw = self.host_hwnd.load(Ordering::Acquire);
                if raw != 0 {
                    unsafe {
                        let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_APP_UPDATE_TIP, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }

        pub fn poll_events(&self) -> Vec<TrayEvent> {
            let mut events = Vec::new();
            while let Ok(ev) = self.rx.try_recv() {
                events.push(ev);
            }
            events
        }
    }

    impl Drop for TrayHandle {
        fn drop(&mut self) {
            let raw = self.host_hwnd.swap(0, Ordering::AcqRel);
            if raw != 0 {
                unsafe {
                    let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            if let Some(h) = self.thread.take() {
                let _ = h.join();
            }
        }
    }

    /// If another MyVM Manager instance is already running (for example minimized to the tray),
    /// ask it to restore & focus its window and return `true`.
    pub fn try_activate_existing() -> bool {
        unsafe {
            let Ok(hwnd) = FindWindowW(HOST_CLASS_NAME, PCWSTR::null()) else {
                return false;
            };
            if hwnd.0.is_null() {
                return false;
            }
            let _ = PostMessageW(Some(hwnd), WM_APP_ACTIVATE, WPARAM(0), LPARAM(0));
            true
        }
    }

    /// Capture the visible top-level window belonging to the current (UI) thread.
    pub fn capture_current_thread_window() -> isize {
        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            unsafe {
                if IsWindowVisible(hwnd).as_bool() {
                    let slot = lparam.0 as *mut isize;
                    if !slot.is_null() {
                        *slot = hwnd.0 as isize;
                        return BOOL(0);
                    }
                }
            }
            BOOL(1)
        }

        let mut found: isize = 0;
        unsafe {
            let tid = GetCurrentThreadId();
            let _ = EnumThreadWindows(tid, Some(enum_proc), LPARAM((&raw mut found) as isize));
        }
        found
    }

    fn show_window_raw(raw: isize) {
        if raw == 0 {
            return;
        }
        unsafe {
            let hwnd = HWND(raw as *mut _);
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }

    fn post_close_raw(raw: isize) {
        if raw == 0 {
            return;
        }
        unsafe {
            let hwnd = HWND(raw as *mut _);
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn copy_tip(dest: &mut [u16; 128], text: &str) {
        dest.fill(0);
        for (slot, unit) in dest.iter_mut().take(127).zip(OsStr::new(text).encode_wide()) {
            *slot = unit;
        }
    }

    fn load_tray_icon(hinstance: HINSTANCE) -> Option<HICON> {
        unsafe {
            if let Ok(handle) = LoadImageW(Some(hinstance), PCWSTR(std::ptr::without_provenance::<u16>(1)), IMAGE_ICON, 32, 32, LR_DEFAULTCOLOR)
                && !handle.0.is_null()
            {
                return Some(HICON(handle.0));
            }
            create_icon_from_rgba()
        }
    }

    unsafe fn create_icon_from_rgba() -> Option<HICON> {
        let data = icons::app_icon_data(32);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: data.width as i32,
                biHeight: -(data.height as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let color_bmp = unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()? };
        if !bits.is_null() {
            let dst = unsafe { std::slice::from_raw_parts_mut(bits as *mut u8, data.rgba.len()) };
            for (src_px, dst_px) in data.rgba.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0.iter_mut()) {
                dst_px[0] = src_px[2]; // B
                dst_px[1] = src_px[1]; // G
                dst_px[2] = src_px[0]; // R
                dst_px[3] = src_px[3]; // A
            }
        }
        let mask_bmp = unsafe { CreateBitmap(data.width as i32, data.height as i32, 1, 1, None) };
        let info = ICONINFO { fIcon: BOOL(1), xHotspot: 0, yHotspot: 0, hbmMask: mask_bmp, hbmColor: color_bmp };
        let icon = unsafe { CreateIconIndirect(&info).ok() };
        unsafe {
            let _ = DeleteObject(color_bmp.into());
            let _ = DeleteObject(mask_bmp.into());
        }
        icon
    }

    fn make_nid(hwnd: HWND, icon: HICON, tip: &str) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: icon,
            ..Default::default()
        };
        copy_tip(&mut nid.szTip, tip);
        nid
    }

    fn run_tray_thread(
        tx: mpsc::Sender<TrayEvent>,
        egui_ctx: egui::Context,
        host_hwnd_slot: Arc<AtomicIsize>,
        main_hwnd: Arc<AtomicIsize>,
        status: Arc<Mutex<TrayStatus>>,
        ready_tx: mpsc::Sender<bool>,
    ) {
        unsafe {
            let Ok(hmodule) = GetModuleHandleW(None) else {
                let _ = ready_tx.send(false);
                return;
            };
            let hinstance = HINSTANCE(hmodule.0);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(tray_wnd_proc),
                hInstance: hinstance,
                lpszClassName: HOST_CLASS_NAME,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let Ok(hwnd) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                HOST_CLASS_NAME,
                w!("MyVM Tray"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance),
                None,
            ) else {
                let _ = ready_tx.send(false);
                return;
            };

            let Some(icon) = load_tray_icon(hinstance) else {
                let _ = DestroyWindow(hwnd);
                let _ = ready_tx.send(false);
                return;
            };

            let taskbar_created_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
            let initial_tip = status.lock().unwrap().tooltip();
            let nid = make_nid(hwnd, icon, &initial_tip);
            if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                let _ = DestroyIcon(icon);
                let _ = DestroyWindow(hwnd);
                let _ = ready_tx.send(false);
                return;
            }

            let ctx = Box::new(HostContext {
                tx,
                egui_ctx,
                main_hwnd,
                status,
                icon,
                taskbar_created_msg,
            });
            let ctx_ptr = Box::into_raw(ctx);
            SetWindowLongPtrW(hwnd, windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA, ctx_ptr as isize);

            host_hwnd_slot.store(hwnd.0 as isize, Ordering::Release);
            let _ = ready_tx.send(true);

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).into() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            host_hwnd_slot.store(0, Ordering::Release);
            let boxed = Box::from_raw(ctx_ptr);
            let _ = DestroyIcon(boxed.icon);
        }
    }

    unsafe fn show_context_menu(hwnd: HWND, ctx: &HostContext) {
        let st = ctx.status.lock().unwrap().clone();
        let l = st.locale;
        let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };

        let open_label = to_wide(l.pick("Open MyVM", "開啟 MyVM"));
        let status_label = to_wide(&match l {
            Locale::EnUs => format!("Docker: {}", st.status_text),
            Locale::ZhTw => format!("Docker：{}", st.status_text),
        });

        unsafe {
            let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN as usize, PCWSTR(open_label.as_ptr()));
            let _ = SetMenuDefaultItem(menu, CMD_OPEN, 0);
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, CMD_STATUS as usize, PCWSTR(status_label.as_ptr()));

            if st.docker_running && !st.docker_busy {
                let stop_label = to_wide(l.pick("Stop Docker", "停止 Docker"));
                let _ = AppendMenuW(menu, MF_STRING, CMD_STOP_DOCKER as usize, PCWSTR(stop_label.as_ptr()));
            } else if st.docker_can_start && !st.docker_running && !st.docker_busy {
                let start_label = to_wide(l.pick("Start Docker", "啟動 Docker"));
                let _ = AppendMenuW(menu, MF_STRING, CMD_START_DOCKER as usize, PCWSTR(start_label.as_ptr()));
            }

            if st.desktop_on {
                let desktop_label = to_wide(i18n::desktop_open_label(l, OpenLabel::Open));
                let flags = if st.desktop_can_open { MF_STRING } else { MF_STRING | MF_GRAYED };
                let _ = AppendMenuW(menu, flags, CMD_OPEN_DESKTOP as usize, PCWSTR(desktop_label.as_ptr()));
            }

            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

            if st.docker_running || st.docker_busy {
                let stop_quit = to_wide(l.pick("Stop Docker & Quit", "停止 Docker 並結束"));
                let _ = AppendMenuW(menu, MF_STRING, CMD_STOP_AND_QUIT as usize, PCWSTR(stop_quit.as_ptr()));
                let quit_only = to_wide(l.pick("Exit Manager (keep Docker running)", "關閉管理員（保留 Docker 執行）"));
                let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT_ONLY as usize, PCWSTR(quit_only.as_ptr()));
            } else {
                let quit_label = to_wide(l.pick("Quit MyVM", "結束 MyVM"));
                let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT_ONLY as usize, PCWSTR(quit_label.as_ptr()));
            }

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
                pt.x,
                pt.y,
                None,
                hwnd,
                None,
            );
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);

            let raw_main = ctx.main_hwnd.load(Ordering::Acquire);
            match cmd.0 as u32 {
                CMD_OPEN => {
                    show_window_raw(raw_main);
                    let _ = ctx.tx.send(TrayEvent::Show);
                    ctx.egui_ctx.request_repaint();
                }
                CMD_START_DOCKER => {
                    show_window_raw(raw_main);
                    let _ = ctx.tx.send(TrayEvent::StartDocker);
                    ctx.egui_ctx.request_repaint();
                }
                CMD_STOP_DOCKER => {
                    show_window_raw(raw_main);
                    let _ = ctx.tx.send(TrayEvent::StopDocker);
                    ctx.egui_ctx.request_repaint();
                }
                CMD_STOP_AND_QUIT => {
                    show_window_raw(raw_main);
                    let _ = ctx.tx.send(TrayEvent::StopDockerAndQuit);
                    ctx.egui_ctx.request_repaint();
                }
                CMD_OPEN_DESKTOP => {
                    show_window_raw(raw_main);
                    let _ = ctx.tx.send(TrayEvent::OpenDesktop);
                    ctx.egui_ctx.request_repaint();
                }
                CMD_QUIT_ONLY => {
                    let _ = ctx.tx.send(TrayEvent::QuitKeepDocker);
                    post_close_raw(raw_main);
                    ctx.egui_ctx.request_repaint();
                }
                _ => {}
            }
        }
    }

    unsafe extern "system" fn tray_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        unsafe {
            let ptr = GetWindowLongPtrW(hwnd, windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA) as *const HostContext;
            if !ptr.is_null() {
                let ctx = &*ptr;
                if msg == WM_TRAY_CALLBACK {
                    let event = (lparam.0 & 0xFFFF) as u32;
                    match event {
                        WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                            show_window_raw(ctx.main_hwnd.load(Ordering::Acquire));
                            let _ = ctx.tx.send(TrayEvent::Show);
                            ctx.egui_ctx.request_repaint();
                        }
                        WM_RBUTTONUP | WM_CONTEXTMENU => {
                            show_context_menu(hwnd, ctx);
                        }
                        _ => {}
                    }
                    return LRESULT(0);
                }
                if msg == WM_APP_UPDATE_TIP {
                    let tip = ctx.status.lock().unwrap().tooltip();
                    let nid = make_nid(hwnd, ctx.icon, &tip);
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                    return LRESULT(0);
                }
                if msg == WM_APP_ACTIVATE {
                    show_window_raw(ctx.main_hwnd.load(Ordering::Acquire));
                    let _ = ctx.tx.send(TrayEvent::Show);
                    ctx.egui_ctx.request_repaint();
                    return LRESULT(0);
                }
                if ctx.taskbar_created_msg != 0 && msg == ctx.taskbar_created_msg {
                    let tip = ctx.status.lock().unwrap().tooltip();
                    let nid = make_nid(hwnd, ctx.icon, &tip);
                    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
                    return LRESULT(0);
                }
            }

            match msg {
                WM_CLOSE => {
                    let nid = NOTIFYICONDATAW {
                        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                        hWnd: hwnd,
                        uID: TRAY_ICON_ID,
                        ..Default::default()
                    };
                    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                    let _ = DestroyWindow(hwnd);
                    LRESULT(0)
                }
                WM_DESTROY => {
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use eframe::egui;

    use super::{TrayEvent, TrayStatus};

    pub struct TrayHandle;

    impl TrayHandle {
        pub fn spawn(_egui_ctx: egui::Context, _initial: TrayStatus) -> Option<Self> {
            None
        }

        pub fn set_main_hwnd(&self, _hwnd: isize) {}
        pub fn has_main_hwnd(&self) -> bool {
            false
        }
        pub fn hide_main_window(&self) {}
        pub fn update_status(&self, _next: TrayStatus) {}
        pub fn poll_events(&self) -> Vec<TrayEvent> {
            Vec::new()
        }
    }

    pub fn try_activate_existing() -> bool {
        false
    }

    pub fn capture_current_thread_window() -> isize {
        0
    }
}

pub use imp::{TrayHandle, capture_current_thread_window, try_activate_existing};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltip_formats_for_both_locales() {
        let en = TrayStatus {
            locale: Locale::EnUs,
            docker_running: true,
            docker_can_start: false,
            docker_busy: false,
            status_text: "Running".into(),
            desktop_on: false,
            desktop_can_open: false,
        };
        assert_eq!(en.tooltip(), "MyVM — Docker: Running");

        let zh = TrayStatus {
            locale: Locale::ZhTw,
            docker_running: false,
            docker_can_start: true,
            docker_busy: false,
            status_text: "已停止".into(),
            desktop_on: false,
            desktop_can_open: false,
        };
        assert_eq!(zh.tooltip(), "MyVM — Docker：已停止");
    }

    #[cfg(windows)]
    #[test]
    fn windows_tray_icon_spawns_updates_and_cleans_up() {
        let ctx = eframe::egui::Context::default();
        let initial = TrayStatus {
            locale: Locale::EnUs,
            docker_running: false,
            docker_can_start: true,
            docker_busy: false,
            status_text: "Stopped".into(),
            desktop_on: false,
            desktop_can_open: false,
        };
        let tray = TrayHandle::spawn(ctx, initial).expect("tray icon spawns on Windows");
        tray.update_status(TrayStatus {
            locale: Locale::ZhTw,
            docker_running: true,
            docker_can_start: false,
            docker_busy: false,
            status_text: "執行中".into(),
            desktop_on: true,
            desktop_can_open: true,
        });
        assert!(tray.poll_events().is_empty());
        drop(tray);
    }
}
