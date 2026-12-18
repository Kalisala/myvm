//! What a container needs to draw on the MyVM desktop (doc section 3.4): its mounts, environment and
//! shared memory. Pure data, with no engine call and no platform code, so the Linux dock and the
//! Windows manager share it. The desktop container's own spec stays in the app's `docker::desktop`.

use super::api::ContainerSpec;

/// Label on the desktop container, and on every app container that draws on the desktop.
pub const LABEL_DESKTOP: &str = "io.myvm.desktop";
/// Named volume with the desktop's runtime directory: the compositor's Wayland socket lives in it.
pub const RUN_VOLUME: &str = "myvm-desktop-run";
/// Named volume with the X11 socket directory, shared with other containers when X11 is on.
pub const X11_VOLUME: &str = "myvm-desktop-x11";
/// The X11 socket directory, in the desktop and in the apps that share it.
pub const X11_DIR: &str = "/tmp/.X11-unix";
/// Where the runtime volume appears inside an app container.
pub const APP_RUN_DIR: &str = "/tmp/myvm-desktop";
/// The Wayland directory inside an app container: `XDG_RUNTIME_DIR` points here.
pub const APP_XDG_RUNTIME_DIR: &str = "/tmp/myvm-desktop/wl";
/// Shared memory for an app container. Firefox and Chromium crash with the 64 MiB default.
pub const APP_SHM_BYTES: u64 = 1 << 30;

/// What a GUI container needs to draw on the desktop (doc section 3.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopAccess {
    /// Named volumes: `(volume, container path)`.
    pub volumes: Vec<(String, String)>,
    /// Environment entries.
    pub env: Vec<String>,
    /// Size of `/dev/shm` in bytes.
    pub shm_size: u64,
}

/// The access recipe for a GUI container. The Wayland directory is always shared. X11 is shared only
/// when `x11` is on, and then `DISPLAY` is set too.
pub fn desktop_access(x11: bool) -> DesktopAccess {
    let mut volumes = vec![(RUN_VOLUME.to_owned(), APP_RUN_DIR.to_owned())];
    let mut env = vec![
        format!("XDG_RUNTIME_DIR={APP_XDG_RUNTIME_DIR}"),
        "WAYLAND_DISPLAY=wayland-0".to_owned(),
        "MOZ_ENABLE_WAYLAND=1".to_owned(),
    ];
    if x11 {
        volumes.push((X11_VOLUME.to_owned(), X11_DIR.to_owned()));
        env.push("DISPLAY=:0".to_owned());
    }
    DesktopAccess { volumes, env, shm_size: APP_SHM_BYTES }
}

/// Give `spec` the access of [`desktop_access`]: its mounts, environment, shared memory and the
/// `io.myvm.desktop=1` label. Anything the spec already sets keeps its value. A mount or variable
/// already there is not added twice, and shared memory keeps the larger size.
pub fn apply_desktop_access(spec: &mut ContainerSpec, x11: bool) {
    let access = desktop_access(x11);
    for (volume, target) in access.volumes {
        if !spec.volumes.iter().any(|(_, existing)| *existing == target) {
            spec.volumes.push((volume, target));
        }
    }
    for entry in access.env {
        if !spec.env.iter().any(|existing| env_key(existing) == env_key(&entry)) {
            spec.env.push(entry);
        }
    }
    spec.shm_size = Some(spec.shm_size.map_or(access.shm_size, |size| size.max(access.shm_size)));
    spec.labels.insert(LABEL_DESKTOP.to_owned(), "1".to_owned());
}

/// The name part of a `NAME=value` environment entry.
fn env_key(entry: &str) -> &str {
    entry.split_once('=').map_or(entry, |(key, _)| key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_for_apps_shares_the_wayland_directory_and_x11_only_when_on() {
        let wayland = desktop_access(false);
        assert_eq!(wayland.volumes, vec![("myvm-desktop-run".to_owned(), "/tmp/myvm-desktop".to_owned())]);
        assert_eq!(
            wayland.env,
            ["XDG_RUNTIME_DIR=/tmp/myvm-desktop/wl", "WAYLAND_DISPLAY=wayland-0", "MOZ_ENABLE_WAYLAND=1"]
        );
        assert_eq!(wayland.shm_size, 1 << 30);

        let x11 = desktop_access(true);
        assert_eq!(x11.volumes.len(), 2);
        assert_eq!(x11.volumes[1], ("myvm-desktop-x11".to_owned(), "/tmp/.X11-unix".to_owned()));
        assert!(x11.env.contains(&"DISPLAY=:0".to_owned()));
        assert!(!wayland.env.iter().any(|e| e.starts_with("DISPLAY=")));
    }

    #[test]
    fn applying_access_adds_mounts_env_shm_and_label_without_overriding() {
        let mut spec = ContainerSpec {
            name: "app".into(),
            image: "alpine".into(),
            env: vec!["WAYLAND_DISPLAY=custom-0".into()],
            shm_size: Some(2 << 30),
            ..Default::default()
        };
        apply_desktop_access(&mut spec, true);
        assert_eq!(spec.env.iter().filter(|e| e.starts_with("WAYLAND_DISPLAY=")).count(), 1);
        assert!(spec.env.contains(&"WAYLAND_DISPLAY=custom-0".to_owned()), "the spec's own value wins");
        assert!(spec.env.contains(&"DISPLAY=:0".to_owned()));
        assert_eq!(spec.shm_size, Some(2 << 30), "the larger shared memory is kept");
        assert_eq!(spec.labels.get("io.myvm.desktop").map(String::as_str), Some("1"));

        // Applying twice changes nothing more.
        let once = spec.clone();
        apply_desktop_access(&mut spec, true);
        assert_eq!(spec, once);

        let mut plain = ContainerSpec { name: "app".into(), image: "alpine".into(), ..Default::default() };
        apply_desktop_access(&mut plain, false);
        assert_eq!(plain.shm_size, Some(1 << 30));
        assert_eq!(plain.volumes.len(), 1);
    }
}
