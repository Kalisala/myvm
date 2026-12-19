//! A bounded log for the session states of the in-desktop manager (doc section 3.9, phase 2b slice C1): the
//! install and build logs. The newest [`LOG_CAP`] lines are kept; older ones are dropped, and the count of dropped
//! lines is kept so the UI can say so.

use std::collections::VecDeque;

/// Most lines a log keeps.
pub const LOG_CAP: usize = 5000;

/// The newest [`LOG_CAP`] entries, oldest first, and how many older ones were dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogBuffer<T> {
    lines: VecDeque<T>,
    dropped: usize,
}

impl<T> Default for LogBuffer<T> {
    fn default() -> Self {
        Self { lines: VecDeque::new(), dropped: 0 }
    }
}

impl<T> LogBuffer<T> {
    /// Add a line at the end. When the log is full, the oldest line goes and the dropped count grows.
    pub fn push(&mut self, line: T) {
        if self.lines.len() == LOG_CAP {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back(line);
    }

    /// The kept lines, oldest first.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> + ExactSizeIterator {
        self.lines.iter()
    }

    /// How many lines are kept.
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// How many lines were dropped to keep the log at its cap.
    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// Remove every line and reset the dropped count.
    pub fn clear(&mut self) {
        self.lines.clear();
        self.dropped = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_keeps_the_newest_lines_and_counts_the_dropped_ones() {
        let mut log = LogBuffer::default();
        for i in 0..LOG_CAP + 3 {
            log.push(i);
        }
        assert_eq!(log.len(), LOG_CAP);
        assert_eq!(log.dropped(), 3);
        assert_eq!(log.iter().next(), Some(&3), "the oldest kept line is the fourth one pushed");
        assert_eq!(log.iter().last(), Some(&(LOG_CAP + 2)));
    }

    #[test]
    fn clear_empties_the_log_and_resets_the_count() {
        let mut log = LogBuffer::default();
        log.push("a");
        assert!(!log.is_empty());
        log.clear();
        assert!(log.is_empty());
        assert_eq!(log.dropped(), 0);
    }
}
