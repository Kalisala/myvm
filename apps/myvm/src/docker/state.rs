//! Pure state for the manager's Docker panel: the setup stepper, the engine's view, the
//! form behind "Set up Docker", and the helpers that turn engine data into table rows.
//!
//! Nothing here touches the disk, the network or egui, so every transition is unit-tested.

use machine::vm_config::VmEntry;

use super::api::ContainerSummary;
use super::{CreateOpts, DEFAULT_API_PORT, DEFAULT_DISK_BYTES, DEFAULT_RAM_MIB, DEFAULT_VCPUS, DEFAULT_VM_NAME, DockerProgress, Stage};

/// Captions of the four setup steps, in order.
pub const STEP_LABELS: [&str; 4] = ["Download Linux image", "Prepare disk", "Install Docker", "Ready"];

/// Setup log lines kept for the details view. Older lines are dropped.
const LOG_LINES: usize = 300;

/// Where one setup step stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    Pending,
    Active,
    Done,
    Failed,
}

/// Stepper state for the four steps. `stage` is the step that is running (`None` before the
/// first event). `failed` marks that running step as failed.
pub fn stepper(stage: Option<Stage>, failed: bool) -> [StepState; 4] {
    let Some(stage) = stage else {
        return std::array::from_fn(|i| match (i, failed) {
            (0, true) => StepState::Failed,
            _ => StepState::Pending,
        });
    };
    let current = stage.index();
    std::array::from_fn(|i| match i.cmp(&current) {
        std::cmp::Ordering::Less => StepState::Done,
        std::cmp::Ordering::Equal if stage == Stage::Ready => StepState::Done,
        std::cmp::Ordering::Equal if failed => StepState::Failed,
        std::cmp::Ordering::Equal => StepState::Active,
        std::cmp::Ordering::Greater => StepState::Pending,
    })
}

/// Overall setup progress from 0.0 to 1.0 for the progress bar. Each step owns a quarter of the
/// bar; the download fills its quarter as bytes arrive.
pub fn overall_fraction(stage: Option<Stage>, download: Option<(u64, Option<u64>)>) -> f32 {
    let base = match stage {
        None => 0.0,
        Some(Stage::Ready) => 1.0,
        Some(stage) => stage.index() as f32 / 4.0,
    };
    let within = match (stage, download) {
        (Some(Stage::Download), Some((done, Some(total)))) if total > 0 => {
            (done as f32 / total as f32).min(1.0) / 4.0
        }
        _ => 0.0,
    };
    (base + within).min(1.0)
}

/// What the setup panel knows, built from the [`DockerProgress`] events of one setup run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SetupTracker {
    /// The step that is running (or last ran).
    pub stage: Option<Stage>,
    /// Latest base-image download progress: bytes so far and the total, when the server sent one.
    pub download: Option<(u64, Option<u64>)>,
    /// Why setup stopped, when it did. The full text, possibly several lines.
    pub failed: Option<String>,
    /// Status and diagnostic lines, oldest first.
    pub lines: Vec<String>,
}

impl SetupTracker {
    /// Fold one progress event into the tracker.
    pub fn apply(&mut self, event: &DockerProgress) {
        match event {
            DockerProgress::Stage(stage) => {
                self.stage = Some(*stage);
                if *stage != Stage::Download {
                    self.download = None;
                }
            }
            DockerProgress::Download { done, total } => {
                self.stage = Some(Stage::Download);
                self.download = Some((*done, *total));
            }
            DockerProgress::Info(line) | DockerProgress::Log(line) => {
                self.lines.push(line.clone());
                let excess = self.lines.len().saturating_sub(LOG_LINES);
                self.lines.drain(..excess);
            }
        }
    }

    /// Record that setup stopped with `reason`.
    pub fn fail(&mut self, reason: impl Into<String>) {
        self.failed = Some(reason.into());
    }

    pub fn steps(&self) -> [StepState; 4] {
        stepper(self.stage, self.failed.is_some())
    }

    pub fn fraction(&self) -> f32 {
        overall_fraction(self.stage, self.download)
    }
}

/// Background work the panel can be busy with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    Setup,
    Start,
    Stop,
}

/// The inputs that decide what the Docker panel shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewInputs {
    /// A VM with a `[docker]` table exists.
    pub has_engine: bool,
    /// Its first boot reported Docker ready.
    pub provisioned: bool,
    /// Its VM process is running.
    pub vm_running: bool,
    /// The background job in progress, if any.
    pub work: Option<Work>,
    /// The last setup run failed and nobody has started another since.
    pub setup_failed: bool,
}

/// The panel's top-level view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineView {
    NotSetUp,
    SettingUp,
    SetupFailed,
    Stopped,
    Starting,
    Running,
    Stopping,
}

/// Choose the view. A setup in progress or a failed setup wins over everything else; then
/// running work; then whether the engine exists and is provisioned.
pub fn engine_view(inputs: ViewInputs) -> EngineView {
    match inputs.work {
        Some(Work::Setup) => EngineView::SettingUp,
        _ if inputs.setup_failed => EngineView::SetupFailed,
        Some(Work::Start) => EngineView::Starting,
        Some(Work::Stop) => EngineView::Stopping,
        None if !(inputs.has_engine && inputs.provisioned) => EngineView::NotSetUp,
        None if inputs.vm_running => EngineView::Running,
        None => EngineView::Stopped,
    }
}

/// Sidebar caption for a view.
pub fn status_label(view: EngineView) -> &'static str {
    match view {
        EngineView::NotSetUp => "Not set up",
        EngineView::SettingUp => "Setting up…",
        EngineView::SetupFailed => "Setup failed",
        EngineView::Stopped => "Stopped",
        EngineView::Starting => "Starting…",
        EngineView::Running => "Running",
        EngineView::Stopping => "Stopping…",
    }
}

/// Index of the Docker engine VM in `vms`: the first VM whose `vm.toml` has a `[docker]` table.
pub fn find_engine(vms: &[VmEntry]) -> Option<usize> {
    vms.iter().position(|vm| vm.def.docker.is_some())
}

/// Indices of the ordinary VMs. The Docker engine is left out because the sidebar pins it.
pub fn normal_vm_indices(vms: &[VmEntry]) -> Vec<usize> {
    vms.iter()
        .enumerate()
        .filter(|(_, vm)| vm.def.docker.is_none())
        .map(|(i, _)| i)
        .collect()
}

/// The values behind the "Set up Docker" card and its Advanced section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupForm {
    pub disk_gib: u64,
    pub ram_gib: u64,
    pub vcpus: u32,
    pub api_port: u16,
}

impl Default for SetupForm {
    fn default() -> Self {
        Self {
            disk_gib: DEFAULT_DISK_BYTES >> 30,
            ram_gib: DEFAULT_RAM_MIB >> 10,
            vcpus: DEFAULT_VCPUS,
            api_port: DEFAULT_API_PORT,
        }
    }
}

impl SetupForm {
    /// The `myvm docker create` options for this form.
    pub fn to_opts(self, force: bool) -> CreateOpts {
        CreateOpts {
            name: DEFAULT_VM_NAME.to_owned(),
            disk_bytes: self.disk_gib << 30,
            ram_mib: self.ram_gib << 10,
            vcpus: self.vcpus,
            api_port: self.api_port,
            image: None,
            force,
        }
    }
}

/// Host ports a container publishes over TCP, lowest first, without IPv4/IPv6 duplicates.
pub fn published_tcp_ports(container: &ContainerSummary) -> Vec<u16> {
    let mut ports: Vec<u16> = container
        .ports
        .iter()
        .filter(|p| p.kind == "tcp")
        .filter_map(|p| p.public_port)
        .filter(|p| *p != 0)
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// The container's name without Docker's leading slash, or its short id when it has none.
pub fn display_name(container: &ContainerSummary) -> String {
    container
        .names
        .first()
        .map(|n| n.trim_start_matches('/').to_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| container.id.chars().take(12).collect())
}

/// Sort for the containers table: running containers first, then by name.
pub fn sort_for_table(list: &mut [ContainerSummary]) {
    list.sort_by(|a, b| {
        is_running(a)
            .cmp(&is_running(b))
            .reverse()
            .then_with(|| display_name(a).cmp(&display_name(b)))
    });
}

pub fn is_running(container: &ContainerSummary) -> bool {
    container.state == "running"
}

/// The volumes MyVM made for this container, which outlive it. Volumes made by anything else are left
/// out, so MyVM never offers to delete them.
pub fn data_volumes(c: &ContainerSummary) -> Vec<String> {
    let own = format!("{}-", display_name(c));
    let made_here = c.labels.contains_key("io.myvm.app");
    c.mounts
        .iter()
        .filter(|m| made_here && m.kind == "volume" && m.name.starts_with(&own))
        .map(|m| m.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::api::PortEntry;
    use super::*;
    use machine::vm_config::{DockerSettings, GuestPreset, VmDefinition};
    use std::path::PathBuf;

    fn entry(name: &str, docker: bool) -> VmEntry {
        let mut def = VmDefinition::for_preset(name, GuestPreset::Linux, PathBuf::from("fw"));
        if docker {
            def.docker = Some(DockerSettings::default());
        }
        VmEntry {
            dir: PathBuf::from(name),
            config_path: PathBuf::from(name).join("vm.toml"),
            def,
        }
    }

    fn container(id: &str, name: &str, state: &str, ports: Vec<PortEntry>) -> ContainerSummary {
        ContainerSummary {
            id: id.to_owned(),
            names: vec![format!("/{name}")],
            image: "nginx:alpine".to_owned(),
            state: state.to_owned(),
            status: "Up 3 minutes".to_owned(),
            ports,
            labels: std::collections::BTreeMap::new(),
            mounts: Vec::new(),
        }
    }

    #[test]
    fn only_volumes_myvm_made_for_the_container_are_offered_for_deletion() {
        let mount = |kind: &str, name: &str| crate::docker::api::MountEntry { kind: kind.into(), name: name.into() };
        let mut c = container("1", "myvm-postgres", "running", vec![]);
        c.mounts = vec![mount("volume", "myvm-postgres-data"), mount("volume", "shared"), mount("bind", "")];
        assert!(data_volumes(&c).is_empty(), "not started by MyVM");
        c.labels.insert("io.myvm.app".into(), "postgres".into());
        assert_eq!(data_volumes(&c), vec!["myvm-postgres-data"]);
    }

    fn tcp(public: u16) -> PortEntry {
        PortEntry { public_port: Some(public), private_port: None, kind: "tcp".to_owned() }
    }

    #[test]
    fn stepper_marks_finished_steps_and_the_active_one() {
        assert_eq!(stepper(None, false), [StepState::Pending; 4]);
        assert_eq!(
            stepper(Some(Stage::Download), false),
            [StepState::Active, StepState::Pending, StepState::Pending, StepState::Pending]
        );
        assert_eq!(
            stepper(Some(Stage::Install), false),
            [StepState::Done, StepState::Done, StepState::Active, StepState::Pending]
        );
    }

    #[test]
    fn stepper_marks_the_failed_step_and_keeps_earlier_ones_done() {
        assert_eq!(
            stepper(Some(Stage::Install), true),
            [StepState::Done, StepState::Done, StepState::Failed, StepState::Pending]
        );
        // Failing before any event still shows the first step as failed.
        assert_eq!(
            stepper(None, true),
            [StepState::Failed, StepState::Pending, StepState::Pending, StepState::Pending]
        );
    }

    #[test]
    fn stepper_is_all_done_when_ready() {
        assert_eq!(stepper(Some(Stage::Ready), false), [StepState::Done; 4]);
    }

    #[test]
    fn setup_tracker_follows_progress_events() {
        let mut t = SetupTracker::default();
        assert_eq!(t.steps(), [StepState::Pending; 4]);

        t.apply(&DockerProgress::Stage(Stage::Download));
        t.apply(&DockerProgress::Download { done: 50, total: Some(200) });
        t.apply(&DockerProgress::Log("downloading the Alpine image".into()));
        assert_eq!(t.steps()[0], StepState::Active);
        assert_eq!(t.download, Some((50, Some(200))));
        assert_eq!(t.lines, vec!["downloading the Alpine image".to_owned()]);

        t.apply(&DockerProgress::Stage(Stage::Prepare));
        assert_eq!(t.download, None, "the download bar is cleared once the download is over");
        assert_eq!(t.steps()[0], StepState::Done);
        assert_eq!(t.steps()[1], StepState::Active);

        t.apply(&DockerProgress::Info("installing Docker in the VM…".into()));
        t.apply(&DockerProgress::Stage(Stage::Install));
        assert_eq!(t.steps()[2], StepState::Active);
        assert_eq!(t.lines.len(), 2);
    }

    #[test]
    fn overall_fraction_grows_with_the_download_and_jumps_per_stage() {
        assert_eq!(overall_fraction(None, None), 0.0);
        assert_eq!(overall_fraction(Some(Stage::Download), Some((0, Some(100)))), 0.0);
        assert!((overall_fraction(Some(Stage::Download), Some((50, Some(100)))) - 0.125).abs() < 1e-6);
        assert!((overall_fraction(Some(Stage::Download), Some((100, Some(100)))) - 0.25).abs() < 1e-6);
        // An unknown total gives no in-step progress, only the step boundary.
        assert_eq!(overall_fraction(Some(Stage::Download), Some((50, None))), 0.0);
        assert_eq!(overall_fraction(Some(Stage::Prepare), None), 0.25);
        assert_eq!(overall_fraction(Some(Stage::Install), None), 0.5);
        assert_eq!(overall_fraction(Some(Stage::Ready), None), 1.0);
    }

    #[test]
    fn a_long_log_keeps_only_the_newest_lines() {
        let mut t = SetupTracker::default();
        for i in 0..(LOG_LINES + 10) {
            t.apply(&DockerProgress::Log(format!("line {i}")));
        }
        assert_eq!(t.lines.len(), LOG_LINES);
        assert_eq!(t.lines.last().map(String::as_str), Some(format!("line {}", LOG_LINES + 9).as_str()));
    }

    #[test]
    fn engine_view_precedence() {
        let base = ViewInputs {
            has_engine: true,
            provisioned: true,
            vm_running: false,
            work: None,
            setup_failed: false,
        };
        assert_eq!(engine_view(base), EngineView::Stopped);
        assert_eq!(engine_view(ViewInputs { vm_running: true, ..base }), EngineView::Running);
        assert_eq!(engine_view(ViewInputs { provisioned: false, ..base }), EngineView::NotSetUp);
        assert_eq!(engine_view(ViewInputs { has_engine: false, ..base }), EngineView::NotSetUp);
        assert_eq!(engine_view(ViewInputs { work: Some(Work::Start), ..base }), EngineView::Starting);
        assert_eq!(engine_view(ViewInputs { work: Some(Work::Stop), vm_running: true, ..base }), EngineView::Stopping);
        // Setup wins over everything, even a leftover engine that looks provisioned.
        assert_eq!(engine_view(ViewInputs { work: Some(Work::Setup), ..base }), EngineView::SettingUp);
    }

    #[test]
    fn failed_setup_shows_retry_and_a_new_attempt_shows_setting_up() {
        let failed = ViewInputs {
            has_engine: true,
            provisioned: false,
            vm_running: false,
            work: None,
            setup_failed: true,
        };
        assert_eq!(engine_view(failed), EngineView::SetupFailed);
        assert_eq!(
            engine_view(ViewInputs { work: Some(Work::Setup), ..failed }),
            EngineView::SettingUp,
            "Try again starts a new setup run, which replaces the failed view"
        );

        let mut t = SetupTracker::default();
        t.apply(&DockerProgress::Stage(Stage::Install));
        t.fail("Docker provisioning failed inside the VM.\nlast line");
        assert_eq!(t.steps()[2], StepState::Failed);
        assert!(t.failed.as_deref().unwrap().contains("last line"));

        // A new run starts from an empty tracker, so the old failure and steps are gone.
        let fresh = SetupTracker::default();
        assert!(fresh.failed.is_none());
        assert_eq!(fresh.steps(), [StepState::Pending; 4]);
    }

    #[test]
    fn find_engine_and_normal_vms_split_on_the_docker_table() {
        let vms = vec![entry("dev", false), entry("docker", true), entry("win", false)];
        assert_eq!(find_engine(&vms), Some(1));
        assert_eq!(normal_vm_indices(&vms), vec![0, 2], "the Docker engine is not a normal VM");
        assert_eq!(find_engine(&[entry("dev", false)]), None);
        assert_eq!(normal_vm_indices(&[entry("docker", true)]), Vec::<usize>::new());
    }

    #[test]
    fn setup_form_defaults_match_the_cli_defaults() {
        let opts = SetupForm::default().to_opts(false);
        assert_eq!(
            opts,
            CreateOpts {
                name: "docker".into(),
                disk_bytes: 32 << 30,
                ram_mib: 4096,
                vcpus: 2,
                api_port: 2375,
                image: None,
                force: false,
            }
        );
        let custom = SetupForm { disk_gib: 64, ram_gib: 8, vcpus: 4, api_port: 2376 }.to_opts(true);
        assert_eq!((custom.disk_bytes, custom.ram_mib, custom.vcpus, custom.api_port, custom.force), (64 << 30, 8192, 4, 2376, true));
    }

    #[test]
    fn published_ports_are_tcp_only_and_deduplicated() {
        let c = container(
            "abc",
            "web",
            "running",
            vec![
                tcp(8080),
                PortEntry { public_port: Some(8080), private_port: None, kind: "tcp".into() }, // IPv6 twin
                PortEntry { public_port: Some(5353), private_port: None, kind: "udp".into() },
                PortEntry { public_port: None, private_port: None, kind: "tcp".into() },
                tcp(3000),
            ],
        );
        assert_eq!(published_tcp_ports(&c), vec![3000, 8080]);
    }

    #[test]
    fn table_shows_running_containers_first_and_strips_the_slash() {
        let mut list = vec![
            container("1", "zeta", "exited", vec![]),
            container("2", "beta", "running", vec![]),
            container("3", "alpha", "exited", vec![]),
            container("4", "gamma", "running", vec![]),
        ];
        sort_for_table(&mut list);
        let names: Vec<String> = list.iter().map(display_name).collect();
        assert_eq!(names, vec!["beta", "gamma", "alpha", "zeta"]);

        let unnamed = ContainerSummary { names: vec![], ..container("0123456789abcdef", "x", "exited", vec![]) };
        assert_eq!(display_name(&unnamed), "0123456789ab");
    }
}
