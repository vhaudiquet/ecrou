use std::path::PathBuf;

use anyhow::anyhow;

use crate::Result;

mod alpine;
mod fetch;
mod reference;
mod resolve;
mod ubuntu;

pub use reference::parse_image_ref;
pub use resolve::resolve_distro_version;
pub(crate) use resolve::{offline_resolved_version, resolve_distro_artifact};

/// Known distributions with optimized direct tarball downloads
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Distro {
    Ubuntu,
    Alpine,
}

/// Represents the source of the container image
#[derive(Debug, Clone, PartialEq)]
pub enum ImageSource {
    /// Direct tarball download from known distro
    DirectTarball {
        distro: Distro,
        version: Option<String>,
    },
    /// OCI/Docker registry image
    OciImage {
        registry: String,
        repository: String,
        tag: String,
        /// A digest pin (`sha256:…`), when the reference carries one
        /// (`repo:tag@sha256:…` or `repo@sha256:…`): the manifest is
        /// fetched by digest and the image is immutable by definition.
        digest: Option<String>,
        architecture: String,
    },
    /// A rootfs archive on the host filesystem, named with a path
    /// ("./rootfs.tar.gz", "/tmp/rootfs.tar"): read directly at prepare
    /// time, never downloaded and never cached as a pristine entry.
    LocalTarball { path: PathBuf },
}

impl Distro {
    pub fn from_name(name: &str) -> Result<Self> {
        match name.to_lowercase().as_str() {
            "ubuntu" => Ok(Distro::Ubuntu),
            "alpine" => Ok(Distro::Alpine),
            _ => Err(anyhow!("Unknown distribution: {}", name).into()),
        }
    }
}

/// Map architecture to OCI standard names
pub fn map_oci_arch(arch: &str) -> String {
    crate::utils::map_oci_arch(arch)
}

/// Map ecrou architecture names to distro-specific names
pub fn map_arch(distro: Distro, arch: &str) -> String {
    let distro_name = match distro {
        Distro::Ubuntu => "ubuntu",
        Distro::Alpine => "alpine",
    };
    crate::utils::map_arch_for_distro(distro_name, arch)
}

/// The concrete artifact behind a distro tarball reference: where to
/// download it and the sha256 the distro publishes for that file.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Artifact {
    pub(crate) url: String,
    pub(crate) sha256: Option<String>,
}

#[cfg(test)]
mod tests;
