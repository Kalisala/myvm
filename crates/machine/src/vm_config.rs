//! Portable TOML VM definitions (`vm.toml`) and VM library directory management.
//!
//! Default library path:
//! - `$MYVM_HOME/vms/<name>/vm.toml` if `MYVM_HOME` is set
//! - `%USERPROFILE%\.myvm\vms\<name>\vm.toml` on Windows
//! - `$HOME/.myvm/vms/<name>/vm.toml` on Unix

use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// File name of a VM definition inside its directory.
pub const VM_CONFIG_FILE: &str = "vm.toml";
/// File name of the live process-per-VM IPC state descriptor inside a VM directory.
pub const VM_RUN_STATE_FILE: &str = ".run.json";

/// Guest OS preset used by the New-VM wizard and `myvm vm create`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuestPreset {
    Linux,
    Windows11,
    Custom,
}

/// Complete declarative definition of a virtual machine (`vm.toml`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmDefinition {
    pub name: String,
    #[serde(default = "default_preset")]
    pub preset: GuestPreset,
    /// Directory containing OVMF `code.fd` and `vars.fd`.
    pub firmware: PathBuf,
    /// Writable OVMF NVRAM file (defaults to `<vm-dir>/vars.fd`).
    #[serde(default)]
    pub vars: Option<PathBuf>,
    /// Virtual CPUs (1..=255).
    #[serde(default = "default_vcpus")]
    pub vcpus: u32,
    /// Guest RAM in MiB (e.g. 2048 = 2 GiB).
    #[serde(default = "default_ram_mib")]
    pub ram_mib: u64,
    /// Primary NVMe virtual disk image (`.qcow2`, `.vhdx`, or `.raw`).
    #[serde(default)]
    pub disk: Option<PathBuf>,
    /// Optical disc ISO image attached to AHCI ATAPI.
    #[serde(default)]
    pub iso: Option<PathBuf>,
    /// Virtual USB Mass Storage disk images attached to xHCI.
    #[serde(default)]
    pub usb_disks: Vec<PathBuf>,
    /// Host USB passthrough filters (`VID:PID` hex strings).
    #[serde(default)]
    pub usb: Vec<String>,
    /// Optional COM2 target (`COM3:115200`, `loopback`, `tcp:host:port`).
    #[serde(default)]
    pub com2: Option<String>,
    /// Enable Intel 82574L (`e1000e`) user-mode NAT networking.
    #[serde(default = "default_true")]
    pub net: bool,
    /// Host-to-guest TCP port forwards in the CLI syntax `[tcp:][HOSTADDR:]HOSTPORT:GUESTPORT`.
    #[serde(default)]
    pub forwards: Vec<String>,
    /// Enable Intel ICH9 HDA audio.
    #[serde(default = "default_true")]
    pub audio: bool,
    /// Enable Hyper-V CPUID/MSR enlightenments.
    #[serde(default = "default_true")]
    pub hyperv: bool,
    /// Enable TPM 2.0 CRB device.
    #[serde(default = "default_true")]
    pub tpm: bool,
    /// Try large pages for guest RAM.
    #[serde(default = "default_true")]
    pub large_pages: bool,
    /// Show the live stats HUD overlay on startup in GUI mode.
    #[serde(default)]
    pub hud: bool,
    /// Docker engine settings (`myvm docker`). Absent for ordinary VMs; kept last so the
    /// `[docker]` table follows every plain value when serialized.
    #[serde(default)]
    pub docker: Option<DockerSettings>,
}

/// Settings for a VM that runs a Docker engine, stored as `[docker]` in `vm.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockerSettings {
    /// Host TCP port that reaches the engine's API (guest port 2375).
    #[serde(default = "default_docker_api_port")]
    pub api_port: u16,
    /// Publish the TCP ports of running containers on the host automatically.
    #[serde(default = "default_true")]
    pub auto_publish: bool,
    /// Host address that auto-published container ports listen on.
    #[serde(default = "default_docker_publish_addr")]
    pub publish_addr: Ipv4Addr,
    /// Run the graphical desktop container (`myvm-desktop`) whenever the engine is running.
    #[serde(default)]
    pub desktop: bool,
    /// Let containers on the desktop use X11 (through Xwayland) as well as Wayland.
    #[serde(default = "default_true")]
    pub desktop_x11: bool,
    /// The desktop's keyboard layout, an xkb name such as `us` or `de`, or `auto` to follow the Windows
    /// keyboard when the desktop starts (doc section 3.9, phase 3).
    #[serde(default = "default_xkb_layout")]
    pub xkb_layout: String,
    /// The xkb variant of the layout, such as `intl`. Empty for the layout's default.
    #[serde(default)]
    pub xkb_variant: String,
    /// Install the Chinese input add-on (fcitx5 with chewing) in the desktop image. It adds about 150 MB.
    #[serde(default)]
    pub ime: bool,
    /// Sound for the desktop: its containers play through the Windows speakers (doc section 5a). It needs the engine VM's
    /// HDA audio device, which the host turns on in the VM's `audio` setting when the desktop is on and this is on; the
    /// change takes effect at the engine's next start.
    #[serde(default = "default_true")]
    pub audio: bool,
    /// The terminal the manager's Terminal buttons open: `console` (the Windows console) or `foot` (a
    /// terminal on the desktop, when the desktop is on).
    #[serde(default = "default_terminal")]
    pub terminal: String,
    /// The host port that reaches the desktop agent (`myvm-agent`, guest port 7410). 0 turns the agent off. The
    /// forward is on 127.0.0.1 only, like the API port (doc section 3.8, phase 4a).
    #[serde(default = "default_agent_port")]
    pub agent_port: u16,
    /// Share text between the Windows clipboard and the desktop's while the desktop window is open (doc section
    /// 3.8, phase 4b). Text copied on Windows, passwords included, then appears in the desktop's clipboard, where
    /// the apps in the desktop can read it. `myvm docker agent clipboard off` stops the guest side too.
    #[serde(default = "default_true")]
    pub clipboard_sync: bool,
    /// Windows folders the containers can bind-mount, as `[[docker.shares]]` (doc section 23, phase 5b-2). Kept last:
    /// an array of tables follows every plain value in the `[docker]` table. The checks are in `dockerkit::shares`.
    #[serde(default)]
    pub shares: Vec<ShareConfig>,
}

/// One Windows folder shared with the engine: a `[[docker.shares]]` entry in `vm.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareConfig {
    /// Letters, digits, `-` and `_`, up to 32 characters. The folder appears in the engine as `/mnt/host/<name>`.
    pub name: String,
    /// The Windows folder: absolute, with a drive letter, and it must exist.
    pub path: String,
    /// Mount it read-only. The share server refuses writes too, so this is not only a mount flag.
    #[serde(default, skip_serializing_if = "is_false")]
    pub read_only: bool,
    /// Allow a drive root such as `C:\`. Off by default: a root gives the containers the whole drive.
    #[serde(default, skip_serializing_if = "is_false")]
    pub allow_root: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn default_docker_api_port() -> u16 {
    2375
}
fn default_docker_publish_addr() -> Ipv4Addr {
    Ipv4Addr::LOCALHOST
}
/// The keyboard layout the desktop follows: the Windows keyboard, resolved when the desktop starts.
pub const XKB_LAYOUT_AUTO: &str = "auto";
fn default_xkb_layout() -> String {
    XKB_LAYOUT_AUTO.to_owned()
}
/// The Windows console. The other choice is `foot`, a terminal on the desktop.
pub const TERMINAL_CONSOLE: &str = "console";
/// A terminal on the desktop (`foot`). It needs the desktop to be on; without it the console is used.
pub const TERMINAL_FOOT: &str = "foot";
fn default_terminal() -> String {
    TERMINAL_CONSOLE.to_owned()
}
/// The desktop agent's port, on the host and in the guest. It is the agent's `DEFAULT_PORT` (myvm-agent).
pub const DEFAULT_AGENT_PORT: u16 = 7410;
fn default_agent_port() -> u16 {
    DEFAULT_AGENT_PORT
}

impl Default for DockerSettings {
    fn default() -> Self {
        Self {
            api_port: default_docker_api_port(),
            auto_publish: true,
            publish_addr: default_docker_publish_addr(),
            desktop: false,
            desktop_x11: true,
            xkb_layout: default_xkb_layout(),
            xkb_variant: String::new(),
            ime: false,
            audio: true,
            terminal: default_terminal(),
            agent_port: default_agent_port(),
            clipboard_sync: true,
            shares: Vec::new(),
        }
    }
}

fn default_preset() -> GuestPreset {
    GuestPreset::Linux
}
fn default_vcpus() -> u32 {
    2
}
fn default_ram_mib() -> u64 {
    2048
}
fn default_true() -> bool {
    true
}

impl VmDefinition {
    /// Build a sensible default VM definition for `preset`.
    pub fn for_preset(name: impl Into<String>, preset: GuestPreset, firmware: PathBuf) -> Self {
        let (vcpus, ram_mib, tpm, hyperv) = match preset {
            // 4 GiB: live ISOs keep their root filesystem in RAM, and a 2 GiB live desktop
            // thrashes to a standstill once a modern browser starts.
            GuestPreset::Linux => (2, 4096, false, true),
            GuestPreset::Windows11 => (4, 4096, true, true),
            GuestPreset::Custom => (2, 2048, false, true),
        };
        Self {
            name: name.into(),
            preset,
            firmware,
            vars: None,
            vcpus,
            ram_mib,
            disk: None,
            iso: None,
            usb_disks: Vec::new(),
            usb: Vec::new(),
            com2: None,
            net: true,
            forwards: Vec::new(),
            audio: true,
            hyperv,
            tpm,
            large_pages: true,
            hud: false,
            docker: None,
        }
    }

    /// Parse `forwards` into port forwards. Forwards need the NAT NIC, so `net` must be on.
    pub fn parsed_forwards(&self) -> Result<Vec<devices::PortForward>, String> {
        if self.forwards.is_empty() {
            return Ok(Vec::new());
        }
        if !self.net {
            return Err("port forwards need the network adapter (set net = true)".to_owned());
        }
        self.forwards
            .iter()
            .map(|spec| spec.parse::<devices::PortForward>().map_err(|e| format!("forward: {e}")))
            .collect()
    }

    /// Guest RAM in bytes.
    pub fn ram_bytes(&self) -> u64 {
        self.ram_mib.saturating_mul(1 << 20)
    }

    /// Resolve a path field relative to `vm_dir` when it is not absolute.
    pub fn resolve_path(vm_dir: &Path, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            vm_dir.join(path)
        }
    }

    /// Load a `vm.toml` file from disk.
    pub fn load(path: &Path) -> io::Result<Self> {
        let text = fs::read_to_string(path)?;
        toml::from_str(&text)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display())))
    }

    /// Serialize and write this definition as pretty TOML.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        fs::write(path, text)
    }
}

/// One discovered VM entry inside a library directory.
#[derive(Clone, Debug)]
pub struct VmEntry {
    pub dir: PathBuf,
    pub config_path: PathBuf,
    pub def: VmDefinition,
}

impl VmEntry {
    pub fn run_state_path(&self) -> PathBuf {
        self.dir.join(VM_RUN_STATE_FILE)
    }

    pub fn snapshots_dir(&self) -> PathBuf {
        self.dir.join("snapshots")
    }

    pub fn resolved_disk(&self) -> Option<PathBuf> {
        self.def.disk.as_deref().map(|p| VmDefinition::resolve_path(&self.dir, p))
    }

    pub fn resolved_vars(&self) -> Option<PathBuf> {
        self.def.vars.as_deref().map(|p| VmDefinition::resolve_path(&self.dir, p))
    }

    pub fn resolved_iso(&self) -> Option<PathBuf> {
        self.def.iso.as_deref().map(|p| VmDefinition::resolve_path(&self.dir, p))
    }
}

/// Return the default MyVM home directory (`$MYVM_HOME` or `~/.myvm`).
pub fn default_myvm_home() -> PathBuf {
    if let Ok(custom) = std::env::var("MYVM_HOME")
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.trim().is_empty()
    {
        return PathBuf::from(profile).join(".myvm");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".myvm");
    }
    PathBuf::from(".myvm")
}

/// Return the default directory containing named VM folders (`<myvm_home>/vms`).
pub fn default_vms_dir() -> PathBuf {
    default_myvm_home().join("vms")
}

/// Auto-locate the bundled OVMF firmware directory (`firmware/ovmf` next to CWD
/// or the executable).
pub fn detect_firmware_dir() -> PathBuf {
    let cwd_candidate = PathBuf::from("firmware").join("ovmf");
    if cwd_candidate.join("code.fd").exists() {
        return fs::canonicalize(&cwd_candidate).unwrap_or(cwd_candidate);
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(4) {
            let cand = ancestor.join("firmware").join("ovmf");
            if cand.join("code.fd").exists() {
                return cand;
            }
        }
    }
    cwd_candidate
}

/// Validate a VM name so it is safe as a directory name.
pub fn validate_vm_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("VM name cannot be empty".to_owned());
    }
    if trimmed == "." || trimmed == ".." {
        return Err("VM name cannot be '.' or '..'".to_owned());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
    {
        return Err("VM name may only contain letters, digits, spaces, '-', '_', '.'".to_owned());
    }
    Ok(())
}

/// List all valid VMs inside `vms_dir`, sorted alphabetically by name.
pub fn list_vms_in(vms_dir: &Path) -> io::Result<Vec<VmEntry>> {
    if !vms_dir.exists() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for item in fs::read_dir(vms_dir)? {
        let item = item?;
        let dir = item.path();
        if !dir.is_dir() {
            continue;
        }
        let config_path = dir.join(VM_CONFIG_FILE);
        if !config_path.is_file() {
            continue;
        }
        match VmDefinition::load(&config_path) {
            Ok(def) => entries.push(VmEntry { dir, config_path, def }),
            Err(e) => log::warn!("skipping invalid VM config {}: {e}", config_path.display()),
        }
    }
    entries.sort_by_key(|a| a.def.name.to_lowercase());
    Ok(entries)
}

/// Resolve a user-supplied VM reference: either a direct path to a `vm.toml`
/// file/folder, or a named VM inside `vms_dir`.
pub fn resolve_vm_entry(vms_dir: &Path, name_or_path: &str) -> io::Result<VmEntry> {
    let direct = PathBuf::from(name_or_path);
    let config_path = if direct.is_file() {
        direct
    } else if direct.join(VM_CONFIG_FILE).is_file() {
        direct.join(VM_CONFIG_FILE)
    } else {
        vms_dir.join(name_or_path).join(VM_CONFIG_FILE)
    };
    let dir = config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let def = VmDefinition::load(&config_path)?;
    Ok(VmEntry { dir, config_path, def })
}

/// Parameters for creating a new managed VM (wizard or `myvm vm create`).
#[derive(Clone, Debug)]
pub struct CreateVmParams {
    pub name: String,
    pub preset: GuestPreset,
    pub firmware: PathBuf,
    pub vcpus: u32,
    pub ram_mib: u64,
    /// Size of the new virtual disk in bytes (`0` skips disk creation).
    pub disk_bytes: u64,
    pub disk_format: storage::DiskFormat,
    pub iso: Option<PathBuf>,
    pub net: bool,
    pub audio: bool,
    pub hyperv: bool,
    pub tpm: bool,
}

/// Create `<vms_dir>/<name>/` with `vm.toml`, optional virtual disk image, and
/// per-VM `vars.fd` copied from `<firmware>/vars.fd` if present.
pub fn create_vm_in(vms_dir: &Path, params: &CreateVmParams) -> io::Result<VmEntry> {
    validate_vm_name(&params.name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let dir = vms_dir.join(params.name.trim());
    if dir.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("VM '{}' already exists at {}", params.name, dir.display()),
        ));
    }
    fs::create_dir_all(&dir)?;

    let disk_rel = if params.disk_bytes > 0 {
        let ext = match params.disk_format {
            storage::DiskFormat::Raw => "raw",
            storage::DiskFormat::Qcow2 => "qcow2",
            storage::DiskFormat::Vhdx => "vhdx",
        };
        let filename = format!("disk.{ext}");
        let disk_path = dir.join(&filename);
        storage::create_disk(&disk_path, params.disk_format, params.disk_bytes)?;
        Some(PathBuf::from(filename))
    } else {
        None
    };

    let vars_src = params.firmware.join("vars.fd");
    let vars_rel = if vars_src.is_file() {
        let dst = dir.join("vars.fd");
        fs::copy(&vars_src, &dst)?;
        Some(PathBuf::from("vars.fd"))
    } else {
        Some(PathBuf::from("vars.fd"))
    };

    let def = VmDefinition {
        name: params.name.trim().to_owned(),
        preset: params.preset,
        firmware: params.firmware.clone(),
        vars: vars_rel,
        vcpus: params.vcpus.clamp(1, 255),
        ram_mib: params.ram_mib.max(128),
        disk: disk_rel,
        iso: params.iso.clone(),
        usb_disks: Vec::new(),
        usb: Vec::new(),
        com2: None,
        net: params.net,
        forwards: Vec::new(),
        audio: params.audio,
        hyperv: params.hyperv,
        tpm: params.tpm,
        large_pages: true,
        hud: false,
        docker: None,
    };

    let config_path = dir.join(VM_CONFIG_FILE);
    def.save(&config_path)?;
    Ok(VmEntry { dir, config_path, def })
}

/// Permanently remove a managed VM directory and all its files.
pub fn delete_vm_dir(entry: &VmEntry) -> io::Result<()> {
    fs::remove_dir_all(&entry.dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_definition_round_trips_toml_and_manages_library() {
        let tmp = std::env::temp_dir().join(format!("myvm-cfg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let entry = create_vm_in(
            &tmp,
            &CreateVmParams {
                name: "alpine-dev".into(),
                preset: GuestPreset::Linux,
                firmware: PathBuf::from("firmware/ovmf"),
                vcpus: 2,
                ram_mib: 1024,
                disk_bytes: 8 << 20,
                disk_format: storage::DiskFormat::Qcow2,
                iso: None,
                net: true,
                audio: true,
                hyperv: true,
                tpm: true,
            },
        )
        .unwrap();

        assert!(entry.config_path.is_file());
        assert!(entry.resolved_disk().unwrap().is_file());

        let listed = list_vms_in(&tmp).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].def.name, "alpine-dev");
        assert_eq!(listed[0].def.ram_bytes(), 1024 << 20);

        let loaded = resolve_vm_entry(&tmp, "alpine-dev").unwrap();
        assert_eq!(loaded.def, entry.def);

        delete_vm_dir(&loaded).unwrap();
        assert!(list_vms_in(&tmp).unwrap().is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn docker_shares_parse_as_array_of_tables_with_safe_defaults() {
        // An old [docker] table has no shares, so nothing is served.
        let old: VmDefinition = toml::from_str("name = \"d\"\nfirmware = \"fw\"\n[docker]\napi_port = 2375\n").unwrap();
        assert!(old.docker.unwrap().shares.is_empty());
        let def: VmDefinition = toml::from_str(
            "name = \"d\"\nfirmware = \"fw\"\n[docker]\n[[docker.shares]]\nname = \"docs\"\npath = 'C:\\Users\\me\\Docs'\n\
             [[docker.shares]]\nname = \"ro\"\npath = 'D:\\data'\nread_only = true\n",
        )
        .unwrap();
        let shares = def.docker.unwrap().shares;
        assert_eq!(shares.len(), 2);
        assert_eq!(shares[0], ShareConfig { name: "docs".into(), path: r"C:\Users\me\Docs".into(), read_only: false, allow_root: false });
        assert!(shares[1].read_only && !shares[1].allow_root);
    }

    #[test]
    fn docker_shares_serialize_without_default_flags_and_keep_the_table_last() {
        let mut settings = DockerSettings::default();
        settings.shares.push(ShareConfig { name: "docs".into(), path: r"C:\Docs".into(), read_only: false, allow_root: false });
        let mut def = VmDefinition::for_preset("d", GuestPreset::Linux, PathBuf::from("fw"));
        def.docker = Some(settings);
        let text = toml::to_string(&def).unwrap();
        assert!(text.contains("[[docker.shares]]"), "{text}");
        assert!(!text.contains("read_only") && !text.contains("allow_root"), "defaults are not written: {text}");
        assert_eq!(toml::from_str::<VmDefinition>(&text).unwrap(), def);
    }

    #[test]
    fn forwards_default_empty_parse_and_require_nic() {
        let mut def = VmDefinition::for_preset("web", GuestPreset::Linux, PathBuf::from("fw"));
        assert!(def.forwards.is_empty());
        assert!(def.parsed_forwards().unwrap().is_empty());

        def.forwards = vec!["2375:2375".into(), "tcp:8080:80".into()];
        let parsed = def.parsed_forwards().unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].host_port, 8080);
        assert_eq!(parsed[1].guest_port, 80);

        def.forwards = vec!["udp:53:53".into()];
        assert!(def.parsed_forwards().unwrap_err().contains("UDP forwarding not supported yet"));

        def.forwards = vec!["2375:2375".into()];
        def.net = false;
        assert!(def.parsed_forwards().unwrap_err().contains("network adapter"));

        // Older vm.toml files have no `forwards` key and must still load.
        let toml_text = "name = \"old\"\nfirmware = \"fw\"\n";
        let old: VmDefinition = toml::from_str(toml_text).unwrap();
        assert!(old.forwards.is_empty());
    }

    #[test]
    fn docker_settings_default_when_missing_and_round_trip() {
        // An old vm.toml has no [docker] table at all.
        let old: VmDefinition = toml::from_str("name = \"old\"\nfirmware = \"fw\"\n").unwrap();
        assert!(old.docker.is_none());

        // A [docker] table with only some keys fills in the rest.
        let partial: VmDefinition =
            toml::from_str("name = \"d\"\nfirmware = \"fw\"\n[docker]\napi_port = 2400\n").unwrap();
        let settings = partial.docker.clone().unwrap();
        assert_eq!(settings.api_port, 2400);
        assert!(settings.auto_publish);
        assert_eq!(settings.publish_addr, Ipv4Addr::LOCALHOST);
        assert_eq!(DockerSettings::default().api_port, 2375);

        // The desktop is off by default, and X11 is on for it, so a [docker] table written before
        // these keys existed still loads with the old behaviour.
        assert!(!settings.desktop);
        assert!(settings.desktop_x11);
        assert!(!DockerSettings::default().desktop);
        assert!(DockerSettings::default().desktop_x11);
        let desktop_on: VmDefinition =
            toml::from_str("name = \"d\"\nfirmware = \"fw\"\n[docker]\ndesktop = true\ndesktop_x11 = false\n").unwrap();
        let settings = desktop_on.docker.unwrap();
        assert!(settings.desktop);
        assert!(!settings.desktop_x11);
        assert_eq!(settings.api_port, 2375);

        // The keyboard, IME and terminal keys were added in phase 3b. A [docker] table written before
        // them loads with the defaults: the host's keyboard, no IME, the Windows console.
        assert_eq!(settings.xkb_layout, "auto");
        assert_eq!(settings.xkb_variant, "");
        assert!(!settings.ime);
        assert_eq!(settings.terminal, "console");
        // The agent port was added in phase 4a. A [docker] table written before it defaults to 7410 (on), and
        // 0 turns the agent off, so the forward is never added for an engine that does not want it.
        assert_eq!(settings.agent_port, 7410, "an old [docker] table gets the agent's port");
        assert_eq!(DockerSettings::default().agent_port, DEFAULT_AGENT_PORT);
        let agent_off: VmDefinition =
            toml::from_str("name = \"d\"\nfirmware = \"fw\"\n[docker]\nagent_port = 0\n").unwrap();
        assert_eq!(agent_off.docker.unwrap().agent_port, 0);
        // The clipboard setting was added in phase 4b. A [docker] table written before it shares the clipboard, and
        // `clipboard_sync = false` turns it off.
        assert!(settings.clipboard_sync, "an old [docker] table shares the clipboard");
        assert!(DockerSettings::default().clipboard_sync);
        let clipboard_off: VmDefinition =
            toml::from_str("name = \"d\"\nfirmware = \"fw\"\n[docker]\nclipboard_sync = false\n").unwrap();
        assert!(!clipboard_off.docker.unwrap().clipboard_sync);
        let new_keys: VmDefinition = toml::from_str(
            "name = \"d\"\nfirmware = \"fw\"\n[docker]\nxkb_layout = \"de\"\nxkb_variant = \"nodeadkeys\"\nime = true\nterminal = \"foot\"\n",
        )
        .unwrap();
        let settings = new_keys.docker.unwrap();
        assert_eq!(settings.xkb_layout, "de");
        assert_eq!(settings.xkb_variant, "nodeadkeys");
        assert!(settings.ime);
        assert_eq!(settings.terminal, "foot");
        assert_eq!(DockerSettings::default().xkb_layout, "auto");
        // Sound is on by default, and an old [docker] table without the key gets that default.
        assert!(DockerSettings::default().audio);
        let old: DockerSettings = toml::from_str("desktop = true\n").expect("an old [docker] table parses");
        assert!(old.audio, "a table from before the key gets the default");

        // Saving and loading keeps the table, and a VM without it still writes no [docker].
        let tmp = std::env::temp_dir().join(format!("myvm-docker-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let mut def = VmDefinition::for_preset("d", GuestPreset::Linux, PathBuf::from("fw"));
        def.docker = Some(DockerSettings {
            api_port: 2376,
            auto_publish: false,
            publish_addr: Ipv4Addr::new(0, 0, 0, 0),
            desktop: true,
            desktop_x11: false,
            xkb_layout: "gb".to_owned(),
            xkb_variant: String::new(),
            ime: true,
            audio: false,
            terminal: "foot".to_owned(),
            agent_port: 0,
            clipboard_sync: false,
            shares: vec![
                ShareConfig { name: "docs".to_owned(), path: r"C:\Users\me\Documents".to_owned(), read_only: true, allow_root: false },
                ShareConfig { name: "media".to_owned(), path: r"D:\".to_owned(), read_only: false, allow_root: true },
            ],
        });
        def.disk = Some(PathBuf::from("disk.qcow2"));
        def.usb_disks = vec![PathBuf::from("seed.img")];
        def.save(&tmp.join("vm.toml")).unwrap();
        let text = fs::read_to_string(tmp.join("vm.toml")).unwrap();
        assert!(text.contains("[docker]"), "{text}");
        assert_eq!(VmDefinition::load(&tmp.join("vm.toml")).unwrap(), def);

        let plain = VmDefinition::for_preset("p", GuestPreset::Linux, PathBuf::from("fw"));
        plain.save(&tmp.join("plain.toml")).unwrap();
        assert!(!fs::read_to_string(tmp.join("plain.toml")).unwrap().contains("[docker]"));
        let _ = fs::remove_dir_all(&tmp);
    }
}
