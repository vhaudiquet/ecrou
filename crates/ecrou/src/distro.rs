use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context};

use crate::Result;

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

/// Parse image reference and return the appropriate source
/// Supports:
/// - Simple distro names: ubuntu, debian, alpine
/// - Distro with version: ubuntu:noble, alpine:3.19
/// - OCI image references: docker://ubuntu:latest, quay.io/centos/centos:stream9
/// - Docker Hub shorthand: ubuntu:latest (without registry prefix)
/// - Digest pins, as docker accepts them: ubuntu@sha256:…, repo:tag@sha256:…
pub fn parse_image_ref(input: &str, arch: &str) -> Result<ImageSource> {
    let input = input.trim();

    // Check for explicit docker:// or oci:// prefix
    if let Some(rest) = input
        .strip_prefix("docker://")
        .or_else(|| input.strip_prefix("oci://"))
    {
        return Ok(parse_oci_ref(rest, arch)?);
    }

    // A reference that names a path stays a path: "./x", "../x" and
    // "/x" can never be a distro name or an OCI reference, and the
    // shell hands unexpanded "~" over only when quoted, which is
    // deliberate. Everything else with a '/' is a registry ref.
    if input.starts_with("./") || input.starts_with("../") || input.starts_with('/') {
        return Ok(ImageSource::LocalTarball {
            path: PathBuf::from(input),
        });
    }

    // Check for registry prefix (contains /)
    if input.contains('/') {
        return Ok(parse_oci_ref(input, arch)?);
    }

    // A digest pin names an OCI manifest, never a distro tarball, so it
    // is peeled before the ':' below would read as a tag separator.
    let (without_digest, digest) = match digest_separator(input) {
        Some(at) => (
            &input[..at],
            Some(validate_digest(&input[at + 1..]).map_err(anyhow::Error::msg)?),
        ),
        None => (input, None),
    };

    // Try to parse as known distro
    let (name, version) = match without_digest.split_once(':') {
        Some((n, v)) => (n, Some(v.to_string())),
        None => (without_digest, None),
    };

    // Check if it's a known distro with optimized path
    match name.to_lowercase().as_str() {
        // A pinned reference is an OCI one (the bare `ubuntu@sha256:…`
        // always parsed that way); the unpinned name stays the tarball.
        "ubuntu" | "alpine" if digest.is_none() => {
            let distro = Distro::from_name(name)?;
            Ok(ImageSource::DirectTarball { distro, version })
        }
        // Arch: use Docker image (has mirrors configured, unlike bootstrap tarball)
        "arch" => {
            let oci_arch = map_oci_arch(arch);
            Ok(ImageSource::OciImage {
                registry: "docker.io".to_string(),
                repository: "library/archlinux".to_string(),
                tag: version.unwrap_or_else(|| "latest".to_string()),
                digest,
                architecture: oci_arch,
            })
        }
        // Special case: gentoo maps to gentoo/stage3 on Docker Hub (full rootfs)
        "gentoo" => {
            let oci_arch = map_oci_arch(arch);
            Ok(ImageSource::OciImage {
                registry: "docker.io".to_string(),
                repository: "gentoo/stage3".to_string(),
                tag: version.unwrap_or_else(|| "latest".to_string()),
                digest,
                architecture: oci_arch,
            })
        }
        // Default to Docker Hub for unknown distros (debian, fedora, etc.)
        _ => Ok(parse_oci_ref(input, arch)?),
    }
}

/// Parse OCI image reference (registry/repo:tag[@digest] or repo:tag[@digest])
fn parse_oci_ref(input: &str, arch: &str) -> anyhow::Result<ImageSource> {
    // Split off a digest pin first: '@' after the last '/' introduces
    // `algo:hex`, which itself contains a colon, so it must be peeled
    // before tag splitting.  Docker accepts `repo:tag@digest` (digest
    // wins) and bare `repo@digest`; so do we.
    let (without_digest, digest) = match digest_separator(input) {
        Some(at) => (
            &input[..at],
            Some(validate_digest(&input[at + 1..]).map_err(anyhow::Error::msg)?),
        ),
        None => (input, None),
    };
    // Split off the tag.  A ':' is a tag separator only when it appears after
    // the last '/'; any ':' before a '/' is a port number
    // (e.g. localhost:5000/image).  With no '/' the single ':' is the tag.
    let (without_tag, tag) = if let Some(slash_pos) = without_digest.rfind('/') {
        let after_slash = &without_digest[slash_pos + 1..];
        if let Some(colon_pos) = after_slash.find(':') {
            (
                &without_digest[..slash_pos + 1 + colon_pos],
                without_digest[slash_pos + 1 + colon_pos + 1..].to_string(),
            )
        } else {
            (without_digest, "latest".to_string())
        }
    } else {
        // No slash: bare "ubuntu" or "ubuntu:latest"
        match without_digest.split_once(':') {
            Some((name, t)) => (name, t.to_string()),
            None => (without_digest, "latest".to_string()),
        }
    };

    // Split without_tag into registry + repository.
    // The first path component is the registry when it contains '.' or ':'
    // (hostname / host:port) or is the literal "localhost".
    let (registry, repository) = if let Some((first, rest)) = without_tag.split_once('/') {
        if first.contains('.') || first.contains(':') || first == "localhost" {
            (first.to_string(), rest.to_string())
        } else {
            // Org-qualified Docker Hub shorthand: "myorg/myimage"
            ("docker.io".to_string(), without_tag.to_string())
        }
    } else {
        // Bare image name → Docker Hub library image
        ("docker.io".to_string(), format!("library/{}", without_tag))
    };

    // Map architecture to OCI standard
    let oci_arch = map_oci_arch(arch);

    Ok(ImageSource::OciImage {
        registry,
        repository,
        tag,
        digest,
        architecture: oci_arch,
    })
}

/// Byte offset of the digest separator ('@' after the last '/'), if the
/// reference carries a digest pin. '@' is not legal in registries,
/// repositories, or tags, so the first one after the last '/' is
/// unambiguous.
fn digest_separator(input: &str) -> Option<usize> {
    let after_slash = match input.rfind('/') {
        Some(slash) => &input[slash + 1..],
        None => input,
    };
    after_slash
        .find('@')
        .map(|at| input.len() - after_slash.len() + at)
}

/// Validate a digest pin: `algo:hex`, hex at least 32 digits — sha256
/// and sha512 are the digests registries actually issue. Returns the
/// lowercased digest.
fn validate_digest(digest: &str) -> anyhow::Result<String> {
    let (algo, hex) = digest
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("invalid image digest {digest:?}: expected algo:hex"))?;
    let ok = !algo.is_empty()
        && algo
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && hex.len() >= 32
        && hex.chars().all(|c| c.is_ascii_hexdigit());
    if !ok {
        return Err(anyhow::anyhow!(
            "invalid image digest {digest:?}: expected e.g. sha256:<64 hex digits>"
        ));
    }
    Ok(format!("{}:{}", algo, hex.to_lowercase()))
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

/// ubuntu-base publishes one directory per series, holding the tarballs
/// of its published point releases next to a `SHA256SUMS` index.
const UBUNTU_BASE_ROOT: &str = "https://cdimage.ubuntu.com/ubuntu-base/releases";

/// The codename ↔ series list Ubuntu publishes, and its LTS-only twin.
const UBUNTU_META_RELEASE: &str = "https://changelogs.ubuntu.com/meta-release";
const UBUNTU_META_RELEASE_LTS: &str = "https://changelogs.ubuntu.com/meta-release-lts";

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

fn ubuntu_artifact(version: Option<&str>, arch: &str) -> anyhow::Result<Artifact> {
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

fn alpine_artifact(version: Option<&str>, arch: &str) -> anyhow::Result<Artifact> {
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

/// GET a small text artifact: a release index or a checksum file.
fn fetch_text(url: &str) -> anyhow::Result<String> {
    let client = crate::download::http_client(Some(Duration::from_secs(30)))?;
    let response = client
        .get(url)
        .send()
        .with_context(|| format!("failed to fetch {url}"))?;
    if !response.status().is_success() {
        return Err(anyhow!("{url} answered HTTP {}", response.status()));
    }
    response
        .text()
        .with_context(|| format!("failed to read {url}"))
}

/// Split a sha256sum-style body into `(file name, digest)` pairs: lines
/// of `<hex>  <name>` or `<hex> *<name>` (the binary-mode marker).
fn parse_sums(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (digest, name) = (fields.next()?, fields.next()?);
            Some((
                name.trim_start_matches('*').to_string(),
                digest.to_lowercase(),
            ))
        })
        .collect()
}

/// The digest an index names for `filename`.
fn expected_digest(text: &str, filename: &str) -> Option<String> {
    parse_sums(text)
        .into_iter()
        .find(|(name, _)| name == filename)
        .map(|(_, digest)| digest)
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
fn select_ubuntu_artifact(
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
struct UbuntuRelease {
    codename: String,
    number: String,
    supported: bool,
}

/// Parse a changelogs.ubuntu.com meta-release body into releases, in
/// file order (oldest first).
fn parse_ubuntu_meta_release(text: &str) -> Vec<UbuntuRelease> {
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
const UBUNTU_META_RELEASE_FILE: &str = "ubuntu-meta-release";

fn stored_meta_release(cache_dir: &Path) -> Option<String> {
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

fn resolve_ubuntu_version(version: Option<&str>, cache_dir: &Path) -> anyhow::Result<String> {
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
fn is_ubuntu_version_number(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

fn resolve_alpine_version(version: Option<&str>, arch: &str) -> anyhow::Result<String> {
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

fn resolve_alpine_url(version: Option<&str>, arch: &str) -> anyhow::Result<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    const SHA256_24_04_3: &str = "6bc2cde3930ad088b3bb46fa45279e96d25bc3810f209850ecbe4722711874f9";
    const SHA256_24_04_5: &str = "e77b6f10c2590cef872b33ee9f635a0e3fd1f57fb074c0e52b5c7f56147a0c86";

    /// The shape of a real ubuntu-base `SHA256SUMS`: several point
    /// releases side by side, the binary-mode `*` marker, every
    /// architecture per file.
    fn ubuntu_sums() -> String {
        format!(
            "{SHA256_24_04_3} *ubuntu-base-24.04.3-base-amd64.tar.gz\n\
             {SHA256_24_04_3} *ubuntu-base-24.04.3-base-arm64.tar.gz\n\
             {SHA256_24_04_5} *ubuntu-base-24.04.5-base-amd64.tar.gz\n\
             {SHA256_24_04_5} *ubuntu-base-24.04.5-base-arm64.tar.gz\n"
        )
    }

    #[test]
    fn a_series_index_names_its_newest_point_release() {
        // The bug this replaces: the URL was spelled from the series
        // number (`ubuntu-base-24.04-base-…`), a file the index never
        // lists, so every Ubuntu download 404'd.
        let entries = parse_sums(&ubuntu_sums());
        let (name, digest) = select_ubuntu_artifact(&entries, "24.04", "amd64").unwrap();
        assert_eq!(name, "ubuntu-base-24.04.5-base-amd64.tar.gz");
        assert_eq!(digest, SHA256_24_04_5);
        // The arch picks its own file.
        assert_eq!(
            select_ubuntu_artifact(&entries, "24.04", "arm64")
                .unwrap()
                .0,
            "ubuntu-base-24.04.5-base-arm64.tar.gz"
        );
        // A series does not answer for an arch it never published.
        assert_eq!(select_ubuntu_artifact(&entries, "24.04", "riscv64"), None);
        // Nor for another series.
        assert_eq!(select_ubuntu_artifact(&entries, "26.04", "amd64"), None);
        // "24.0" must not match "24.04.5".
        assert_eq!(select_ubuntu_artifact(&entries, "24.0", "amd64"), None);
    }

    #[test]
    fn a_point_release_names_its_own_tarball_and_only_that_one() {
        let entries = parse_sums(&ubuntu_sums());
        assert_eq!(
            select_ubuntu_artifact(&entries, "24.04.3", "amd64")
                .unwrap()
                .0,
            "ubuntu-base-24.04.3-base-amd64.tar.gz"
        );
        // A pruned point release is an error, never a silent newer one.
        assert_eq!(select_ubuntu_artifact(&entries, "24.04.4", "amd64"), None);
    }

    #[test]
    fn a_series_opening_release_ranks_below_its_point_releases() {
        // 22.04 published the bare series tarball first, then .1, .2…
        let text = format!(
            "{SHA256_24_04_3} *ubuntu-base-22.04-base-amd64.tar.gz\n\
             {SHA256_24_04_5} *ubuntu-base-22.04.5-base-amd64.tar.gz\n"
        );
        let entries = parse_sums(&text);
        assert_eq!(
            select_ubuntu_artifact(&entries, "22.04", "amd64")
                .unwrap()
                .0,
            "ubuntu-base-22.04.5-base-amd64.tar.gz"
        );
        assert_eq!(
            select_ubuntu_artifact(&entries, "22.04", "amd64")
                .unwrap()
                .1,
            SHA256_24_04_5
        );
    }

    #[test]
    fn the_core_variant_of_old_releases_is_an_artifact_too() {
        // 14.04 ships `-core-`, not `-base-`.
        let text = format!("{SHA256_24_04_3} *ubuntu-base-14.04-core-amd64.tar.gz\n");
        let entries = parse_sums(&text);
        assert_eq!(
            select_ubuntu_artifact(&entries, "14.04", "amd64")
                .unwrap()
                .0,
            "ubuntu-base-14.04-core-amd64.tar.gz"
        );
    }

    #[test]
    fn malformed_index_lines_are_skipped() {
        let mut text = String::from("not-a-checksum-line\n");
        text.push_str(SHA256_24_04_3);
        text.push('\n');
        text.push_str(&format!(
            "{SHA256_24_04_3} *ubuntu-base-24.04.5-base-amd64.tar.gz\n"
        ));
        let entries = parse_sums(&text);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "ubuntu-base-24.04.5-base-amd64.tar.gz");
        assert_eq!(
            expected_digest(&text, "ubuntu-base-24.04.5-base-amd64.tar.gz").as_deref(),
            Some(SHA256_24_04_3)
        );
        assert_eq!(expected_digest(&text, "absent.tar.gz"), None);
    }

    #[test]
    fn a_codename_resolves_from_the_cached_meta_release_offline() {
        let dir = tempfile::tempdir().unwrap();
        // Nothing stored yet: a codename is not a version number, so
        // resolving it would need the network.
        assert_eq!(
            offline_resolved_version(&Distro::Ubuntu, Some("noble"), dir.path()),
            None
        );
        std::fs::write(
            dir.path().join(UBUNTU_META_RELEASE_FILE),
            "Dist: noble\nVersion: 24.04.5 LTS\nSupported: 1\n\
             Dist: resolute\nVersion: 26.04.1 LTS\nSupported: 1\n\
             Dist: plucky\nVersion: 25.04\nSupported: 0\n",
        )
        .unwrap();
        assert_eq!(
            offline_resolved_version(&Distro::Ubuntu, Some("noble"), dir.path()).as_deref(),
            Some("24.04")
        );
        assert_eq!(
            offline_resolved_version(&Distro::Ubuntu, Some("NOBLE"), dir.path()).as_deref(),
            Some("24.04")
        );
        // A number needs no list at all, series or point release.
        assert_eq!(
            offline_resolved_version(&Distro::Ubuntu, Some("26.04"), dir.path()).as_deref(),
            Some("26.04")
        );
        assert_eq!(
            offline_resolved_version(&Distro::Ubuntu, Some("24.04.5"), dir.path()).as_deref(),
            Some("24.04.5")
        );
        // A floating alias stays floating.
        assert_eq!(
            offline_resolved_version(&Distro::Ubuntu, Some("lts"), dir.path()),
            None
        );
    }

    #[test]
    fn ubuntu_series_codenames_and_point_releases_resolve_identically() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(UBUNTU_META_RELEASE_FILE),
            "Dist: noble\nVersion: 24.04.5 LTS\nSupported: 1\n\
             Dist: resolute\nVersion: 26.04.1 LTS\nSupported: 1\n",
        )
        .unwrap();
        // The alias promise: number and codename are the same image —
        // same resolved version, so the same cache key. No network.
        assert_eq!(
            resolve_ubuntu_version(Some("26.04"), dir.path()).unwrap(),
            resolve_ubuntu_version(Some("resolute"), dir.path()).unwrap()
        );
        assert_eq!(
            resolve_ubuntu_version(Some("resolute"), dir.path()).unwrap(),
            "26.04"
        );
        assert_eq!(
            resolve_ubuntu_version(Some("NOBLE"), dir.path()).unwrap(),
            "24.04"
        );
        // A point release is a tarball of its own: asking for one must
        // not silently hand back a different one.
        assert_eq!(
            resolve_ubuntu_version(Some("24.04.2"), dir.path()).unwrap(),
            "24.04.2"
        );
    }

    #[test]
    fn artifact_resolution_refuses_an_unresolved_ubuntu_alias() {
        // Download time sees a resolved version; an alias reaching it is
        // a caller bug, and says so without a network round trip.
        let err = ubuntu_artifact(Some("noble"), "amd64").unwrap_err();
        assert!(err.to_string().contains("not a release"), "{err}");
    }

    fn oci(registry: &str, repository: &str, tag: &str) -> ImageSource {
        ImageSource::OciImage {
            registry: registry.to_string(),
            repository: repository.to_string(),
            tag: tag.to_string(),
            digest: None,
            architecture: "amd64".to_string(),
        }
    }

    fn parse(input: &str) -> ImageSource {
        parse_oci_ref(input, "amd64").expect("parse failed")
    }

    #[test]
    fn test_bare_name() {
        // "ubuntu" → Docker Hub library, tag=latest
        let src = parse("ubuntu");
        assert_eq!(src, oci("docker.io", "library/ubuntu", "latest"));
    }

    #[test]
    fn test_name_with_tag() {
        let src = parse("ubuntu:noble");
        assert_eq!(src, oci("docker.io", "library/ubuntu", "noble"));
    }

    #[test]
    fn test_org_repo() {
        let src = parse("myorg/myimage:v2");
        assert_eq!(src, oci("docker.io", "myorg/myimage", "v2"));
    }

    #[test]
    fn test_registry_with_port_no_tag() {
        // The colon in "localhost:5000" must NOT be treated as a tag separator
        let src = parse("localhost:5000/myimage");
        assert_eq!(src, oci("localhost:5000", "myimage", "latest"));
    }

    #[test]
    fn test_registry_with_port_and_tag() {
        let src = parse("localhost:5000/myimage:v1");
        assert_eq!(src, oci("localhost:5000", "myimage", "v1"));
    }

    #[test]
    fn test_registry_with_port_and_org() {
        let src = parse("localhost:5000/org/myimage:v1");
        assert_eq!(src, oci("localhost:5000", "org/myimage", "v1"));
    }

    #[test]
    fn test_named_registry() {
        let src = parse("quay.io/centos/centos:stream9");
        assert_eq!(src, oci("quay.io", "centos/centos", "stream9"));
    }

    #[test]
    fn test_docker_hub_fqdn() {
        let src = parse("registry-1.docker.io/library/ubuntu:noble");
        assert_eq!(src, oci("registry-1.docker.io", "library/ubuntu", "noble"));
    }

    /// After resolve_distro_version, alpine:edge carries a date string like
    /// "20250401".  resolve_alpine_url must still produce a URL under the
    /// "edge" CDN directory, not a bogus "v20250401.0" directory.
    #[test]
    fn test_alpine_edge_resolved_date_uses_edge_directory() {
        // Simulate the already-resolved version that main.rs stores after calling
        // resolve_distro_version("edge", …).
        let url = resolve_alpine_url(Some("20250401"), "amd64").unwrap();
        assert!(
            url.contains("/alpine/edge/"),
            "expected URL to contain '/alpine/edge/' but got: {}",
            url
        );
        assert!(
            url.contains("minirootfs-20250401-"),
            "expected URL to contain 'minirootfs-20250401-' but got: {}",
            url
        );
    }

    #[test]
    fn a_dotted_relative_reference_names_a_local_tarball() {
        let local = |p: &str| ImageSource::LocalTarball {
            path: std::path::PathBuf::from(p),
        };
        let src = parse_image_ref("./rootfs.tar.gz", "amd64").expect("parses");
        assert_eq!(src, local("./rootfs.tar.gz"));
        assert_eq!(
            parse_image_ref("../images/rootfs.tar", "amd64").expect("parses"),
            local("../images/rootfs.tar")
        );
        assert_eq!(
            parse_image_ref("/tmp/rootfs.tar.zst", "amd64").expect("parses"),
            local("/tmp/rootfs.tar.zst")
        );
    }

    const SHA256_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn digest_pins_parse_like_docker_references() {
        // Bare digest ref
        let src = parse(&format!("ubuntu@sha256:{SHA256_ABC}"));
        let ImageSource::OciImage {
            registry,
            repository,
            tag,
            digest,
            ..
        } = src
        else {
            panic!("expected OCI source");
        };
        assert_eq!(registry, "docker.io");
        assert_eq!(repository, "library/ubuntu");
        assert_eq!(tag, "latest");
        assert_eq!(
            digest.as_deref(),
            Some(format!("sha256:{SHA256_ABC}").as_str())
        );

        // Tag + digest: the digest wins, the tag rides along
        let src = parse(&format!("ubuntu:24.04@sha256:{SHA256_ABC}"));
        let ImageSource::OciImage { tag, digest, .. } = src else {
            panic!("expected OCI source");
        };
        assert_eq!(tag, "24.04");
        assert!(digest.is_some());

        // Registry-qualified digest ref, port included
        let src = parse(&format!("localhost:5000/org/img@sha256:{SHA256_ABC}"));
        let ImageSource::OciImage {
            registry,
            repository,
            digest,
            ..
        } = src
        else {
            panic!("expected OCI source");
        };
        assert_eq!(registry, "localhost:5000");
        assert_eq!(repository, "org/img");
        assert!(digest.is_some());
    }

    /// A digest pin on a distro name must survive the shortcut: it
    /// used to be glued onto the tag (`arch:latest@sha256:…`) or onto
    /// the tarball version (`ubuntu:24.04@sha256:…`).
    #[test]
    fn a_digest_pin_on_a_distro_name_stays_a_digest() {
        let pinned = format!("sha256:{SHA256_ABC}");

        // arch/gentoo map onto OCI repositories; the pin rides along.
        for (input, repository) in [
            ("arch:latest", "library/archlinux"),
            ("gentoo", "gentoo/stage3"),
        ] {
            let src = parse_image_ref(&format!("{input}@{pinned}"), "amd64").unwrap();
            let ImageSource::OciImage {
                registry,
                repository: repo,
                tag,
                digest,
                ..
            } = src
            else {
                panic!("expected OCI source for {input}");
            };
            assert_eq!(registry, "docker.io");
            assert_eq!(repo, repository);
            assert_eq!(tag, "latest");
            assert_eq!(digest.as_deref(), Some(pinned.as_str()));
        }

        // ubuntu/alpine are tarball shortcuts, but a pin names an OCI
        // manifest: it takes the OCI route, tag intact (the same route
        // a bare `ubuntu@sha256:…` always took).
        let src = parse_image_ref(&format!("ubuntu:24.04@{pinned}"), "amd64").unwrap();
        let ImageSource::OciImage {
            repository,
            tag,
            digest,
            ..
        } = src
        else {
            panic!("expected OCI source");
        };
        assert_eq!(repository, "library/ubuntu");
        assert_eq!(tag, "24.04");
        assert_eq!(digest.as_deref(), Some(pinned.as_str()));

        // The unpinned shortcut is untouched.
        assert!(matches!(
            parse_image_ref("ubuntu:24.04", "amd64").unwrap(),
            ImageSource::DirectTarball { .. }
        ));
        assert!(matches!(
            parse_image_ref("alpine", "amd64").unwrap(),
            ImageSource::DirectTarball { .. }
        ));

        // A malformed pin after a distro name is still an error.
        assert!(parse_image_ref("arch@sha256:tooshort", "amd64").is_err());
    }

    #[test]
    fn malformed_digests_are_named_errors() {
        for bad in [
            "ubuntu@sha256:tooshort",
            "ubuntu@sha256",
            "ubuntu@sha256:zz7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ] {
            assert!(
                parse_image_ref(&format!("docker://{bad}"), "amd64").is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn path_like_registry_references_are_never_local_files() {
        // A leading path component that is a hostname stays OCI: only
        // "./", "../" and "/" introduce a local archive.
        assert_eq!(
            parse("mydir/image"),
            oci("docker.io", "mydir/image", "latest")
        );
    }
    #[test]
    fn meta_release_parsing_extracts_codename_number_pairs() {
        let text = "Dist: noble\nVersion: 24.04 LTS\nSupported: 1\n\
                    Dist: questing\nVersion: 25.10\nSupported: 1\n\
                    Dist: plucky\nVersion: 25.04\nSupported: 0\n";
        let releases = parse_ubuntu_meta_release(text);
        assert_eq!(releases.len(), 3);
        assert_eq!(releases[0].codename, "noble");
        assert_eq!(releases[0].number, "24.04");
        assert!(releases[0].supported);
        // A point release normalises to YY.MM
        let text = "Dist: noble\nVersion: 24.04.2 LTS\nSupported: 1\n";
        assert_eq!(parse_ubuntu_meta_release(text)[0].number, "24.04");
    }
}
