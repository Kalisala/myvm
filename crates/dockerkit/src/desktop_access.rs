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
/// Label on the desktop container: `1` when its Chinese input add-on (fcitx5) is installed. App containers
/// read it from the desktop container to decide whether to get the input method's variables.
pub const LABEL_DESKTOP_IME: &str = "io.myvm.desktop.ime";
/// Label on the desktop container: `1` when it has the sound device (`/dev/snd`) and runs PulseAudio (phase 5a).
pub const LABEL_DESKTOP_AUDIO: &str = "io.myvm.desktop.audio";
/// The PulseAudio socket as the desktop container sees it: in its runtime directory, next to the Wayland socket.
pub const DESKTOP_PULSE_SOCKET: &str = "/run/myvm/pulse/native";
/// The same socket inside an app container, where the runtime volume is mounted at [`APP_RUN_DIR`].
pub const APP_PULSE_SOCKET: &str = "/tmp/myvm-desktop/pulse/native";
/// The environment entry that points libpulse (Firefox, Chromium, VLC) at the desktop's sound server. With no sound
/// server the socket is absent, so libpulse fails at once and the app falls back, as it does without this entry.
pub const APP_PULSE_ENV: &str = "PULSE_SERVER=unix:/tmp/myvm-desktop/pulse/native";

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
/// when `x11` is on, and then `DISPLAY` is set too. Without the input method add-on, see [`desktop_access_with`].
pub fn desktop_access(x11: bool) -> DesktopAccess {
    desktop_access_with(x11, false)
}

/// [`desktop_access`] with the Chinese input add-on. When `ime` is on, the toolkits are told to use the
/// fcitx input method (`GTK_IM_MODULE`, `QT_IM_MODULE`, `XMODIFIERS`), so text typed into a GTK or Qt app goes
/// through fcitx5. The add-on is installed in the desktop image by its `IME` build argument.
pub fn desktop_access_with(x11: bool, ime: bool) -> DesktopAccess {
    let mut volumes = vec![(RUN_VOLUME.to_owned(), APP_RUN_DIR.to_owned())];
    let mut env = vec![
        format!("XDG_RUNTIME_DIR={APP_XDG_RUNTIME_DIR}"),
        "WAYLAND_DISPLAY=wayland-0".to_owned(),
        "MOZ_ENABLE_WAYLAND=1".to_owned(),
        APP_PULSE_ENV.to_owned(),
    ];
    if x11 {
        volumes.push((X11_VOLUME.to_owned(), X11_DIR.to_owned()));
        env.push("DISPLAY=:0".to_owned());
    }
    if ime {
        env.extend(IME_ENV.iter().map(|entry| (*entry).to_owned()));
    }
    DesktopAccess { volumes, env, shm_size: APP_SHM_BYTES }
}

/// The input method variables of an app container when the Chinese input add-on is on.
pub const IME_ENV: [&str; 3] = ["GTK_IM_MODULE=fcitx", "QT_IM_MODULE=fcitx", "XMODIFIERS=@im=fcitx"];

/// Give `spec` the access of [`desktop_access`]: its mounts, environment, shared memory and the
/// `io.myvm.desktop=1` label. Anything the spec already sets keeps its value. A mount or variable
/// already there is not added twice, and shared memory keeps the larger size.
pub fn apply_desktop_access(spec: &mut ContainerSpec, x11: bool) {
    apply_desktop_access_with(spec, x11, false);
}

/// [`apply_desktop_access`] with the Chinese input add-on, see [`desktop_access_with`].
pub fn apply_desktop_access_with(spec: &mut ContainerSpec, x11: bool, ime: bool) {
    let access = desktop_access_with(x11, ime);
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
            [
                "XDG_RUNTIME_DIR=/tmp/myvm-desktop/wl",
                "WAYLAND_DISPLAY=wayland-0",
                "MOZ_ENABLE_WAYLAND=1",
                "PULSE_SERVER=unix:/tmp/myvm-desktop/pulse/native",
            ]
        );
        assert_eq!(wayland.shm_size, 1 << 30);

        let x11 = desktop_access(true);
        assert_eq!(x11.volumes.len(), 2);
        assert_eq!(x11.volumes[1], ("myvm-desktop-x11".to_owned(), "/tmp/.X11-unix".to_owned()));
        assert!(x11.env.contains(&"DISPLAY=:0".to_owned()));
        assert!(!wayland.env.iter().any(|e| e.starts_with("DISPLAY=")));
    }

    #[test]
    fn the_pulse_socket_is_in_the_shared_runtime_volume_for_both_sides() {
        // The desktop's socket and the app's env point at the same file in the one volume, so no mount is added for sound.
        assert_eq!(APP_PULSE_ENV, format!("PULSE_SERVER=unix:{APP_PULSE_SOCKET}"));
        assert_eq!(APP_PULSE_SOCKET, format!("{APP_RUN_DIR}/pulse/native"));
        assert_eq!(DESKTOP_PULSE_SOCKET, "/run/myvm/pulse/native");
        assert_eq!(desktop_access(false).volumes.len(), 1, "sound adds no mount");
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

    #[test]
    fn the_input_method_variables_are_added_only_when_ime_is_on() {
        let off = desktop_access_with(false, false);
        assert_eq!(off, desktop_access(false), "the old recipe is the ime-off recipe");
        assert!(!off.env.iter().any(|e| e.starts_with("GTK_IM_MODULE") || e.starts_with("XMODIFIERS")));

        let on = desktop_access_with(false, true);
        for wanted in ["GTK_IM_MODULE=fcitx", "QT_IM_MODULE=fcitx", "XMODIFIERS=@im=fcitx"] {
            assert!(on.env.contains(&wanted.to_owned()), "{wanted} missing from {:?}", on.env);
        }
        assert_eq!(on.env.len(), off.env.len() + 3);
        assert_eq!(on.volumes, off.volumes, "input does not change the mounts");
        assert_eq!(on.shm_size, off.shm_size);
    }

    #[test]
    fn applying_the_input_method_keeps_what_the_spec_sets_and_is_idempotent() {
        let mut spec = ContainerSpec {
            name: "app".into(),
            image: "alpine".into(),
            env: vec!["QT_IM_MODULE=ibus".into()],
            ..Default::default()
        };
        apply_desktop_access_with(&mut spec, false, true);
        assert!(spec.env.contains(&"QT_IM_MODULE=ibus".to_owned()), "the spec's own value wins");
        assert!(!spec.env.contains(&"QT_IM_MODULE=fcitx".to_owned()));
        assert!(spec.env.contains(&"GTK_IM_MODULE=fcitx".to_owned()));
        let once = spec.clone();
        apply_desktop_access_with(&mut spec, false, true);
        assert_eq!(spec, once);

        // The old entry point adds no input method variables.
        let mut plain = ContainerSpec { name: "app".into(), image: "alpine".into(), ..Default::default() };
        apply_desktop_access(&mut plain, false);
        assert!(!plain.env.iter().any(|e| e.starts_with("GTK_IM_MODULE")));
    }
}
