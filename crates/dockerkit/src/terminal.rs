//! Terminals in a container, opened on the desktop (doc sections 3.6 and 3.9).
//!
//! A terminal is `foot` running in the desktop container, and `foot` runs `docker exec -it` into the
//! target container. The argv and the environment are pure builders, tested here without an engine.
//! [`open_terminal`] starts the window through the engine's exec API. The Windows manager and the
//! Linux dock both open terminals this way.

use crate::api;

/// Name of the desktop container.
pub const DESKTOP_CONTAINER: &str = "myvm-desktop";
/// Where the desktop container sees its runtime directory and the Wayland socket.
pub const DESKTOP_RUN_DIR: &str = "/run/myvm";

/// The argv that a terminal window runs on the desktop: `foot` with a shell that is `docker exec -it`
/// into `container`. The container name is a single argument, never part of a shell string.
pub fn terminal_argv(container: &str) -> Vec<String> {
    terminal_argv_with(container, None)
}

/// Like [`terminal_argv`], but the program is `cmd` (a program and its arguments, never a shell string)
/// instead of `sh`. `None`, or an empty list, runs `sh`.
pub fn terminal_argv_with(container: &str, cmd: Option<&[String]>) -> Vec<String> {
    let mut argv: Vec<String> =
        ["foot", "-e", "docker", "exec", "-it", container].into_iter().map(str::to_owned).collect();
    match cmd.filter(|words| !words.is_empty()) {
        Some(words) => argv.extend(words.iter().cloned()),
        None => argv.push("sh".to_owned()),
    }
    argv
}

/// The environment a terminal needs to reach the desktop's compositor.
pub fn terminal_env() -> Vec<String> {
    vec![format!("XDG_RUNTIME_DIR={DESKTOP_RUN_DIR}/wl"), "WAYLAND_DISPLAY=wayland-0".to_owned()]
}

/// Open a terminal window on the desktop, attached to `container`, running its shell. The exec is
/// detached, so the window belongs to the desktop and this call returns once the engine has started it.
pub fn open_terminal(port: u16, container: &str) -> Result<(), String> {
    open_terminal_with(port, container, None)
}

/// Like [`open_terminal`], but runs `cmd` in the container instead of the shell.
pub fn open_terminal_with(port: u16, container: &str, cmd: Option<&[String]>) -> Result<(), String> {
    if !api::valid_container_ref(container) {
        return Err(format!("'{container}' is not a container name or id"));
    }
    api::exec_start_detached(port, DESKTOP_CONTAINER, &terminal_argv_with(container, cmd), &terminal_env())
        .map(|_| ())
        .map_err(|e| format!("open a terminal on the desktop: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_argv_passes_the_container_as_one_argument() {
        let argv = terminal_argv("web;rm -rf /");
        assert_eq!(argv, ["foot", "-e", "docker", "exec", "-it", "web;rm -rf /", "sh"]);
        assert!(!argv.iter().any(|a| a == "-c"), "no shell string is built");
    }

    #[test]
    fn terminal_env_reaches_the_compositor_socket() {
        assert_eq!(terminal_env(), ["XDG_RUNTIME_DIR=/run/myvm/wl", "WAYLAND_DISPLAY=wayland-0"]);
    }

    #[test]
    fn open_terminal_refuses_a_bad_container_before_contacting_the_engine() {
        // Port 1 is never open, so an attempt to connect would fail with a different message.
        let err = open_terminal(1, "bad name").unwrap_err();
        assert!(err.contains("not a container name or id"), "{err}");
    }

    #[test]
    fn terminal_argv_with_runs_the_given_program_and_arguments() {
        let words = vec!["python3".to_owned(), "-i".to_owned()];
        let argv = terminal_argv_with("web", Some(&words));
        assert_eq!(argv, ["foot", "-e", "docker", "exec", "-it", "web", "python3", "-i"]);
    }

    #[test]
    fn terminal_argv_with_falls_back_to_the_shell_without_a_program() {
        let expected = ["foot", "-e", "docker", "exec", "-it", "web", "sh"];
        assert_eq!(terminal_argv_with("web", None), expected);
        assert_eq!(terminal_argv_with("web", Some(&[])), expected);
    }

    #[test]
    fn open_terminal_with_refuses_a_bad_container_before_contacting_the_engine() {
        let words = vec!["sh".to_owned()];
        let err = open_terminal_with(1, "bad name", Some(&words)).unwrap_err();
        assert!(err.contains("not a container name or id"), "{err}");
    }
}
