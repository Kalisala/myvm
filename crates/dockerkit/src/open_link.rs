//! Opening a web link from the dock (doc section 3.9). The dock runs inside the engine, where the browser is not
//! installed, so "Open" starts Firefox in its desktop app container instead: `docker exec -d <firefox> firefox <url>`.
//! This module is the decision only: whether the link may be given to a program, which container runs the browser,
//! and the argument list. The engine call is the dock's (`api::exec_start_detached`), with no shell in between.

use crate::api::ContainerSummary;
use crate::editor_state::is_on_desktop;
use crate::state;
use crate::ui_state::LABEL_APP;

/// The template id of the Firefox desktop app (`templates::CATALOGUE`). Its containers carry it in `LABEL_APP`.
pub const BROWSER_APP: &str = "firefox";
/// The program run inside that container.
pub const BROWSER_COMMAND: &str = "firefox";
/// The longest link the dock will open. Longer text is refused rather than passed on.
pub const MAX_LINK_BYTES: usize = 2048;

/// Why a link may not be opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkProblem {
    /// Nothing but spaces.
    Empty,
    /// Longer than [`MAX_LINK_BYTES`].
    TooLong,
    /// Not an `http://` or `https://` link with a host after the scheme.
    NotWebLink,
    /// Contains a space or another control character.
    HasSpace,
}

/// Check that `url` is a web link that can be given to the browser as one argument: `http://` or `https://` with a
/// host, no whitespace or control characters, at most [`MAX_LINK_BYTES`] long. Returns the trimmed link.
pub fn check_link(url: &str) -> Result<&str, LinkProblem> {
    let link = url.trim();
    if link.is_empty() {
        return Err(LinkProblem::Empty);
    }
    if link.len() > MAX_LINK_BYTES {
        return Err(LinkProblem::TooLong);
    }
    let lower = link.to_ascii_lowercase();
    let after_scheme = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://"));
    // The host is what follows the scheme; an empty one, or a path straight after `//`, is not a link to a site.
    if after_scheme.is_none_or(|rest| rest.is_empty() || rest.starts_with('/')) {
        return Err(LinkProblem::NotWebLink);
    }
    if link.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(LinkProblem::HasSpace);
    }
    Ok(link)
}

/// The Firefox desktop app container to run the browser in: running, labelled as the Firefox app and on the desktop.
/// When there are several, the first by name is taken, so the choice does not change between two readings.
pub fn firefox_container(containers: &[ContainerSummary]) -> Option<&ContainerSummary> {
    containers
        .iter()
        .filter(|c| {
            c.labels.get(LABEL_APP).map(String::as_str) == Some(BROWSER_APP)
                && is_on_desktop(&c.labels)
                && state::is_running(c)
        })
        .min_by_key(|c| state::display_name(c))
}

/// The argument list for the browser: the program and the link, as separate elements. No shell reads it.
pub fn browser_argv(link: &str) -> Vec<String> {
    vec![BROWSER_COMMAND.to_owned(), link.to_owned()]
}

/// What the dock does with an "Open" request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenPlan {
    /// Start `argv` detached in the container with id `container`.
    Run { container: String, argv: Vec<String> },
    /// No running Firefox desktop app: the dock offers to start one.
    NoBrowser,
    /// The link may not be opened.
    Refused(LinkProblem),
}

/// Decide how to open `url` given the containers the engine lists. A refused link is refused whether or not a browser
/// runs.
pub fn plan_open(url: &str, containers: &[ContainerSummary]) -> OpenPlan {
    let link = match check_link(url) {
        Ok(link) => link,
        Err(problem) => return OpenPlan::Refused(problem),
    };
    match firefox_container(containers) {
        Some(container) => OpenPlan::Run { container: container.id.clone(), argv: browser_argv(link) },
        None => OpenPlan::NoBrowser,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::desktop_access::LABEL_DESKTOP;

    fn app(id: &str, name: &str, app: &str, state: &str, on_desktop: bool) -> ContainerSummary {
        let mut labels = BTreeMap::from([(LABEL_APP.to_owned(), app.to_owned())]);
        if on_desktop {
            labels.insert(LABEL_DESKTOP.to_owned(), "1".to_owned());
        }
        ContainerSummary {
            id: id.to_owned(),
            names: vec![format!("/{name}")],
            image: "myvm/app-firefox:abc".to_owned(),
            state: state.to_owned(),
            status: String::new(),
            ports: Vec::new(),
            labels,
            mounts: Vec::new(),
        }
    }

    #[test]
    fn good_web_links_pass_and_come_back_trimmed() {
        assert_eq!(check_link("http://localhost:8080/"), Ok("http://localhost:8080/"));
        assert_eq!(check_link("  https://example.test/a?b=c#d  "), Ok("https://example.test/a?b=c#d"));
        assert_eq!(check_link("HTTP://LOCALHOST/"), Ok("HTTP://LOCALHOST/"), "the scheme is not case sensitive");
    }

    #[test]
    fn other_schemes_and_empty_hosts_are_refused() {
        for bad in ["javascript:alert(1)", "file:///etc/passwd", "ftp://host/", "localhost:8080", "http://", "https:///x"] {
            assert_eq!(check_link(bad), Err(LinkProblem::NotWebLink), "{bad}");
        }
        assert_eq!(check_link("   "), Err(LinkProblem::Empty));
    }

    #[test]
    fn a_space_or_a_control_character_is_refused() {
        assert_eq!(check_link("http://example.test/a b"), Err(LinkProblem::HasSpace));
        assert_eq!(check_link("http://example.test/\ttab"), Err(LinkProblem::HasSpace));
        assert_eq!(check_link("http://example.test/\nnewline"), Err(LinkProblem::HasSpace));
        assert_eq!(check_link("http://example.test/\u{7}bell"), Err(LinkProblem::HasSpace));
    }

    #[test]
    fn a_link_longer_than_the_limit_is_refused() {
        let at_limit = format!("http://x/{}", "a".repeat(MAX_LINK_BYTES - "http://x/".len()));
        assert_eq!(at_limit.len(), MAX_LINK_BYTES);
        assert!(check_link(&at_limit).is_ok());
        let over = format!("{at_limit}a");
        assert_eq!(check_link(&over), Err(LinkProblem::TooLong));
    }

    #[test]
    fn the_browser_is_the_running_firefox_app_on_the_desktop() {
        let containers = vec![
            app("c-web", "myvm-nginx", "nginx", "running", false),
            app("c-ff-stopped", "myvm-firefox-old", BROWSER_APP, "exited", true),
            app("c-ff-off-desktop", "firefox-plain", BROWSER_APP, "running", false),
            app("c-ff", "myvm-firefox", BROWSER_APP, "running", true),
        ];
        assert_eq!(firefox_container(&containers).map(|c| c.id.as_str()), Some("c-ff"));
    }

    #[test]
    fn with_no_running_firefox_there_is_no_browser() {
        assert!(firefox_container(&[]).is_none());
        let only_stopped = vec![app("c", "myvm-firefox", BROWSER_APP, "exited", true)];
        assert!(firefox_container(&only_stopped).is_none());
    }

    #[test]
    fn two_running_firefox_apps_give_the_first_by_name_every_time() {
        let containers = vec![
            app("c-b", "myvm-firefox-2", BROWSER_APP, "running", true),
            app("c-a", "myvm-firefox", BROWSER_APP, "running", true),
        ];
        assert_eq!(firefox_container(&containers).map(|c| c.id.as_str()), Some("c-a"));
        let reversed: Vec<_> = containers.into_iter().rev().collect();
        assert_eq!(firefox_container(&reversed).map(|c| c.id.as_str()), Some("c-a"));
    }

    #[test]
    fn the_argv_is_the_program_and_the_link_as_two_elements() {
        assert_eq!(browser_argv("http://a/?x=1&y=2"), vec!["firefox".to_owned(), "http://a/?x=1&y=2".to_owned()]);
    }

    #[test]
    fn a_plan_runs_firefox_by_container_id_with_the_checked_link() {
        let containers = vec![app("c-ff", "myvm-firefox", BROWSER_APP, "running", true)];
        assert_eq!(
            plan_open("http://localhost:8082/", &containers),
            OpenPlan::Run { container: "c-ff".to_owned(), argv: vec!["firefox".to_owned(), "http://localhost:8082/".to_owned()] }
        );
    }

    #[test]
    fn a_plan_without_a_browser_says_so() {
        assert_eq!(plan_open("http://localhost:8082/", &[]), OpenPlan::NoBrowser);
    }

    #[test]
    fn a_refused_link_is_refused_even_when_a_browser_runs() {
        let containers = vec![app("c-ff", "myvm-firefox", BROWSER_APP, "running", true)];
        assert_eq!(plan_open("javascript:void(0)", &containers), OpenPlan::Refused(LinkProblem::NotWebLink));
        assert_eq!(plan_open("http://a b/", &[]), OpenPlan::Refused(LinkProblem::HasSpace));
    }
}
