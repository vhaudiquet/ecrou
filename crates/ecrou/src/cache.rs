//! The rootfs tarball cache: entries and freshness.
//!
//! One directory of content-addressed-ish entries: every downloaded
//! rootfs lives under a name derived from its source, an advisory lock
//! keeps concurrent runs from downloading the same image twice, and a
//! digest sidecar lets floating tags be re-checked cheaply. The
//! lifecycle that drives it — prepare, pull — lives in
//! [`crate::rootfs`].

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context};

use crate::distro::{Distro, ImageSource};
use crate::download::digest_sidecar;
use crate::progress::Progress;
use crate::registry::fetch_oci_digest;
use crate::Result;

/// Whether the cached entry has moved upstream since it was written.
///
/// An unpinned OCI tag moves when the registry's manifest digest moves; a
/// distro reference moves when the distro republishes it under a new file
/// — an Ubuntu series publishes a tarball per point release, so `24.04`
/// points at `24.04.5` today and `24.04.6` later. Both compare against the
/// digest recorded from the last download. A digest pin is immutable and
/// never checked; a lookup failure keeps the cache rather than
/// hard-failing, because freshness is a pull-time re-check, not a gate.
pub(crate) fn entry_moved(source: &ImageSource, cache_path: &Path, arch: &str) -> bool {
    if !cache_path.exists() {
        return false; // cache absent — the missing-file check triggers the download
    }
    let published = match source {
        ImageSource::OciImage {
            registry,
            repository,
            tag,
            digest,
            ..
        } => {
            // A digest pin is immutable by definition: the pin names the
            // manifest. An unpinned tag is a mutable pointer — every one
            // of them, not just ":latest" — so a pull re-checks them all.
            if digest.is_some() {
                return false;
            }
            match fetch_oci_digest(registry, repository, tag) {
                Ok(current) => current.trim().to_string(),
                Err(e) => {
                    log::warn!("could not check image freshness ({}); using cache", e);
                    return false;
                }
            }
        }
        ImageSource::DirectTarball { distro, version } => {
            let artifact =
                match crate::distro::resolve_distro_artifact(distro, version.as_deref(), arch) {
                    Ok(artifact) => artifact,
                    Err(e) => {
                        log::warn!("could not check image freshness ({}); using cache", e);
                        return false;
                    }
                };
            let Some(sha256) = artifact.sha256 else {
                log::warn!(
                    "no published checksum for {}; using cache",
                    cache_path.display()
                );
                return false;
            };
            sha256
        }
        ImageSource::LocalTarball { .. } => return false,
    };
    let stored = std::fs::read_to_string(digest_sidecar(cache_path)).ok();
    stored.as_deref().map(str::trim) != Some(published.as_str())
}

/// An exclusive advisory lock on one cache entry, held while a run
/// downloads it: a second run preparing the same image blocks here and
/// then reuses the winner's entry instead of downloading a duplicate
/// the atomic rename would throw away. The lock file is a permanent
/// zero-byte sidecar; flock releases when the holder exits, crashed or
/// not.
pub(crate) struct EntryLock {
    _file: std::fs::File,
}

impl EntryLock {
    /// Block until the entry is free, telling the sink what the run
    /// is waiting on (a silent block reads as a hang). `no_cache`
    /// callers skip the lock entirely: an explicit fresh download
    /// never waits.
    pub(crate) fn acquire(entry: &Path, progress: &dyn Progress) -> anyhow::Result<Self> {
        use std::os::fd::AsRawFd;

        let lock_path = crate::utils::sidecar(entry, "lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .read(true)
            .open(&lock_path)
            .with_context(|| format!("Failed to open the entry lock {}", lock_path.display()))?;

        let held = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if held != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::WouldBlock {
                return Err(
                    anyhow::Error::from(err).context(format!("locking {}", lock_path.display()))
                );
            }
            log::warn!(
                "waiting for another ecrou run to finish preparing {}",
                entry.display()
            );
            progress.message(&format!(
                "Waiting for another ecrou run to finish preparing {}",
                entry.display()
            ));
            let held = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if held != 0 {
                return Err(anyhow::Error::from(std::io::Error::last_os_error())
                    .context(format!("locking {}", lock_path.display())));
            }
        }
        Ok(EntryLock { _file: file })
    }
}

/// The image tarball cache (default location: `~/.cache/ecrou`).
#[derive(Debug, Clone)]
pub struct RootfsCache {
    pub(crate) dir: PathBuf,
}

impl RootfsCache {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        RootfsCache { dir: dir.into() }
    }

    /// Default cache directory: `~/.cache/ecrou` (or the platform equivalent).
    pub fn default_dir() -> Result<PathBuf> {
        dirs::cache_dir()
            .map(|p| p.join("ecrou"))
            .ok_or_else(|| anyhow!("Could not determine cache directory").into())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Cache entry (tarball path) for an image source and architecture.
    pub fn tarball_path(&self, source: &ImageSource, arch: &str) -> PathBuf {
        self.dir.join(generate_cache_filename(source, arch))
    }
}

/// The host resolver config, ready to provision into the machine: the
/// engine proxies guest sockets to the host's stack, so a nameserver
/// line that works on the host works in the machine, loopback stub
/// included. Without it the guest has whatever the image shipped,
/// which is usually nothing. Best effort: None leaves the image's own
/// file standing.
pub(crate) fn host_resolver_content() -> Option<String> {
    // Loopback addresses do not cross: 127.0.0.53 stays inside the
    // guest, where nothing listens. The source of truth is
    // systemd-resolved's uplink config when present, and loopback
    // nameservers are dropped from whatever is copied.
    match first_nonempty(&[
        Path::new("/run/systemd/resolve/resolv.conf"),
        Path::new("/etc/resolv.conf"),
    ]) {
        Some(s) => {
            let content = drop_loopback_nameservers(&s);
            if content.contains("nameserver ") {
                Some(content)
            } else {
                log::debug!("host resolver config has no usable nameserver; leaving the image's");
                None
            }
        }
        None => {
            log::debug!("no host resolver config; leaving the image's in place");
            None
        }
    }
}

/// The first readable file among `paths` with content. An empty file is
/// a missing one - systemd-resolved leaves an empty uplink config when
/// it has no upstream - and the next source may still answer.
fn first_nonempty(paths: &[&Path]) -> Option<String> {
    paths
        .iter()
        .find_map(|path| match std::fs::read_to_string(path) {
            Ok(text) if !text.trim().is_empty() => Some(text),
            Ok(_) => None,
            Err(e) => {
                log::debug!("no resolver config at {} ({e})", path.display());
                None
            }
        })
}

/// Lines naming a loopback nameserver go: the guest's loopback is its
/// own, and the stub resolvers live on the host's. Both families count:
/// systemd-resolved's stub answers on `127.0.0.53` and `::1`.
fn drop_loopback_nameservers(config: &str) -> String {
    config
        .lines()
        .filter(|line| {
            let rest = match line.trim_start().strip_prefix("nameserver ") {
                Some(r) => r.trim(),
                None => return true,
            };
            !(rest.starts_with("127.") || rest == "::1")
        })
        .fold(String::new(), |mut acc, line| {
            acc.push_str(line);
            acc.push('\n');
            acc
        })
}

/// Escape one reference field into a cache entry name. `_` separates
/// the fields, so it is escaped inside one, with `%` as the escape
/// character: a tag literally named `sha256_abc` and the pin
/// `sha256:abc` cannot land on the same entry.
fn escape_field(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    for c in field.chars() {
        match c {
            '%' => out.push_str("%25"),
            '_' => out.push_str("%5F"),
            ':' => out.push_str("%3A"),
            '/' => out.push_str("%2F"),
            '\\' => out.push_str("%5C"),
            c => out.push(c),
        }
    }
    out
}

/// The cache entry name of a distro tarball: the one place the layout
/// is written. `version` is whatever the caller carries - a resolved
/// number, or `latest` before one is known.
pub(crate) fn distro_entry_name(distro: Distro, version: &str, arch: &str) -> String {
    format!(
        "{}-{}-{}.tar.gz",
        distro.name(),
        version,
        distro.arch_name(arch)
    )
}

/// The distro, version and distro arch a cache entry name carries, when
/// it is a distro tarball entry: the inverse of [`distro_entry_name`].
pub(crate) fn parse_distro_entry(name: &str) -> Option<(Distro, &str, &str)> {
    let stem = name.strip_suffix(".tar.gz")?;
    [Distro::Ubuntu, Distro::Alpine]
        .into_iter()
        .find_map(|distro| {
            let rest = stem.strip_prefix(distro.name())?.strip_prefix('-')?;
            let (version, arch) = rest.rsplit_once('-')?;
            Some((distro, version, arch))
        })
}

/// Generate a cache filename based on the image source
fn generate_cache_filename(source: &ImageSource, arch: &str) -> String {
    match source {
        ImageSource::DirectTarball { distro, version } => {
            // Pure naming: no URL resolution, no network, ever — a
            // path derivation is a string shape, not an I/O decision.
            // The version here is whatever the caller carries
            // (resolve_source resolves before prepare, so internal
            // paths always name numbers). Dist artifacts are gzipped
            // tarballs; a new artifact format changes extraction and
            // this line together.
            distro_entry_name(*distro, version.as_deref().unwrap_or("latest"), arch)
        }
        ImageSource::OciImage {
            registry,
            repository,
            tag,
            digest,
            architecture,
        } => {
            // Escape for filename. A digest pin replaces the tag in the
            // name: two references differing only by pin must not share
            // an entry.
            let reference = digest.as_deref().unwrap_or(tag);
            format!(
                "oci_{}_{}_{}_{}.tar.gz",
                escape_field(registry),
                escape_field(repository),
                escape_field(reference),
                escape_field(architecture)
            )
        }
        ImageSource::LocalTarball { path } => {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("rootfs");
            // Size and mtime key the entry: an edited archive lands
            // in a fresh entry name, never a stale one.
            let meta = std::fs::metadata(path);
            let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = meta
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("local-{}-{:x}-{:x}.tar.gz", escape_field(stem), len, mtime)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_nameservers_dropped() {
        let config = "# comment\nnameserver 127.0.0.53\noptions edns0\nnameserver 192.168.1.1\nnameserver 127.0.0.1\n";
        assert_eq!(
            drop_loopback_nameservers(config),
            "# comment\noptions edns0\nnameserver 192.168.1.1\n"
        );
        // A search line whose address-ish token is untouched.
        let config = "search 127.example\nnameserver 10.0.0.1\n";
        assert_eq!(
            drop_loopback_nameservers(config),
            "search 127.example\nnameserver 10.0.0.1\n"
        );
        // The IPv6 loopback is as useless in the guest as the IPv4 one.
        let config = "nameserver ::1\nnameserver 2001:db8::53\n";
        assert_eq!(
            drop_loopback_nameservers(config),
            "nameserver 2001:db8::53\n"
        );
    }

    #[test]
    fn an_empty_resolver_config_falls_through_to_the_next_source() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("resolv.conf");
        std::fs::write(&empty, "\n").unwrap();
        let full = dir.path().join("fallback.conf");
        std::fs::write(&full, "nameserver 192.0.2.53\n").unwrap();
        let absent = dir.path().join("absent.conf");

        // An empty file is a missing one: the fallback still answers.
        assert_eq!(
            first_nonempty(&[&empty, &full]).as_deref(),
            Some("nameserver 192.0.2.53\n")
        );
        assert_eq!(
            first_nonempty(&[&absent, &full]).as_deref(),
            Some("nameserver 192.0.2.53\n")
        );
        // Nothing to copy: the image's own config stays.
        assert_eq!(first_nonempty(&[&empty, &absent]), None);
    }

    fn direct_tarball(distro: Distro, version: &str) -> ImageSource {
        ImageSource::DirectTarball {
            distro,
            version: Some(version.to_string()),
        }
    }

    #[test]
    fn cache_filename_direct_tarball() {
        // Explicit version, already resolved to a number: no network lookups
        let cache = RootfsCache::new("/cache");
        assert_eq!(
            cache.tarball_path(&direct_tarball(Distro::Ubuntu, "24.04"), "amd64"),
            PathBuf::from("/cache/ubuntu-24.04-amd64.tar.gz")
        );
        assert_eq!(
            cache.tarball_path(&direct_tarball(Distro::Alpine, "3.23.1"), "amd64"),
            PathBuf::from("/cache/alpine-3.23.1-x86_64.tar.gz")
        );
    }

    #[test]
    fn a_distro_entry_name_parses_back() {
        for distro in [Distro::Ubuntu, Distro::Alpine] {
            let name = distro_entry_name(distro, "24.04.3", "arm64");
            assert_eq!(
                parse_distro_entry(&name),
                Some((distro, "24.04.3", distro.arch_name("arm64").as_str()))
            );
        }
        // Foreign entries and sidecars do not parse as distro entries.
        assert_eq!(
            parse_distro_entry("oci-docker_io-library_ubuntu-latest-amd64.tar.gz"),
            None
        );
        assert_eq!(parse_distro_entry("ubuntu-24.04-amd64.img"), None);
        assert_eq!(parse_distro_entry("ubuntu-24.04-amd64.tar.gz.lock"), None);
    }

    fn oci(tag: &str, digest: Option<&str>) -> ImageSource {
        ImageSource::OciImage {
            registry: "docker.io".to_string(),
            repository: "library/ubuntu".to_string(),
            tag: tag.to_string(),
            digest: digest.map(str::to_string),
            architecture: "amd64".to_string(),
        }
    }

    #[test]
    fn cache_filename_oci_escaped() {
        let cache = RootfsCache::new("/cache");
        assert_eq!(
            cache.tarball_path(&oci("latest", None), "amd64"),
            PathBuf::from("/cache/oci_docker.io_library%2Fubuntu_latest_amd64.tar.gz")
        );
    }

    #[test]
    fn a_tag_named_like_a_pin_gets_its_own_entry() {
        let cache = RootfsCache::new("/cache");
        // The pin's `:` and the tag's literal `_` must not collapse into
        // the same character.
        assert_ne!(
            cache.tarball_path(&oci("sha256_abc", None), "amd64"),
            cache.tarball_path(&oci("unused", Some("sha256:abc")), "amd64")
        );
    }

    #[test]
    fn sidecars_keep_the_whole_entry_name() {
        // `x.tar.gz` and a future `x.tar.zst` must not share `x.tar.lock`.
        assert_eq!(
            crate::utils::sidecar(Path::new("/cache/x.tar.gz"), "lock"),
            PathBuf::from("/cache/x.tar.gz.lock")
        );
        assert_ne!(
            crate::utils::sidecar(Path::new("/cache/x.tar.gz"), "img"),
            crate::utils::sidecar(Path::new("/cache/x.tar.zst"), "img")
        );
    }

    #[test]
    fn a_digest_pin_names_its_own_cache_entry() {
        let cache = RootfsCache::new(std::path::PathBuf::from("/cache"));
        let tagged = crate::distro::parse_image_ref("ubuntu:24.04", "amd64").unwrap();
        let pinned = crate::distro::parse_image_ref(
            "ubuntu:24.04@sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "amd64",
        )
        .unwrap();
        assert_ne!(
            cache.tarball_path(&tagged, "amd64"),
            cache.tarball_path(&pinned, "amd64"),
            "a pin must not share the tag's entry"
        );
    }

    #[test]
    fn a_digest_pin_is_never_checked_for_freshness() {
        // Even with a :latest tag riding along, the pin wins: this
        // must return without any registry contact (it would hang the
        // test suite offline if it tried).
        let pinned = crate::distro::parse_image_ref(
            "ubuntu:latest@sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "amd64",
        )
        .unwrap();
        let existing = tempfile::NamedTempFile::new().unwrap();
        assert!(!entry_moved(&pinned, existing.path(), "amd64"));
    }
}
