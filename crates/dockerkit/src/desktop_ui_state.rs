//! Pure state behind the Desktop card in the Docker panel: the status line, the "Open desktop" button
//! and the restart hint, worked out from the engine view, the desktop setting, the desktop's status,
//! the display window and whether a task is running.
//!
//! Nothing here touches egui or the engine. The panel feeds in what it knows and draws what comes
//! back, so the rules are unit-tested here.

use super::desktop_status::DesktopStatus;
use super::state::EngineView;
use super::display::DisplayStatus;

/// What the card's status line says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardStatus {
    /// The desktop setting is off.
    Off,
    /// The engine is not set up, or its setup failed, so there is nothing to open yet.
    NeedsSetup,
    /// The engine is stopped. Opening the desktop starts it.
    EngineStopped,
    /// The engine is starting.
    EngineStarting,
    /// The engine is shutting down.
    EngineStopping,
    /// The engine answers, but the desktop's status has not been read yet.
    Checking,
    /// The desktop image is not on the engine yet; the first open builds it.
    NotBuilt,
    /// The desktop container is stopped. Opening it starts it again.
    Stopped,
    /// The desktop container runs, but its compositor is not answering yet.
    Starting,
    /// The desktop runs and its window is hidden.
    Ready,
    /// The desktop runs and its window is on screen.
    WindowOpen,
    /// The desktop could not be read. The text says why.
    Failed(String),
}

/// The label of the card's button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenLabel {
    /// "Open desktop".
    Open,
    /// "Starting…": a task is running, or the engine or desktop is starting.
    Starting,
    /// "Turn on desktop first": the desktop setting is off.
    TurnOnFirst,
}

/// A note shown under the status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hint {
    /// The engine runs without a display window, because it started before the desktop was on. One
    /// restart of the engine fixes it.
    RestartEngineOnce,
}

/// Everything the card draws, decided from its inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardModel {
    pub status: CardStatus,
    /// Whether "Open desktop" can be clicked.
    pub open_enabled: bool,
    pub open_label: OpenLabel,
    pub hint: Option<Hint>,
}

/// What the panel does when the desktop checkbox changes. The setting is always saved first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleStep {
    /// Save only. The engine is not answering, so the next start takes care of the container.
    Save,
    /// Save, then make sure the desktop container runs.
    SaveAndEnsure,
    /// Save, then remove the desktop container. Its image and saved data stay.
    SaveAndRemove,
}

/// What to do when the desktop checkbox is changed to `turn_on`, given whether the engine answers.
pub fn toggle_step(turn_on: bool, answering: bool) -> ToggleStep {
    match (turn_on, answering) {
        (true, true) => ToggleStep::SaveAndEnsure,
        (false, true) => ToggleStep::SaveAndRemove,
        (_, false) => ToggleStep::Save,
    }
}

/// The card's model for these inputs:
///
/// * `engine`: the engine's view from [`super::state::engine_view`];
/// * `desktop_on`: the `desktop` setting in `vm.toml`;
/// * `desktop`: the desktop's status from the last poll, or `None` before the first one;
/// * `display`: the display window from the engine's status, or `None` when the engine runs
///   without a window (or is not running);
/// * `busy`: an engine start or stop, or a desktop task, is in flight.
pub fn card_model(
    engine: EngineView,
    desktop_on: bool,
    desktop: Option<&DesktopStatus>,
    display: Option<DisplayStatus>,
    busy: bool,
) -> CardModel {
    if !desktop_on {
        return CardModel {
            status: CardStatus::Off,
            open_enabled: false,
            open_label: OpenLabel::TurnOnFirst,
            hint: None,
        };
    }
    let desktop_starting = engine == EngineView::Running && matches!(desktop, Some(DesktopStatus::Starting));
    // A task that is running while the engine shuts down is not a start, so it never says "Starting…".
    let in_progress =
        engine == EngineView::Starting || desktop_starting || (busy && engine != EngineView::Stopping);
    let engine_allows = match engine {
        // Opening from a stopped engine starts it, and the window is shown once it answers.
        EngineView::Stopped => true,
        // A running engine can show its window only if it was booted with one.
        EngineView::Running => display.is_some() && !desktop_starting,
        _ => false,
    };
    CardModel {
        status: status_line(engine, desktop, display),
        open_enabled: !busy && engine_allows,
        open_label: if in_progress { OpenLabel::Starting } else { OpenLabel::Open },
        hint: (engine == EngineView::Running && display.is_none()).then_some(Hint::RestartEngineOnce),
    }
}

fn status_line(engine: EngineView, desktop: Option<&DesktopStatus>, display: Option<DisplayStatus>) -> CardStatus {
    match engine {
        EngineView::NotSetUp | EngineView::SettingUp | EngineView::SetupFailed => CardStatus::NeedsSetup,
        EngineView::Stopped => CardStatus::EngineStopped,
        EngineView::Starting => CardStatus::EngineStarting,
        EngineView::Stopping => CardStatus::EngineStopping,
        EngineView::Running => match desktop {
            None => CardStatus::Checking,
            Some(DesktopStatus::NotBuilt) => CardStatus::NotBuilt,
            Some(DesktopStatus::Stopped) => CardStatus::Stopped,
            Some(DesktopStatus::Starting) => CardStatus::Starting,
            Some(DesktopStatus::Ready) => match display {
                Some(DisplayStatus::Visible { .. }) => CardStatus::WindowOpen,
                _ => CardStatus::Ready,
            },
            Some(DesktopStatus::Failed(reason)) => CardStatus::Failed(reason.clone()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIDDEN: Option<DisplayStatus> = Some(DisplayStatus::Hidden);
    const VISIBLE: Option<DisplayStatus> = Some(DisplayStatus::Visible { width: 1280, height: 800 });

    fn model(
        engine: EngineView,
        desktop_on: bool,
        desktop: Option<DesktopStatus>,
        display: Option<DisplayStatus>,
        busy: bool,
    ) -> CardModel {
        card_model(engine, desktop_on, desktop.as_ref(), display, busy)
    }

    #[test]
    fn a_switched_off_desktop_says_so_whatever_the_engine_does() {
        for engine in [
            EngineView::NotSetUp,
            EngineView::SettingUp,
            EngineView::SetupFailed,
            EngineView::Stopped,
            EngineView::Starting,
            EngineView::Running,
            EngineView::Stopping,
        ] {
            for busy in [false, true] {
                let m = model(engine, false, Some(DesktopStatus::Ready), VISIBLE, busy);
                assert_eq!(m.status, CardStatus::Off, "{engine:?}");
                assert!(!m.open_enabled, "{engine:?}");
                assert_eq!(m.open_label, OpenLabel::TurnOnFirst, "{engine:?}");
                assert_eq!(m.hint, None, "{engine:?}");
            }
        }
    }

    #[test]
    fn an_engine_that_is_not_set_up_has_nothing_to_open() {
        for engine in [EngineView::NotSetUp, EngineView::SettingUp, EngineView::SetupFailed] {
            let m = model(engine, true, None, None, false);
            assert_eq!(m.status, CardStatus::NeedsSetup, "{engine:?}");
            assert!(!m.open_enabled, "{engine:?}");
            assert_eq!(m.open_label, OpenLabel::Open, "{engine:?}");
            assert_eq!(m.hint, None, "{engine:?}");
        }
    }

    #[test]
    fn a_stopped_engine_can_be_opened_because_opening_starts_it() {
        let m = model(EngineView::Stopped, true, None, None, false);
        assert_eq!(m.status, CardStatus::EngineStopped);
        assert!(m.open_enabled);
        assert_eq!(m.open_label, OpenLabel::Open);
        // No restart hint: the engine is not running, so the next start adds the display.
        assert_eq!(m.hint, None);
    }

    #[test]
    fn a_starting_engine_disables_the_button_and_says_starting() {
        let m = model(EngineView::Starting, true, None, None, true);
        assert_eq!(m.status, CardStatus::EngineStarting);
        assert!(!m.open_enabled);
        assert_eq!(m.open_label, OpenLabel::Starting);
        assert_eq!(m.hint, None);
    }

    #[test]
    fn a_stopping_engine_disables_the_button_without_saying_starting() {
        let m = model(EngineView::Stopping, true, Some(DesktopStatus::Ready), VISIBLE, true);
        assert_eq!(m.status, CardStatus::EngineStopping);
        assert!(!m.open_enabled);
        assert_eq!(m.open_label, OpenLabel::Open);
    }

    #[test]
    fn a_running_engine_whose_desktop_is_not_read_yet_is_checking() {
        let m = model(EngineView::Running, true, None, HIDDEN, false);
        assert_eq!(m.status, CardStatus::Checking);
        assert!(m.open_enabled, "opening does the full check itself");
        assert_eq!(m.open_label, OpenLabel::Open);
        assert_eq!(m.hint, None);
    }

    #[test]
    fn a_desktop_that_is_not_built_yet_can_still_be_opened() {
        let m = model(EngineView::Running, true, Some(DesktopStatus::NotBuilt), HIDDEN, false);
        assert_eq!(m.status, CardStatus::NotBuilt);
        assert!(m.open_enabled);
        assert_eq!(m.open_label, OpenLabel::Open);
    }

    #[test]
    fn a_stopped_desktop_container_can_be_opened_to_start_it_again() {
        let m = model(EngineView::Running, true, Some(DesktopStatus::Stopped), HIDDEN, false);
        assert_eq!(m.status, CardStatus::Stopped);
        assert!(m.open_enabled);
        assert_eq!(m.open_label, OpenLabel::Open);
    }

    #[test]
    fn a_desktop_that_is_starting_disables_the_button() {
        let m = model(EngineView::Running, true, Some(DesktopStatus::Starting), HIDDEN, false);
        assert_eq!(m.status, CardStatus::Starting);
        assert!(!m.open_enabled, "a second open would wait for the same start");
        assert_eq!(m.open_label, OpenLabel::Starting);
    }

    #[test]
    fn a_ready_desktop_with_a_hidden_window_can_be_opened() {
        let m = model(EngineView::Running, true, Some(DesktopStatus::Ready), HIDDEN, false);
        assert_eq!(m.status, CardStatus::Ready);
        assert!(m.open_enabled);
        assert_eq!(m.open_label, OpenLabel::Open);
        assert_eq!(m.hint, None);
    }

    #[test]
    fn a_ready_desktop_with_its_window_on_screen_says_so_and_can_still_be_raised() {
        let m = model(EngineView::Running, true, Some(DesktopStatus::Ready), VISIBLE, false);
        assert_eq!(m.status, CardStatus::WindowOpen);
        assert!(m.open_enabled, "clicking raises the window");
        assert_eq!(m.open_label, OpenLabel::Open);
    }

    #[test]
    fn an_engine_started_without_a_display_needs_one_restart_and_cannot_open() {
        let m = model(EngineView::Running, true, Some(DesktopStatus::Ready), None, false);
        assert_eq!(m.status, CardStatus::Ready);
        assert!(!m.open_enabled);
        assert_eq!(m.open_label, OpenLabel::Open);
        assert_eq!(m.hint, Some(Hint::RestartEngineOnce));
    }

    #[test]
    fn the_restart_hint_also_shows_while_the_desktop_is_not_read_yet() {
        let m = model(EngineView::Running, true, None, None, false);
        assert_eq!(m.status, CardStatus::Checking);
        assert!(!m.open_enabled);
        assert_eq!(m.hint, Some(Hint::RestartEngineOnce));
    }

    #[test]
    fn the_restart_hint_is_not_shown_for_a_stopped_engine_or_a_desktop_that_is_off() {
        assert_eq!(model(EngineView::Stopped, true, None, None, false).hint, None);
        assert_eq!(model(EngineView::Running, false, None, None, false).hint, None);
    }

    #[test]
    fn a_failed_desktop_shows_its_reason_and_can_be_retried() {
        let reason = "the engine is not answering".to_owned();
        let m = model(EngineView::Running, true, Some(DesktopStatus::Failed(reason.clone())), HIDDEN, false);
        assert_eq!(m.status, CardStatus::Failed(reason));
        assert!(m.open_enabled, "a retry is the way to recover");
        assert_eq!(m.open_label, OpenLabel::Open);
    }

    #[test]
    fn a_running_task_disables_the_button_and_says_starting_on_a_ready_desktop() {
        let m = model(EngineView::Running, true, Some(DesktopStatus::Ready), HIDDEN, true);
        assert_eq!(m.status, CardStatus::Ready, "the status line keeps the real state");
        assert!(!m.open_enabled);
        assert_eq!(m.open_label, OpenLabel::Starting);
    }

    #[test]
    fn a_running_task_disables_the_button_on_a_stopped_engine_too() {
        let m = model(EngineView::Stopped, true, None, None, true);
        assert!(!m.open_enabled);
        assert_eq!(m.open_label, OpenLabel::Starting);
    }

    #[test]
    fn a_task_while_the_desktop_is_off_still_says_turn_it_on_first() {
        let m = model(EngineView::Running, false, Some(DesktopStatus::Ready), HIDDEN, true);
        assert_eq!(m.open_label, OpenLabel::TurnOnFirst);
        assert!(!m.open_enabled);
    }

    #[test]
    fn the_hint_appears_exactly_when_a_running_engine_has_no_window_and_the_desktop_is_on() {
        for engine in [
            EngineView::NotSetUp,
            EngineView::SettingUp,
            EngineView::SetupFailed,
            EngineView::Stopped,
            EngineView::Starting,
            EngineView::Running,
            EngineView::Stopping,
        ] {
            for desktop_on in [false, true] {
                for display in [None, HIDDEN, VISIBLE] {
                    for busy in [false, true] {
                        let m = model(engine, desktop_on, Some(DesktopStatus::Ready), display, busy);
                        let expected = desktop_on && engine == EngineView::Running && display.is_none();
                        assert_eq!(m.hint.is_some(), expected, "{engine:?} on={desktop_on} {display:?} busy={busy}");
                    }
                }
            }
        }
    }

    #[test]
    fn an_open_button_is_never_enabled_without_a_window_on_a_running_engine() {
        for desktop in [
            None,
            Some(DesktopStatus::NotBuilt),
            Some(DesktopStatus::Stopped),
            Some(DesktopStatus::Ready),
            Some(DesktopStatus::Failed("x".to_owned())),
        ] {
            let m = model(EngineView::Running, true, desktop.clone(), None, false);
            assert!(!m.open_enabled, "{desktop:?}");
        }
    }

    #[test]
    fn toggling_on_with_a_running_engine_ensures_the_desktop() {
        assert_eq!(toggle_step(true, true), ToggleStep::SaveAndEnsure);
    }

    #[test]
    fn toggling_off_with_a_running_engine_removes_the_desktop() {
        assert_eq!(toggle_step(false, true), ToggleStep::SaveAndRemove);
    }

    #[test]
    fn toggling_without_an_answering_engine_only_saves() {
        assert_eq!(toggle_step(true, false), ToggleStep::Save);
        assert_eq!(toggle_step(false, false), ToggleStep::Save);
    }
}
