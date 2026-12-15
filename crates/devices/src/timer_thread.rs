//! Real-time [`TimerQueue`] served by one dedicated thread, and the host clock
//! that drives it.
//!
//! The thread sleeps until the earliest deadline and then runs every callback
//! that is due, outside the lock. Scheduling a deadline earlier than the current
//! earliest one wakes the thread so it can re-arm.
//!
//! * Windows: the sleep is a high-resolution waitable timer, waited on together
//!   with an auto-reset event that carries wakeups.
//! * Elsewhere: a condition variable with `wait_timeout`.

use std::io;
use std::panic::{self, AssertUnwindSafe};
#[cfg(not(windows))]
use std::sync::Condvar;
#[cfg(not(windows))]
use std::sync::PoisonError;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::time::{Clock, TimerId, TimerQueue};
use crate::timer_agenda::{Agenda, Callback, lock};

/// Guest clock backed by the host's monotonic clock, reading zero at creation.
pub struct HostClock {
    start: Instant,
}

impl HostClock {
    pub fn new() -> Self {
        Self { start: Instant::now() }
    }
}

impl Default for HostClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for HostClock {
    fn now(&self) -> Duration {
        self.start.elapsed()
    }
}

/// A [`TimerQueue`] served by one thread. Dropping it stops the thread; callbacks
/// still pending at that point are dropped without running.
pub struct TimerThread {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

struct Shared {
    state: Mutex<State>,
    #[cfg(not(windows))]
    wake: Condvar,
    #[cfg(windows)]
    wake: os::Event,
}

struct State {
    agenda: Agenda,
    shutdown: bool,
}

impl TimerThread {
    /// Start the timer thread. Deadlines are read against `clock`.
    pub fn new(clock: Arc<dyn Clock>) -> io::Result<Self> {
        #[cfg(windows)]
        let (wake, timer) = (os::Event::new()?, os::Timer::new()?);

        let shared = Arc::new(Shared {
            state: Mutex::new(State { agenda: Agenda::default(), shutdown: false }),
            #[cfg(not(windows))]
            wake: Condvar::new(),
            #[cfg(windows)]
            wake,
        });

        let worker = Arc::clone(&shared);
        let thread = thread::Builder::new().name("myvm-timers".into()).spawn(move || {
            #[cfg(windows)]
            run_windows(&worker, clock.as_ref(), &timer);
            #[cfg(not(windows))]
            run_condvar(&worker, clock.as_ref());
        })?;

        Ok(Self { shared, thread: Some(thread) })
    }

    fn notify(&self) {
        #[cfg(windows)]
        self.shared.wake.set();
        #[cfg(not(windows))]
        self.shared.wake.notify_one();
    }
}

impl TimerQueue for TimerThread {
    fn schedule(&self, deadline: Duration, callback: Box<dyn FnOnce() + Send>) -> TimerId {
        let mut state = lock(&self.shared.state);
        let earlier = state.agenda.next_deadline().is_none_or(|top| deadline < top);
        let id = state.agenda.insert(deadline, callback);
        drop(state);
        if earlier {
            self.notify();
        }
        id
    }

    fn cancel(&self, id: TimerId) {
        lock(&self.shared.state).agenda.cancel(id);
    }
}

impl Drop for TimerThread {
    fn drop(&mut self) {
        lock(&self.shared.state).shutdown = true;
        self.notify();
        if let Some(thread) = self.thread.take() {
            // A callback may hold the last handle to this queue; never join
            // the thread we are running on.
            if thread.thread().id() != thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

/// Run one callback. A panic is logged and contained so that one faulty device
/// does not stop every other timer.
fn fire(callback: Callback) {
    if panic::catch_unwind(AssertUnwindSafe(callback)).is_err() {
        log::error!("timer callback panicked");
    }
}

#[cfg(not(windows))]
fn run_condvar(shared: &Shared, clock: &dyn Clock) {
    let mut state = lock(&shared.state);
    loop {
        if state.shutdown {
            return;
        }
        let now = clock.now();
        let due = state.agenda.pop_due(now);
        if let Some((_, callback)) = due {
            drop(state);
            fire(callback);
            state = lock(&shared.state);
            continue;
        }
        let next = state.agenda.next_deadline();
        state = match next {
            // The earliest live deadline is in the future here, since
            // `pop_due` found nothing due.
            Some(deadline) => {
                let wait = deadline.saturating_sub(now);
                shared
                    .wake
                    .wait_timeout(state, wait)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
            None => shared.wake.wait(state).unwrap_or_else(PoisonError::into_inner),
        };
    }
}

#[cfg(windows)]
fn run_windows(shared: &Shared, clock: &dyn Clock, timer: &os::Timer) {
    // Deadline the timer is currently armed for; `None` when disarmed or
    // when the timer has just fired.
    let mut armed: Option<Duration> = None;
    loop {
        let mut state = lock(&shared.state);
        if state.shutdown {
            return;
        }
        let now = clock.now();
        let due = state.agenda.pop_due(now);
        if let Some((_, callback)) = due {
            drop(state);
            fire(callback);
            continue;
        }
        match state.agenda.next_deadline() {
            Some(deadline) if armed != Some(deadline) => {
                timer.arm(deadline.saturating_sub(clock.now()));
                armed = Some(deadline);
            }
            Some(_) => {}
            None => {
                if armed.take().is_some() {
                    timer.disarm();
                }
            }
        }
        drop(state);

        match os::wait(timer, &shared.wake) {
            os::Woke::Timer => armed = None,
            os::Woke::Event => {}
            os::Woke::Failed => {
                log::error!("timer thread wait failed; retrying");
                armed = None;
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

#[cfg(windows)]
mod os {
    use std::io;
    use std::time::Duration;

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CancelWaitableTimer, CreateEventW,
        CreateWaitableTimerExW, INFINITE, SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS,
        WaitForMultipleObjects,
    };
    use windows::core::PCWSTR;

    /// A kernel object handle, closed on drop.
    struct Handle(HANDLE);

    // SAFETY: kernel object handles may be used from any thread; the wrapper
    // only closes the handle, once, on drop.
    unsafe impl Send for Handle {}
    unsafe impl Sync for Handle {}

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: we own this handle and close it exactly once.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    /// Auto-reset event. A `set` while the thread is busy stays pending, so a
    /// wakeup is never lost.
    pub(super) struct Event(Handle);

    impl Event {
        pub(super) fn new() -> io::Result<Self> {
            // SAFETY: default security, unnamed, auto-reset, initially unsignalled.
            let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
                .map_err(io::Error::other)?;
            Ok(Self(Handle(handle)))
        }

        pub(super) fn set(&self) {
            // SAFETY: the handle is valid for the lifetime of `self`.
            let _ = unsafe { SetEvent(self.0.0) };
        }
    }

    /// One-shot waitable timer, high resolution where the OS supports it.
    pub(super) struct Timer(Handle);

    impl Timer {
        pub(super) fn new() -> io::Result<Self> {
            // SAFETY: as for `Event::new`. The high-resolution flag is only a
            // request, so fall back to a plain timer on older systems.
            let handle = unsafe {
                CreateWaitableTimerExW(
                    None,
                    PCWSTR::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS.0,
                )
            }
            .or_else(|_| unsafe {
                CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0)
            })
            .map_err(io::Error::other)?;
            Ok(Self(Handle(handle)))
        }

        /// Fire once, `after` from now. Rounded up to 100 ns units so it never
        /// fires early.
        pub(super) fn arm(&self, after: Duration) {
            let units = after.as_nanos().div_ceil(100).clamp(1, i64::MAX as u128) as i64;
            let due = -units; // negative means relative to now
            // SAFETY: `due` outlives the call; no completion routine is used.
            let _ = unsafe { SetWaitableTimer(self.0.0, &due, 0, None, None, false) };
        }

        pub(super) fn disarm(&self) {
            // SAFETY: the handle is valid for the lifetime of `self`.
            let _ = unsafe { CancelWaitableTimer(self.0.0) };
        }
    }

    pub(super) enum Woke {
        Timer,
        Event,
        Failed,
    }

    /// Wait until the timer fires or an event is set.
    pub(super) fn wait(timer: &Timer, wake: &Event) -> Woke {
        let handles = [timer.0.0, wake.0.0];
        // SAFETY: both handles are valid and live for the duration of the call.
        let result = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        match result.0 {
            0 => Woke::Timer,
            1 => Woke::Event,
            _ => Woke::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn host_clock_starts_at_zero_and_is_monotonic() {
        let clock = HostClock::new();
        let first = clock.now();
        assert!(first < Duration::from_secs(1));
        assert!(clock.now() >= first);
    }

    /// Real time: ordering, cancellation, and an earlier deadline waking a
    /// thread that is already sleeping towards a later one. Takes about 150 ms.
    #[test]
    fn fires_in_deadline_order_honours_cancel_and_earlier_wakeups() {
        let clock: Arc<dyn Clock> = Arc::new(HostClock::new());
        let queue = TimerThread::new(Arc::clone(&clock)).expect("start timer thread");
        let (tx, rx) = mpsc::channel::<&'static str>();
        let named = |name: &'static str| -> Box<dyn FnOnce() + Send> {
            let tx = tx.clone();
            Box::new(move || {
                let _ = tx.send(name);
            })
        };
        let at = |ms: u64| clock.now() + Duration::from_millis(ms);

        // The thread goes to sleep towards 150 ms first...
        queue.schedule(at(150), named("late"));
        // ...so these earlier deadlines must wake it.
        queue.schedule(at(40), named("c"));
        queue.schedule(at(10), named("early"));
        queue.schedule(at(20), named("b"));
        let cancelled = queue.schedule(at(30), named("cancelled"));
        queue.cancel(cancelled);

        let order: Vec<_> = (0..4)
            .map(|_| rx.recv_timeout(Duration::from_secs(2)).expect("callback fired"))
            .collect();
        assert_eq!(order, ["early", "b", "c", "late"]);
        assert!(rx.try_recv().is_err(), "cancelled callback must not run");

        drop(queue); // joins the thread
    }

    #[test]
    fn callbacks_may_schedule_more_callbacks() {
        let clock: Arc<dyn Clock> = Arc::new(HostClock::new());
        let queue = Arc::new(TimerThread::new(Arc::clone(&clock)).expect("start timer thread"));
        let (tx, rx) = mpsc::channel::<u8>();
        let inner_queue = Arc::clone(&queue);
        let inner_tx = tx.clone();
        queue.schedule(
            clock.now() + Duration::from_millis(5),
            Box::new(move || {
                let _ = tx.send(1);
                let _ = inner_queue.schedule(
                    Duration::ZERO,
                    Box::new(move || {
                        let _ = inner_tx.send(2);
                    }),
                );
            }),
        );
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(1));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Ok(2));
    }
}
