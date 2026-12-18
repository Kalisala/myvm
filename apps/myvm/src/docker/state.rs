//! The part of the Docker panel's state that needs a VM entry: finding the engine VM among the
//! others. The pure state (stepper, engine view, table helpers) is in `dockerkit::state`, and is
//! re-exported here so the existing `docker::state::*` paths keep working.

use machine::vm_config::VmEntry;

pub use dockerkit::state::*;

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

#[cfg(test)]
mod tests {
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

    #[test]
    fn find_engine_and_normal_vms_split_on_the_docker_table() {
        let vms = vec![entry("dev", false), entry("docker", true), entry("win", false)];
        assert_eq!(find_engine(&vms), Some(1));
        assert_eq!(normal_vm_indices(&vms), vec![0, 2], "the Docker engine is not a normal VM");
        assert_eq!(find_engine(&[entry("dev", false)]), None);
        assert_eq!(normal_vm_indices(&[entry("docker", true)]), Vec::<usize>::new());
    }
}
