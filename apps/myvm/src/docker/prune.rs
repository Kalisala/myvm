//! Removing the old dock and desktop images once a new one runs (doc 3a-2). The choice is `dockerkit::image_cleanup::old_build_tags`,
//! which is pure and tested there. This module only reads the engine and removes what it names.
//!
//! It is best effort: a read or a removal that fails is ignored, so a start is never blocked by it. Each removal logs one
//! line. An image that stays is left for a later start, or for the Clean up window.

use super::{DockerProgress, api};
use dockerkit::image_cleanup::old_build_tags;

/// Remove the `myvm/dock` and `myvm/desktop` images that a newer build replaced and no container uses. Logs one line per
/// removal. Call it after the container of the new image runs.
pub fn prune_old_builds(port: u16, progress: &mut dyn FnMut(DockerProgress)) {
    let (Ok(images), Ok(containers)) = (api::list_images(port), api::all_containers(port)) else {
        return;
    };
    for id in old_build_tags(&images, &containers) {
        if api::remove_image(port, &id, false).is_ok() {
            let name = images
                .iter()
                .find(|image| image.id == id)
                .and_then(|image| image.tags.first().cloned())
                .unwrap_or_else(|| id.clone());
            progress(DockerProgress::Log(format!("removed the old image {name}")));
        }
    }
}
