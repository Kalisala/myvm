//! The display window's state as the VM process reports it. The app's IPC sends it inside the live
//! status, and the desktop UI reads it; the JSON form (`{"state":"hidden"}` or
//! `{"state":"visible","width":…,"height":…}`) is part of the IPC wire format, so keep it as it is.

use serde::{Deserialize, Serialize};

/// Display window state reported in `VmLiveStatus::display`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DisplayStatus {
    Hidden,
    Visible { width: u32, height: u32 },
}
