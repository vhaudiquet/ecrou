//! Ubuntu releases: meta-release, artifacts, versions
//!
//! Part of distro reference handling; see [`crate::distro`] for the whole.

use super::fetch::fetch_text;
use super::fetch::parse_sums;
use super::map_arch;
use super::Artifact;
use super::Distro;
use anyhow::anyhow;
use anyhow::Context;
use std::path::Path;

/// ubuntu-base publishes one directory per series, holding the tarballs
/// of its published point releases next to a `SHA256SUMS` index.
const UBUNTU_BASE_ROOT: &str = "https://cdimage.ubuntu.com/ubuntu-base/releases";

/// The codename ↔ series list Ubuntu publishes, and its LTS-only twin.
const UBUNTU_META_RELEASE: &str = "https://changelogs.ubuntu.com/meta-release";

const UBUNTU_META_RELEASE_LTS: &str = "https://changelogs.ubuntu.com/meta-release-lts";

pub(super) fn ubuntu_artifact(version: Option<&str>, arch: &str) -> anyhow::Result<Artifact> {
    let number = version.unwrap_or("latest");
    // Resolution answers aliases and codenames; by download time the
    // source carries a series number or a point release.
    if !is_ubuntu_version_number(number) {
        return Err(anyhow!(
            "Ubuntu reference {number:?} is not a release: resolve the alias before downloading"
        ));
    }
    let arch = map_arch(Distro::Ubuntu, arch);
    // One directory per series, point releases included: `24.04.3`
    // lives in `24.04`'s directory, which the index names.
    let dir = format!(
        "{UBUNTU_BASE_ROOT}/{}/release",
        number.splitn(3, '.').take(2).collect::<Vec<_>>().join(".")
    );
    let sums_url = format!("{dir}/SHA256SUMS");
    let text = fetch_text(&sums_url).with_context(|| {
        format!(
            "Ubuntu {number} publishes no base image index at {sums_url} \
             (releases past end of life move to old-releases.ubuntu.com)"
        )
    })?;
    let entries = parse_sums(&text);
    let (name, sha256) = select_ubuntu_artifact(&entries, number, &arch).ok_or_else(|| {
        anyhow!(
            "Ubuntu {number} publishes nothing for {arch}: {}",
            listing(&entries, &arch)
        )
    })?;
    Ok(Artifact {
        url: format!("{dir}/{name}"),
        sha256: Some(sha256),
    })
}

/// Pick the file `number` names for `arch` out of a series index.
///
/// A base tarball is `ubuntu-base-{version}-{variant}-{arch}.tar.gz`,
/// where `{version}` is the bare series for its first release and
/// `{series}.{point}` from the first point release on, and `{variant}`
/// is `base` (`core` for 14.04). `number` names a series (`24.04`,
/// which resolves to its newest published point release) or one tarball
/// exactly (`24.04.3`, which must still be published — point releases
/// are pruned).
pub(super) fn select_ubuntu_artifact(
    entries: &[(String, String)],
    number: &str,
    arch: &str,
) -> Option<(String, String)> {
    let suffix = format!("-{arch}.tar.gz");
    let exact = number.matches('.').count() >= 2;
    let mut best: Option<(u64, bool, &str, &str)> = None;

    for (name, digest) in entries {
        let Some(rest) = name
            .strip_prefix("ubuntu-base-")
            .and_then(|r| r.strip_suffix(&suffix))
        else {
            continue;
        };
        let Some((version, variant)) = rest.split_once('-') else {
            continue;
        };
        let point = if version == number {
            0
        } else if !exact {
            let Some(rest) = version
                .strip_prefix(number)
                .and_then(|r| r.strip_prefix('.'))
            else {
                continue;
            };
            if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            match rest.parse() {
                Ok(point) => point,
                Err(_) => continue,
            }
        } else {
            continue;
        };
        let better = match best {
            Some((top, base, _, _)) => (point, variant == "base") > (top, base),
            None => true,
        };
        if better {
            best = Some((point, variant == "base", name, digest));
        }
    }
    best.map(|(_, _, name, digest)| (name.to_string(), digest.to_string()))
}

/// What an index lists for `arch`, for an error that says why nothing
/// matched.
fn listing(entries: &[(String, String)], arch: &str) -> String {
    let suffix = format!("-{arch}.tar.gz");
    let mut names: Vec<&str> = entries
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| name.ends_with(&suffix))
        .collect();
    if names.is_empty() {
        return format!("its SHA256SUMS lists nothing for {arch}");
    }
    names.sort_unstable();
    format!("its SHA256SUMS lists {}", names.join(", "))
}

/// One entry of a meta-release file.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct UbuntuRelease {
    pub(super) codename: String,
    pub(super) number: String,
    pub(super) supported: bool,
}

/// Parse a changelogs.ubuntu.com meta-release body into releases, in
/// file order (oldest first).
pub(super) fn parse_ubuntu_meta_release(text: &str) -> Vec<UbuntuRelease> {
    let mut releases = Vec::new();
    let mut current: Option<(String, String, bool)> = None;

    fn flush(current: &mut Option<(String, String, bool)>, releases: &mut Vec<UbuntuRelease>) {
        if let Some((codename, number, supported)) = current.take() {
            if !number.is_empty() {
                releases.push(UbuntuRelease {
                    codename,
                    number,
                    supported,
                });
            }
        }
    }

    for line in text.lines() {
        if let Some(dist) = line.strip_prefix("Dist: ") {
            flush(&mut current, &mut releases);
            current = Some((dist.trim().to_string(), String::new(), false));
        } else if let Some(version) = line.strip_prefix("Version: ") {
            // "22.04", "22.04 LTS", "24.04.1 LTS" — normalise to YY.MM:
            // a codename names a series, and the published index, not
            // this list, says which point release the series has.
            let raw = version.split_whitespace().next().unwrap_or("");
            if let Some((_, number, _)) = current.as_mut() {
                *number = normalise_ubuntu_number(raw);
            }
        } else if line.trim_start().starts_with("Supported: 1") {
            if let Some((_, _, supported)) = current.as_mut() {
                *supported = true;
            }
        }
    }
    flush(&mut current, &mut releases);
    releases
}

/// The last meta-release body fetched, kept in the cache directory. The
/// codename ↔ series list is data, not build-time knowledge: a codename
/// this build has never heard of resolves as soon as Ubuntu publishes it.
/// Keeping the last body lets a boot that names a codename resolve
/// without the network; a codename the stored body does not list (a new
/// release, or no copy yet) costs one fetch.
pub(super) const UBUNTU_META_RELEASE_FILE: &str = "ubuntu-meta-release";

pub(super) fn stored_meta_release(cache_dir: &Path) -> Option<String> {
    std::fs::read_to_string(cache_dir.join(UBUNTU_META_RELEASE_FILE)).ok()
}

/// Best effort: a cache that cannot be written only costs the next
/// codename reference a fetch.
fn store_meta_release(cache_dir: &Path, body: &str) {
    if std::fs::create_dir_all(cache_dir).is_ok() {
        let _ = std::fs::write(cache_dir.join(UBUNTU_META_RELEASE_FILE), body);
    }
}

/// Releases from a fresh fetch. Only the full list is worth keeping: the
/// LTS-only twin carries a subset of the codenames.
fn fetch_ubuntu_meta_releases(url: &str, cache_dir: &Path) -> anyhow::Result<Vec<UbuntuRelease>> {
    let body = fetch_text(url)?;
    if url == UBUNTU_META_RELEASE {
        store_meta_release(cache_dir, &body);
    }
    Ok(parse_ubuntu_meta_release(&body))
}

/// The YY.MM number of the newest supported release in a meta-release file.
/// Pass the LTS-only URL for the latest LTS, the full URL for the latest
/// release.
fn fetch_ubuntu_latest_number(url: &str, cache_dir: &Path) -> anyhow::Result<String> {
    fetch_ubuntu_meta_releases(url, cache_dir)?
        .into_iter()
        .rfind(|r| r.supported)
        .map(|r| r.number)
        .ok_or_else(|| anyhow!("no supported Ubuntu release listed in {url}"))
}

/// "24.04.5" and "24.04" name the same series, which is what a codename
/// maps to. The list can run ahead of the published tarballs (20.04.6
/// exists, but never got a base image), so the series is as far as this
/// answer goes: the index picks the file.
fn normalise_ubuntu_number(raw: &str) -> String {
    let mut parts = raw.splitn(3, '.');
    match (parts.next(), parts.next()) {
        (Some(a), Some(b)) => format!("{a}.{b}"),
        _ => raw.to_string(),
    }
}

/// A codename becomes its YY.MM number, read from the cached
/// meta-release body; a codename that body does not list triggers a
/// fetch, so the answer tracks Ubuntu's publications rather than this
/// build's age.
fn ubuntu_codename_to_number(codename: &str, cache_dir: &Path) -> anyhow::Result<String> {
    let lower = codename.to_lowercase();
    let number = |releases: &[UbuntuRelease]| {
        releases
            .iter()
            .find(|r| r.codename == lower)
            .map(|r| r.number.clone())
    };

    if let Some(body) = stored_meta_release(cache_dir) {
        if let Some(number) = number(&parse_ubuntu_meta_release(&body)) {
            return Ok(number);
        }
    }
    if let Some(number) = number(&fetch_ubuntu_meta_releases(UBUNTU_META_RELEASE, cache_dir)?) {
        return Ok(number);
    }
    Err(anyhow!(
        "Unknown Ubuntu version {codename:?}: use the YY.MM number (e.g. 26.04) \
         or a codename Ubuntu lists (e.g. resolute, noble)"
    ))
}

pub(super) fn resolve_ubuntu_version(
    version: Option<&str>,
    cache_dir: &Path,
) -> anyhow::Result<String> {
    let version = version.unwrap_or("latest");
    match version {
        "latest" => fetch_ubuntu_latest_number(UBUNTU_META_RELEASE, cache_dir),
        "lts" | "latest-lts" => fetch_ubuntu_latest_number(UBUNTU_META_RELEASE_LTS, cache_dir),
        // A number is the release itself: YY.MM names a series (the
        // download takes its current point release from the published
        // index) and YY.MM.P names one published tarball exactly.
        // `ubuntu:24.04` and `ubuntu:noble` therefore resolve to the
        // same string, offline and identically.
        other if is_ubuntu_version_number(other) => Ok(other.to_string()),
        other => ubuntu_codename_to_number(other, cache_dir),
    }
}

/// Returns true for strings of the form "YY.MM" or "YY.MM.P" — every
/// dot-separated component numeric. A series and its point releases are
/// different references: the series follows the newest published point
/// release, a point release names one tarball.
pub(super) fn is_ubuntu_version_number(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}
