//! The few things the shared UI must ask its host platform to do: open a URL in the browser and
//! open a terminal running a shell in a container.
//!
//! Those are platform code (the Windows manager opens `explorer` and a console window), so the host
//! installs them once at startup with [`install`] and the UI calls the wrappers [`open_url`] and
//! [`open_shell`]. Until a host has installed them, [`open_url`] does nothing and [`open_shell`]
//! returns an `Unsupported` error that the UI shows to the user.

use std::io;
use std::sync::OnceLock;

/// Open a terminal running `cmd` (or the container's default shell) in `container` on `engine`.
/// `title` names the terminal window or tab.
pub type OpenShellFn = fn(engine: &str, container: &str, cmd: Option<&[String]>, title: &str) -> io::Result<()>;

/// The platform functions the shared UI calls. Plain function pointers, so a host passes its own
/// free functions without a trait object or a lifetime.
#[derive(Clone, Copy)]
pub struct HostActions {
    /// Open `url` in the user's browser.
    pub open_url: fn(&str),
    /// Open a terminal in a container. See [`OpenShellFn`].
    pub open_shell: OpenShellFn,
    /// Make the desktop ready before an app that draws on it starts: the desktop container runs and its
    /// compositor answers. The argument is the engine's API port. An error is shown to the user.
    pub prepare_desktop: fn(u16) -> Result<(), String>,
    /// Show the desktop window, where the apps draw.
    pub show_desktop: fn(),
    /// Whether the desktop is turned on, so an app can draw on it. The Windows manager answers with the
    /// engine's setting; the Linux dock runs on the desktop, so it answers yes.
    pub desktop_available: fn() -> bool,
}

static HOST: OnceLock<HostActions> = OnceLock::new();

/// Install the host's actions for the rest of the process. The first install wins; a later call is
/// ignored, so a host should install once, before it draws its first frame.
pub fn install(actions: HostActions) {
    install_in(&HOST, actions);
}

/// Open `url` in the browser through the installed host. Does nothing if no host is installed.
pub fn open_url(url: &str) {
    open_url_in(&HOST, url);
}

/// Open a terminal in `container` through the installed host. Without a host it returns an
/// `Unsupported` error rather than pretending a window opened.
pub fn open_shell(engine: &str, container: &str, cmd: Option<&[String]>, title: &str) -> io::Result<()> {
    open_shell_in(&HOST, engine, container, cmd, title)
}

/// Make the desktop ready for an app on the engine at `api_port`, through the installed host. Without a
/// host there is no desktop to prepare, so this succeeds.
pub fn prepare_desktop(api_port: u16) -> Result<(), String> {
    prepare_desktop_in(&HOST, api_port)
}

/// Show the desktop window through the installed host. Does nothing without a host.
pub fn show_desktop() {
    show_desktop_in(&HOST);
}

/// Whether the desktop is turned on through the installed host. Without a host there is no desktop, so
/// this is `false`.
pub fn desktop_available() -> bool {
    desktop_available_in(&HOST)
}

// The `*_in` functions take the slot as a parameter so the tests can use their own slot. The
// global `HOST` can be set only once per process, so the tests never touch it.

fn install_in(slot: &OnceLock<HostActions>, actions: HostActions) {
    let _ = slot.set(actions);
}

fn open_url_in(slot: &OnceLock<HostActions>, url: &str) {
    if let Some(host) = slot.get() {
        (host.open_url)(url);
    }
}

fn open_shell_in(
    slot: &OnceLock<HostActions>,
    engine: &str,
    container: &str,
    cmd: Option<&[String]>,
    title: &str,
) -> io::Result<()> {
    match slot.get() {
        Some(host) => (host.open_shell)(engine, container, cmd, title),
        None => Err(io::Error::new(io::ErrorKind::Unsupported, "no host is installed to open a terminal")),
    }
}

fn prepare_desktop_in(slot: &OnceLock<HostActions>, api_port: u16) -> Result<(), String> {
    match slot.get() {
        Some(host) => (host.prepare_desktop)(api_port),
        None => Ok(()),
    }
}

fn show_desktop_in(slot: &OnceLock<HostActions>) {
    if let Some(host) = slot.get() {
        (host.show_desktop)();
    }
}

fn desktop_available_in(slot: &OnceLock<HostActions>) -> bool {
    slot.get().is_some_and(|host| (host.desktop_available)())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Calls the fakes below record, in order: `url:<url>` and `shell:<engine>|<container>|<cmd>|<title>`.
    static CALLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn record_url(url: &str) {
        CALLS.lock().unwrap().push(format!("url:{url}"));
    }

    fn record_shell(engine: &str, container: &str, cmd: Option<&[String]>, title: &str) -> io::Result<()> {
        let cmd = cmd.map(|words| words.join(" ")).unwrap_or_default();
        CALLS.lock().unwrap().push(format!("shell:{engine}|{container}|{cmd}|{title}"));
        Ok(())
    }

    fn refuse_everything(_: &str) {
        panic!("a second install must not replace the first host");
    }

    #[test]
    fn without_a_host_the_wrappers_do_nothing_and_say_so() {
        let slot = OnceLock::new();
        open_url_in(&slot, "https://example.test/");
        let err = open_shell_in(&slot, "docker", "web", None, "web").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }

    /// Desktop calls the fakes below record, in order: `prepare:<port>` and `show`.
    static DESKTOP_CALLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn record_prepare(api_port: u16) -> Result<(), String> {
        DESKTOP_CALLS.lock().unwrap().push(format!("prepare:{api_port}"));
        if api_port == 0 { Err("the desktop is off".to_owned()) } else { Ok(()) }
    }

    fn record_show() {
        DESKTOP_CALLS.lock().unwrap().push("show".to_owned());
    }

    #[test]
    fn without_a_host_the_desktop_needs_nothing_and_an_installed_host_gets_the_calls() {
        let slot = OnceLock::new();
        assert_eq!(prepare_desktop_in(&slot, 2375), Ok(()), "no host means no desktop to prepare");
        show_desktop_in(&slot);

        install_in(
            &slot,
            HostActions {
                open_url: record_url,
                open_shell: record_shell,
                prepare_desktop: record_prepare,
                show_desktop: record_show,
                desktop_available: || true,
            },
        );
        DESKTOP_CALLS.lock().unwrap().clear();
        assert_eq!(prepare_desktop_in(&slot, 2375), Ok(()));
        assert_eq!(prepare_desktop_in(&slot, 0), Err("the desktop is off".to_owned()));
        show_desktop_in(&slot);
        assert_eq!(*DESKTOP_CALLS.lock().unwrap(), vec!["prepare:2375", "prepare:0", "show"]);
    }

    #[test]
    fn an_installed_host_receives_the_calls_and_the_first_install_wins() {
        let slot = OnceLock::new();
        install_in(
            &slot,
            HostActions {
                open_url: record_url,
                open_shell: record_shell,
                prepare_desktop: |_| Ok(()),
                show_desktop: || {},
                desktop_available: || true,
            },
        );
        // A later install must be ignored: the wrappers still reach the first host.
        install_in(
            &slot,
            HostActions {
                open_url: refuse_everything,
                open_shell: |_, _, _, _| Err(io::Error::other("the second host must not be called")),
                prepare_desktop: |_| Err("the second host must not be called".to_owned()),
                show_desktop: || panic!("the second host must not be called"),
                desktop_available: || panic!("the second host must not be called"),
            },
        );

        CALLS.lock().unwrap().clear();
        open_url_in(&slot, "https://example.test/");
        let words = vec!["sh".to_owned(), "-l".to_owned()];
        open_shell_in(&slot, "docker", "web", Some(&words), "web shell").unwrap();
        open_shell_in(&slot, "docker", "db", None, "db").unwrap();

        assert_eq!(
            *CALLS.lock().unwrap(),
            vec![
                "url:https://example.test/".to_owned(),
                "shell:docker|web|sh -l|web shell".to_owned(),
                "shell:docker|db||db".to_owned(),
            ]
        );
    }

    fn desktop_off() -> bool {
        false
    }

    fn desktop_on() -> bool {
        true
    }

    #[test]
    fn desktop_availability_is_off_without_a_host_and_follows_the_installed_host() {
        let empty = OnceLock::new();
        assert!(!desktop_available_in(&empty), "no host means no desktop");

        let off = OnceLock::new();
        install_in(
            &off,
            HostActions {
                open_url: record_url,
                open_shell: record_shell,
                prepare_desktop: |_| Ok(()),
                show_desktop: || {},
                desktop_available: desktop_off,
            },
        );
        assert!(!desktop_available_in(&off));

        let on = OnceLock::new();
        install_in(
            &on,
            HostActions {
                open_url: record_url,
                open_shell: record_shell,
                prepare_desktop: |_| Ok(()),
                show_desktop: || {},
                desktop_available: desktop_on,
            },
        );
        assert!(desktop_available_in(&on));
    }
}
