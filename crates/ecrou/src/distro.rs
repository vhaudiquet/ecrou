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

    /// The name used in URLs and cache entries.
    pub fn name(self) -> &'static str {
        match self {
            Distro::Ubuntu => "ubuntu",
            Distro::Alpine => "alpine",
        }
    }

    /// The distro's own spelling of `arch` (Alpine's `aarch64` where the
    /// OCI registry says `arm64`).
    pub fn arch_name(self, arch: &str) -> String {
        crate::utils::map_arch_for_distro(self.name(), arch)
    }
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
