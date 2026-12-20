//! The curated one-click app catalogue ([`CATALOGUE`]), and the defaults for running any image
//! ([`custom_spec`]). Both produce an [`AppLaunch`], which [`super::run::run_app`] starts.
//!
//! To add an app, append an [`AppTemplate`] to `CATALOGUE`. Use image tags that exist upstream,
//! and prefer the small `-alpine` or `-slim` variants. Every app is reachable only from this PC:
//! MyVM forwards published ports to `127.0.0.1`, so authentication can be relaxed for local use
//! where a comment says so.

use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::hash::{BuildHasher, Hasher};
use std::net::TcpListener;

use crate::api::{self, ContainerSpec, ImageInfo, PortMap, Proto};
use crate::appimage::{gui_dockerfile, gui_image_tag};
use crate::desktop_access::{LABEL_DESKTOP_IME, apply_desktop_access_with};
use crate::terminal::DESKTOP_CONTAINER;

/// How the UI opens a running app. Static form, for the catalogue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenSpec {
    /// Open `scheme://localhost:<host port><path>`. `container_port` must be one of the app's ports.
    Browser { container_port: u16, scheme: &'static str, path: &'static str },
    /// Attach an interactive console that runs `cmd` in the container.
    Shell { cmd: &'static [&'static str] },
    /// Show the app's window on the MyVM desktop, where `cmd` runs. Only a GUI app has this (see [`GuiSpec`]).
    Desktop { cmd: &'static [&'static str] },
    /// Nothing to open; the hint says how to connect.
    None,
}

/// [`OpenSpec`] with owned strings, as it is stored on a container and read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Open {
    Browser { container_port: u16, scheme: String, path: String },
    Shell { cmd: Vec<String> },
    Desktop { cmd: Vec<String> },
    None,
}

impl From<OpenSpec> for Open {
    fn from(spec: OpenSpec) -> Self {
        match spec {
            OpenSpec::Browser { container_port, scheme, path } => {
                Self::Browser { container_port, scheme: scheme.to_owned(), path: path.to_owned() }
            }
            OpenSpec::Shell { cmd } => Self::Shell { cmd: cmd.iter().map(|s| (*s).to_owned()).collect() },
            OpenSpec::Desktop { cmd } => Self::Desktop { cmd: cmd.iter().map(|s| (*s).to_owned()).collect() },
            OpenSpec::None => Self::None,
        }
    }
}

impl Open {
    /// The label value stored under `io.myvm.open`: `none`, `browser:<scheme>:<port>:<path>` or
    /// `shell:<JSON array>`.
    pub fn to_label(&self) -> String {
        match self {
            Self::None => "none".to_owned(),
            Self::Browser { container_port, scheme, path } => format!("browser:{scheme}:{container_port}:{path}"),
            Self::Shell { cmd } => format!("shell:{}", serde_json::to_string(cmd).unwrap_or_else(|_| "[]".to_owned())),
            Self::Desktop { cmd } => format!("desktop:{}", serde_json::to_string(cmd).unwrap_or_else(|_| "[]".to_owned())),
        }
    }

    /// Read a label value written by [`Open::to_label`].
    pub fn from_label(text: &str) -> Option<Self> {
        if text == "none" {
            return Some(Self::None);
        }
        if let Some(rest) = text.strip_prefix("browser:") {
            let mut parts = rest.splitn(3, ':');
            let scheme = parts.next()?;
            let container_port = parts.next()?.parse().ok()?;
            let path = parts.next()?;
            return Some(Self::Browser { container_port, scheme: scheme.to_owned(), path: path.to_owned() });
        }
        if let Some(json) = text.strip_prefix("desktop:") {
            return serde_json::from_str(json).ok().map(|cmd| Self::Desktop { cmd });
        }
        let json = text.strip_prefix("shell:")?;
        serde_json::from_str(json).ok().map(|cmd| Self::Shell { cmd })
    }
}

/// An environment variable of an app. A variable with `prompt` is asked for in the UI; the value
/// the user gives (or `default` when they give none) goes into the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvVar {
    pub name: &'static str,
    pub default: &'static str,
    /// The question shown to the user. `None` means the variable is fixed to `default`.
    pub prompt: Option<&'static str>,
    /// Shown masked in the UI and included in the connection hint.
    pub secret: bool,
    /// With an empty `default`, generate a random value (for passwords).
    pub random: bool,
}

/// What a GUI app adds to its catalogue entry. Its image is built from the running desktop image with
/// `packages` installed (see [`super::appimage`]). `x11` also shares the X11 socket, for apps that need it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuiSpec {
    pub packages: &'static [&'static str],
    pub x11: bool,
}

/// One curated app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppTemplate {
    pub id: &'static str,
    pub title: &'static str,
    /// One friendly sentence.
    pub description: &'static str,
    /// One of "Desktop", "Web", "Programming", "Databases", "Tools", "Linux" (the gallery's `CATEGORIES`).
    pub category: &'static str,
    /// Image reference with a tag, such as `nginx:alpine`.
    pub image: &'static str,
    /// `(container port, preferred host port)`. A taken host port is replaced by the next free one.
    pub ports: &'static [(u16, u16)],
    pub env: &'static [EnvVar],
    /// Replaces the image's default command. `None` keeps it.
    pub cmd: Option<&'static [&'static str]>,
    /// Named volumes: `(suffix, container path)`. The volume is named `<container name>-<suffix>`,
    /// so a second copy of an app never shares the first one's data.
    pub volumes: &'static [(&'static str, &'static str)],
    /// Bind mounts from the guest: `(guest path, container path)`.
    pub binds: &'static [(&'static str, &'static str)],
    pub open: OpenSpec,
    /// Allocate a terminal for the main process.
    pub tty: bool,
    pub open_stdin: bool,
    /// Rough compressed download size, for the UI. An estimate, not a measurement.
    pub approx_download_mb: u32,
    /// Shown after start. `<port>` becomes the host port, and `<password>` the first secret value.
    pub connection_hint: Option<&'static str>,
    /// Set for an app that draws on the desktop. Its `open` is then [`OpenSpec::Desktop`].
    pub gui: Option<GuiSpec>,
}

/// A variable fixed to a value, never asked about.
const FIXED_DBUS_ADDRESS: EnvVar =
    EnvVar { name: "DBUS_SESSION_BUS_ADDRESS", default: "unix:path=/tmp/myvm-bus", prompt: None, secret: false, random: false };
const FIXED_DBUS_REMOTE: EnvVar = EnvVar { name: "MOZ_DBUS_REMOTE", default: "1", prompt: None, secret: false, random: false };

const PASSWORD_PROMPT: EnvVar =
    EnvVar { name: "", default: "", prompt: Some("Password"), secret: true, random: true };

/// The curated apps, in the order the UI shows them. The apps of one category are kept together: the
/// gallery starts a new header at each change of category. The desktop apps come first.
pub const CATALOGUE: &[AppTemplate] = &[
    AppTemplate {
        id: "firefox",
        title: "Firefox",
        description: "A web browser in a window on the MyVM desktop.",
        category: "Desktop",
        image: "alpine:3.25",
        ports: &[],
        // DBus lets a second `firefox <link>` (the dock's "Open") reach this window. Wayland Firefox has no other way
        // to be told, and without it the second one says "already running, but not responding".
        env: &[FIXED_DBUS_ADDRESS, FIXED_DBUS_REMOTE],
        cmd: Some(&[
            "sh",
            "-c",
            "rm -f /tmp/myvm-bus; dbus-daemon --session --address=\"$DBUS_SESSION_BUS_ADDRESS\" --fork --nopidfile; exec firefox",
        ]),
        volumes: &[("profile", "/home/app")],
        binds: &[],
        open: OpenSpec::Desktop { cmd: &["firefox"] },
        tty: false,
        open_stdin: false,
        approx_download_mb: 110,
        gui: Some(GuiSpec { packages: &["firefox", "dbus", "font-noto-cjk", "libpulse"], x11: false }),
        connection_hint: None,
    },
    AppTemplate {
        id: "chromium",
        title: "Chromium",
        description: "The Chromium web browser, in a window on the MyVM desktop.",
        category: "Desktop",
        image: "alpine:3.25",
        ports: &[],
        env: &[],
        cmd: None,
        volumes: &[("profile", "/home/app")],
        binds: &[],
        // The container runs as root, and Chromium refuses to start as root with its sandbox on.
        open: OpenSpec::Desktop {
            cmd: &["chromium", "--no-sandbox", "--ozone-platform=wayland", "--disable-gpu"],
        },
        tty: false,
        open_stdin: false,
        approx_download_mb: 150,
        gui: Some(GuiSpec { packages: &["chromium", "font-noto-cjk"], x11: false }),
        connection_hint: None,
    },
    AppTemplate {
        id: "gimp",
        title: "GIMP image editor",
        description: "A photo and image editor, in a window on the MyVM desktop.",
        category: "Desktop",
        image: "alpine:3.25",
        ports: &[],
        env: &[],
        cmd: None,
        volumes: &[("profile", "/home/app")],
        binds: &[],
        open: OpenSpec::Desktop { cmd: &["gimp"] },
        tty: false,
        open_stdin: false,
        approx_download_mb: 250,
        gui: Some(GuiSpec { packages: &["gimp", "font-noto-cjk"], x11: false }),
        connection_hint: None,
    },
    AppTemplate {
        id: "libreoffice",
        title: "LibreOffice",
        description: "Writer, Calc and Impress for documents, spreadsheets and slides, in a window on the MyVM desktop.",
        category: "Desktop",
        image: "alpine:3.25",
        ports: &[],
        env: &[],
        cmd: None,
        volumes: &[("profile", "/home/app")],
        binds: &[],
        // `soffice` is LibreOffice's own launcher; with no file it opens the Start Center, where the three
        // programs are chosen. I believe Alpine's libreoffice packages install /usr/bin/soffice. Not verified.
        open: OpenSpec::Desktop { cmd: &["soffice"] },
        tty: false,
        open_stdin: false,
        approx_download_mb: 350,
        gui: Some(GuiSpec {
            packages: &["libreoffice-writer", "libreoffice-calc", "libreoffice-impress", "libreoffice-gtk", "font-noto-cjk"],
            x11: false,
        }),
        connection_hint: None,
    },
    AppTemplate {
        id: "vlc",
        title: "VLC media player",
        description: "A media player for videos and music, in a window on the MyVM desktop.",
        category: "Desktop",
        image: "alpine:3.25",
        ports: &[],
        env: &[],
        cmd: None,
        volumes: &[("profile", "/home/app")],
        binds: &[],
        open: OpenSpec::Desktop { cmd: &["vlc"] },
        tty: false,
        open_stdin: false,
        approx_download_mb: 120,
        gui: Some(GuiSpec { packages: &["vlc", "vlc-qt", "font-noto-cjk"], x11: false }),
        connection_hint: None,
    },
    AppTemplate {
        id: "mousepad",
        title: "Mousepad text editor",
        description: "A simple text editor, in a window on the MyVM desktop.",
        category: "Desktop",
        image: "alpine:3.25",
        ports: &[],
        env: &[],
        cmd: None,
        volumes: &[("profile", "/home/app")],
        binds: &[],
        open: OpenSpec::Desktop { cmd: &["mousepad"] },
        tty: false,
        open_stdin: false,
        approx_download_mb: 30,
        gui: Some(GuiSpec { packages: &["mousepad", "font-noto-cjk"], x11: false }),
        connection_hint: None,
    },
    AppTemplate {
        id: "pcmanfm",
        title: "PCManFM file manager",
        description: "A file manager, in a window on the MyVM desktop.",
        category: "Desktop",
        image: "alpine:3.25",
        ports: &[],
        env: &[],
        cmd: None,
        volumes: &[("profile", "/home/app")],
        binds: &[],
        open: OpenSpec::Desktop { cmd: &["pcmanfm"] },
        tty: false,
        open_stdin: false,
        approx_download_mb: 30,
        gui: Some(GuiSpec { packages: &["pcmanfm", "font-noto-cjk"], x11: false }),
        connection_hint: None,
    },
    AppTemplate {
        id: "nginx",
        title: "Web server (nginx)",
        description: "A fast web server. Put your site in the volume and open it in your browser.",
        category: "Web",
        image: "nginx:alpine",
        ports: &[(80, 8080)],
        env: &[],
        cmd: None,
        volumes: &[],
        binds: &[],
        open: OpenSpec::Browser { container_port: 80, scheme: "http", path: "/" },
        tty: false,
        open_stdin: false,
        approx_download_mb: 12,
        gui: None,
        connection_hint: None,
    },
    AppTemplate {
        id: "python",
        title: "Python",
        description: "A Python 3 interpreter in a box. Opens a Python prompt you can type into.",
        category: "Programming",
        image: "python:3-alpine",
        ports: &[],
        env: &[],
        // Keeps the container alive; the console runs `python3` inside it.
        cmd: Some(&["sleep", "infinity"]),
        volumes: &[("work", "/work")],
        binds: &[],
        open: OpenSpec::Shell { cmd: &["python3"] },
        tty: false,
        open_stdin: false,
        approx_download_mb: 20,
        gui: None,
        connection_hint: None,
    },
    AppTemplate {
        id: "node",
        title: "Node.js",
        description: "JavaScript on the server. Opens a Node prompt you can type into.",
        category: "Programming",
        image: "node:lts-alpine",
        ports: &[],
        env: &[],
        cmd: Some(&["sleep", "infinity"]),
        volumes: &[("work", "/work")],
        binds: &[],
        open: OpenSpec::Shell { cmd: &["node"] },
        tty: false,
        open_stdin: false,
        approx_download_mb: 45,
        gui: None,
        connection_hint: None,
    },
    AppTemplate {
        id: "jupyter",
        title: "Jupyter Notebook",
        description: "Python notebooks for data work, opened in your browser. Files live in the work volume.",
        category: "Programming",
        image: "quay.io/jupyter/base-notebook:latest",
        ports: &[(8888, 8888)],
        env: &[],
        // The app is reachable only from this PC (MyVM forwards to 127.0.0.1), so the access token
        // is turned off. `IdentityProvider.token` is the Jupyter Server 2 setting; an empty value disables it.
        cmd: Some(&["start-notebook.py", "--IdentityProvider.token="]),
        volumes: &[("work", "/home/jovyan/work")],
        binds: &[],
        open: OpenSpec::Browser { container_port: 8888, scheme: "http", path: "/lab" },
        tty: false,
        open_stdin: false,
        approx_download_mb: 450,
        gui: None,
        connection_hint: None,
    },
    AppTemplate {
        id: "vscode",
        title: "VS Code in the browser",
        description: "The VS Code editor running in a browser tab. Your project files live in the volume.",
        category: "Programming",
        image: "codercom/code-server:latest",
        ports: &[(8080, 8080)],
        env: &[EnvVar {
            name: "PASSWORD",
            default: "",
            prompt: Some("Password for the editor"),
            secret: true,
            random: true,
        }],
        cmd: None,
        volumes: &[("project", "/home/coder/project")],
        binds: &[],
        open: OpenSpec::Browser { container_port: 8080, scheme: "http", path: "/" },
        tty: false,
        open_stdin: false,
        approx_download_mb: 300,
        gui: None,
        connection_hint: None,
    },
    AppTemplate {
        id: "postgres",
        title: "PostgreSQL",
        description: "A PostgreSQL database for your projects. Data is kept in a volume between restarts.",
        category: "Databases",
        image: "postgres:17-alpine",
        ports: &[(5432, 5432)],
        env: &[EnvVar { name: "POSTGRES_PASSWORD", ..PASSWORD_PROMPT }],
        cmd: None,
        volumes: &[("data", "/var/lib/postgresql/data")],
        binds: &[],
        open: OpenSpec::None,
        tty: false,
        open_stdin: false,
        approx_download_mb: 90,
        gui: None,
        connection_hint: Some("postgresql://postgres:<password>@localhost:<port>/postgres"),
    },
    AppTemplate {
        id: "redis",
        title: "Redis",
        description: "A fast in-memory key-value store, handy as a cache or message queue.",
        category: "Databases",
        image: "redis:alpine",
        ports: &[(6379, 6379)],
        env: &[],
        cmd: None,
        volumes: &[("data", "/data")],
        binds: &[],
        open: OpenSpec::None,
        tty: false,
        open_stdin: false,
        approx_download_mb: 15,
        gui: None,
        connection_hint: Some("redis://localhost:<port>"),
    },
    AppTemplate {
        id: "mariadb",
        title: "MariaDB (MySQL compatible)",
        description: "A MySQL-compatible database server. Data is kept in a volume between restarts.",
        category: "Databases",
        image: "mariadb:lts",
        ports: &[(3306, 3306)],
        env: &[EnvVar { name: "MARIADB_ROOT_PASSWORD", ..PASSWORD_PROMPT }],
        cmd: None,
        volumes: &[("data", "/var/lib/mysql")],
        binds: &[],
        open: OpenSpec::None,
        tty: false,
        open_stdin: false,
        approx_download_mb: 120,
        gui: None,
        connection_hint: Some("mysql://root:<password>@localhost:<port>"),
    },
    AppTemplate {
        id: "portainer",
        title: "Portainer (Docker dashboard)",
        description: "A web dashboard for managing containers, images and volumes.",
        category: "Tools",
        image: "portainer/portainer-ce:lts",
        ports: &[(9443, 9443)],
        env: &[],
        cmd: None,
        volumes: &[("data", "/data")],
        // The engine's own socket, so Portainer manages the containers of this engine. The path is
        // inside the MyVM guest, where dockerd runs.
        binds: &[("/var/run/docker.sock", "/var/run/docker.sock")],
        open: OpenSpec::Browser { container_port: 9443, scheme: "https", path: "/" },
        tty: false,
        open_stdin: false,
        approx_download_mb: 80,
        gui: None,
        connection_hint: Some("Your browser will warn about the self-signed certificate. Continue, then create the admin account."),
    },
    AppTemplate {
        id: "ubuntu",
        title: "Ubuntu shell",
        description: "A clean Ubuntu 24.04 environment with a bash prompt. Good for trying commands safely.",
        category: "Linux",
        image: "ubuntu:24.04",
        ports: &[],
        env: &[],
        cmd: Some(&["sleep", "infinity"]),
        volumes: &[("home", "/root")],
        binds: &[],
        open: OpenSpec::Shell { cmd: &["bash"] },
        tty: false,
        open_stdin: false,
        approx_download_mb: 30,
        gui: None,
        connection_hint: None,
    },
    AppTemplate {
        id: "alpine",
        title: "Alpine shell",
        description: "A tiny Linux environment with a shell. Starts in seconds.",
        category: "Linux",
        image: "alpine:latest",
        ports: &[],
        env: &[],
        cmd: Some(&["sleep", "infinity"]),
        volumes: &[("home", "/root")],
        binds: &[],
        open: OpenSpec::Shell { cmd: &["sh"] },
        tty: false,
        open_stdin: false,
        approx_download_mb: 4,
        gui: None,
        connection_hint: None,
    },
];

/// The catalogue entry with this id.
pub fn find(id: &str) -> Option<&'static AppTemplate> {
    CATALOGUE.iter().find(|t| t.id == id)
}

/// Everything `run_app` needs for one launch: the container, how to open it, and a hint line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppLaunch {
    pub container: ContainerSpec,
    pub open: Open,
    pub hint: Option<String>,
    /// An image to build on the engine before the container starts (a GUI app). `None` when the
    /// container's image is used as it is.
    pub build: Option<ImageBuild>,
}

/// An image built on the engine from `dockerfile`, and tagged `tag`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageBuild {
    pub tag: String,
    pub dockerfile: String,
}

/// Refusal, and the hint of a GUI app, when there is no running desktop to build its image on.
pub const DESKTOP_NOT_RUNNING: &str = "The desktop is not running. Turn it on in the Docker panel first.";

/// Names and host ports already in use on the engine: every container's name, and every host port
/// that a container publishes or is set up to publish. MyVM's own host forwards are not visible here,
/// but [`free_host_port`] also checks that a loopback listener can bind each candidate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Taken {
    pub names: HashSet<String>,
    pub ports: HashSet<u16>,
    /// Container name the user asked for, used as it is instead of a generated one.
    pub wanted_name: Option<String>,
    /// The image of the desktop container, which GUI apps are built on. `None` when there is no desktop
    /// container.
    pub desktop_image: Option<String>,
    /// The desktop container was made with the Chinese input add-on (its [`LABEL_DESKTOP_IME`] label). GUI apps
    /// then get the input method's variables too.
    pub desktop_ime: bool,
}

/// Collect [`Taken`] from the engine's containers.
pub fn taken_resources(api_port: u16) -> Result<Taken, String> {
    let mut taken = Taken::default();
    for summary in api::all_containers(api_port)? {
        if summary.names.iter().any(|name| name.trim_start_matches('/') == DESKTOP_CONTAINER) {
            taken.desktop_image = Some(summary.image.clone());
            taken.desktop_ime = summary.labels.get(LABEL_DESKTOP_IME).is_some_and(|v| v == "1");
        }
        let info = api::inspect_container(api_port, &summary.id)?;
        taken.names.insert(info.name);
        taken.ports.extend(info.configured_host_ports);
        taken.ports.extend(info.published.iter().map(|(host, _)| *host));
    }
    Ok(taken)
}

fn port_is_free(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// The first port at or after `preferred` that is not in `taken` and that a loopback listener can
/// bind. Past 65535 the search wraps to 1024. Port 0 is never returned. If nothing is free,
/// `preferred` is returned unchanged, and the engine reports the clash when the container starts.
pub fn free_host_port(preferred: u16, taken: &HashSet<u16>) -> u16 {
    let start = preferred.max(1);
    (start..=u16::MAX)
        .chain(1024..start)
        .find(|p| !taken.contains(p) && port_is_free(*p))
        .unwrap_or(preferred)
}

/// `name`, or `name-2`, `name-3`, ... whichever is free.
fn unique_name(base: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(base) {
        return base.to_owned();
    }
    (2u32..).map(|n| format!("{base}-{n}")).find(|n| !taken.contains(n)).unwrap_or_else(|| base.to_owned())
}

/// A random suggestion for a password. The seeds come from the OS through [`RandomState`], so this
/// is not guessable in practice, though it is not a cryptographic generator.
pub fn random_secret() -> String {
    let mut out = String::with_capacity(20);
    for i in 0..3u64 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(i);
        let _ = write!(out, "{:016x}", hasher.finish());
    }
    out.truncate(20);
    out
}

/// Fill `<port>` and `<password>` in a connection hint.
pub fn fill_hint(hint: &str, host_port: u16, secret: Option<&str>) -> String {
    let filled = hint.replace("<port>", &host_port.to_string());
    match secret {
        Some(value) => filled.replace("<password>", value),
        None => filled,
    }
}

/// Build the launch for a catalogue app.
///
/// `inputs` maps a variable name to the value the user typed (empty values count as not typed),
/// and `port.<container port>` to a host port the user chose. A secret with no typed value and no
/// default gets a generated one. Container names and host ports are chosen to avoid `taken`.
pub fn spec_from_template(t: &AppTemplate, inputs: &BTreeMap<String, String>, taken: &Taken) -> AppLaunch {
    let name = taken.wanted_name.clone().unwrap_or_else(|| unique_name(&format!("myvm-{}", t.id), &taken.names));

    let mut env = Vec::new();
    let mut first_secret = None;
    for var in t.env {
        let typed = inputs.get(var.name).filter(|v| !v.is_empty()).cloned();
        let value = typed.unwrap_or_else(|| {
            if var.default.is_empty() && var.random { random_secret() } else { var.default.to_owned() }
        });
        if var.secret && first_secret.is_none() {
            first_secret = Some(value.clone());
        }
        if !value.is_empty() {
            env.push(format!("{}={value}", var.name));
        }
    }

    let mut used = taken.ports.clone();
    let mut ports = Vec::new();
    for &(container, preferred) in t.ports {
        let chosen = inputs.get(&format!("port.{container}")).and_then(|v| v.parse::<u16>().ok()).unwrap_or(preferred);
        let host = free_host_port(chosen, &used);
        used.insert(host);
        ports.push(PortMap { host, container, proto: Proto::Tcp });
    }

    let mut labels = BTreeMap::new();
    let open = Open::from(t.open);
    labels.insert("io.myvm.app".to_owned(), t.id.to_owned());
    labels.insert("io.myvm.title".to_owned(), t.title.to_owned());
    labels.insert("io.myvm.open".to_owned(), open.to_label());

    let mut hint = t.connection_hint.map(|h| {
        let first_host = ports.first().map_or(0, |p| p.host);
        fill_hint(h, first_host, first_secret.as_deref())
    });
    if let (Open::None, Some(hint)) = (&open, &hint) {
        labels.insert(LABEL_CONNECT.to_owned(), hint.clone());
    }

    let mut image = t.image.to_owned();
    let mut build = None;
    let mut cmd: Option<Vec<String>> = t.cmd.map(|c| c.iter().map(|s| (*s).to_owned()).collect());
    let mut restart_unless_stopped = true;
    let mut gui_x11 = None;
    if let (Some(gui), Open::Desktop { cmd: open_cmd }) = (t.gui, &open) {
        gui_x11 = Some(gui.x11);
        // A closed window stays closed: the app does not start again on its own.
        restart_unless_stopped = false;
        if cmd.is_none() && !open_cmd.is_empty() {
            cmd = Some(open_cmd.clone());
        }
        match &taken.desktop_image {
            Some(base) => {
                let dockerfile = gui_dockerfile(base, gui.packages);
                let tag = gui_image_tag(t.id, &dockerfile);
                image.clone_from(&tag);
                build = Some(ImageBuild { tag, dockerfile });
            }
            None => hint = Some(DESKTOP_NOT_RUNNING.to_owned()),
        }
    }

    let mut container = ContainerSpec {
        name: name.clone(),
        image,
        cmd,
        entrypoint: None,
        env,
        tty: t.tty,
        open_stdin: t.open_stdin,
        ports,
        volumes: t
            .volumes
            .iter()
            .map(|(suffix, target)| (format!("{name}-{suffix}"), (*target).to_owned()))
            .collect(),
        volume_labels: match &first_secret {
            Some(secret) if password_lives_in_data(t) => BTreeMap::from([(LABEL_SECRET.to_owned(), secret.clone())]),
            _ => BTreeMap::new(),
        },
        binds: t.binds.iter().map(|(host, target)| ((*host).to_owned(), (*target).to_owned())).collect(),
        binds_ro: Vec::new(),
        devices: Vec::new(),
        privileged: false,
        // A browser on the desktop opens links such as http://localhost:8080/ from the dock. Published ports live
        // on the engine VM, so the browser shares its network: "localhost" is then the machine the port is on.
        network_mode: (matches!(t.id, "firefox" | "chromium") && gui_x11.is_some()).then(|| "host".to_owned()),
        pid_mode: None,
        shm_size: None,
        restart_unless_stopped,
        restart_on_failure: None,
        labels,
    };
    if let Some(x11) = gui_x11 {
        apply_desktop_access_with(&mut container, x11, taken.desktop_ime);
    }
    AppLaunch { container, open, hint, build }
}

/// Container label holding the connection address of an app that has nothing to open.
pub const LABEL_CONNECT: &str = "io.myvm.connect";

/// Volume label holding the password its database was set up with.
const LABEL_SECRET: &str = "io.myvm.secret";

/// These databases read the password only when their data folder is empty. Afterwards the one
/// stored in the data applies, whatever the container is given.
fn password_lives_in_data(t: &AppTemplate) -> bool {
    matches!(t.id, "postgres" | "mariadb")
}

/// [`spec_from_template`], plus a check for data kept from an earlier container of the same name. A
/// database started on kept data gets the password that data was set up with, so the connection
/// details shown are right. The second value tells the user about it.
pub fn launch_from_template(
    api_port: u16,
    t: &AppTemplate,
    inputs: &BTreeMap<String, String>,
    taken: &Taken,
) -> Result<(AppLaunch, Option<String>), String> {
    let launch = spec_from_template(t, inputs, taken);
    let Some((volume, _)) = launch.container.volumes.first().filter(|_| password_lives_in_data(t)) else {
        return Ok((launch, None));
    };
    let Some(labels) = api::volume_labels(api_port, volume)? else { return Ok((launch, None)) };
    Ok(reuse_saved_password(t, inputs, taken, launch, labels.get(LABEL_SECRET)))
}

fn reuse_saved_password(
    t: &AppTemplate,
    inputs: &BTreeMap<String, String>,
    taken: &Taken,
    launch: AppLaunch,
    saved: Option<&String>,
) -> (AppLaunch, Option<String>) {
    let (Some(saved), Some(var)) = (saved, t.env.iter().find(|v| v.secret)) else {
        let note = "This database has data from before and keeps the password it was first set up with, so the \
                    password below may not work. To start fresh, remove it and delete its saved data.";
        return (launch, Some(note.to_owned()));
    };
    if inputs.get(var.name) == Some(saved) {
        return (launch, None);
    }
    let mut inputs = inputs.clone();
    inputs.insert(var.name.to_owned(), saved.clone());
    let note = "Your earlier data is still here, so its earlier password applies. To start fresh, remove this \
                and delete its saved data.";
    (spec_from_template(t, &inputs, taken), Some(note.to_owned()))
}

/// Program names that keep a terminal open when started without arguments.
const INTERACTIVE_PROGRAMS: &[&str] = &[
    "sh", "bash", "ash", "zsh", "dash", "fish", "python", "python2", "python3", "node", "ipython", "irb", "lua",
    "ruby", "perl", "php",
];

/// TCP ports that usually serve a web page, so a browser button makes sense for them.
pub const WEB_PORTS: &[u16] = &[80, 443, 3000, 4000, 5000, 5173, 8000, 8080, 8081, 8888, 9000, 9443];

fn is_interactive_program(program: &str) -> bool {
    let base = program.rsplit('/').next().unwrap_or(program);
    INTERACTIVE_PROGRAMS.contains(&base)
}

/// A short name from an image reference: `quay.io/jupyter/base-notebook:latest` gives `base-notebook`.
pub fn name_stem(image: &str) -> String {
    let repo = image.split('@').next().unwrap_or(image);
    let last = repo.rsplit('/').next().unwrap_or(repo);
    let last = last.split(':').next().unwrap_or(last);
    let mut out: String =
        last.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    out.truncate(40);
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() { "app".to_owned() } else { trimmed.to_owned() }
}

/// Defaults for running any image the user names. Every exposed TCP port gets a host port (its own
/// number when free). The image's environment and command are kept.
///
/// If the image runs no service (no TCP port) and its program is a shell or an interpreter, the
/// container gets a terminal and stays alive, and the console opens that program. A TCP port that
/// is a common web port opens in the browser. Other images get no open button.
pub fn custom_spec(image: &str, info: &ImageInfo, taken: &Taken) -> AppLaunch {
    let name = taken
        .wanted_name
        .clone()
        .unwrap_or_else(|| unique_name(&format!("myvm-{}", name_stem(image)), &taken.names));
    let tcp_ports: Vec<u16> = info.exposed_ports.iter().filter(|(_, p)| *p == Proto::Tcp).map(|(n, _)| *n).collect();

    let program = info.entrypoint.first().or_else(|| info.cmd.first()).map_or("", String::as_str);
    let interactive = tcp_ports.is_empty() && (program.is_empty() || is_interactive_program(program));

    let open = if interactive {
        let cmd = if program.is_empty() { "sh".to_owned() } else { program.to_owned() };
        Open::Shell { cmd: vec![cmd] }
    } else if let Some(port) = tcp_ports.iter().copied().find(|p| WEB_PORTS.contains(p)) {
        let scheme = if matches!(port, 443 | 9443) { "https" } else { "http" };
        Open::Browser { container_port: port, scheme: scheme.to_owned(), path: "/".to_owned() }
    } else {
        Open::None
    };

    let mut used = taken.ports.clone();
    let mut ports = Vec::new();
    for &container in &tcp_ports {
        let host = free_host_port(container, &used);
        used.insert(host);
        ports.push(PortMap { host, container, proto: Proto::Tcp });
    }

    let volumes = info
        .volumes
        .iter()
        .enumerate()
        .map(|(i, target)| (format!("{name}-volume{}", i + 1), target.clone()))
        .collect();

    let mut labels = BTreeMap::new();
    labels.insert("io.myvm.app".to_owned(), "custom".to_owned());
    labels.insert("io.myvm.title".to_owned(), image.to_owned());
    labels.insert("io.myvm.open".to_owned(), open.to_label());

    let container = ContainerSpec {
        name,
        image: image.to_owned(),
        cmd: None,
        entrypoint: None,
        env: info.env.clone(),
        tty: interactive,
        open_stdin: interactive,
        ports,
        volumes,
        volume_labels: BTreeMap::new(),
        binds: Vec::new(),
        binds_ro: Vec::new(),
        devices: Vec::new(),
        privileged: false,
        network_mode: None,
        pid_mode: None,
        shm_size: None,
        restart_unless_stopped: true,
        restart_on_failure: None,
        labels,
    };
    AppLaunch { container, open, hint: None, build: None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::{http, scripted_engine};

    fn inputs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    #[test]
    fn catalogue_is_consistent() {
        let mut ids = HashSet::new();
        for t in CATALOGUE {
            assert!(ids.insert(t.id), "duplicate id {}", t.id);
            assert!(!t.title.is_empty() && !t.description.is_empty(), "{} needs text", t.id);
            assert!(
                ["Desktop", "Web", "Programming", "Databases", "Tools", "Linux"].contains(&t.category),
                "{}: category",
                t.id
            );
            assert!(t.image.contains(':'), "{}: image needs a tag", t.id);
            for (container, host) in t.ports {
                assert!(*container > 0 && *host > 0, "{}: ports must be non-zero", t.id);
            }
            if t.gui.is_some() {
                assert!(matches!(t.open, OpenSpec::Desktop { .. }), "{}: a GUI app opens on the desktop", t.id);
            }
            if let OpenSpec::Browser { container_port, .. } = t.open {
                assert!(
                    t.ports.iter().any(|(c, _)| *c == container_port),
                    "{} opens port {container_port}, which it does not publish",
                    t.id
                );
            }
            for var in t.env {
                assert!(!var.name.is_empty() && !var.name.contains('='), "{}: env name", t.id);
                if var.random {
                    assert!(var.default.is_empty(), "{}: a random value has no default", t.id);
                }
            }
            assert!(find(t.id).is_some());
        }
        assert!(CATALOGUE.len() >= 10);
    }

    #[test]
    fn desktop_apps_are_consistent_and_come_first() {
        let desktop: Vec<&AppTemplate> = CATALOGUE.iter().filter(|t| t.category == "Desktop").collect();
        assert_eq!(desktop.len(), 7, "the desktop apps: firefox, chromium, gimp, libreoffice, vlc, mousepad, pcmanfm");
        let block = CATALOGUE.iter().take_while(|t| t.category == "Desktop").count();
        assert_eq!(block, desktop.len(), "the desktop apps are one block at the start of the catalogue");
        for t in &desktop {
            assert!(t.gui.is_some(), "{}: a desktop app is a GUI app", t.id);
        }
        for t in CATALOGUE.iter().filter(|t| t.gui.is_some()) {
            assert_eq!(t.category, "Desktop", "{}: a GUI app is in the Desktop category", t.id);
            let Some(gui) = t.gui else { unreachable!() };
            match t.open {
                OpenSpec::Desktop { cmd } => {
                    assert!(!cmd.is_empty() && cmd.iter().all(|word| !word.is_empty()), "{}: a command to run", t.id);
                }
                _ => panic!("{}: a GUI app opens on the desktop", t.id),
            }
            assert!(!gui.packages.is_empty(), "{}: a GUI app installs packages", t.id);
            let unique: HashSet<&str> = gui.packages.iter().copied().collect();
            assert_eq!(unique.len(), gui.packages.len(), "{}: a package is listed twice", t.id);
            assert!(t.ports.is_empty(), "{}: a desktop app publishes no port", t.id);
        }
    }

    #[test]
    fn spec_from_template_avoids_taken_names_and_ports_and_names_volumes() {
        let nginx = find("nginx").unwrap();
        let taken = Taken {
            names: HashSet::from(["myvm-nginx".to_owned()]),
            ports: HashSet::from([8080u16]),
            ..Default::default()
        };
        let launch = spec_from_template(nginx, &BTreeMap::new(), &taken);
        assert_eq!(launch.container.name, "myvm-nginx-2");
        let mapping = launch.container.ports[0];
        assert_eq!((mapping.container, mapping.proto), (80, Proto::Tcp));
        assert!(mapping.host > 8080, "8080 is taken, got {}", mapping.host);
        assert_eq!(launch.open, Open::Browser { container_port: 80, scheme: "http".into(), path: "/".into() });
        assert_eq!(launch.container.labels["io.myvm.app"], "nginx");
        assert_eq!(launch.container.labels["io.myvm.open"], "browser:http:80:/");
        assert!(launch.container.restart_unless_stopped);

        let data = spec_from_template(find("redis").unwrap(), &BTreeMap::new(), &Taken::default());
        assert_eq!(data.container.volumes, vec![("myvm-redis-data".to_owned(), "/data".to_owned())]);
    }

    #[test]
    fn a_second_copy_of_an_app_gets_its_own_volume() {
        let taken = Taken { names: HashSet::from(["myvm-postgres".to_owned()]), ..Default::default() };
        let second = spec_from_template(find("postgres").unwrap(), &BTreeMap::new(), &taken);
        assert_eq!(second.container.volumes[0].0, "myvm-postgres-2-data");
    }

    #[test]
    fn kept_database_data_brings_its_password_back() {
        let pg = find("postgres").unwrap();
        let typed = inputs(&[("POSTGRES_PASSWORD", "new")]);
        let taken = Taken::default();
        let first = || spec_from_template(pg, &typed, &taken);
        assert_eq!(first().container.volume_labels[LABEL_SECRET], "new");

        let (launch, note) = reuse_saved_password(pg, &typed, &taken, first(), Some(&"old".to_owned()));
        assert!(launch.container.env.contains(&"POSTGRES_PASSWORD=old".to_owned()));
        assert!(launch.hint.unwrap().contains("postgres:old@"));
        assert!(note.is_some());

        let (same, note) = reuse_saved_password(pg, &typed, &taken, first(), Some(&"new".to_owned()));
        assert!(same.container.env.contains(&"POSTGRES_PASSWORD=new".to_owned()));
        assert_eq!(note, None);

        // Data from before passwords were recorded: say so instead of showing a wrong one silently.
        assert!(reuse_saved_password(pg, &typed, &taken, first(), None).1.unwrap().contains("may not work"));
        // Apps that read the password on every start do not record it.
        assert!(spec_from_template(find("vscode").unwrap(), &BTreeMap::new(), &taken).container.volume_labels.is_empty());
    }

    #[test]
    fn spec_from_template_applies_typed_values_and_generates_missing_secrets() {
        let pg = find("postgres").unwrap();
        let launch = spec_from_template(pg, &inputs(&[("POSTGRES_PASSWORD", "hunter2")]), &Taken::default());
        assert!(launch.container.env.contains(&"POSTGRES_PASSWORD=hunter2".to_owned()));
        let host = launch.container.ports[0].host;
        assert_eq!(launch.hint.as_deref(), Some(format!("postgresql://postgres:hunter2@localhost:{host}/postgres").as_str()));
        assert_eq!(launch.open, Open::None);
        assert_eq!(launch.container.labels.get(LABEL_CONNECT), launch.hint.as_ref());

        // No typed value: a generated secret goes into both the variable and the hint.
        let generated = spec_from_template(pg, &BTreeMap::new(), &Taken::default());
        let password = generated
            .container
            .env
            .iter()
            .find_map(|e| e.strip_prefix("POSTGRES_PASSWORD="))
            .unwrap()
            .to_owned();
        assert_eq!(password.len(), 20);
        assert!(generated.hint.unwrap().contains(&password));
    }

    #[test]
    fn a_user_chosen_port_is_used_as_the_preferred_port() {
        let redis = find("redis").unwrap();
        let launch = spec_from_template(redis, &inputs(&[("port.6379", "16379")]), &Taken::default());
        assert_eq!(launch.container.ports[0].host, free_host_port(16379, &HashSet::new()));
    }

    #[test]
    fn free_host_port_skips_taken_and_busy_ports() {
        let busy = TcpListener::bind("127.0.0.1:0").unwrap();
        let p = busy.local_addr().unwrap().port();
        let got = free_host_port(p, &HashSet::new());
        assert_ne!(got, p, "a port that is bound must not be returned");
        assert!(TcpListener::bind(("127.0.0.1", got)).is_ok());

        let taken: HashSet<u16> = (p..p.saturating_add(3)).collect();
        let got = free_host_port(p, &taken);
        assert!(!taken.contains(&got));
        assert_ne!(free_host_port(0, &HashSet::new()), 0);
    }

    #[test]
    fn custom_spec_maps_web_ports_and_opens_a_browser() {
        let info = ImageInfo {
            exposed_ports: vec![(80, Proto::Tcp), (443, Proto::Tcp)],
            cmd: vec!["nginx".into(), "-g".into(), "daemon off;".into()],
            ..Default::default()
        };
        let launch = custom_spec("nginx:mainline", &info, &Taken::default());
        assert!(!launch.container.tty && !launch.container.open_stdin);
        assert_eq!(launch.container.name, "myvm-nginx");
        assert_eq!(launch.container.ports.len(), 2);
        assert_eq!(launch.container.ports[0].container, 80);
        assert_eq!(launch.container.ports[1].container, 443);
        assert_eq!(launch.open, Open::Browser { container_port: 80, scheme: "http".into(), path: "/".into() });
        assert!(launch.container.cmd.is_none(), "the image's own command is kept");
    }

    #[test]
    fn custom_spec_gives_a_shell_to_interactive_images_and_leaves_daemons_alone() {
        let python = ImageInfo { cmd: vec!["python3".into()], ..Default::default() };
        let launch = custom_spec("python:3-alpine", &python, &Taken::default());
        assert!(launch.container.tty && launch.container.open_stdin);
        assert_eq!(launch.open, Open::Shell { cmd: vec!["python3".into()] });
        assert!(launch.container.ports.is_empty());

        let daemon = ImageInfo { cmd: vec!["/usr/bin/worker".into()], ..Default::default() };
        let launch = custom_spec("example/worker", &daemon, &Taken::default());
        assert!(!launch.container.tty);
        assert_eq!(launch.open, Open::None);

        let bare = custom_spec("scratchy:1", &ImageInfo::default(), &Taken::default());
        assert_eq!(bare.open, Open::Shell { cmd: vec!["sh".into()] });
    }

    #[test]
    fn custom_spec_names_from_the_last_path_part_and_volumes_from_the_image() {
        let info = ImageInfo { volumes: vec!["/data".into()], cmd: vec!["sh".into()], ..Default::default() };
        let launch = custom_spec("quay.io/jupyter/base-notebook:latest", &info, &Taken::default());
        assert_eq!(launch.container.name, "myvm-base-notebook");
        assert_eq!(launch.container.volumes, vec![("myvm-base-notebook-volume1".to_owned(), "/data".to_owned())]);
    }

    #[test]
    fn open_labels_round_trip() {
        let cases = [
            Open::None,
            Open::Browser { container_port: 8888, scheme: "http".into(), path: "/lab".into() },
            Open::Shell { cmd: vec!["bash".into(), "-l".into()] },
            Open::Desktop { cmd: vec!["firefox".into(), "--new-window".into()] },
            Open::Desktop { cmd: Vec::new() },
        ];
        for open in cases {
            assert_eq!(Open::from_label(&open.to_label()), Some(open.clone()));
        }
        assert_eq!(Open::from_label("garbage"), None);
        assert_eq!(Open::from_label("desktop:garbage"), None);
        assert_eq!(Open::from_label("desktop:{}"), None, "a desktop command is a JSON array");
    }

    #[test]
    fn a_desktop_open_label_is_a_json_array_of_the_command() {
        let open = Open::Desktop { cmd: vec!["firefox".into(), "--new-window".into()] };
        assert_eq!(open.to_label(), r#"desktop:["firefox","--new-window"]"#);
        assert_eq!(Open::from(OpenSpec::Desktop { cmd: &["gimp"] }).to_label(), r#"desktop:["gimp"]"#);
    }

    /// A GUI app that is not in the catalogue. The tests use it for the desktop path only.
    const FIXTURE: AppTemplate = AppTemplate {
        id: "fixture-gui",
        title: "Fixture GUI",
        description: "A test-only GUI app.",
        category: "Tools",
        image: "alpine:3",
        ports: &[],
        env: &[],
        cmd: None,
        volumes: &[("profile", "/home/app/.mozilla")],
        binds: &[],
        open: OpenSpec::Desktop { cmd: &["firefox", "--new-window"] },
        tty: false,
        open_stdin: false,
        approx_download_mb: 1,
        connection_hint: None,
        gui: Some(GuiSpec { packages: &["firefox", "font-dejavu"], x11: false }),
    };

    #[test]
    fn the_browsers_share_the_engine_network_and_firefox_gets_a_dbus_for_open_link() {
        let taken = Taken { desktop_image: Some("myvm/desktop:abc123def456".to_owned()), ..Default::default() };
        for id in ["firefox", "chromium"] {
            let template = CATALOGUE.iter().find(|t| t.id == id).unwrap();
            let launch = spec_from_template(template, &BTreeMap::new(), &taken);
            assert_eq!(launch.container.network_mode.as_deref(), Some("host"), "{id}");
        }
        let firefox = CATALOGUE.iter().find(|t| t.id == "firefox").unwrap();
        let launch = spec_from_template(firefox, &BTreeMap::new(), &taken);
        assert!(launch.container.env.iter().any(|e| e == "MOZ_DBUS_REMOTE=1"));
        assert!(launch.container.env.iter().any(|e| e.starts_with("DBUS_SESSION_BUS_ADDRESS=")));
        assert_eq!(launch.container.cmd.as_ref().unwrap()[0], "sh");
    }

    #[test]
    fn a_gui_template_is_built_on_the_desktop_image_with_the_desktop_access() {
        let desktop = "myvm/desktop:abc123def456";
        let taken = Taken { desktop_image: Some(desktop.to_owned()), ..Default::default() };
        let launch = spec_from_template(&FIXTURE, &BTreeMap::new(), &taken);

        let dockerfile = gui_dockerfile(desktop, &["firefox", "font-dejavu"]);
        let tag = gui_image_tag("fixture-gui", &dockerfile);
        assert_eq!(launch.build, Some(ImageBuild { tag: tag.clone(), dockerfile }));
        assert_eq!(launch.hint, None);
        assert_eq!(launch.open, Open::Desktop { cmd: vec!["firefox".into(), "--new-window".into()] });

        let c = &launch.container;
        assert_eq!(c.name, "myvm-fixture-gui");
        assert_eq!(c.image, tag);
        assert_eq!(c.cmd, Some(vec!["firefox".to_owned(), "--new-window".to_owned()]));
        assert_eq!(
            c.env,
            vec![
                "XDG_RUNTIME_DIR=/tmp/myvm-desktop/wl".to_owned(),
                "WAYLAND_DISPLAY=wayland-0".to_owned(),
                "MOZ_ENABLE_WAYLAND=1".to_owned(),
                "PULSE_SERVER=unix:/tmp/myvm-desktop/pulse/native".to_owned(),
            ]
        );
        assert_eq!(
            c.volumes,
            vec![
                ("myvm-fixture-gui-profile".to_owned(), "/home/app/.mozilla".to_owned()),
                ("myvm-desktop-run".to_owned(), "/tmp/myvm-desktop".to_owned()),
            ]
        );
        assert_eq!(c.shm_size, Some(1 << 30));
        assert!(!c.privileged && c.network_mode.is_none());
        assert!(!c.restart_unless_stopped, "a closed window is not started again");
        assert_eq!(c.labels["io.myvm.desktop"], "1");
        assert_eq!(c.labels["io.myvm.open"], r#"desktop:["firefox","--new-window"]"#);
        assert_eq!(c.labels["io.myvm.app"], "fixture-gui");
        assert_eq!(c.labels["io.myvm.title"], "Fixture GUI");
    }

    #[test]
    fn a_template_command_wins_over_the_desktop_command_and_x11_is_shared_when_asked() {
        let own = AppTemplate { cmd: Some(&["sh"]), gui: Some(GuiSpec { packages: &[], x11: true }), ..FIXTURE };
        let taken = Taken { desktop_image: Some("myvm/desktop:abc".to_owned()), ..Default::default() };
        let c = spec_from_template(&own, &BTreeMap::new(), &taken).container;
        assert_eq!(c.cmd, Some(vec!["sh".to_owned()]));
        assert!(c.env.contains(&"DISPLAY=:0".to_owned()));
        assert!(c.volumes.contains(&("myvm-desktop-x11".to_owned(), "/tmp/.X11-unix".to_owned())));
    }

    #[test]
    fn a_gui_template_without_a_desktop_has_no_build_and_says_why() {
        let launch = spec_from_template(&FIXTURE, &BTreeMap::new(), &Taken::default());
        assert_eq!(launch.build, None);
        assert_eq!(launch.container.image, "alpine:3", "the image stays the template's own");
        assert_eq!(launch.hint.as_deref(), Some("The desktop is not running. Turn it on in the Docker panel first."));
        assert_eq!(launch.open, Open::Desktop { cmd: vec!["firefox".into(), "--new-window".into()] });
    }

    #[test]
    fn a_gui_app_gets_the_input_method_variables_only_when_the_desktop_has_the_add_on() {
        let desktop = "myvm/desktop:abc123def456";
        let off = Taken { desktop_image: Some(desktop.to_owned()), ..Default::default() };
        let on = Taken { desktop_ime: true, ..off.clone() };
        let env_of = |taken: &Taken| spec_from_template(&FIXTURE, &BTreeMap::new(), taken).container.env;
        assert!(!env_of(&off).iter().any(|e| e.starts_with("GTK_IM_MODULE")), "no add-on, no variables");
        let env = env_of(&on);
        assert!(env.contains(&"GTK_IM_MODULE=fcitx".to_owned()), "{env:?}");
        assert!(env.contains(&"XMODIFIERS=@im=fcitx".to_owned()), "{env:?}");
    }

    #[test]
    fn taken_resources_finds_the_desktop_image_from_its_container() {
        let list = r#"[{"Id":"d1","Names":["/myvm-desktop"],"Image":"myvm/desktop:abc123def456","State":"running",
            "Labels":{"io.myvm.desktop.ime":"1"}},
            {"Id":"w1","Names":["/web"],"Image":"nginx:alpine","State":"running"}]"#;
        let inspect = |name: &str, image: &str| {
            format!(r#"{{"Id":"x","Name":"/{name}","State":{{"Status":"running"}},"Config":{{"Image":"{image}","Tty":false}}}}"#)
        };
        let (port, _) = scripted_engine(vec![
            ("/containers/json", vec![http("200 OK", list)]),
            ("/containers/d1/json", vec![http("200 OK", &inspect("myvm-desktop", "myvm/desktop:abc123def456"))]),
            ("/containers/w1/json", vec![http("200 OK", &inspect("web", "nginx:alpine"))]),
        ]);
        let taken = taken_resources(port).unwrap();
        assert_eq!(taken.desktop_image.as_deref(), Some("myvm/desktop:abc123def456"));
        assert!(taken.desktop_ime, "the desktop's label says the add-on is installed");
        assert!(taken.names.contains("myvm-desktop") && taken.names.contains("web"));

        let (port, _) = scripted_engine(vec![("/containers/json", vec![http("200 OK", "[]")])]);
        let none = taken_resources(port).unwrap();
        assert_eq!(none.desktop_image, None);
        assert!(!none.desktop_ime);
    }

    #[test]
    fn the_browsers_and_players_that_play_sound_have_libpulse() {
        // Firefox links PipeWire and not libpulse, so it needs libpulse to use the desktop's PulseAudio socket.
        // Chromium and VLC already depend on libpulse in Alpine 3.25 (checked in the package index), so they are not listed.
        let firefox = CATALOGUE.iter().find(|t| t.id == "firefox").and_then(|t| t.gui).expect("firefox is a GUI app");
        assert!(firefox.packages.contains(&"libpulse"), "{:?}", firefox.packages);
    }

    #[test]
    fn connection_hints_fill_in_the_port_and_password() {
        assert_eq!(fill_hint("redis://localhost:<port>", 6380, None), "redis://localhost:6380");
        assert_eq!(
            fill_hint("mysql://root:<password>@localhost:<port>", 3307, Some("s3cret")),
            "mysql://root:s3cret@localhost:3307"
        );
    }
}
