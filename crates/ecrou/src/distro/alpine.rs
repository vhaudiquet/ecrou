//! Alpine releases: CDN indexes, artifacts, versions
//!
//! Part of distro reference handling; see [`crate::distro`] for the whole.

use super::fetch::expected_digest;
use super::fetch::fetch_text;
use super::map_arch;
use super::Artifact;
use super::Distro;
use anyhow::anyhow;
use anyhow::Context;
use std::time::Duration;

pub(super) fn alpine_artifact(version: Option<&str>, arch: &str) -> anyhow::Result<Artifact> {
    let url = resolve_alpine_url(version, arch)?;
    let filename = url.rsplit('/').next().unwrap_or("");
    let sha256 = match fetch_text(&format!("{url}.sha256")) {
        Ok(text) => {
            let digest = expected_digest(&text, filename);
            if digest.is_none() {
                log::warn!(
                    "checksum artifact {url}.sha256 does not list {filename}; \
                     proceeding without verification"
                );
            }
            digest
        }
        Err(e) => {
            log::warn!("could not fetch published checksum ({e}); proceeding without verification");
            None
        }
    };
    Ok(Artifact { url, sha256 })
}

/// Fetch the current Alpine minirootfs version from latest-releases.yaml on the CDN.
/// The `latest-stable/` directory is a server-side symlink; the YAML file it contains
/// tells us the exact version number needed for the tarball filename.
/// Fetch the latest minirootfs version for a given Alpine CDN branch.
/// `branch` is the directory name on the CDN, e.g. `"latest-stable"` or `"v3.23"`.
fn fetch_alpine_version_from_branch(branch: &str, arch: &str) -> anyhow::Result<String> {
    #[derive(serde::Deserialize)]
    struct AlpineRelease {
        file: Option<String>,
        version: Option<String>,
    }

    let url = format!(
        "https://dl-cdn.alpinelinux.org/alpine/{}/releases/{}/latest-releases.yaml",
        branch, arch
    );
    let client = crate::download::http_client(Some(Duration::from_secs(30)))?;
    let text = client
        .get(&url)
        .send()
        .with_context(|| {
            format!(
                "Failed to fetch Alpine latest-releases.yaml for branch {}",
                branch
            )
        })?
        .text()
        .context("Failed to read Alpine latest-releases.yaml")?;

    let releases: Vec<AlpineRelease> =
        serde_yaml::from_str(&text).context("Failed to parse Alpine latest-releases.yaml")?;

    for release in releases {
        let is_minirootfs = release
            .file
            .as_deref()
            .map(|f| f.contains("minirootfs"))
            .unwrap_or(false);
        if is_minirootfs {
            // Prefer explicit `version:` field; fall back to parsing the filename.
            // Filename format: alpine-minirootfs-3.23.0-x86_64.tar.gz
            if let Some(v) = release.version {
                return Ok(v);
            }
            if let Some(v) = release.file.as_deref().and_then(|f| f.split('-').nth(2)) {
                return Ok(v.to_string());
            }
        }
    }

    Err(anyhow!(
        "Could not find minirootfs entry in Alpine latest-releases.yaml for branch {}",
        branch
    ))
}

fn fetch_alpine_latest_version(arch: &str) -> anyhow::Result<String> {
    fetch_alpine_version_from_branch("latest-stable", arch)
}

/// Resolve a `major.minor` Alpine series (e.g. `"3.24"`) to its current
/// patch release by querying the CDN branch `v{minor}`.
fn fetch_alpine_minor_version(minor: &str, arch: &str) -> anyhow::Result<String> {
    fetch_alpine_version_from_branch(&format!("v{}", minor), arch)
}

pub(super) fn resolve_alpine_version(version: Option<&str>, arch: &str) -> anyhow::Result<String> {
    let alpine_arch = map_arch(Distro::Alpine, arch);
    Ok(match version.unwrap_or("latest") {
        "latest" | "stable" => fetch_alpine_latest_version(&alpine_arch)?,
        // edge is a rolling branch; query the CDN to get the current
        // date-stamped version (e.g. "20250401") so the URL and cache key
        // are correct.  resolve_alpine_url maps this date string back to the
        // "edge" CDN directory via the all-digits guard in its release match.
        "edge" => fetch_alpine_version_from_branch("edge", &alpine_arch)?,
        v => {
            // "3.23"   — one dot: major.minor series → fetch current patch from CDN
            // "3.23.0" — two dots: full version already → pass through as-is
            let dots = v.chars().filter(|&c| c == '.').count();
            if dots == 1 {
                fetch_alpine_minor_version(v, &alpine_arch)?
            } else {
                v.to_string()
            }
        }
    })
}

pub(super) fn resolve_alpine_url(version: Option<&str>, arch: &str) -> anyhow::Result<String> {
    let version_str = version.unwrap_or("latest");
    let alpine_arch = map_arch(Distro::Alpine, arch);
    let version_num = resolve_alpine_version(Some(version_str), arch)?;

    // Derive the CDN release directory from the version string.
    // After resolve_distro_version runs, version_str may already be the
    // *resolved* value rather than the original alias:
    //   "latest"/"stable" → e.g. "3.23.1"  (dots present → v3.23 below)
    //   "edge"            → e.g. "20250401" (all digits, no dots)
    //   "3.23"            → e.g. "3.23.1"  (dots present → v3.23 below)
    // The all-digit check catches resolved edge dates and maps them back to
    // the "edge" CDN directory.
    let release = match version_str {
        "latest" | "stable" => "latest-stable".to_string(),
        "edge" => "edge".to_string(),
        v if v.chars().all(|c| c.is_ascii_digit()) => "edge".to_string(),
        other => {
            // "3.23" or "3.23.1" → "v3.23"
            let mut parts = other.splitn(3, '.');
            let major = parts.next().unwrap_or("0");
            let minor = parts.next().unwrap_or("0");
            format!("v{}.{}", major, minor)
        }
    };

    Ok(format!(
        "https://dl-cdn.alpinelinux.org/alpine/{}/releases/{}/alpine-minirootfs-{}-{}.tar.gz",
        release, alpine_arch, version_num, alpine_arch
    ))
}
