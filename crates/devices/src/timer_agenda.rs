//! Pending-callback bookkeeping shared by the real and the manual timer queue.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::time::TimerId;

pub(crate) type Callback = Box<dyn FnOnce() + Send>;

/// Lock that ignores poisoning: a panicking callback must not wedge the device
/// models that share the queue.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Deadline-ordered callbacks. Ties fire in scheduling order.
#[derive(Default)]
pub(crate) struct Agenda {
    /// Min-heap of `(deadline, id)`. An id missing from `callbacks` was
    /// cancelled; its entry is skipped when it reaches the top.
    heap: BinaryHeap<Reverse<(Duration, u64)>>,
    callbacks: HashMap<u64, Callback>,
    next_id: u64,
}

impl Agenda {
    pub(crate) fn insert(&mut self, deadline: Duration, callback: Callback) -> TimerId {
        let id = self.next_id;
        self.next_id += 1;
        self.heap.push(Reverse((deadline, id)));
        self.callbacks.insert(id, callback);
        TimerId(id)
    }

    pub(crate) fn cancel(&mut self, id: TimerId) {
        self.callbacks.remove(&id.0);
        // Cancelled entries stay in the heap until they reach the top. Rebuild
        // when they outnumber live ones so a cancel-heavy device cannot grow it.
        if self.heap.len() > 2 * self.callbacks.len() + 64 {
            let callbacks = &self.callbacks;
            self.heap.retain(|Reverse((_, id))| callbacks.contains_key(id));
        }
    }

    /// Deadline of the earliest live callback.
    pub(crate) fn next_deadline(&mut self) -> Option<Duration> {
        while let Some(&Reverse((deadline, id))) = self.heap.peek() {
            if self.callbacks.contains_key(&id) {
                return Some(deadline);
            }
            self.heap.pop();
        }
        None
    }

    /// Remove and return the earliest live callback whose deadline is at or
    /// before `now`.
    pub(crate) fn pop_due(&mut self, now: Duration) -> Option<(Duration, Callback)> {
        loop {
            let &Reverse((deadline, id)) = self.heap.peek()?;
            if deadline > now {
                return None;
            }
            self.heap.pop();
            if let Some(callback) = self.callbacks.remove(&id) {
                return Some((deadline, callback));
            }
        }
    }

    /// Number of live (scheduled, not cancelled, not yet popped) callbacks.
    pub(crate) fn len(&self) -> usize {
        self.callbacks.len()
    }
}
