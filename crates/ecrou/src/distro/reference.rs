//! Image reference parsing
//!
//! Part of distro reference handling; see [`crate::distro`] for the whole.

use super::Distro;
use super::ImageSource;
use crate::utils::map_oci_arch;
use crate::Result;
use std::path::PathBuf;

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
pub(super) fn parse_oci_ref(input: &str, arch: &str) -> anyhow::Result<ImageSource> {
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
