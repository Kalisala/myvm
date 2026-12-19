//! The container form of an edit, and the create body it turns into (doc section 3.9, phase 2b slice A).
//!
//! Pure: JSON from the engine in, plain values and JSON out, with no engine call, so every rule here is
//! tested without a socket. Docker cannot change an existing container's environment, ports, mounts or
//! command, so an edit builds a new body with [`create_body_from_form`] and [`crate::recreate::recreate`]
//! swaps the containers. The body starts from the old container's own `Config` and `HostConfig`, so the
//! settings the form does not show (memory limits, devices, capabilities, labels, log configuration, DNS,
//! the working directory...) carry over unchanged.

use std::collections::{BTreeMap, HashSet};

use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::api::{parse_image_ref, parse_port_key, valid_container_ref, valid_volume_name, Proto};
use crate::desktop_access;
use crate::files::SRV_MYVM;

/// The restart policy as the form offers it. `OnFailure` keeps the old retry count when the old policy
/// was also `on-failure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RestartChoice {
    #[default]
    No,
    UnlessStopped,
    Always,
    OnFailure,
}

/// A named volume (`Type: volume`) or a host path (`Type: bind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeKind {
    Named,
    Bind,
}

/// One published port. `host: None` publishes to a random host port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortRow {
    pub host: Option<u16>,
    pub container: u16,
    pub proto: Proto,
    /// The host address the port is bound to; empty or `0.0.0.0` means all addresses.
    pub host_ip: String,
}

/// One mount: a named volume, or a path on the engine's filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeRow {
    pub kind: VolumeKind,
    /// The volume name (named) or the path (bind).
    pub source: String,
    /// The path inside the container.
    pub target: String,
    pub read_only: bool,
}

/// A container's settings as the edit form shows and changes them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContainerForm {
    pub name: String,
    pub image: String,
    /// Only the variables the creator or the user set, not the ones the image brings.
    pub env: Vec<(String, String)>,
    /// `Some` only when it differs from the image's entrypoint.
    pub entrypoint: Option<Vec<String>>,
    /// `Some` only when it differs from the image's command.
    pub cmd: Option<Vec<String>>,
    pub ports: Vec<PortRow>,
    pub volumes: Vec<VolumeRow>,
    pub tty: bool,
    pub open_stdin: bool,
    pub restart: RestartChoice,
    pub privileged: bool,
    /// The network mode as inspected, such as `bridge`, `host` or the name of a user network.
    pub network_mode: String,
    /// Anonymous volumes (their names are 64 hex digits). They are not carried over: the old container
    /// keeps them, so the UI can say so. Each entry is the path the volume was mounted at.
    pub kept_anonymous: Vec<String>,
    /// Labels added on top of the old container's labels (for example `io.myvm.desktop=1`).
    pub labels_add: BTreeMap<String, String>,
    /// Shared memory in bytes. `None` keeps the old container's size.
    pub shm_size: Option<u64>,
}

/// Which part of the form a problem is about. The index is the row, counted from 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormField {
    Name,
    Image,
    Env(usize),
    Port(usize),
    Volume(usize),
    /// The entrypoint text, when it cannot be read (an unclosed quote). Set by the editor state.
    Entrypoint,
    /// The command text, when it cannot be read (an unclosed quote). Set by the editor state.
    Command,
}

/// One thing that must be fixed before the form can be applied. The UI translates `kind`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormProblem {
    pub field: FormField,
    pub kind: ProblemKind,
}

// ---------------------------------------------------------------------------------------------
// Reading the engine's inspect JSON
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct Binding {
    #[serde(rename = "HostIp", default)]
    host_ip: String,
    #[serde(rename = "HostPort", default)]
    host_port: String,
}

#[derive(Deserialize)]
struct Mount {
    #[serde(rename = "Type", default)]
    kind: String,
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Source", default)]
    source: String,
    #[serde(rename = "Destination", default)]
    destination: String,
    #[serde(rename = "RW", default = "writable")]
    rw: bool,
}

fn writable() -> bool {
    true
}

#[derive(Deserialize, Default)]
struct RestartSetting {
    #[serde(rename = "Name", default)]
    name: String,
}

/// The string entries of a list field. A missing field or `null` is an empty list.
fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

/// Parse a field that may be missing or `null`, as its default in that case.
fn parse_or_default<T: serde::de::DeserializeOwned + Default>(value: Option<&Value>, what: &str) -> Result<T, String> {
    match value {
        None | Some(Value::Null) => Ok(T::default()),
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| format!("{what}: {e}")),
    }
}

/// Split `NAME=value` at the first `=`. An entry without one is a name with an empty value.
fn split_env(entry: &str) -> (String, String) {
    match entry.split_once('=') {
        Some((name, value)) => (name.to_owned(), value.to_owned()),
        None => (entry.to_owned(), String::new()),
    }
}

/// Docker names an anonymous volume with 64 hex digits.
fn is_anonymous_volume_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The first 12 characters of a container id: the short id, which is also the default hostname.
fn short_id(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

/// Whether a network mode names a user-defined network (not one of the built-in modes).
fn is_user_network(name: &str) -> bool {
    !name.is_empty() && !matches!(name, "bridge" | "host" | "none" | "default") && !name.starts_with("container:")
}

/// The form a container's inspect output describes. `container` is `GET /containers/{id}/json`, and `image`
/// is `GET /images/{name}/json` for the image it was created from.
///
/// The environment keeps only the entries the image does not set (an exact `NAME=value` match, so a
/// variable the user changed is kept). The command and entrypoint are kept only when they differ from the
/// image's. Anonymous volumes are not in `volumes`; their paths go to `kept_anonymous`.
pub fn form_from_inspect(container: &Value, image: &Value) -> Result<ContainerForm, String> {
    let config = container.get("Config").filter(|c| c.is_object()).ok_or("the container has no Config object")?;
    let host = container.get("HostConfig").unwrap_or(&Value::Null);
    let image_config = image.get("Config").unwrap_or(&Value::Null);

    let image_env = string_list(image_config.get("Env"));
    let env: Vec<(String, String)> = string_list(config.get("Env"))
        .into_iter()
        .filter(|entry| !image_env.contains(entry))
        .map(|entry| split_env(&entry))
        .collect();

    let image_entrypoint = string_list(image_config.get("Entrypoint"));
    let entrypoint = string_list(config.get("Entrypoint"));
    let entrypoint = (entrypoint != image_entrypoint).then_some(entrypoint);
    let image_cmd = string_list(image_config.get("Cmd"));
    let cmd = string_list(config.get("Cmd"));
    let cmd = (cmd != image_cmd).then_some(cmd);

    let bindings: BTreeMap<String, Option<Vec<Binding>>> =
        parse_or_default(host.get("PortBindings"), "HostConfig.PortBindings")?;
    let mut ports = Vec::new();
    for (key, list) in &bindings {
        let (container_port, proto) =
            parse_port_key(key).ok_or_else(|| format!("port key '{key}' is not understood"))?;
        for binding in list.iter().flatten() {
            let host_port = match binding.host_port.trim() {
                "" => None,
                text => Some(text.parse::<u16>().map_err(|_| format!("host port '{text}' is not a port number"))?),
            };
            ports.push(PortRow { host: host_port, container: container_port, proto, host_ip: binding.host_ip.clone() });
        }
    }

    let mounts: Vec<Mount> = parse_or_default(container.get("Mounts"), "Mounts")?;
    let mut volumes = Vec::new();
    let mut kept_anonymous = Vec::new();
    for mount in &mounts {
        match mount.kind.as_str() {
            "volume" if is_anonymous_volume_name(&mount.name) => kept_anonymous.push(mount.destination.clone()),
            "volume" => volumes.push(VolumeRow {
                kind: VolumeKind::Named,
                source: mount.name.clone(),
                target: mount.destination.clone(),
                read_only: !mount.rw,
            }),
            "bind" => volumes.push(VolumeRow {
                kind: VolumeKind::Bind,
                source: mount.source.clone(),
                target: mount.destination.clone(),
                read_only: !mount.rw,
            }),
            // tmpfs and other kinds are not in the form; they stay in HostConfig when the body is built.
            _ => {}
        }
    }

    let policy: RestartSetting = parse_or_default(host.get("RestartPolicy"), "HostConfig.RestartPolicy")?;
    let restart = match policy.name.as_str() {
        "" | "no" => RestartChoice::No,
        "unless-stopped" => RestartChoice::UnlessStopped,
        "always" => RestartChoice::Always,
        "on-failure" => RestartChoice::OnFailure,
        other => return Err(format!("restart policy '{other}' is not supported")),
    };

    Ok(ContainerForm {
        name: container.get("Name").and_then(Value::as_str).unwrap_or_default().trim_start_matches('/').to_owned(),
        image: config.get("Image").and_then(Value::as_str).unwrap_or_default().to_owned(),
        env,
        entrypoint,
        cmd,
        ports,
        volumes,
        tty: config.get("Tty").and_then(Value::as_bool).unwrap_or(false),
        open_stdin: config.get("OpenStdin").and_then(Value::as_bool).unwrap_or(false),
        restart,
        privileged: host.get("Privileged").and_then(Value::as_bool).unwrap_or(false),
        network_mode: host.get("NetworkMode").and_then(Value::as_str).unwrap_or_default().to_owned(),
        kept_anonymous,
        labels_add: BTreeMap::new(),
        shm_size: None,
    })
}

// ---------------------------------------------------------------------------------------------
// Building the create body
// ---------------------------------------------------------------------------------------------

/// The `POST /containers/create` body for the edited container. `old` is the old container's inspect JSON.
///
/// Start from the old `Config` and `HostConfig`, then overlay the form:
/// - `Image`, `Env` (only the form's variables; the image adds its own), `Tty`, `OpenStdin`, `Labels`
///   (the old labels plus `labels_add`).
/// - `Entrypoint` and `Cmd` are set when the form has them and removed otherwise, so the image's apply.
/// - `ExposedPorts` and `HostConfig.PortBindings` are rebuilt from the ports.
/// - `HostConfig.Binds` is rebuilt from the volumes, and `HostConfig.Mounts` is removed, so no volume is
///   listed twice.
/// - `RestartPolicy`, `Privileged`, `NetworkMode` and `ShmSize` (the larger of the old and the form's).
/// - `NetworkingConfig` for the user-defined networks, with the old aliases minus the old short id.
///
/// Removed before anything else: `Hostname` when it is the old short id, an empty `Domainname`, and
/// `HostConfig.ContainerIDFile`, so the new container does not pin the old one's identity.
pub fn create_body_from_form(old: &Value, form: &ContainerForm) -> Result<Value, String> {
    let old_config = old.get("Config").and_then(Value::as_object).ok_or("the container has no Config object")?;
    let old_id = old.get("Id").and_then(Value::as_str).unwrap_or_default();
    let mut config: Map<String, Value> = old_config.clone();

    if !old_id.is_empty() && config.get("Hostname").and_then(Value::as_str) == Some(short_id(old_id)) {
        config.remove("Hostname");
    }
    if config.get("Domainname").is_none_or(|d| d.is_null() || d.as_str() == Some("")) {
        config.remove("Domainname");
    }

    config.insert("Image".to_owned(), json!(form.image));
    config.insert(
        "Env".to_owned(),
        json!(form.env.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>()),
    );
    set_or_remove(&mut config, "Entrypoint", form.entrypoint.as_ref());
    set_or_remove(&mut config, "Cmd", form.cmd.as_ref());
    config.insert("Tty".to_owned(), json!(form.tty));
    config.insert("OpenStdin".to_owned(), json!(form.open_stdin));
    config.insert("ExposedPorts".to_owned(), exposed_ports(&form.ports));
    let mut labels = config.get("Labels").and_then(Value::as_object).cloned().unwrap_or_default();
    for (key, value) in &form.labels_add {
        labels.insert(key.clone(), json!(value));
    }
    config.insert("Labels".to_owned(), Value::Object(labels));

    let mut host = old.get("HostConfig").and_then(Value::as_object).cloned().unwrap_or_default();
    host.remove("ContainerIDFile");
    host.remove("Binds");
    host.remove("Mounts");
    host.insert("PortBindings".to_owned(), port_bindings(&form.ports));
    host.insert("Binds".to_owned(), json!(binds(&form.volumes)));
    let policy = restart_policy(form.restart, host.get("RestartPolicy"));
    host.insert("RestartPolicy".to_owned(), policy);
    host.insert("Privileged".to_owned(), json!(form.privileged));
    if !form.network_mode.is_empty() {
        host.insert("NetworkMode".to_owned(), json!(form.network_mode));
    }
    if let Some(shm) = form.shm_size {
        let current = host.get("ShmSize").and_then(Value::as_u64).unwrap_or(0);
        host.insert("ShmSize".to_owned(), json!(current.max(shm)));
    }

    let mut body = config;
    body.insert("HostConfig".to_owned(), Value::Object(host));
    let endpoints = endpoints(old, form);
    if !endpoints.is_empty() {
        body.insert("NetworkingConfig".to_owned(), json!({"EndpointsConfig": endpoints}));
    }
    Ok(Value::Object(body))
}

/// Set `key` to the list, or remove the key when there is no list (so the image's value applies).
fn set_or_remove(config: &mut Map<String, Value>, key: &str, value: Option<&Vec<String>>) {
    match value {
        Some(list) => {
            config.insert(key.to_owned(), json!(list));
        }
        None => {
            config.remove(key);
        }
    }
}

/// `port/proto` for one port row.
fn port_key(port: &PortRow) -> String {
    format!("{}/{}", port.container, port.proto.as_str())
}

fn exposed_ports(ports: &[PortRow]) -> Value {
    let mut map = Map::new();
    for port in ports {
        map.insert(port_key(port), json!({}));
    }
    Value::Object(map)
}

fn port_bindings(ports: &[PortRow]) -> Value {
    let mut map = Map::new();
    for port in ports {
        let entry = map.entry(port_key(port)).or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(list) = entry {
            let host_port = port.host.map(|h| h.to_string()).unwrap_or_default();
            list.push(json!({"HostIp": port.host_ip, "HostPort": host_port}));
        }
    }
    Value::Object(map)
}

fn binds(volumes: &[VolumeRow]) -> Vec<String> {
    volumes
        .iter()
        .map(|v| {
            if v.read_only {
                format!("{}:{}:ro", v.source, v.target)
            } else {
                format!("{}:{}", v.source, v.target)
            }
        })
        .collect()
}

/// The restart policy for the form's choice. `OnFailure` keeps the old retry count only when the old policy
/// was `on-failure` too; every other choice has no retries.
fn restart_policy(choice: RestartChoice, old: Option<&Value>) -> Value {
    let (name, retries) = match choice {
        RestartChoice::No => ("no", 0),
        RestartChoice::UnlessStopped => ("unless-stopped", 0),
        RestartChoice::Always => ("always", 0),
        RestartChoice::OnFailure => {
            let was_on_failure = old.and_then(|p| p.get("Name")).and_then(Value::as_str) == Some("on-failure");
            let retries = if was_on_failure {
                old.and_then(|p| p.get("MaximumRetryCount")).and_then(Value::as_u64).unwrap_or(0)
            } else {
                0
            };
            ("on-failure", retries)
        }
    };
    json!({"Name": name, "MaximumRetryCount": retries})
}

/// `EndpointsConfig` for the user-defined networks: every network the old container was attached to, and the
/// form's network mode when it is a user network. Aliases are kept, minus the old short id.
fn endpoints(old: &Value, form: &ContainerForm) -> Map<String, Value> {
    let short = old.get("Id").and_then(Value::as_str).map(short_id).unwrap_or_default();
    let mut networks: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(attached) = old.get("NetworkSettings").and_then(|n| n.get("Networks")).and_then(Value::as_object) {
        for (name, network) in attached {
            if is_user_network(name) {
                let aliases: Vec<String> = string_list(network.get("Aliases"))
                    .into_iter()
                    .filter(|alias| !alias.is_empty() && alias.as_str() != short)
                    .collect();
                networks.insert(name.clone(), aliases);
            }
        }
    }
    if is_user_network(&form.network_mode) {
        networks.entry(form.network_mode.clone()).or_default();
    }
    networks.into_iter().map(|(name, aliases)| (name, json!({"Aliases": aliases}))).collect()
}

// ---------------------------------------------------------------------------------------------
// Checking and describing an edit
// ---------------------------------------------------------------------------------------------

/// What is wrong with a row or a field. The UI translates the kind; [`ProblemKind::english`] is the English text,
/// which the tests and logs use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProblemKind {
    NameEmpty,
    NameInvalid,
    /// Another container already has this name (set by the editor state).
    NameTaken(String),
    ImageEmpty,
    ImageInvalid,
    EnvNameInvalid,
    EnvNameRepeated(String),
    PortContainerRange,
    PortHostRange,
    /// The host port is published by another container.
    PortHostUsedByOther(u16),
    PortHostRepeated(u16),
    VolumeTargetNotAbsolute,
    VolumeTargetRepeated(String),
    VolumeNameInvalid,
    VolumeHostPathNotAbsolute,
    /// The entrypoint or command text has a quote that is not closed (set by the editor state).
    CommandUnclosedQuote,
    /// The entrypoint or command text ends with a backslash (set by the editor state).
    CommandTrailingBackslash,
}

impl ProblemKind {
    /// The English text of the problem.
    pub fn english(&self) -> String {
        match self {
            Self::NameEmpty => "Enter a name for the container".to_owned(),
            Self::NameInvalid => {
                "Use 2 or more letters, digits, '_', '-' or '.', starting with a letter or digit".to_owned()
            }
            Self::NameTaken(name) => format!("A container named {name} already exists"),
            Self::ImageEmpty => "Enter an image".to_owned(),
            Self::ImageInvalid => "The image name is not valid".to_owned(),
            Self::EnvNameInvalid => "A variable name cannot be empty or contain '=' or spaces".to_owned(),
            Self::EnvNameRepeated(name) => format!("Variable {name} is set twice"),
            Self::PortContainerRange => "The container port must be from 1 to 65535".to_owned(),
            Self::PortHostRange => "The host port must be from 1 to 65535".to_owned(),
            Self::PortHostUsedByOther(port) => format!("Host port {port} is used by another container"),
            Self::PortHostRepeated(port) => format!("Host port {port} is used by another row"),
            Self::VolumeTargetNotAbsolute => "The path inside the container must start with /".to_owned(),
            Self::VolumeTargetRepeated(target) => format!("{target} is already mounted"),
            Self::VolumeNameInvalid => "The volume name is not valid".to_owned(),
            Self::VolumeHostPathNotAbsolute => "The host path must be absolute (start with /)".to_owned(),
            Self::CommandUnclosedQuote => "a double quote is not closed".to_owned(),
            Self::CommandTrailingBackslash => "the text ends with a backslash".to_owned(),
        }
    }
}

/// Every problem that stops the form from being applied. `taken_host_ports` are the host ports that OTHER
/// containers publish: the container's own ports are not in it, so keeping them is not a conflict.
pub fn validate_form(form: &ContainerForm, taken_host_ports: &HashSet<u16>) -> Vec<FormProblem> {
    let mut problems = Vec::new();

    if form.name.is_empty() {
        problems.push(FormProblem { field: FormField::Name, kind: ProblemKind::NameEmpty });
    } else if !valid_container_ref(&form.name)
        || form.name.len() < 2
        || !form.name.starts_with(|c: char| c.is_ascii_alphanumeric())
    {
        problems.push(FormProblem { field: FormField::Name, kind: ProblemKind::NameInvalid });
    }

    if form.image.trim().is_empty() {
        problems.push(FormProblem { field: FormField::Image, kind: ProblemKind::ImageEmpty });
    } else if parse_image_ref(&form.image).is_err() {
        problems.push(FormProblem { field: FormField::Image, kind: ProblemKind::ImageInvalid });
    }

    let mut seen_env = HashSet::new();
    for (index, (name, _)) in form.env.iter().enumerate() {
        let kind = if name.is_empty() || name.contains('=') || name.chars().any(char::is_whitespace) {
            Some(ProblemKind::EnvNameInvalid)
        } else if !seen_env.insert(name.as_str()) {
            Some(ProblemKind::EnvNameRepeated(name.clone()))
        } else {
            None
        };
        if let Some(kind) = kind {
            problems.push(FormProblem { field: FormField::Env(index), kind });
        }
    }

    let mut seen_host_ports = HashSet::new();
    for (index, port) in form.ports.iter().enumerate() {
        let kind = if port.container == 0 {
            Some(ProblemKind::PortContainerRange)
        } else if port.host == Some(0) {
            Some(ProblemKind::PortHostRange)
        } else if let Some(host) = port.host {
            if taken_host_ports.contains(&host) {
                Some(ProblemKind::PortHostUsedByOther(host))
            } else if !seen_host_ports.insert(host) {
                Some(ProblemKind::PortHostRepeated(host))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(kind) = kind {
            problems.push(FormProblem { field: FormField::Port(index), kind });
        }
    }

    let mut seen_targets = HashSet::new();
    for (index, volume) in form.volumes.iter().enumerate() {
        let kind = if !volume.target.starts_with('/') {
            Some(ProblemKind::VolumeTargetNotAbsolute)
        } else if !seen_targets.insert(volume.target.as_str()) {
            Some(ProblemKind::VolumeTargetRepeated(volume.target.clone()))
        } else {
            match volume.kind {
                VolumeKind::Named if !valid_volume_name(&volume.source) => Some(ProblemKind::VolumeNameInvalid),
                VolumeKind::Bind if !volume.source.starts_with('/') => Some(ProblemKind::VolumeHostPathNotAbsolute),
                _ => None,
            }
        };
        if let Some(kind) = kind {
            problems.push(FormProblem { field: FormField::Volume(index), kind });
        }
    }
    problems
}

/// Which command a [`DiffItem::Command`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandField {
    Entrypoint,
    Command,
}

/// How an entrypoint or command changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandChange {
    /// The image's value was replaced.
    Overridden,
    /// The override was removed, so the image's value applies again.
    BackToImageDefault,
    /// The override was replaced by another one.
    Changed,
}

/// One change between two forms. [`DiffItem::english`] is the English line; the UI translates the item itself.
/// Environment values never appear here, because they may be secrets: only the names do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffItem {
    Name { from: String, to: String },
    Image { from: String, to: String },
    Environment { added: Vec<String>, removed: Vec<String>, changed: Vec<String> },
    Command { field: CommandField, change: CommandChange },
    PortAdded(PortRow),
    PortRemoved(PortRow),
    VolumeAdded(VolumeRow),
    VolumeRemoved(VolumeRow),
    Tty { from: bool, to: bool },
    OpenStdin { from: bool, to: bool },
    Restart { from: RestartChoice, to: RestartChoice },
    Privileged { from: bool, to: bool },
    Network { from: String, to: String },
    LabelAdded(String),
    LabelRemoved(String),
    SharedMemory { from: Option<u64>, to: Option<u64> },
}

impl DiffItem {
    /// The English line for this change.
    pub fn english(&self) -> String {
        match self {
            Self::Name { from, to } => format!("Name: {from} -> {to}"),
            Self::Image { from, to } => format!("Image: {from} -> {to}"),
            Self::Environment { added, removed, changed } => {
                let parts: Vec<String> = added
                    .iter()
                    .map(|n| format!("+{n}"))
                    .chain(removed.iter().map(|n| format!("-{n}")))
                    .chain(changed.iter().map(|n| format!("~{n}")))
                    .collect();
                format!("Environment: {}", parts.join(", "))
            }
            Self::Command { field, change } => {
                let label = match field {
                    CommandField::Entrypoint => "Entrypoint",
                    CommandField::Command => "Command",
                };
                let what = match change {
                    CommandChange::Overridden => "overridden",
                    CommandChange::BackToImageDefault => "back to the image default",
                    CommandChange::Changed => "changed",
                };
                format!("{label}: {what}")
            }
            Self::PortAdded(port) => format!("Port {} added", port_text(port)),
            Self::PortRemoved(port) => format!("Port {} removed", port_text(port)),
            Self::VolumeAdded(volume) => format!("{} added", volume_text(volume)),
            Self::VolumeRemoved(volume) => format!("{} removed", volume_text(volume)),
            Self::Tty { from, to } => format!("Terminal (TTY): {} -> {}", yes_no(*from), yes_no(*to)),
            Self::OpenStdin { from, to } => format!("Keep stdin open: {} -> {}", yes_no(*from), yes_no(*to)),
            Self::Restart { from, to } => format!("Restart policy: {} -> {}", restart_text(*from), restart_text(*to)),
            Self::Privileged { from, to } => format!("Privileged: {} -> {}", yes_no(*from), yes_no(*to)),
            Self::Network { from, to } => format!("Network: {from} -> {to}"),
            Self::LabelAdded(key) => format!("Label {key} added"),
            Self::LabelRemoved(key) => format!("Label {key} removed"),
            Self::SharedMemory { from, to } => format!("Shared memory: {} -> {}", shm_text(*from), shm_text(*to)),
        }
    }
}

/// The changes between two forms, in the order the confirm step shows them.
pub fn diff_items(before: &ContainerForm, after: &ContainerForm) -> Vec<DiffItem> {
    let mut items = Vec::new();
    if before.name != after.name {
        items.push(DiffItem::Name { from: before.name.clone(), to: after.name.clone() });
    }
    if before.image != after.image {
        items.push(DiffItem::Image { from: before.image.clone(), to: after.image.clone() });
    }
    items.extend(env_diff(before, after));
    let entrypoint = command_change(before.entrypoint.as_ref(), after.entrypoint.as_ref());
    items.extend(entrypoint.map(|change| DiffItem::Command { field: CommandField::Entrypoint, change }));
    let command = command_change(before.cmd.as_ref(), after.cmd.as_ref());
    items.extend(command.map(|change| DiffItem::Command { field: CommandField::Command, change }));
    for port in &after.ports {
        if !before.ports.contains(port) {
            items.push(DiffItem::PortAdded(port.clone()));
        }
    }
    for port in &before.ports {
        if !after.ports.contains(port) {
            items.push(DiffItem::PortRemoved(port.clone()));
        }
    }
    for volume in &after.volumes {
        if !before.volumes.contains(volume) {
            items.push(DiffItem::VolumeAdded(volume.clone()));
        }
    }
    for volume in &before.volumes {
        if !after.volumes.contains(volume) {
            items.push(DiffItem::VolumeRemoved(volume.clone()));
        }
    }
    if before.tty != after.tty {
        items.push(DiffItem::Tty { from: before.tty, to: after.tty });
    }
    if before.open_stdin != after.open_stdin {
        items.push(DiffItem::OpenStdin { from: before.open_stdin, to: after.open_stdin });
    }
    if before.restart != after.restart {
        items.push(DiffItem::Restart { from: before.restart, to: after.restart });
    }
    if before.privileged != after.privileged {
        items.push(DiffItem::Privileged { from: before.privileged, to: after.privileged });
    }
    if before.network_mode != after.network_mode {
        items.push(DiffItem::Network { from: before.network_mode.clone(), to: after.network_mode.clone() });
    }
    for key in after.labels_add.keys() {
        if !before.labels_add.contains_key(key) {
            items.push(DiffItem::LabelAdded(key.clone()));
        }
    }
    for key in before.labels_add.keys() {
        if !after.labels_add.contains_key(key) {
            items.push(DiffItem::LabelRemoved(key.clone()));
        }
    }
    if before.shm_size != after.shm_size {
        items.push(DiffItem::SharedMemory { from: before.shm_size, to: after.shm_size });
    }
    items
}

/// One English line per change between two forms (see [`diff_items`]).
pub fn diff_forms(before: &ContainerForm, after: &ContainerForm) -> Vec<String> {
    diff_items(before, after).iter().map(DiffItem::english).collect()
}

/// The variables added (`+NAME`), removed (`-NAME`) or with a changed value (`~NAME`), or `None` when none are.
fn env_diff(before: &ContainerForm, after: &ContainerForm) -> Option<DiffItem> {
    let old: BTreeMap<&str, &str> = before.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let new: BTreeMap<&str, &str> = after.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let added: Vec<String> =
        after.env.iter().filter(|(name, _)| !old.contains_key(name.as_str())).map(|(name, _)| name.clone()).collect();
    let removed: Vec<String> =
        before.env.iter().filter(|(name, _)| !new.contains_key(name.as_str())).map(|(name, _)| name.clone()).collect();
    let changed: Vec<String> = after
        .env
        .iter()
        .filter(|(name, value)| old.get(name.as_str()).is_some_and(|old_value| *old_value != value.as_str()))
        .map(|(name, _)| name.clone())
        .collect();
    (!(added.is_empty() && removed.is_empty() && changed.is_empty()))
        .then_some(DiffItem::Environment { added, removed, changed })
}

/// How a command changed, or `None` when it did not.
fn command_change(before: Option<&Vec<String>>, after: Option<&Vec<String>>) -> Option<CommandChange> {
    match (before, after) {
        (None, None) => None,
        (Some(a), Some(b)) if a == b => None,
        (None, Some(_)) => Some(CommandChange::Overridden),
        (Some(_), None) => Some(CommandChange::BackToImageDefault),
        (Some(_), Some(_)) => Some(CommandChange::Changed),
    }
}

fn port_text(port: &PortRow) -> String {
    let host = port.host.map_or_else(|| "random".to_owned(), |h| h.to_string());
    let proto = if port.proto == Proto::Udp { "/udp" } else { "" };
    let address = if port.host_ip.is_empty() || port.host_ip == "0.0.0.0" {
        String::new()
    } else {
        format!(" on {}", port.host_ip)
    };
    format!("{host} -> {}{proto}{address}", port.container)
}

fn volume_text(volume: &VolumeRow) -> String {
    let kind = if is_config_bind(volume) {
        "Config file"
    } else {
        match volume.kind {
            VolumeKind::Named => "Volume",
            VolumeKind::Bind => "Bind",
        }
    };
    let read_only = if volume.read_only { " (read-only)" } else { "" };
    format!("{kind} {} -> {}{read_only}", volume.source, volume.target)
}

/// Whether a mount is a config file kept in `/srv/myvm` on the engine (see the file editor, doc 3.9): a bind whose
/// source is that folder or a path under it. The diff and the review screen describe these as config files.
pub fn is_config_bind(volume: &VolumeRow) -> bool {
    volume.kind == VolumeKind::Bind
        && (volume.source == SRV_MYVM || volume.source.strip_prefix(SRV_MYVM).is_some_and(|rest| rest.starts_with('/')))
}

fn yes_no(flag: bool) -> &'static str {
    if flag {
        "yes"
    } else {
        "no"
    }
}

fn restart_text(choice: RestartChoice) -> &'static str {
    match choice {
        RestartChoice::No => "no",
        RestartChoice::UnlessStopped => "unless-stopped",
        RestartChoice::Always => "always",
        RestartChoice::OnFailure => "on-failure",
    }
}

fn shm_text(bytes: Option<u64>) -> String {
    match bytes {
        None => "default".to_owned(),
        Some(b) if b % (1 << 30) == 0 => format!("{} GiB", b >> 30),
        Some(b) if b % (1 << 20) == 0 => format!("{} MiB", b >> 20),
        Some(b) => format!("{b} bytes"),
    }
}

/// The "Recreate with desktop" change: the desktop's mounts and variables, the desktop label, and shared
/// memory of 1 GiB (the larger size is kept). Applying it twice changes nothing more, and anything the form
/// already sets (a mount at the same path, a variable with the same name) keeps its value.
pub fn apply_desktop(form: &mut ContainerForm, x11: bool) {
    let access = desktop_access::desktop_access(x11);
    for (source, target) in access.volumes {
        if !form.volumes.iter().any(|v| v.target == target) {
            form.volumes.push(VolumeRow { kind: VolumeKind::Named, source, target, read_only: false });
        }
    }
    for entry in access.env {
        let (name, value) = split_env(&entry);
        if !form.env.iter().any(|(existing, _)| existing == &name) {
            form.env.push((name, value));
        }
    }
    form.shm_size = Some(form.shm_size.map_or(access.shm_size, |size| size.max(access.shm_size)));
    form.labels_add.insert(desktop_access::LABEL_DESKTOP.to_owned(), "1".to_owned());
}

/// Make `form` mount `source` (a file under `/srv/myvm`, on the engine) at `target` read-only or read-write, as a
/// config file. A row with the same target is replaced, so a layer file or a volume at that path becomes the bind
/// rather than a second row for the same path.
pub fn add_config_bind(form: &mut ContainerForm, source: String, target: String, read_only: bool) {
    let row = VolumeRow { kind: VolumeKind::Bind, source, target: target.clone(), read_only };
    match form.volumes.iter_mut().find(|volume| volume.target == target) {
        Some(existing) => *existing = row,
        None => form.volumes.push(row),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NGINX_ID: &str = "062a63a76fd6e22700af893dbe71aa697c3406517c30bdfffef95baea9273071";
    /// A 64-hex anonymous volume name, as Docker makes one.
    const ANON: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// `GET /images/nginx:alpine/json`, trimmed to the fields the form reads (taken from the engine).
    const NGINX_IMAGE: &str = r#"{"Id":"sha256:25a0ee122bb000ec1286aa01f6dd34c8e01fb1a2c730e723398c513093cdc2c8",
        "RepoTags":["nginx:alpine"],"Config":{"ExposedPorts":{"80/tcp":{}},
        "Env":["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin","NGINX_VERSION=1.31.11",
        "PKG_RELEASE=1","DYNPKG_RELEASE=1","NJS_VERSION=1.0.2","NJS_RELEASE=1","ACME_VERSION=0.4.2"],
        "Entrypoint":["/docker-entrypoint.sh"],"Cmd":["nginx","-g","daemon off;"],"WorkingDir":"/",
        "Labels":{"maintainer":"NGINX Docker Maintainers <docker-maint@nginx.com>"},"StopSignal":"SIGQUIT"}}"#;

    /// `GET /containers/myvm-nginx/json`, trimmed from the engine's reply. It adds a user variable, a named
    /// volume, a bind mount and an anonymous volume, plus host settings the form does not show (memory, DNS,
    /// log configuration), so the tests can see what each rule keeps. ANON_ID stands for the anonymous
    /// volume's name.
    const NGINX_CONTAINER: &str = r#"{"Id":"062a63a76fd6e22700af893dbe71aa697c3406517c30bdfffef95baea9273071",
        "Name":"/myvm-nginx","Created":"2026-12-18T03:36:23.89357304Z","Path":"/docker-entrypoint.sh",
        "Args":["nginx","-g","daemon off;"],"State":{"Status":"running","Running":true,"Paused":false},
        "Mounts":[
          {"Type":"volume","Name":"myvm-nginx-data","Source":"/var/lib/docker/volumes/myvm-nginx-data/_data",
           "Destination":"/usr/share/nginx/html","Driver":"local","Mode":"z","RW":true,"Propagation":""},
          {"Type":"bind","Source":"/srv/myvm/nginx/default.conf","Destination":"/etc/nginx/conf.d/default.conf",
           "Mode":"ro","RW":false,"Propagation":"rprivate"},
          {"Type":"volume","Name":"ANON_ID","Source":"/var/lib/docker/volumes/ANON_ID/_data",
           "Destination":"/var/cache/nginx","Driver":"local","Mode":"","RW":true,"Propagation":""}],
        "Config":{"Hostname":"062a63a76fd6","Domainname":"","User":"","AttachStdin":false,"AttachStdout":false,
          "AttachStderr":false,"ExposedPorts":{"80/tcp":{}},"Tty":false,"OpenStdin":false,"StdinOnce":false,
          "Env":["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin","NGINX_VERSION=1.31.11",
          "PKG_RELEASE=1","DYNPKG_RELEASE=1","NJS_VERSION=1.0.2","NJS_RELEASE=1","ACME_VERSION=0.4.2",
          "APP_MODE=production"],
          "Cmd":["nginx","-g","daemon off;"],"Image":"nginx:alpine","Volumes":null,"WorkingDir":"/",
          "Entrypoint":["/docker-entrypoint.sh"],
          "Labels":{"io.myvm.app":"nginx","io.myvm.open":"browser:http:80:/","io.myvm.title":"Web server (nginx)",
          "maintainer":"NGINX Docker Maintainers <docker-maint@nginx.com>"},"StopSignal":"SIGQUIT"},
        "HostConfig":{"Binds":["myvm-nginx-data:/usr/share/nginx/html",
          "/srv/myvm/nginx/default.conf:/etc/nginx/conf.d/default.conf:ro","ANON_ID:/var/cache/nginx"],
          "ContainerIDFile":"","LogConfig":{"Type":"json-file","Config":{"max-size":"10m"}},
          "NetworkMode":"bridge","PortBindings":{"80/tcp":[{"HostIp":"0.0.0.0","HostPort":"8080"}]},
          "RestartPolicy":{"Name":"unless-stopped","MaximumRetryCount":0},"AutoRemove":false,
          "Privileged":false,"Dns":["1.1.1.1"],"CapAdd":["NET_BIND_SERVICE"],"ShmSize":67108864,
          "Memory":268435456,"CpuShares":512,"Runtime":"runc","ReadonlyRootfs":false},
        "NetworkSettings":{"Networks":{"bridge":{"Aliases":null,"NetworkID":"b3752c09fb183378e9fee4ebd2773adf87f1de91b16c2e29f7c37cdba2015a97","IPAddress":"172.17.0.2"}},
          "Ports":{"80/tcp":[{"HostIp":"0.0.0.0","HostPort":"8080"}]}}}"#;

    fn nginx() -> (Value, Value) {
        let container: Value = serde_json::from_str(&NGINX_CONTAINER.replace("ANON_ID", ANON)).unwrap();
        let image: Value = serde_json::from_str(NGINX_IMAGE).unwrap();
        (container, image)
    }

    /// The form the fixture container shows, as the tests below expect it.
    fn valid_form() -> ContainerForm {
        ContainerForm {
            name: "myvm-nginx".into(),
            image: "nginx:alpine".into(),
            env: vec![("APP_MODE".into(), "production".into())],
            ports: vec![PortRow { host: Some(8080), container: 80, proto: Proto::Tcp, host_ip: "0.0.0.0".into() }],
            volumes: vec![
                VolumeRow {
                    kind: VolumeKind::Named,
                    source: "myvm-nginx-data".into(),
                    target: "/usr/share/nginx/html".into(),
                    read_only: false,
                },
                VolumeRow {
                    kind: VolumeKind::Bind,
                    source: "/srv/myvm/nginx/default.conf".into(),
                    target: "/etc/nginx/conf.d/default.conf".into(),
                    read_only: true,
                },
            ],
            restart: RestartChoice::UnlessStopped,
            network_mode: "bridge".into(),
            ..Default::default()
        }
    }

    /// What Docker reports for a container created from `body` on `image`: the image's environment, entrypoint
    /// and command fill in what the body leaves out, and the binds show up as mounts.
    fn inspected_from(body: &Value, image: &Value) -> Value {
        let image_config = &image["Config"];
        let mut env: Vec<String> = body["Env"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect();
        for entry in image_config["Env"].as_array().unwrap() {
            let entry = entry.as_str().unwrap();
            let name = entry.split('=').next().unwrap();
            if !env.iter().any(|set| set.split('=').next() == Some(name)) {
                env.push(entry.to_owned());
            }
        }
        let cmd = body.get("Cmd").cloned().unwrap_or_else(|| image_config["Cmd"].clone());
        let entrypoint = body.get("Entrypoint").cloned().unwrap_or_else(|| image_config["Entrypoint"].clone());
        let mounts: Vec<Value> = body["HostConfig"]["Binds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|bind| {
                let parts: Vec<&str> = bind.as_str().unwrap().split(':').collect();
                let rw = parts.get(2) != Some(&"ro");
                if parts[0].starts_with('/') {
                    json!({"Type": "bind", "Source": parts[0], "Destination": parts[1], "RW": rw})
                } else {
                    json!({"Type": "volume", "Name": parts[0],
                           "Source": format!("/var/lib/docker/volumes/{}/_data", parts[0]),
                           "Destination": parts[1], "RW": rw})
                }
            })
            .collect();
        let mut networks = Map::new();
        if let Some(endpoints) = body["NetworkingConfig"]["EndpointsConfig"].as_object() {
            for (name, endpoint) in endpoints {
                networks.insert(name.clone(), json!({"Aliases": endpoint["Aliases"].clone()}));
            }
        }
        json!({
            "Id": "new1", "Name": "/myvm-nginx", "State": {"Status": "created"},
            "Config": {"Image": body["Image"], "Env": env, "Cmd": cmd, "Entrypoint": entrypoint,
                       "Tty": body["Tty"], "OpenStdin": body["OpenStdin"], "Labels": body["Labels"]},
            "HostConfig": body["HostConfig"],
            "Mounts": mounts,
            "NetworkSettings": {"Networks": networks},
        })
    }

    #[test]
    fn form_from_inspect_reads_what_the_form_shows() {
        let (old, image) = nginx();
        let form = form_from_inspect(&old, &image).unwrap();
        assert_eq!(form.name, "myvm-nginx");
        assert_eq!(form.image, "nginx:alpine");
        assert_eq!(form.env, vec![("APP_MODE".to_owned(), "production".to_owned())], "the image's variables are left out");
        assert_eq!(form.entrypoint, None);
        assert_eq!(form.cmd, None);
        assert_eq!(
            form.ports,
            vec![PortRow { host: Some(8080), container: 80, proto: Proto::Tcp, host_ip: "0.0.0.0".into() }]
        );
        assert_eq!(form.volumes, valid_form().volumes);
        assert_eq!(form.kept_anonymous, vec!["/var/cache/nginx".to_owned()]);
        assert_eq!(form.restart, RestartChoice::UnlessStopped);
        assert!(!form.tty && !form.open_stdin && !form.privileged);
        assert_eq!(form.network_mode, "bridge");
        assert!(form.labels_add.is_empty());
        assert_eq!(form.shm_size, None);
    }

    #[test]
    fn form_from_inspect_keeps_the_command_and_entrypoint_only_when_they_differ_from_the_image() {
        let (mut old, image) = nginx();
        old["Config"]["Cmd"] = json!(["nginx", "-T"]);
        old["Config"]["Entrypoint"] = json!(["/bin/sh", "-c"]);
        let form = form_from_inspect(&old, &image).unwrap();
        assert_eq!(form.cmd, Some(vec!["nginx".to_owned(), "-T".to_owned()]));
        assert_eq!(form.entrypoint, Some(vec!["/bin/sh".to_owned(), "-c".to_owned()]));
    }

    #[test]
    fn form_from_inspect_compares_image_variables_exactly_and_keeps_a_changed_one() {
        let (mut old, image) = nginx();
        old["Config"]["Env"] = json!(["NGINX_VERSION=1.0.0", "PKG_RELEASE=1", "EXTRA=x"]);
        let form = form_from_inspect(&old, &image).unwrap();
        assert_eq!(
            form.env,
            vec![("NGINX_VERSION".to_owned(), "1.0.0".to_owned()), ("EXTRA".to_owned(), "x".to_owned())]
        );
    }

    #[test]
    fn form_from_inspect_refuses_what_it_cannot_read() {
        let (old, image) = nginx();
        let mut restart = old.clone();
        restart["HostConfig"]["RestartPolicy"]["Name"] = json!("sometimes");
        assert!(form_from_inspect(&restart, &image).unwrap_err().contains("'sometimes'"));

        let mut key = old.clone();
        key["HostConfig"]["PortBindings"] = json!({"x/tcp": [{"HostIp": "", "HostPort": "1"}]});
        assert!(form_from_inspect(&key, &image).unwrap_err().contains("'x/tcp'"));

        let mut host = old.clone();
        host["HostConfig"]["PortBindings"] = json!({"80/tcp": [{"HostIp": "", "HostPort": "http"}]});
        assert!(form_from_inspect(&host, &image).unwrap_err().contains("'http'"));

        assert!(form_from_inspect(&json!({"Name": "/x"}), &image).unwrap_err().contains("no Config"));
    }

    #[test]
    fn create_body_round_trips_through_the_inspected_form() {
        let (old, image) = nginx();
        let form = form_from_inspect(&old, &image).unwrap();
        let body = create_body_from_form(&old, &form).unwrap();
        let again = form_from_inspect(&inspected_from(&body, &image), &image).unwrap();
        // The anonymous volume is not in the body, so the second read has none to remember.
        assert!(again.kept_anonymous.is_empty());
        assert_eq!(ContainerForm { kept_anonymous: form.kept_anonymous.clone(), ..again.clone() }, form);
        // Editing the second form gives the same body again.
        assert_eq!(create_body_from_form(&old, &again).unwrap(), body);
    }

    #[test]
    fn create_body_keeps_what_the_form_does_not_show() {
        let (old, image) = nginx();
        let body = create_body_from_form(&old, &form_from_inspect(&old, &image).unwrap()).unwrap();
        assert_eq!(body["Image"], "nginx:alpine");
        assert_eq!(body["HostConfig"]["Memory"], 268435456);
        assert_eq!(body["HostConfig"]["CpuShares"], 512);
        assert_eq!(body["HostConfig"]["LogConfig"]["Config"]["max-size"], "10m");
        assert_eq!(body["HostConfig"]["Dns"][0], "1.1.1.1");
        assert_eq!(body["HostConfig"]["CapAdd"][0], "NET_BIND_SERVICE");
        assert_eq!(body["HostConfig"]["ShmSize"], 67108864);
        assert_eq!(body["HostConfig"]["Runtime"], "runc");
        assert_eq!(body["WorkingDir"], "/");
        assert_eq!(body["StopSignal"], "SIGQUIT");
        assert_eq!(body["Labels"]["io.myvm.app"], "nginx");
        assert_eq!(body["Labels"]["io.myvm.title"], "Web server (nginx)");
    }

    #[test]
    fn create_body_drops_what_would_pin_the_old_identity() {
        let (mut old, image) = nginx();
        old["HostConfig"]["ContainerIDFile"] = json!("/run/old.cid");
        let body = create_body_from_form(&old, &form_from_inspect(&old, &image).unwrap()).unwrap();
        assert!(body.get("Hostname").is_none(), "the short id hostname is not sent");
        assert!(body.get("Domainname").is_none(), "an empty domain name is not sent");
        assert!(body["HostConfig"].get("ContainerIDFile").is_none());

        let mut named = old.clone();
        named["Config"]["Hostname"] = json!("web-1");
        let body = create_body_from_form(&named, &form_from_inspect(&named, &image).unwrap()).unwrap();
        assert_eq!(body["Hostname"], "web-1", "a hostname the user chose is kept");
    }

    #[test]
    fn create_body_sends_only_the_forms_variables_and_leaves_the_command_to_the_image_when_unset() {
        let (old, image) = nginx();
        let form = form_from_inspect(&old, &image).unwrap();
        let body = create_body_from_form(&old, &form).unwrap();
        assert_eq!(body["Env"], json!(["APP_MODE=production"]), "the image brings its own variables");
        assert!(body.get("Entrypoint").is_none());
        assert!(body.get("Cmd").is_none());

        let mut custom = form.clone();
        custom.entrypoint = Some(vec!["sh".into(), "-c".into()]);
        custom.cmd = Some(vec!["echo hi".into()]);
        custom.env = vec![("APP_MODE".into(), "debug".into()), ("EXTRA".into(), "1".into())];
        let body = create_body_from_form(&old, &custom).unwrap();
        assert_eq!(body["Entrypoint"], json!(["sh", "-c"]));
        assert_eq!(body["Cmd"], json!(["echo hi"]));
        assert_eq!(body["Env"], json!(["APP_MODE=debug", "EXTRA=1"]));
    }

    #[test]
    fn create_body_rebuilds_ports_and_mounts_without_listing_a_mount_twice() {
        let (old, image) = nginx();
        let mut form = form_from_inspect(&old, &image).unwrap();
        form.ports = vec![
            PortRow { host: None, container: 80, proto: Proto::Tcp, host_ip: String::new() },
            PortRow { host: Some(53), container: 53, proto: Proto::Udp, host_ip: "127.0.0.1".into() },
        ];
        form.volumes.pop();
        let body = create_body_from_form(&old, &form).unwrap();
        assert_eq!(body["ExposedPorts"], json!({"80/tcp": {}, "53/udp": {}}));
        assert_eq!(
            body["HostConfig"]["PortBindings"],
            json!({
                "80/tcp": [{"HostIp": "", "HostPort": ""}],
                "53/udp": [{"HostIp": "127.0.0.1", "HostPort": "53"}]
            })
        );
        assert_eq!(body["HostConfig"]["Binds"], json!(["myvm-nginx-data:/usr/share/nginx/html"]));
        assert!(body["HostConfig"].get("Mounts").is_none());
    }

    #[test]
    fn create_body_sets_the_restart_policy_and_keeps_old_retries_only_for_on_failure() {
        let (old, image) = nginx();
        let mut form = form_from_inspect(&old, &image).unwrap();
        assert_eq!(
            create_body_from_form(&old, &form).unwrap()["HostConfig"]["RestartPolicy"],
            json!({"Name": "unless-stopped", "MaximumRetryCount": 0})
        );
        form.restart = RestartChoice::No;
        assert_eq!(
            create_body_from_form(&old, &form).unwrap()["HostConfig"]["RestartPolicy"],
            json!({"Name": "no", "MaximumRetryCount": 0})
        );
        form.restart = RestartChoice::OnFailure;
        assert_eq!(
            create_body_from_form(&old, &form).unwrap()["HostConfig"]["RestartPolicy"],
            json!({"Name": "on-failure", "MaximumRetryCount": 0}),
            "from another policy there are no old retries to keep"
        );
        let mut retrying = old.clone();
        retrying["HostConfig"]["RestartPolicy"] = json!({"Name": "on-failure", "MaximumRetryCount": 3});
        assert_eq!(
            create_body_from_form(&retrying, &form).unwrap()["HostConfig"]["RestartPolicy"],
            json!({"Name": "on-failure", "MaximumRetryCount": 3})
        );
    }

    #[test]
    fn create_body_adds_user_networks_with_their_aliases_but_not_the_old_short_id() {
        let (mut old, image) = nginx();
        let bridge = create_body_from_form(&old, &form_from_inspect(&old, &image).unwrap()).unwrap();
        assert!(bridge.get("NetworkingConfig").is_none(), "the default bridge needs no endpoints");

        old["HostConfig"]["NetworkMode"] = json!("appnet");
        old["NetworkSettings"]["Networks"] = json!({"appnet": {"Aliases": ["web", &NGINX_ID[..12]]}});
        let body = create_body_from_form(&old, &form_from_inspect(&old, &image).unwrap()).unwrap();
        assert_eq!(body["NetworkingConfig"]["EndpointsConfig"], json!({"appnet": {"Aliases": ["web"]}}));
        assert_eq!(body["HostConfig"]["NetworkMode"], "appnet");

        // A user network named by the mode still gets an endpoint when the inspect does not list it.
        old["NetworkSettings"]["Networks"] = json!({});
        let body = create_body_from_form(&old, &form_from_inspect(&old, &image).unwrap()).unwrap();
        assert_eq!(body["NetworkingConfig"]["EndpointsConfig"], json!({"appnet": {"Aliases": []}}));
    }

    #[test]
    fn create_body_merges_extra_labels_and_keeps_the_larger_shared_memory() {
        let (old, image) = nginx();
        let mut form = form_from_inspect(&old, &image).unwrap();
        form.labels_add.insert("io.myvm.desktop".into(), "1".into());
        let body = create_body_from_form(&old, &form).unwrap();
        assert_eq!(body["Labels"]["io.myvm.desktop"], "1");
        assert_eq!(body["Labels"]["io.myvm.app"], "nginx", "labels already there stay");
        assert_eq!(body["HostConfig"]["ShmSize"], 67108864, "no size on the form keeps the old one");

        form.shm_size = Some(1 << 30);
        assert_eq!(create_body_from_form(&old, &form).unwrap()["HostConfig"]["ShmSize"], 1 << 30);
        let mut big = old.clone();
        big["HostConfig"]["ShmSize"] = json!(2u64 << 30);
        assert_eq!(create_body_from_form(&big, &form).unwrap()["HostConfig"]["ShmSize"], 2u64 << 30);
    }

    #[test]
    fn create_body_refuses_a_container_without_a_config() {
        let err = create_body_from_form(&json!({"Id": "x"}), &ContainerForm::default()).unwrap_err();
        assert!(err.contains("no Config"));
    }

    #[test]
    fn validate_form_accepts_a_good_form_and_flags_each_kind_of_problem_at_its_row() {
        let fields = |form: &ContainerForm, taken: &[u16]| -> Vec<FormField> {
            let taken: HashSet<u16> = taken.iter().copied().collect();
            validate_form(form, &taken).into_iter().map(|p| p.field).collect()
        };
        assert!(fields(&valid_form(), &[]).is_empty());
        assert_eq!(fields(&valid_form(), &[8080]), vec![FormField::Port(0)], "another container publishes 8080");

        let mut form = valid_form();
        form.name = String::new();
        assert_eq!(fields(&form, &[]), vec![FormField::Name]);
        form.name = "web one".into();
        assert_eq!(fields(&form, &[]), vec![FormField::Name]);
        form.name = "-web".into();
        assert_eq!(fields(&form, &[]), vec![FormField::Name]);

        let mut form = valid_form();
        form.image = "bad image".into();
        assert_eq!(fields(&form, &[]), vec![FormField::Image]);
        form.image = " ".into();
        assert_eq!(fields(&form, &[]), vec![FormField::Image]);

        let mut form = valid_form();
        form.env = vec![("".into(), "x".into())];
        assert_eq!(fields(&form, &[]), vec![FormField::Env(0)]);
        form.env = vec![("A=B".into(), "x".into())];
        assert_eq!(fields(&form, &[]), vec![FormField::Env(0)]);
        form.env = vec![("A B".into(), "x".into())];
        assert_eq!(fields(&form, &[]), vec![FormField::Env(0)]);
        form.env = vec![("K".into(), "1".into()), ("K".into(), "2".into())];
        assert_eq!(fields(&form, &[]), vec![FormField::Env(1)], "the second of two equal names is flagged");

        let port = |host: Option<u16>, container: u16| PortRow { host, container, proto: Proto::Tcp, host_ip: String::new() };
        let mut form = valid_form();
        form.ports = vec![port(Some(9000), 80), port(Some(9000), 81)];
        assert_eq!(fields(&form, &[]), vec![FormField::Port(1)]);
        form.ports = vec![port(Some(9000), 0)];
        assert_eq!(fields(&form, &[]), vec![FormField::Port(0)]);
        form.ports = vec![port(Some(0), 80)];
        assert_eq!(fields(&form, &[]), vec![FormField::Port(0)]);
        form.ports = vec![port(None, 80), port(None, 81)];
        assert!(fields(&form, &[]).is_empty(), "random host ports never clash");

        let mut form = valid_form();
        form.volumes[0].target = "data".into();
        assert_eq!(fields(&form, &[]), vec![FormField::Volume(0)]);
        let mut form = valid_form();
        form.volumes[1].target = "/usr/share/nginx/html".into();
        assert_eq!(fields(&form, &[]), vec![FormField::Volume(1)]);
        let mut form = valid_form();
        form.volumes[0].source = "x".into();
        assert_eq!(fields(&form, &[]), vec![FormField::Volume(0)], "a volume name needs two characters");
        let mut form = valid_form();
        form.volumes[1].source = "relative/path".into();
        assert_eq!(fields(&form, &[]), vec![FormField::Volume(1)]);
    }

    #[test]
    fn diff_forms_lists_each_change_and_never_prints_a_value() {
        let mut before = valid_form();
        before.env = vec![("BAR".into(), "1".into()), ("BAZ".into(), "1".into())];
        assert!(diff_forms(&before, &before).is_empty());

        let mut after = before.clone();
        after.env = vec![("FOO".into(), "hunter2".into()), ("BAZ".into(), "debug-secret".into())];
        after.ports = vec![PortRow { host: Some(9090), container: 80, proto: Proto::Tcp, host_ip: "0.0.0.0".into() }];
        after.volumes.pop();
        after.cmd = Some(vec!["nginx".into(), "-T".into()]);
        after.restart = RestartChoice::Always;
        after.shm_size = Some(1 << 30);
        after.labels_add.insert("io.myvm.desktop".into(), "1".into());

        let lines = diff_forms(&before, &after);
        assert_eq!(
            lines,
            vec![
                "Environment: +FOO, -BAR, ~BAZ",
                "Command: overridden",
                "Port 9090 -> 80 added",
                "Port 8080 -> 80 removed",
                "Config file /srv/myvm/nginx/default.conf -> /etc/nginx/conf.d/default.conf (read-only) removed",
                "Restart policy: unless-stopped -> always",
                "Label io.myvm.desktop added",
                "Shared memory: default -> 1 GiB",
            ]
        );
        for line in &lines {
            assert!(!line.contains("hunter2") && !line.contains("debug-secret") && !line.contains("production"));
        }
    }

    #[test]
    fn diff_describes_a_port_on_udp_or_a_named_address_and_a_volume_added() {
        let before = valid_form();
        let mut after = before.clone();
        after.ports.push(PortRow { host: None, container: 53, proto: Proto::Udp, host_ip: "127.0.0.1".into() });
        after.volumes.push(VolumeRow {
            kind: VolumeKind::Named,
            source: "cache-data".into(),
            target: "/var/cache".into(),
            read_only: false,
        });
        assert_eq!(
            diff_forms(&before, &after),
            vec!["Port random -> 53/udp on 127.0.0.1 added", "Volume cache-data -> /var/cache added"]
        );
    }

    #[test]
    fn apply_desktop_adds_the_access_once_and_keeps_what_the_form_already_sets() {
        let (old, image) = nginx();
        let mut form = form_from_inspect(&old, &image).unwrap();
        apply_desktop(&mut form, false);
        assert!(form.volumes.contains(&VolumeRow {
            kind: VolumeKind::Named,
            source: "myvm-desktop-run".into(),
            target: "/tmp/myvm-desktop".into(),
            read_only: false,
        }));
        assert!(form.env.contains(&("WAYLAND_DISPLAY".into(), "wayland-0".into())));
        assert!(form.env.contains(&("XDG_RUNTIME_DIR".into(), "/tmp/myvm-desktop/wl".into())));
        assert_eq!(form.shm_size, Some(1 << 30));
        assert_eq!(form.labels_add.get("io.myvm.desktop").map(String::as_str), Some("1"));

        let once = form.clone();
        apply_desktop(&mut form, false);
        assert_eq!(form, once, "applying it twice changes nothing more");
        apply_desktop(&mut form, true);
        assert!(form.env.contains(&("DISPLAY".into(), ":0".into())));
        assert_eq!(form.volumes.iter().filter(|v| v.target == "/tmp/.X11-unix").count(), 1);

        let body = create_body_from_form(&old, &form).unwrap();
        assert_eq!(body["HostConfig"]["ShmSize"], 1 << 30);
        assert_eq!(body["Labels"]["io.myvm.desktop"], "1");

        let mut own = valid_form();
        own.volumes.push(VolumeRow {
            kind: VolumeKind::Bind,
            source: "/srv/x".into(),
            target: "/tmp/myvm-desktop".into(),
            read_only: true,
        });
        own.env.push(("WAYLAND_DISPLAY".into(), "custom-0".into()));
        own.shm_size = Some(2 << 30);
        apply_desktop(&mut own, false);
        assert_eq!(own.volumes.iter().filter(|v| v.target == "/tmp/myvm-desktop").count(), 1, "the form's own mount wins");
        assert_eq!(own.env.iter().filter(|(k, _)| k.as_str() == "WAYLAND_DISPLAY").count(), 1);
        assert!(own.env.contains(&("WAYLAND_DISPLAY".into(), "custom-0".into())));
        assert_eq!(own.shm_size, Some(2 << 30), "the larger shared memory is kept");
    }

    #[test]
    fn add_config_bind_adds_a_bind_row_and_replaces_a_row_with_the_same_target() {
        let mut form = valid_form();
        let before = form.volumes.len();
        add_config_bind(&mut form, "/srv/myvm/web/app.conf".into(), "/etc/app/app.conf".into(), false);
        assert_eq!(form.volumes.len(), before + 1);
        let row = form.volumes.last().unwrap();
        assert_eq!(
            (row.kind, row.source.as_str(), row.target.as_str(), row.read_only),
            (VolumeKind::Bind, "/srv/myvm/web/app.conf", "/etc/app/app.conf", false)
        );

        // A named volume at the same target is converted, not duplicated.
        add_config_bind(&mut form, "/srv/myvm/web/data.conf".into(), "/usr/share/nginx/html".into(), true);
        assert_eq!(form.volumes.len(), before + 1, "the row with that target is replaced");
        let converted = form.volumes.iter().find(|v| v.target == "/usr/share/nginx/html").unwrap();
        assert_eq!(
            (converted.kind, converted.source.as_str(), converted.read_only),
            (VolumeKind::Bind, "/srv/myvm/web/data.conf", true)
        );
    }

    #[test]
    fn add_config_bind_keeps_a_form_that_validates_and_binds_in_the_create_body() {
        let mut form = valid_form();
        add_config_bind(&mut form, "/srv/myvm/web/app.conf".into(), "/etc/app/app.conf".into(), true);
        assert!(validate_form(&form, &HashSet::new()).is_empty(), "{:?}", validate_form(&form, &HashSet::new()));
        let old = json!({
            "Config": {"Image": "nginx:alpine", "Env": ["APP_MODE=production"]},
            "HostConfig": {"NetworkMode": "bridge"},
        });
        let body = create_body_from_form(&old, &form).unwrap();
        let binds: Vec<&str> = body["HostConfig"]["Binds"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(binds.contains(&"/srv/myvm/web/app.conf:/etc/app/app.conf:ro"), "{binds:?}");
    }

    #[test]
    fn a_bind_from_srv_myvm_is_described_as_a_config_file_in_the_diff() {
        let before = valid_form();
        let mut after = valid_form();
        add_config_bind(&mut after, "/srv/myvm/web/app.conf".into(), "/etc/app/app.conf".into(), true);
        assert_eq!(
            diff_forms(&before, &after),
            vec!["Config file /srv/myvm/web/app.conf -> /etc/app/app.conf (read-only) added".to_owned()]
        );
        // A bind from another host folder keeps the plain wording, and so does a name that only starts the same way.
        let plain = VolumeRow { kind: VolumeKind::Bind, source: "/srv/myvm2/x".into(), target: "/x".into(), read_only: false };
        assert!(!is_config_bind(&plain));
        assert!(is_config_bind(&VolumeRow { source: "/srv/myvm".into(), ..plain.clone() }), "the folder itself");
        assert!(!is_config_bind(&VolumeRow { kind: VolumeKind::Named, source: "/srv/myvm/x".into(), ..plain.clone() }));
        assert_eq!(
            diff_forms(&before, &{
                let mut form = valid_form();
                form.volumes.push(plain.clone());
                form
            }),
            vec!["Bind /srv/myvm2/x -> /x added".to_owned()]
        );
    }
}
