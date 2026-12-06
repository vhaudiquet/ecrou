//! Resolving a reference to a concrete version
//!
//! Part of distro reference handling; see [`crate::distro`] for the whole.

use super::alpine::alpine_artifact;
use super::alpine::resolve_alpine_version;
use super::ubuntu::is_ubuntu_version_number;
use super::ubuntu::parse_ubuntu_meta_release;
use super::ubuntu::resolve_ubuntu_version;
use super::ubuntu::stored_meta_release;
use super::ubuntu::ubuntu_artifact;
use super::Artifact;
use super::Distro;
use crate::Result;
use std::path::Path;

/// Resolve a distro tarball reference to the file to download.
///
/// Ubuntu is the authority on the file name: a series publishes one
/// tarball per point release (`ubuntu-base-24.04.5-base-amd64.tar.gz`),
/// older ones are pruned, and the name therefore cannot be spelled from
/// the series alone. The series' `SHA256SUMS` index names the current
/// one and carries its digest, so a single fetch answers both questions,
/// and a missing index is an error — there is no file to guess at.
///
/// Alpine's URL follows from the version; its per-file `.sha256` is best
/// effort and a failure degrades to an unverified download.
pub(crate) fn resolve_distro_artifact(
    distro: &Distro,
    version: Option<&str>,
    arch: &str,
) -> anyhow::Result<Artifact> {
    match distro {
        Distro::Ubuntu => ubuntu_artifact(version, arch),
        Distro::Alpine => alpine_artifact(version, arch),
    }
}

/// The version a reference resolves to without touching the network,
/// when it names one entry exactly: an Ubuntu YY.MM series or point
/// release, an Ubuntu codename the cache's meta-release copy lists, or a
/// full Alpine X.Y.Z. Floating references — "latest", "lts", "edge", an
/// Alpine "X.Y" series — return None and need the network or the cache
/// to answer.
pub(crate) fn offline_resolved_version(
    distro: &Distro,
    version: Option<&str>,
    cache_dir: &Path,
) -> Option<String> {
    let v = version.unwrap_or("latest");
    match distro {
        Distro::Ubuntu => {
            if is_ubuntu_version_number(v) {
                Some(v.to_string())
            } else {
                // A codename is one release, and the stored list says
                // which one. Without that list the reference floats.
                let body = stored_meta_release(cache_dir)?;
                parse_ubuntu_meta_release(&body)
                    .into_iter()
                    .find(|r| r.codename == v.to_lowercase())
                    .map(|r| r.number)
            }
        }
        Distro::Alpine => {
            // "3.23.1" is one tarball; "3.23" floats to the current
            // patch release, and "latest"/"edge" float entirely.
            (v.matches('.').count() == 2).then(|| v.to_string())
        }
    }
}

/// Resolve the canonical version string for a distro: a series number
/// (Ubuntu YY.MM) or point release, an Alpine X.Y.Z or edge date. The
/// network answers only what this build cannot derive — a floating alias
/// ("latest", "lts"), or a codename the cache's meta-release copy does
/// not list. The result names a cache key and, for Ubuntu, the release
/// directory the download index lives in.
pub fn resolve_distro_version(
    distro: &Distro,
    version: Option<&str>,
    arch: &str,
    cache_dir: &Path,
) -> Result<String> {
    Ok(match distro {
        Distro::Ubuntu => resolve_ubuntu_version(version, cache_dir),
        Distro::Alpine => resolve_alpine_version(version, arch),
    }?)
}
