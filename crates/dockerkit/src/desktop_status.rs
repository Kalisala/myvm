//! What the desktop container is doing, as the CLI and the Docker panel show it. The functions
//! that read it from the engine stay in the app's `docker::desktop` module.

use std::fmt;

/// What the desktop is doing, as `myvm docker desktop status` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopStatus {
    /// The desktop image is not on the engine yet.
    NotBuilt,
    /// The image is there, but the desktop container is not running.
    Stopped,
    /// The container runs, but its Wayland socket is not there yet.
    Starting,
    /// The compositor's socket exists, so apps can connect.
    Ready,
    /// The engine could not say. The text says why.
    Failed(String),
}

impl fmt::Display for DesktopStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotBuilt => f.write_str("not built yet (the first start builds it)"),
            Self::Stopped => f.write_str("stopped"),
            Self::Starting => f.write_str("starting"),
            Self::Ready => f.write_str("ready"),
            Self::Failed(reason) => write!(f, "failed: {reason}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_text_reads_well_in_the_cli() {
        assert_eq!(DesktopStatus::NotBuilt.to_string(), "not built yet (the first start builds it)");
        assert_eq!(DesktopStatus::Ready.to_string(), "ready");
        assert_eq!(DesktopStatus::Failed("boom".into()).to_string(), "failed: boom");
    }
}
