//! Clipboard sync between the Windows clipboard and the desktop's (doc section 3.8, phase 4b). This module is the
//! pure decision: it is told what each side holds now and says what to write where. The Windows reads and writes,
//! the agent calls and the polling live in the app (`apps/myvm/src/docker/clipboard.rs`).
//!
//! The rules:
//! - Text only. A reading that is absent, empty or over [`MAX_TEXT_BYTES`] is not text to sync, and it does not
//!   change anything. Clearing a clipboard is not synced, and copying an image does not wipe the text on the other
//!   side.
//! - The first reading of each side is its baseline: whatever each side held when sync started is not sent anywhere.
//!   Only a later change moves text.
//! - A change on one side is written to the other. When both sides changed since the last sync point, the change
//!   observed most recently wins.
//! - Loop prevention: a side that already holds the text the other side agrees on is not written again. A write
//!   the caller could not make is offered again on the next reading, so a failed write is retried without any
//!   extra state.
//! - Disabled means no action at all. Turning sync back on starts from a fresh baseline.
//!
//! Time is passed in as a [`Duration`] since any fixed point the caller chooses, so the tests use a fake clock.

use std::time::Duration;

/// The largest text that is synced, in bytes: the agent's own limit for `GET` and `POST /clipboard`.
pub const MAX_TEXT_BYTES: usize = 256 * 1024;

/// The flag file in the desktop container. While it exists, the agent refuses clipboard calls (403).
pub const CLIPBOARD_OFF_FLAG: &str = "/run/myvm/clipboard.off";

/// What the caller should do after a reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Nothing to write.
    Nothing,
    /// Write this text to the desktop's clipboard.
    PushToGuest(String),
    /// Write this text to the Windows clipboard.
    PullToHost(String),
}

/// One side's state: the last text it held, and when that text last changed after the baseline.
#[derive(Debug, Default, Clone)]
struct Side {
    /// Whether this side has had a reading since sync was last (re)started.
    seen: bool,
    /// The last text read from this side. `None` until it has had some text.
    last: Option<String>,
    /// When `last` last changed after the baseline. `None` while the side still holds its baseline.
    changed_at: Option<Duration>,
}

/// Which side a reading came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    Host,
    Guest,
}

/// The sync state machine. Feed it every successful reading with [`host_text`](Self::host_text) or
/// [`guest_text`](Self::guest_text) and apply the [`Action`] it returns.
#[derive(Debug, Clone)]
pub struct ClipboardSync {
    enabled: bool,
    host: Side,
    guest: Side,
    /// The text both sides held at the last sync point, if there was one.
    synced: Option<String>,
}

impl ClipboardSync {
    pub fn new(enabled: bool) -> Self {
        Self { enabled, host: Side::default(), guest: Side::default(), synced: None }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Turn sync on or off. A change starts from a fresh baseline; the same value changes nothing.
    pub fn set_enabled(&mut self, on: bool) {
        if on != self.enabled {
            *self = Self::new(on);
        }
    }

    /// The Windows clipboard's text now (`None` when it holds no text), read at `now`.
    pub fn host_text(&mut self, now: Duration, text: Option<&str>) -> Action {
        self.observe(Which::Host, now, text)
    }

    /// The desktop's clipboard text now (`None` when it holds no text), read at `now`.
    pub fn guest_text(&mut self, now: Duration, text: Option<&str>) -> Action {
        self.observe(Which::Guest, now, text)
    }

    fn observe(&mut self, which: Which, now: Duration, text: Option<&str>) -> Action {
        if !self.enabled {
            return Action::Nothing;
        }
        let text = usable(text);
        let side = match which {
            Which::Host => &mut self.host,
            Which::Guest => &mut self.guest,
        };
        if !side.seen {
            // The baseline: what the side holds when sync starts is recorded, not sent.
            side.seen = true;
            side.last = text.map(str::to_owned);
        } else if let Some(text) = text
            && side.last.as_deref() != Some(text)
        {
            side.last = Some(text.to_owned());
            side.changed_at = Some(now);
        }
        self.decide()
    }

    /// The one decision, made again after every reading. It is idempotent: a write not yet made is offered again.
    fn decide(&mut self) -> Action {
        if let (Some(host), Some(guest)) = (&self.host.last, &self.guest.last)
            && host == guest
        {
            self.synced = Some(host.clone());
            return Action::Nothing;
        }
        let host_moved = moved(&self.host, self.synced.as_deref());
        let guest_moved = moved(&self.guest, self.synced.as_deref());
        let (push, pull) = match (host_moved, guest_moved) {
            (false, false) => return Action::Nothing,
            (true, false) => (true, false),
            (false, true) => (false, true),
            // Both changed since the last sync point: the more recent change wins. A tie goes to the host.
            (true, true) => {
                let host_at = self.host.changed_at.unwrap_or_default();
                let guest_at = self.guest.changed_at.unwrap_or_default();
                (host_at >= guest_at, host_at < guest_at)
            }
        };
        if push && let Some(text) = &self.host.last {
            return Action::PushToGuest(text.clone());
        }
        if pull && let Some(text) = &self.guest.last {
            return Action::PullToHost(text.clone());
        }
        Action::Nothing
    }
}

/// Whether a side has changed since the last sync point: it changed after its baseline, and its text is not the
/// text both sides agreed on.
fn moved(side: &Side, synced: Option<&str>) -> bool {
    side.changed_at.is_some() && side.last.as_deref() != synced
}

/// The text to sync from a reading: non-empty, and within [`MAX_TEXT_BYTES`]. Anything else is no text.
pub fn usable(text: Option<&str>) -> Option<&str> {
    text.filter(|t| !t.is_empty() && t.len() <= MAX_TEXT_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// A state machine whose sides both have a baseline, with `text` on both.
    fn paired(text: &str) -> ClipboardSync {
        let mut sync = ClipboardSync::new(true);
        assert_eq!(sync.host_text(at(0), Some(text)), Action::Nothing);
        assert_eq!(sync.guest_text(at(0), Some(text)), Action::Nothing);
        sync
    }

    #[test]
    fn the_baseline_is_not_sent_even_when_the_sides_differ() {
        let mut sync = ClipboardSync::new(true);
        assert_eq!(sync.host_text(at(0), Some("windows")), Action::Nothing);
        assert_eq!(sync.guest_text(at(0), Some("guest")), Action::Nothing);
        assert_eq!(sync.host_text(at(1000), Some("windows")), Action::Nothing, "still the baseline");
        assert_eq!(sync.guest_text(at(1000), Some("guest")), Action::Nothing, "still the baseline");
    }

    #[test]
    fn a_host_copy_is_pushed_to_the_guest() {
        let mut sync = paired("a");
        assert_eq!(sync.host_text(at(1000), Some("b")), Action::PushToGuest("b".into()));
    }

    #[test]
    fn a_guest_copy_is_pulled_to_the_host() {
        let mut sync = paired("a");
        assert_eq!(sync.guest_text(at(1000), Some("c")), Action::PullToHost("c".into()));
    }

    #[test]
    fn a_write_is_not_echoed_back() {
        let mut sync = paired("a");
        assert_eq!(sync.host_text(at(1000), Some("b")), Action::PushToGuest("b".into()));
        // The guest now reads what we wrote: the sides agree, so nothing goes back to the host.
        assert_eq!(sync.guest_text(at(1250), Some("b")), Action::Nothing);
        // And the host reading the same text again is not a change.
        assert_eq!(sync.host_text(at(1500), Some("b")), Action::Nothing);
        assert_eq!(sync.guest_text(at(2000), Some("b")), Action::Nothing);
    }

    #[test]
    fn a_pull_is_not_echoed_back() {
        let mut sync = paired("a");
        assert_eq!(sync.guest_text(at(1000), Some("g")), Action::PullToHost("g".into()));
        assert_eq!(sync.host_text(at(1250), Some("g")), Action::Nothing);
        assert_eq!(sync.guest_text(at(2000), Some("g")), Action::Nothing);
    }

    #[test]
    fn an_unchanged_side_is_not_resent() {
        let mut sync = paired("a");
        assert_eq!(sync.host_text(at(1000), Some("b")), Action::PushToGuest("b".into()));
        assert_eq!(sync.guest_text(at(1250), Some("b")), Action::Nothing);
        // The same host reading again, with the guest still agreeing, sends nothing.
        for step in 0..20 {
            assert_eq!(sync.host_text(at(1500 + step * 250), Some("b")), Action::Nothing);
        }
    }

    #[test]
    fn a_write_that_did_not_land_is_offered_again() {
        // The caller could not reach the agent, so the guest never received "b".
        let mut sync = paired("a");
        assert_eq!(sync.host_text(at(1000), Some("b")), Action::PushToGuest("b".into()));
        assert_eq!(sync.host_text(at(1250), Some("b")), Action::PushToGuest("b".into()));
        // The guest still reads "a" (it did not change), so the push is still due, and it is not a guest copy.
        assert_eq!(sync.guest_text(at(1500), Some("a")), Action::PushToGuest("b".into()));
        // Once the guest takes the text, the sides agree.
        assert_eq!(sync.guest_text(at(1750), Some("b")), Action::Nothing);
    }

    #[test]
    fn a_pull_that_did_not_land_is_offered_again() {
        let mut sync = paired("a");
        assert_eq!(sync.guest_text(at(1000), Some("g")), Action::PullToHost("g".into()));
        assert_eq!(sync.host_text(at(1250), Some("a")), Action::PullToHost("g".into()));
        assert_eq!(sync.host_text(at(1500), Some("g")), Action::Nothing);
    }

    #[test]
    fn the_more_recent_change_wins_when_both_sides_changed() {
        let mut sync = paired("a");
        // The host copied first (seen at 1000 ms), then the guest (seen at 2000 ms). The guest wins.
        assert_eq!(sync.host_text(at(1000), Some("h")), Action::PushToGuest("h".into()));
        // The push did not land in this test: the guest reads its own new copy instead.
        assert_eq!(sync.guest_text(at(2000), Some("g")), Action::PullToHost("g".into()));
    }

    #[test]
    fn the_host_wins_when_it_changed_last() {
        let mut sync = paired("a");
        assert_eq!(sync.guest_text(at(1000), Some("g")), Action::PullToHost("g".into()));
        // The pull did not land: the host copies something newer before it is retried.
        assert_eq!(sync.host_text(at(2000), Some("h")), Action::PushToGuest("h".into()));
    }

    #[test]
    fn a_tie_goes_to_the_host() {
        let mut sync = paired("a");
        assert_eq!(sync.guest_text(at(1000), Some("g")), Action::PullToHost("g".into()));
        // Both sides observed in the same instant: the host's reading is taken as the more recent.
        assert_eq!(sync.host_text(at(1000), Some("h")), Action::PushToGuest("h".into()));
    }

    #[test]
    fn no_text_on_a_side_changes_nothing() {
        let mut sync = paired("a");
        assert_eq!(sync.host_text(at(1000), None), Action::Nothing);
        assert_eq!(sync.host_text(at(1250), Some("")), Action::Nothing, "an empty copy is not synced");
        // The guest's text is still the baseline "a", so clearing the host did not push anything.
        assert_eq!(sync.guest_text(at(1500), Some("a")), Action::Nothing);
    }

    #[test]
    fn clearing_the_host_does_not_wipe_the_guest() {
        let mut sync = paired("a");
        assert_eq!(sync.host_text(at(1000), Some("b")), Action::PushToGuest("b".into()));
        assert_eq!(sync.guest_text(at(1250), Some("b")), Action::Nothing);
        // A clipboard with only an image (no text) on the host.
        assert_eq!(sync.host_text(at(1500), None), Action::Nothing);
        assert_eq!(sync.guest_text(at(1750), Some("b")), Action::Nothing);
    }

    #[test]
    fn a_guest_with_no_text_at_start_gets_the_host_copy() {
        let mut sync = ClipboardSync::new(true);
        assert_eq!(sync.host_text(at(0), Some("a")), Action::Nothing);
        assert_eq!(sync.guest_text(at(0), None), Action::Nothing, "an empty desktop clipboard is the baseline");
        assert_eq!(sync.host_text(at(1000), Some("b")), Action::PushToGuest("b".into()));
    }

    #[test]
    fn a_guest_copy_after_a_text_free_baseline_is_pulled() {
        let mut sync = ClipboardSync::new(true);
        assert_eq!(sync.host_text(at(0), None), Action::Nothing);
        assert_eq!(sync.guest_text(at(0), None), Action::Nothing);
        assert_eq!(sync.guest_text(at(1000), Some("g")), Action::PullToHost("g".into()));
    }

    #[test]
    fn a_host_text_copy_with_no_guest_text_at_all_is_pushed() {
        let mut sync = ClipboardSync::new(true);
        assert_eq!(sync.host_text(at(0), None), Action::Nothing);
        assert_eq!(sync.guest_text(at(0), None), Action::Nothing);
        assert_eq!(sync.host_text(at(500), Some("hello")), Action::PushToGuest("hello".into()));
    }

    #[test]
    fn disabled_never_syncs() {
        let mut sync = ClipboardSync::new(false);
        assert!(!sync.enabled());
        assert_eq!(sync.host_text(at(0), Some("a")), Action::Nothing);
        assert_eq!(sync.guest_text(at(0), Some("b")), Action::Nothing);
        assert_eq!(sync.host_text(at(1000), Some("c")), Action::Nothing);
        assert_eq!(sync.guest_text(at(2000), Some("d")), Action::Nothing);
    }

    #[test]
    fn turning_sync_on_starts_from_a_fresh_baseline() {
        let mut sync = paired("a");
        sync.set_enabled(false);
        // While off, both sides change.
        assert_eq!(sync.host_text(at(1000), Some("off-host")), Action::Nothing);
        assert_eq!(sync.guest_text(at(1500), Some("off-guest")), Action::Nothing);
        sync.set_enabled(true);
        // The sides now differ, but that is the baseline, not a change.
        assert_eq!(sync.host_text(at(2000), Some("off-host")), Action::Nothing);
        assert_eq!(sync.guest_text(at(2000), Some("off-guest")), Action::Nothing);
        assert_eq!(sync.host_text(at(3000), Some("new")), Action::PushToGuest("new".into()));
    }

    #[test]
    fn setting_the_same_value_keeps_the_state() {
        let mut sync = paired("a");
        sync.set_enabled(true);
        assert_eq!(sync.host_text(at(1000), Some("b")), Action::PushToGuest("b".into()));
    }

    #[test]
    fn the_size_limit_is_inclusive_and_text_only() {
        let limit = "a".repeat(MAX_TEXT_BYTES);
        let over = "a".repeat(MAX_TEXT_BYTES + 1);
        assert_eq!(usable(Some(&limit)).map(str::len), Some(MAX_TEXT_BYTES));
        assert_eq!(usable(Some(&over)), None);
        assert_eq!(usable(Some("")), None);
        assert_eq!(usable(None), None);
        assert_eq!(usable(Some("héllo 🙂")), Some("héllo 🙂"));

        let mut sync = paired("a");
        assert_eq!(sync.host_text(at(1000), Some(&over)), Action::Nothing, "over the limit is not synced");
        assert_eq!(sync.host_text(at(1250), Some(&limit)), Action::PushToGuest(limit.clone()));
    }

    #[test]
    fn unicode_text_passes_through_unchanged() {
        let mut sync = paired("a");
        let text = "中文 剪貼簿 — \"quoted\"\nline two 🙂";
        assert_eq!(sync.host_text(at(1000), Some(text)), Action::PushToGuest(text.to_owned()));
    }

    #[test]
    fn the_flag_path_matches_the_agent() {
        assert_eq!(CLIPBOARD_OFF_FLAG, "/run/myvm/clipboard.off");
    }
}
