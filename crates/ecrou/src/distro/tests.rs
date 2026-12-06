//! Unit tests for distro references and version resolution.

use super::alpine::resolve_alpine_url;
use super::fetch::expected_digest;
use super::fetch::parse_sums;
use super::reference::parse_image_ref;
use super::reference::parse_oci_ref;
use super::resolve::offline_resolved_version;
use super::ubuntu::parse_ubuntu_meta_release;
use super::ubuntu::resolve_ubuntu_version;
use super::ubuntu::select_ubuntu_artifact;
use super::ubuntu::ubuntu_artifact;
use super::ubuntu::UBUNTU_META_RELEASE_FILE;
use super::Distro;
use super::ImageSource;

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
