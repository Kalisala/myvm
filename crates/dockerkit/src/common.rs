//! Plain values shared by the Docker code: the setup stages, the progress events that long
//! operations report, the options for a new engine and the defaults for one. Nothing here needs
//! Windows, a VM or the IPC, so a Linux front end can use them as they are.

use std::path::PathBuf;

/// Name of the engine VM folder and VM when none is given.
pub const DEFAULT_VM_NAME: &str = "docker";
pub const DEFAULT_DISK_BYTES: u64 = 32 << 30;
pub const DEFAULT_RAM_MIB: u64 = 4096;
pub const DEFAULT_VCPUS: u32 = 2;
pub const DEFAULT_API_PORT: u16 = 2375;
/// The in-desktop Docker manager's container (doc section 3.9). It is shared by the dock and the file tools.
pub const DOCK_CONTAINER: &str = "myvm-dock";

/// One step of setup, in order. The manager's stepper shows these four.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Fetch and verify the pinned base image (or reuse the cached copy).
    Download,
    /// Copy the image into the VM folder, grow the disk and write the configuration seed.
    Prepare,
    /// First boot: the guest installs Docker and reports ready.
    Install,
    /// Setup is complete.
    Ready,
}

impl Stage {
    /// Position of the stage in setup order, from 0 (download) to 3 (ready).
    pub fn index(self) -> usize {
        self as usize
    }
}

/// Progress from the long-running Docker operations. The app's CLI prints it; the manager's
/// Docker panel turns it into its stepper, progress bar and log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DockerProgress {
    /// A setup step has started.
    Stage(Stage),
    /// Base-image download progress, reported about every 5 % (or every 16 MiB when the size is unknown).
    Download { done: u64, total: Option<u64> },
    /// A status line for the user. The CLI prints it on stdout.
    Info(String),
    /// A diagnostic line. The CLI prints it on stderr.
    Log(String),
}

/// Parsed `docker create` options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateOpts {
    pub name: String,
    pub disk_bytes: u64,
    pub ram_mib: u64,
    pub vcpus: u32,
    pub api_port: u16,
    /// A local qcow2 to use instead of the downloaded Alpine image (not hash-checked).
    pub image: Option<PathBuf>,
    pub force: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_follow_setup_order() {
        assert_eq!(
            [Stage::Download, Stage::Prepare, Stage::Install, Stage::Ready].map(Stage::index),
            [0, 1, 2, 3]
        );
    }
}
