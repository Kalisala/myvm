//! The pure rules of the Linux dock: the environment settings, the engine snapshot and when it counts as
//! changed, the routing of the shared UI's requests, and the notices the dock writes itself. Nothing here
//! touches the window, the network or the process environment, so the unit tests run on any host.

use std::path::PathBuf;

use dockerkit::api::{ContainerAction, ContainerSummary};
use dockerkit::common::DEFAULT_API_PORT;
use dockerkit::ui_state::{OpenAction, status_without_uptime};
use dockui::docker_apps_ui::AppsRequest;
use dockui::i18n::Locale;
use dockui::icons;
use eframe::egui::IconData;

/// The Wayland app id of the dock's window. The desktop's window rule (`apps/myvm/assets/desktop/dock-rule.sh`)
/// matches it to place the window, so it must not change.
pub const APP_ID: &str = "myvm-dock";
/// The window title.
pub const WINDOW_TITLE: &str = "MyVM Docker";

/// The window icon: the MyVM logo at 64 pixels, from `dockui::icons::app_icon_data`.
pub fn window_icon() -> IconData {
    icons::app_icon_data(64)
}

/// The language the dock starts in: the one saved in its settings when that is a known tag, else the one from its
/// environment (`from_env`).
pub fn start_locale(saved: Option<&str>, from_env: Locale) -> Locale {
    match saved {
        Some(tag) if tag.eq_ignore_ascii_case("en-US") => Locale::EnUs,
        Some(tag) if tag.eq_ignore_ascii_case("zh-TW") => Locale::ZhTw,
        _ => from_env,
    }
}

/// The settings the dock reads from its environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// The engine's API port on `127.0.0.1`.
    pub port: u16,
    /// The language of the UI at start.
    pub locale: Locale,
    /// The desktop agent's port on `127.0.0.1`, for the Desktop popover. 0 means the agent is off, and the popover is
    /// not shown.
    pub agent_port: u16,
}

/// Build the settings from the environment values (`None` when unset). The values are passed in so the tests need no
/// environment. An unset or blank value takes the default: port 2375, en-US, and the agent off (0).
pub fn parse_config(port: Option<&str>, locale: Option<&str>, agent_port: Option<&str>) -> Result<Config, String> {
    Ok(Config { port: parse_port(port)?, locale: parse_locale(locale)?, agent_port: parse_agent_port(agent_port)? })
}

/// The desktop agent's port from `MYVM_AGENT_PORT`. Unset or blank means 0, the agent is off. Otherwise it is a TCP port.
fn parse_agent_port(text: Option<&str>) -> Result<u16, String> {
    match non_blank(text) {
        None => Ok(0),
        Some(text) => match text.parse::<u16>() {
            Ok(port) => Ok(port),
            Err(_) => Err(format!("MYVM_AGENT_PORT must be a TCP port from 0 to 65535, not '{text}'")),
        },
    }
}

fn non_blank(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|text| !text.is_empty())
}

fn parse_port(text: Option<&str>) -> Result<u16, String> {
    match non_blank(text) {
        None => Ok(DEFAULT_API_PORT),
        Some(text) => match text.parse::<u16>() {
            Ok(port) if port != 0 => Ok(port),
            _ => Err(format!("MYVM_DOCKER_PORT must be a TCP port from 1 to 65535, not '{text}'")),
        },
    }
}

fn parse_locale(text: Option<&str>) -> Result<Locale, String> {
    match non_blank(text) {
        None => Ok(Locale::EnUs),
        Some(text) if text.eq_ignore_ascii_case("en-US") => Ok(Locale::EnUs),
        Some(text) if text.eq_ignore_ascii_case("zh-TW") => Ok(Locale::ZhTw),
        Some(text) => Err(format!("MYVM_LOCALE must be en-US or zh-TW, not '{text}'")),
    }
}

/// The dock's own cache folder: `$XDG_CACHE_HOME/myvm-dock`, or `/tmp/myvm-dock` when that is unset.
pub fn cache_dir(xdg_cache_home: Option<&str>) -> PathBuf {
    let base = non_blank(xdg_cache_home).map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    base.join("myvm-dock")
}

/// One reading of the engine, taken by the poller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// The engine answered its ping.
    pub reachable: bool,
    /// The containers (running or not), or why they could not be read. `None` until the first poll ends.
    pub containers: Option<Result<Vec<ContainerSummary>, String>>,
}

/// What the top bar and the banner show about the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineState {
    /// No poll has finished yet.
    Checking,
    /// The engine answers.
    Reachable,
    /// The engine does not answer.
    Unreachable,
}

impl Snapshot {
    pub fn engine_state(&self) -> EngineState {
        if self.containers.is_none() {
            EngineState::Checking
        } else if self.reachable {
            EngineState::Reachable
        } else {
            EngineState::Unreachable
        }
    }
}

/// The snapshot to publish after a poll, or `None` when it equals the last one. The poller asks egui to
/// repaint only in the first case, so an unchanged engine costs no frames.
///
/// The uptime in a container's status (`Up 12 seconds`) is not a change: it grows every second for a young
/// container, which would repaint the dock every poll. A status that differs only in its uptime is not published, so
/// the list keeps the text it had. The next real change publishes the fresh text.
pub fn changed(previous: &Snapshot, next: Snapshot) -> Option<Snapshot> {
    (uptime_blind(previous) != uptime_blind(&next)).then_some(next)
}

/// The snapshot as the change check compares it: each container's status without its uptime.
fn uptime_blind(snapshot: &Snapshot) -> Snapshot {
    let mut blind = snapshot.clone();
    if let Some(Ok(containers)) = &mut blind.containers {
        for container in containers {
            container.status = status_without_uptime(&container.status);
        }
    }
    blind
}

/// What the dock does with one request from the shared UI.
pub enum Action {
    /// Start, stop or remove a container on a background thread.
    Container { id: String, name: String, action: ContainerAction },
    /// Remove a container after the user confirms, and offer to delete its saved data.
    AskRemove { id: String, name: String, volumes: Vec<String> },
    /// Open a web link in Firefox, the desktop app that runs in the engine (see `dockerkit::open_link`).
    OpenLink { url: String },
    /// Anything else: the shared UI carries it out.
    Dispatch(AppsRequest),
}

/// Sort a request from the shared UI into the dock's own actions and the shared UI's. A browser link, from an
/// "Open" button or a published port, goes to Firefox: the dock has no browser of its own.
pub fn route(request: AppsRequest) -> Action {
    match request {
        AppsRequest::ContainerAction { id, name, action } => Action::Container { id, name, action },
        AppsRequest::AskRemove { id, name, volumes } => Action::AskRemove { id, name, volumes },
        AppsRequest::OpenUrl(url) | AppsRequest::Open { action: OpenAction::Browser(url), .. } => Action::OpenLink { url },
        other => Action::Dispatch(other),
    }
}

/// The short status beside the engine dot in the top bar.
pub fn status_text(l: Locale, state: EngineState) -> &'static str {
    match state {
        EngineState::Checking => l.pick("Checking the engine…", "正在檢查引擎…"),
        EngineState::Reachable => l.pick("Engine running", "引擎運作中"),
        EngineState::Unreachable => l.pick("Engine not reachable", "無法連線到引擎"),
    }
}

/// The banner shown while the engine does not answer.
pub fn unreachable_text(l: Locale, port: u16) -> String {
    match l {
        Locale::EnUs => format!("Docker engine not reachable on 127.0.0.1:{port}"),
        Locale::ZhTw => format!("無法連線到 127.0.0.1:{port} 上的 Docker 引擎"),
    }
}

/// The notice after a container start, stop or removal succeeded. `delete_data` is set only for a removal
/// that also deleted the container's saved volumes.
pub fn done_message(l: Locale, name: &str, action: ContainerAction, delete_data: bool) -> String {
    match (l, action) {
        (Locale::EnUs, ContainerAction::Start) => format!("Started '{name}'."),
        (Locale::EnUs, ContainerAction::Stop) => format!("Stopped '{name}'."),
        (Locale::EnUs, ContainerAction::Restart) => format!("Restarted '{name}'."),
        (Locale::EnUs, ContainerAction::Remove) if delete_data => {
            format!("Removed '{name}' and its saved data.")
        }
        (Locale::EnUs, ContainerAction::Remove) => format!("Removed '{name}'."),
        (Locale::ZhTw, ContainerAction::Start) => format!("已啟動「{name}」。"),
        (Locale::ZhTw, ContainerAction::Stop) => format!("已停止「{name}」。"),
        (Locale::ZhTw, ContainerAction::Restart) => format!("已重新啟動「{name}」。"),
        (Locale::ZhTw, ContainerAction::Remove) if delete_data => {
            format!("已移除「{name}」及其保存資料。")
        }
        (Locale::ZhTw, ContainerAction::Remove) => format!("已移除「{name}」。"),
    }
}

/// The error when the container is gone but one of its saved volumes would not delete.
pub fn volume_error(l: Locale, name: &str, volume: &str, error: &str) -> String {
    match l {
        Locale::EnUs => format!("Removed '{name}', but its saved data '{volume}' is still there: {error}"),
        Locale::ZhTw => format!("已移除「{name}」，但保存資料「{volume}」未能刪除：{error}"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::*;

    fn container(id: &str) -> ContainerSummary {
        ContainerSummary {
            id: id.to_owned(),
            names: Vec::new(),
            image: "alpine".to_owned(),
            state: "running".to_owned(),
            status: "Up 1 minute".to_owned(),
            ports: Vec::new(),
            labels: BTreeMap::new(),
            mounts: Vec::new(),
        }
    }

    fn reachable_with(ids: &[&str]) -> Snapshot {
        Snapshot { reachable: true, containers: Some(Ok(ids.iter().map(|id| container(id)).collect())) }
    }

    fn listed_ids(snapshot: &Snapshot) -> Vec<String> {
        match &snapshot.containers {
            Some(Ok(list)) => list.iter().map(|c| c.id.clone()).collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn port_defaults_to_the_engine_port_when_unset_or_blank() {
        assert_eq!(parse_config(None, None, None).unwrap().port, DEFAULT_API_PORT);
        assert_eq!(parse_config(Some(""), None, None).unwrap().port, DEFAULT_API_PORT);
        assert_eq!(parse_config(Some("   "), None, None).unwrap().port, DEFAULT_API_PORT);
    }

    #[test]
    fn port_reads_a_valid_number_with_surrounding_space() {
        assert_eq!(parse_config(Some(" 2376 "), None, None).unwrap().port, 2376);
    }

    #[test]
    fn port_rejects_zero_out_of_range_and_text() {
        for bad in ["0", "65536", "-1", "abc", "2375x"] {
            let err = parse_config(Some(bad), None, None).unwrap_err();
            assert!(err.contains("MYVM_DOCKER_PORT"), "{bad}: {err}");
        }
    }

    #[test]
    fn locale_defaults_to_en_us_and_accepts_both_tags_in_any_case() {
        assert_eq!(parse_config(None, None, None).unwrap().locale, Locale::EnUs);
        assert_eq!(parse_config(None, Some("en-US"), None).unwrap().locale, Locale::EnUs);
        assert_eq!(parse_config(None, Some("zh-TW"), None).unwrap().locale, Locale::ZhTw);
        assert_eq!(parse_config(None, Some("ZH-tw"), None).unwrap().locale, Locale::ZhTw);
    }

    #[test]
    fn locale_rejects_other_languages() {
        let err = parse_config(None, Some("fr-FR"), None).unwrap_err();
        assert!(err.contains("MYVM_LOCALE") && err.contains("fr-FR"), "{err}");
    }

    #[test]
    fn cache_folder_is_under_the_xdg_cache_home_or_tmp() {
        assert_eq!(cache_dir(Some("/home/app/.cache")), Path::new("/home/app/.cache").join("myvm-dock"));
        assert_eq!(cache_dir(None), Path::new("/tmp").join("myvm-dock"));
        assert_eq!(cache_dir(Some("  ")), Path::new("/tmp").join("myvm-dock"));
    }

    #[test]
    fn engine_state_is_checking_until_a_poll_ends() {
        assert_eq!(Snapshot::default().engine_state(), EngineState::Checking);
        let ping_only = Snapshot { reachable: true, containers: None };
        assert_eq!(ping_only.engine_state(), EngineState::Checking);
    }

    #[test]
    fn engine_state_follows_the_ping_once_polled() {
        assert_eq!(reachable_with(&["a"]).engine_state(), EngineState::Reachable);
        let down = Snapshot { reachable: false, containers: Some(Err("connection refused".to_owned())) };
        assert_eq!(down.engine_state(), EngineState::Unreachable);
    }

    #[test]
    fn an_identical_poll_is_not_a_change() {
        let previous = reachable_with(&["a", "b"]);
        assert_eq!(changed(&previous, reachable_with(&["a", "b"])), None);
        assert_eq!(changed(&Snapshot::default(), Snapshot::default()), None);
    }

    #[test]
    fn the_first_poll_is_a_change() {
        let next = reachable_with(&[]);
        assert_eq!(changed(&Snapshot::default(), next.clone()), Some(next));
    }

    #[test]
    fn a_container_added_or_gone_is_a_change() {
        let before = reachable_with(&["a"]);
        let added = changed(&before, reachable_with(&["a", "b"])).expect("added");
        assert_eq!(listed_ids(&added), ["a", "b"]);
        assert!(changed(&before, reachable_with(&[])).is_some());
    }

    fn with_status(id: &str, status: &str) -> Snapshot {
        let mut snapshot = reachable_with(&[id]);
        if let Some(Ok(list)) = &mut snapshot.containers {
            list[0].status = status.to_owned();
        }
        snapshot
    }

    fn status_of(snapshot: &Snapshot) -> String {
        match &snapshot.containers {
            Some(Ok(list)) => list[0].status.clone(),
            _ => String::new(),
        }
    }

    #[test]
    fn a_status_that_only_gains_uptime_is_not_a_change() {
        let before = with_status("a", "Up 12 seconds");
        assert_eq!(changed(&before, with_status("a", "Up 13 seconds")), None);
        assert_eq!(changed(&with_status("a", "Up 3 minutes"), with_status("a", "Up 9 minutes")), None);
        assert_eq!(changed(&with_status("a", "Up 2 minutes (healthy)"), with_status("a", "Up 3 minutes (healthy)")), None);
    }

    #[test]
    fn a_change_of_health_or_state_is_a_change_and_publishes_the_fresh_uptime() {
        let before = with_status("a", "Up 12 seconds");
        let healthy = with_status("a", "Up 14 seconds (healthy)");
        assert_eq!(changed(&before, healthy.clone()), Some(healthy.clone()));
        assert_eq!(status_of(&changed(&before, healthy).expect("health changed")), "Up 14 seconds (healthy)");
        let mut exited = with_status("a", "Exited (0) 1 second ago");
        if let Some(Ok(list)) = &mut exited.containers {
            list[0].state = "exited".to_owned();
        }
        assert!(changed(&before, exited).is_some(), "a container that stopped is a change");
    }

    #[test]
    fn a_real_change_publishes_the_new_uptime_not_the_old_one() {
        let before = with_status("a", "Up 40 seconds");
        let next = with_status("b", "Up 41 seconds");
        let published = changed(&before, next).expect("a container was added");
        assert_eq!(status_of(&published), "Up 41 seconds");
    }

    #[test]
    fn losing_the_engine_is_a_change_even_when_the_list_was_empty() {
        let before = reachable_with(&[]);
        let down = Snapshot { reachable: false, containers: Some(Err("refused".to_owned())) };
        assert_eq!(changed(&before, down.clone()), Some(down));
    }

    #[test]
    fn route_keeps_container_actions_and_removals_for_the_dock() {
        let start = AppsRequest::ContainerAction {
            id: "x1".to_owned(),
            name: "web".to_owned(),
            action: ContainerAction::Start,
        };
        match route(start) {
            Action::Container { id, name, action } => {
                assert_eq!((id.as_str(), name.as_str(), action), ("x1", "web", ContainerAction::Start));
            }
            _ => panic!("a container action must stay with the dock"),
        }
        let ask = AppsRequest::AskRemove { id: "x2".to_owned(), name: "db".to_owned(), volumes: vec!["data".to_owned()] };
        match route(ask) {
            Action::AskRemove { id, volumes, .. } => assert_eq!((id.as_str(), volumes.len()), ("x2", 1)),
            _ => panic!("a removal must ask first"),
        }
    }

    #[test]
    fn route_hands_everything_else_to_the_shared_ui_unchanged() {
        match route(AppsRequest::Terminal { name: "web".to_owned() }) {
            Action::Dispatch(AppsRequest::Terminal { name }) => assert_eq!(name, "web"),
            _ => panic!("a terminal goes to the shared UI"),
        }
        match route(AppsRequest::OpenCompose) {
            Action::Dispatch(AppsRequest::OpenCompose) => {}
            _ => panic!("the Compose window is opened by the shared UI"),
        }
        match route(AppsRequest::Open { name: "web".to_owned(), action: OpenAction::Shell(None) }) {
            Action::Dispatch(AppsRequest::Open { name, .. }) => assert_eq!(name, "web"),
            _ => panic!("a shell is opened by the shared UI"),
        }
    }

    #[test]
    fn a_web_link_goes_to_firefox_from_both_buttons_and_published_ports() {
        match route(AppsRequest::OpenUrl("http://127.0.0.1:8080/".to_owned())) {
            Action::OpenLink { url } => assert_eq!(url, "http://127.0.0.1:8080/"),
            _ => panic!("a published port's link goes to Firefox"),
        }
        let open = AppsRequest::Open {
            name: "web".to_owned(),
            action: OpenAction::Browser("http://localhost:8080/".to_owned()),
        };
        match route(open) {
            Action::OpenLink { url } => assert_eq!(url, "http://localhost:8080/"),
            _ => panic!("an Open button on a web container goes to Firefox"),
        }
        // Copying an address does not open a browser, so it stays with the shared UI.
        let copy = AppsRequest::Open { name: "redis".to_owned(), action: OpenAction::Copy("redis://localhost:6379".to_owned()) };
        assert!(matches!(route(copy), Action::Dispatch(AppsRequest::Open { .. })));
    }

    #[test]
    fn the_window_keeps_the_app_id_the_desktop_rule_matches_and_its_title() {
        assert_eq!(APP_ID, "myvm-dock");
        assert_eq!(WINDOW_TITLE, "MyVM Docker");
        let rule = include_str!("../../myvm/assets/desktop/dock-rule.sh");
        assert!(rule.contains(&format!("identifier=\\\"{APP_ID}\\\"")), "dock-rule.sh must match the dock's app id");
    }

    #[test]
    fn the_window_icon_is_the_logo_at_64_pixels() {
        let icon = window_icon();
        assert_eq!((icon.width, icon.height), (64, 64));
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
    }

    #[test]
    fn the_start_language_is_the_saved_one_when_it_is_known() {
        assert_eq!(start_locale(Some("zh-TW"), Locale::EnUs), Locale::ZhTw);
        assert_eq!(start_locale(Some("EN-us"), Locale::ZhTw), Locale::EnUs);
        assert_eq!(start_locale(Some("fr-FR"), Locale::ZhTw), Locale::ZhTw, "an unknown tag falls back to the environment");
        assert_eq!(start_locale(None, Locale::ZhTw), Locale::ZhTw);
    }


    #[test]
    fn done_messages_follow_the_action_and_the_language() {
        assert_eq!(done_message(Locale::EnUs, "web", ContainerAction::Start, false), "Started 'web'.");
        assert_eq!(done_message(Locale::EnUs, "web", ContainerAction::Stop, false), "Stopped 'web'.");
        assert_eq!(done_message(Locale::EnUs, "web", ContainerAction::Remove, false), "Removed 'web'.");
        assert_eq!(
            done_message(Locale::EnUs, "web", ContainerAction::Remove, true),
            "Removed 'web' and its saved data."
        );
        assert_eq!(done_message(Locale::EnUs, "web", ContainerAction::Restart, false), "Restarted 'web'.");
        assert_eq!(done_message(Locale::ZhTw, "web", ContainerAction::Start, false), "已啟動「web」。");
        assert_eq!(done_message(Locale::ZhTw, "web", ContainerAction::Restart, false), "已重新啟動「web」。");
        assert_eq!(done_message(Locale::ZhTw, "web", ContainerAction::Remove, true), "已移除「web」及其保存資料。");
    }

    #[test]
    fn a_failed_volume_delete_names_the_container_and_the_volume() {
        let text = volume_error(Locale::EnUs, "web", "pgdata", "in use");
        assert!(text.contains("'web'") && text.contains("'pgdata'") && text.contains("in use"), "{text}");
        assert!(volume_error(Locale::ZhTw, "web", "pgdata", "in use").contains("「pgdata」"));
    }

    #[test]
    fn the_banner_names_the_port_the_dock_tried() {
        assert_eq!(unreachable_text(Locale::EnUs, 2375), "Docker engine not reachable on 127.0.0.1:2375");
        assert!(unreachable_text(Locale::ZhTw, 2375).contains("127.0.0.1:2375"));
    }

    #[test]
    fn status_text_has_a_translation_for_every_state() {
        for state in [EngineState::Checking, EngineState::Reachable, EngineState::Unreachable] {
            assert!(!status_text(Locale::EnUs, state).is_empty());
            assert!(!status_text(Locale::ZhTw, state).is_empty());
            assert_ne!(status_text(Locale::EnUs, state), status_text(Locale::ZhTw, state));
        }
    }


    #[test]
    fn the_agent_port_is_off_unless_it_is_given() {
        assert_eq!(parse_config(None, None, None).unwrap().agent_port, 0, "unset: the agent is off");
        assert_eq!(parse_config(None, None, Some(" ")).unwrap().agent_port, 0, "blank: off");
        assert_eq!(parse_config(None, None, Some("7410")).unwrap().agent_port, 7410);
        assert_eq!(parse_config(None, None, Some("0")).unwrap().agent_port, 0);
        assert!(parse_config(None, None, Some("seven")).unwrap_err().contains("MYVM_AGENT_PORT"));
    }
}
