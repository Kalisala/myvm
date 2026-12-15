//! Deterministic [`Clock`] and [`TimerQueue`] for tests. Guest time moves only
//! when a test calls [`ManualTimers::advance`], which runs the due callbacks in
//! deadline order on the calling thread.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::time::{Clock, TimerId, TimerQueue};
use crate::timer_agenda::{Agenda, lock};

/// A clock that stands still until a [`ManualTimers`] advances it.
#[derive(Debug, Default)]
pub struct ManualClock {
    now: Mutex<Duration>,
}

impl ManualClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// Move to `t`, unless the clock is already at or past it.
    pub(crate) fn advance_to(&self, t: Duration) {
        let mut now = lock(&self.now);
        if t > *now {
            *now = t;
        }
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Duration {
        *lock(&self.now)
    }
}

/// A [`TimerQueue`] driven by a [`ManualClock`]. Nothing fires until
/// [`ManualTimers::advance`] is called.
pub struct ManualTimers {
    clock: Arc<ManualClock>,
    agenda: Mutex<Agenda>,
}

impl ManualTimers {
    pub fn new(clock: Arc<ManualClock>) -> Self {
        Self { clock, agenda: Mutex::new(Agenda::default()) }
    }

    /// Move the clock forward by `by`, running every callback that falls due,
    /// in deadline order (ties in scheduling order).
    ///
    /// While a callback runs, the clock reads that callback's deadline. Callbacks
    /// may schedule more; any that fall due before the new time run in this same
    /// call. Afterwards the clock reads the old time plus `by`.
    pub fn advance(&self, by: Duration) {
        let target = self.clock.now() + by;
        loop {
            let due = lock(&self.agenda).pop_due(target);
            let Some((deadline, callback)) = due else { break };
            self.clock.advance_to(deadline);
            callback();
        }
        self.clock.advance_to(target);
    }

    /// Callbacks scheduled and neither fired nor cancelled yet.
    pub fn pending(&self) -> usize {
        lock(&self.agenda).len()
    }
}

impl TimerQueue for ManualTimers {
    fn schedule(&self, deadline: Duration, callback: Box<dyn FnOnce() + Send>) -> TimerId {
        lock(&self.agenda).insert(deadline, callback)
    }

    fn cancel(&self, id: TimerId) {
        lock(&self.agenda).cancel(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn setup() -> (Arc<ManualClock>, Arc<ManualTimers>) {
        let clock = Arc::new(ManualClock::new());
        let timers = Arc::new(ManualTimers::new(Arc::clone(&clock)));
        (clock, timers)
    }

    #[test]
    fn fires_in_deadline_order_with_clock_at_each_deadline() {
        let (clock, timers) = setup();
        let log = Arc::new(Mutex::new(Vec::<(&'static str, Duration)>::new()));
        for (name, at) in [("30", 30), ("10a", 10), ("20", 20), ("10b", 10)] {
            let log = Arc::clone(&log);
            let clock = Arc::clone(&clock);
            timers.schedule(
                ms(at),
                Box::new(move || lock(&log).push((name, clock.now()))),
            );
        }

        timers.advance(ms(25));
        assert_eq!(
            *lock(&log),
            [("10a", ms(10)), ("10b", ms(10)), ("20", ms(20))],
            "ties fire in scheduling order"
        );
        assert_eq!(clock.now(), ms(25));
        assert_eq!(timers.pending(), 1);

        timers.advance(ms(10));
        assert_eq!(lock(&log).last(), Some(&("30", ms(30))));
        assert_eq!(clock.now(), ms(35));
        assert_eq!(timers.pending(), 0);
    }

    #[test]
    fn callbacks_may_schedule_more_and_due_ones_fire_in_the_same_advance() {
        let (_clock, timers) = setup();
        let log = Arc::new(Mutex::new(Vec::<u32>::new()));
        let inner = Arc::clone(&timers);
        let log_outer = Arc::clone(&log);
        timers.schedule(
            ms(10),
            Box::new(move || {
                lock(&log_outer).push(10);
                let log_inner = Arc::clone(&log_outer);
                inner.schedule(ms(15), Box::new(move || lock(&log_inner).push(15)));
                let log_later = Arc::clone(&log_outer);
                inner.schedule(ms(50), Box::new(move || lock(&log_later).push(50)));
            }),
        );

        timers.advance(ms(20));
        assert_eq!(*lock(&log), [10, 15]);
        assert_eq!(timers.pending(), 1);
    }

    #[test]
    fn cancelled_callbacks_never_run() {
        let (_clock, timers) = setup();
        let log = Arc::new(Mutex::new(0u32));
        let hit = Arc::clone(&log);
        let id = timers.schedule(ms(5), Box::new(move || *lock(&hit) += 1));
        timers.cancel(id);
        timers.cancel(id); // cancelling again is a no-op
        assert_eq!(timers.pending(), 0);

        timers.advance(ms(100));
        assert_eq!(*lock(&log), 0);
    }

    #[test]
    fn past_deadlines_fire_on_the_next_advance_without_moving_time_back() {
        let (clock, timers) = setup();
        timers.advance(ms(50));
        let log = Arc::new(Mutex::new(false));
        let hit = Arc::clone(&log);
        timers.schedule(ms(10), Box::new(move || *lock(&hit) = true));

        timers.advance(Duration::ZERO);
        assert!(*lock(&log));
        assert_eq!(clock.now(), ms(50));
    }
}
