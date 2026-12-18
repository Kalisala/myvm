//! Bridges a running [`machine::pc::PcMachine`] (potentially across guest
//! resets) to the [`frontend`] traits (`DisplaySource`, `InputSink`, `StatsProvider`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use devices::input::{KeyCode, MouseButtons};
use devices::{BochsDisplay, DirtyUpdate, DisplayMode, I8042};
use frontend::{DisplaySource, FrameMode, FrameUpdate, InputSink, PixelFormat, StatsOverlayData, StatsProvider};
use machine::pc::{StopHandle, StopReason};
use machine::{ExitStats, REASON_NAMES, StatsSnapshot};
use usb::UsbTablet;

struct ActiveVm {
    display: Arc<BochsDisplay>,
    ps2: Arc<I8042>,
    tablet: Arc<UsbTablet>,
    stats: Arc<ExitStats>,
    vcpu_count: u32,
    stop: StopHandle,
}

/// Shared handle linking the background VM loop and the main-thread GUI window.
pub struct GuiBridge {
    active: RwLock<Option<ActiveVm>>,
    closed: AtomicBool,
    preferred_size: Mutex<(u16, u16)>,
    last_input: Mutex<Option<Instant>>,
    prev_stats: Mutex<Option<(usize, StatsSnapshot)>>,
}

impl GuiBridge {
    pub fn new(initial_w: u16, initial_h: u16) -> Arc<Self> {
        Arc::new(Self {
            active: RwLock::new(None),
            closed: AtomicBool::new(false),
            preferred_size: Mutex::new((initial_w, initial_h)),
            last_input: Mutex::new(None),
            prev_stats: Mutex::new(None),
        })
    }

    /// Attach a freshly constructed [`PcMachine`]'s display, input, stats, and
    /// stop handles. Returns `false` if the GUI window has already closed.
    pub fn attach(
        &self,
        display: Arc<BochsDisplay>,
        ps2: Arc<I8042>,
        tablet: Arc<UsbTablet>,
        stats: Arc<ExitStats>,
        vcpu_count: u32,
        stop: StopHandle,
    ) -> bool {
        if self.closed.load(Ordering::Acquire) {
            stop.request(StopReason::Requested);
            return false;
        }
        let (pw, ph) = *self.preferred_size.lock().unwrap();
        display.set_preferred_size(pw, ph);
        let mut guard = self.active.write().unwrap();
        *guard = Some(ActiveVm {
            display,
            ps2,
            tablet,
            stats,
            vcpu_count,
            stop,
        });
        drop(guard);
        *self.prev_stats.lock().unwrap() = None;
        true
    }

    /// Detach after a VM attempt ends (before a reset rebuild or exit).
    pub fn detach(&self) {
        *self.active.write().unwrap() = None;
    }

    /// Called by the window when the user closes it. Stops any running VM.
    pub fn request_close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(active) = self.active.read().unwrap().as_ref() {
            active.stop.request(StopReason::Requested);
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn mark_input(&self) {
        *self.last_input.lock().unwrap() = Some(Instant::now());
    }
}

fn to_frame_mode(mode: DisplayMode) -> FrameMode {
    FrameMode {
        width: mode.width,
        height: mode.height,
        stride_bytes: mode.stride_bytes,
        format: if mode.big_endian {
            PixelFormat::Rgbx8888
        } else {
            PixelFormat::Bgrx8888
        },
    }
}

impl DisplaySource for GuiBridge {
    fn poll_frame(&self, f: &mut dyn FnMut(FrameUpdate<'_>)) {
        let display = {
            let guard = self.active.read().unwrap();
            guard.as_ref().map(|a| Arc::clone(&a.display))
        };
        let Some(display) = display else {
            f(FrameUpdate::Disabled);
            return;
        };
        display.poll_frame(|update| match update {
            DirtyUpdate::Disabled => f(FrameUpdate::Disabled),
            DirtyUpdate::Unchanged => f(FrameUpdate::Unchanged),
            DirtyUpdate::Full { mode, pixels } => {
                if mode.bpp == 32 {
                    f(FrameUpdate::Full { mode: to_frame_mode(mode), pixels });
                } else {
                    f(FrameUpdate::Unchanged);
                }
            }
            DirtyUpdate::DirtyRows { mode, rows, pixels } => {
                if mode.bpp == 32 {
                    f(FrameUpdate::DirtyRows { mode: to_frame_mode(mode), rows, pixels });
                } else {
                    f(FrameUpdate::Unchanged);
                }
            }
        });
    }

    fn set_preferred_size(&self, width: u32, height: u32) {
        let w = width.clamp(320, 4096) as u16;
        let h = height.clamp(200, 4096) as u16;
        *self.preferred_size.lock().unwrap() = (w, h);
        if let Some(active) = self.active.read().unwrap().as_ref() {
            active.display.set_preferred_size(w, h);
        }
    }

    fn request_full_refresh(&self) {
        if let Some(active) = self.active.read().unwrap().as_ref() {
            active.display.request_full_refresh();
        }
    }
}

impl InputSink for GuiBridge {
    fn send_key(&self, key: KeyCode, pressed: bool) {
        let ps2 = {
            let guard = self.active.read().unwrap();
            guard.as_ref().map(|a| Arc::clone(&a.ps2))
        };
        if let Some(ps2) = ps2 {
            self.mark_input();
            ps2.inject_key(key, pressed);
        }
    }

    fn send_mouse_abs(&self, x: u16, y: u16, buttons: MouseButtons, wheel: i8) {
        let tablet = {
            let guard = self.active.read().unwrap();
            guard.as_ref().map(|a| Arc::clone(&a.tablet))
        };
        if let Some(tablet) = tablet {
            self.mark_input();
            tablet.inject_abs(x, y, buttons.to_hid_mask(), wheel);
        }
    }

    fn send_mouse_rel(&self, dx: i16, dy: i16, dz: i8, buttons: MouseButtons) {
        let handles = {
            let guard = self.active.read().unwrap();
            guard
                .as_ref()
                .map(|a| (Arc::clone(&a.ps2), Arc::clone(&a.tablet)))
        };
        if let Some((ps2, tablet)) = handles
            && !tablet.is_configured()
        {
            self.mark_input();
            ps2.inject_mouse_rel(dx, dy, dz, buttons);
        }
    }

    fn last_input_at(&self) -> Option<Instant> {
        *self.last_input.lock().unwrap()
    }
}

impl StatsProvider for GuiBridge {
    fn snapshot(&self) -> StatsOverlayData {
        let stats_info = {
            let guard = self.active.read().unwrap();
            guard.as_ref().map(|a| (Arc::clone(&a.stats), a.vcpu_count))
        };
        let Some((stats, vcpus)) = stats_info else {
            return StatsOverlayData::default();
        };

        let key = Arc::as_ptr(&stats) as usize;
        let now_snap = stats.snapshot();
        let mut prev_guard = self.prev_stats.lock().unwrap();
        let prev = match *prev_guard {
            Some((k, s)) if k == key => Some(s),
            _ => None,
        };
        *prev_guard = Some((key, now_snap));
        drop(prev_guard);

        let Some(prev) = prev else {
            return StatsOverlayData {
                total_exits_per_sec: now_snap.total_rate(),
                exits_per_sec: REASON_NAMES
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &name)| {
                        let r = if now_snap.elapsed.as_secs_f64() > 0.0 {
                            now_snap.exits[i] as f64 / now_snap.elapsed.as_secs_f64()
                        } else {
                            0.0
                        };
                        (r > 0.0).then_some((name, r))
                    })
                    .collect(),
                vcpu_run_pct: 0.0,
                handler_ms_per_sec: 0.0,
            };
        };

        let dt = now_snap.elapsed.saturating_sub(prev.elapsed).as_secs_f64();
        if dt <= 0.0 {
            return StatsOverlayData::default();
        }
        let d_total = now_snap.total_exits.saturating_sub(prev.total_exits);
        let d_run = now_snap.run_time.saturating_sub(prev.run_time).as_secs_f64();
        let d_handler = now_snap
            .handler_time
            .saturating_sub(prev.handler_time)
            .as_secs_f64();

        let exits_per_sec = REASON_NAMES
            .iter()
            .enumerate()
            .filter_map(|(i, &name)| {
                let d = now_snap.exits[i].saturating_sub(prev.exits[i]);
                (d > 0).then_some((name, d as f64 / dt))
            })
            .collect();

        StatsOverlayData {
            total_exits_per_sec: d_total as f64 / dt,
            exits_per_sec,
            vcpu_run_pct: ((d_run / (dt * f64::from(vcpus.max(1)))) * 100.0).clamp(0.0, 100.0),
            handler_ms_per_sec: (d_handler / dt) * 1_000.0,
        }
    }
}
