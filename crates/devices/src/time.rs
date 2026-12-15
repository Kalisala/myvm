//! Guest time sources for timer devices (PIT, RTC, HPET, ACPI PM timer).
//!
//! Devices never read the host clock directly and never spawn their own
//! threads: they read a [`Clock`] and schedule callbacks on a [`TimerQueue`].
//! This keeps devices testable with a manual clock and keeps all timer work on
//! one high-resolution timer thread (PLAN.md §2).

use std::time::Duration;

/// Monotonic guest time, starting at 0 when the VM is created.
pub trait Clock: Send + Sync {
    fn now(&self) -> Duration;
}

/// Opaque handle for a scheduled callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TimerId(pub u64);

/// Runs callbacks at guest-time deadlines.
pub trait TimerQueue: Send + Sync {
    /// Run `callback` once, as soon as possible after guest time `deadline`
    /// (on the next timer-thread wakeup if it is already past). Callbacks run
    /// on the timer thread; they must be short and may schedule further
    /// callbacks.
    ///
    /// Contract (devices call this while holding their own lock):
    /// `schedule` never runs the callback inline on the caller's thread.
    fn schedule(&self, deadline: Duration, callback: Box<dyn FnOnce() + Send>) -> TimerId;

    /// Cancel a pending callback. Cancelling a fired or unknown id is a no-op.
    /// Never blocks waiting for a callback that is currently running (it may
    /// still run; callbacks must tolerate firing after cancellation, e.g. by
    /// checking a generation counter).
    fn cancel(&self, id: TimerId);
}
