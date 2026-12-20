//! The state of the dock's Desktop popover (phase 4c, part 2): the open windows and a small picture of the desktop,
//! read from the desktop agent every few seconds while the popover is open.
//!
//! Pure. [`DesktopView`] decides when a read is due and keeps what the last read returned; it starts no thread and
//! makes no call. The dock runs the read on a worker thread (`apps/myvm-dock`), passes the result to
//! [`DesktopView::finish_read`], and the popover (`dockui::desktop_popover`) draws what the state holds.

use std::time::Duration;

use crate::agent::{AgentError, WindowInfo};

/// How often the popover reads the desktop while it is open.
pub const REFRESH: Duration = Duration::from_secs(3);
/// The width the picture of the desktop is asked for, in pixels. The agent scales the screen to this width.
pub const THUMBNAIL_WIDTH: u32 = 320;

/// Why a read failed, as the popover words it. Each variant has one sentence in `dockui::i18n`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewError {
    /// The desktop is not running, or its agent is not running. The dock cannot read its token either.
    NotRunning,
    /// The agent refused the token. The dock reads the token again next time.
    Unauthorized,
    /// The agent is switched off (its port is 0, or the agent answers that it is disabled).
    Disabled,
    /// The agent did not answer in time.
    Timeout,
    /// Anything else: a bad answer or an engine error.
    Other,
}

impl ViewError {
    /// Whether a failure means the token the dock holds may be wrong, so the next read must fetch it again.
    pub fn forgets_token(self) -> bool {
        matches!(self, Self::NotRunning | Self::Unauthorized)
    }
}

impl From<&AgentError> for ViewError {
    fn from(error: &AgentError) -> Self {
        match error {
            AgentError::NotRunning => Self::NotRunning,
            AgentError::Unauthorized => Self::Unauthorized,
            AgentError::Disabled => Self::Disabled,
            AgentError::Timeout => Self::Timeout,
            AgentError::Invalid(_) | AgentError::Engine(_) => Self::Other,
        }
    }
}

/// One open window, as the popover lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowRow {
    pub title: String,
    pub app_id: String,
}

impl From<WindowInfo> for WindowRow {
    fn from(info: WindowInfo) -> Self {
        Self { title: info.title, app_id: info.app_id }
    }
}

/// What one read of the desktop returned. The two parts fail separately: a window list with no picture is still shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    pub windows: Result<Vec<WindowRow>, ViewError>,
    /// The PNG picture of the desktop, `THUMBNAIL_WIDTH` pixels wide.
    pub thumbnail: Result<Vec<u8>, ViewError>,
}

/// The popover's state. The dock holds one for the whole run.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DesktopView {
    open: bool,
    fetching: bool,
    last_started: Option<Duration>,
    /// The windows of the last read that got them. Empty when the last read failed.
    pub windows: Vec<WindowRow>,
    /// Whether a read has finished, so the popover can show "loading" before the first.
    pub loaded: bool,
    /// The PNG picture of the last read that got one.
    pub thumbnail: Option<Vec<u8>>,
    /// Goes up with each new picture, so the UI knows to decode it again.
    pub thumbnail_version: u64,
    /// The sentence for the first failure of the last read: the windows call first, then the picture.
    pub error: Option<ViewError>,
}

impl DesktopView {
    /// A view with nothing read yet and the popover closed.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the popover is open. Reads happen only while it is.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Set whether the popover is open. Closing it stops the reads; the last result stays.
    pub fn set_open(&mut self, open: bool) {
        self.open = open;
    }

    /// Whether a read is running on a worker.
    pub fn is_fetching(&self) -> bool {
        self.fetching
    }

    /// Whether a read should start at `now`, the time since the dock started: the popover is open, no read is running,
    /// and the last one started [`REFRESH`] or more ago (or none has started).
    pub fn read_due(&self, now: Duration) -> bool {
        self.open
            && !self.fetching
            && self.last_started.is_none_or(|started| now.saturating_sub(started) >= REFRESH)
    }

    /// Note that a read started at `now`. Call this when the worker is sent off.
    pub fn start_read(&mut self, now: Duration) {
        self.fetching = true;
        self.last_started = Some(now);
    }

    /// Store the result of a read. A failed window list empties the list; a failed picture clears the picture.
    pub fn finish_read(&mut self, reading: Reading) {
        self.fetching = false;
        self.loaded = true;
        self.error = reading.windows.as_ref().err().or(reading.thumbnail.as_ref().err()).copied();
        self.windows = reading.windows.unwrap_or_default();
        match reading.thumbnail {
            Ok(png) => {
                self.thumbnail = Some(png);
                self.thumbnail_version += 1;
            }
            Err(_) => self.thumbnail = None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    fn window(title: &str) -> WindowRow {
        WindowRow { title: title.to_owned(), app_id: format!("app.{title}") }
    }

    #[test]
    fn nothing_is_read_while_the_popover_is_closed() {
        let view = DesktopView::new();
        assert!(!view.read_due(secs(0)));
        assert!(!view.read_due(secs(3600)));
    }

    #[test]
    fn the_first_read_is_due_at_once_when_the_popover_opens() {
        let mut view = DesktopView::new();
        view.set_open(true);
        assert!(view.read_due(secs(0)));
        view.start_read(secs(10));
        assert!(view.is_fetching());
        assert!(!view.read_due(secs(20)), "a read is running, so no second one");
    }

    #[test]
    fn reads_repeat_every_three_seconds_while_open() {
        let mut view = DesktopView::new();
        view.set_open(true);
        view.start_read(secs(10));
        view.finish_read(Reading { windows: Ok(vec![]), thumbnail: Ok(vec![1]) });
        assert!(!view.read_due(secs(12)), "two seconds is too soon");
        assert!(view.read_due(secs(13)), "three seconds is due");
    }

    #[test]
    fn closing_stops_the_reads_and_reopening_reads_at_once_when_stale() {
        let mut view = DesktopView::new();
        view.set_open(true);
        view.start_read(secs(10));
        view.finish_read(Reading { windows: Ok(vec![window("a")]), thumbnail: Ok(vec![1]) });
        view.set_open(false);
        assert!(!view.read_due(secs(100)), "closed: nothing is read");
        assert_eq!(view.windows, vec![window("a")], "the last result stays");
        view.set_open(true);
        assert!(view.read_due(secs(100)), "open again, and the last read is old");
    }

    #[test]
    fn a_read_that_finishes_after_closing_is_still_kept() {
        let mut view = DesktopView::new();
        view.set_open(true);
        view.start_read(secs(0));
        view.set_open(false);
        view.finish_read(Reading { windows: Ok(vec![window("late")]), thumbnail: Err(ViewError::Timeout) });
        assert_eq!(view.windows, vec![window("late")]);
        assert!(!view.is_fetching());
    }

    #[test]
    fn a_window_list_error_empties_the_list_and_is_the_error_shown() {
        let mut view = DesktopView::new();
        view.finish_read(Reading { windows: Ok(vec![window("a")]), thumbnail: Ok(vec![1]) });
        view.finish_read(Reading { windows: Err(ViewError::NotRunning), thumbnail: Err(ViewError::NotRunning) });
        assert!(view.windows.is_empty());
        assert_eq!(view.error, Some(ViewError::NotRunning), "the windows call's error comes first");
        assert_eq!(view.thumbnail, None, "a failed picture clears the last one");
    }

    #[test]
    fn a_failed_picture_keeps_the_window_list() {
        let mut view = DesktopView::new();
        view.finish_read(Reading { windows: Ok(vec![window("a")]), thumbnail: Err(ViewError::Timeout) });
        assert_eq!(view.windows, vec![window("a")]);
        assert_eq!(view.error, Some(ViewError::Timeout), "the picture's error is shown when the windows worked");
        assert!(view.loaded);
    }

    #[test]
    fn each_new_picture_goes_up_a_version_so_it_is_decoded_again() {
        let mut view = DesktopView::new();
        view.finish_read(Reading { windows: Ok(vec![]), thumbnail: Ok(vec![1, 2]) });
        let first = view.thumbnail_version;
        view.finish_read(Reading { windows: Ok(vec![]), thumbnail: Ok(vec![3]) });
        assert!(view.thumbnail_version > first);
        assert_eq!(view.thumbnail, Some(vec![3]));
        assert_eq!(view.error, None);
    }

    #[test]
    fn agent_errors_map_to_the_view_errors_and_only_two_forget_the_token() {
        assert_eq!(ViewError::from(&AgentError::NotRunning), ViewError::NotRunning);
        assert_eq!(ViewError::from(&AgentError::Unauthorized), ViewError::Unauthorized);
        assert_eq!(ViewError::from(&AgentError::Disabled), ViewError::Disabled);
        assert_eq!(ViewError::from(&AgentError::Timeout), ViewError::Timeout);
        assert_eq!(ViewError::from(&AgentError::Invalid("x".into())), ViewError::Other);
        assert_eq!(ViewError::from(&AgentError::Engine("x".into())), ViewError::Other);
        assert!(ViewError::NotRunning.forgets_token());
        assert!(ViewError::Unauthorized.forgets_token());
        assert!(!ViewError::Timeout.forgets_token());
        assert!(!ViewError::Other.forgets_token());
    }

    #[test]
    fn window_info_becomes_a_row() {
        let row = WindowRow::from(WindowInfo { app_id: "foot".into(), title: "shell".into() });
        assert_eq!(row, WindowRow { title: "shell".into(), app_id: "foot".into() });
    }
}
