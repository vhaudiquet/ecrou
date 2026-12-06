//! Unit tests for the image pipeline.

use super::*;
use crate::image::paths::{path_components, resolve_path};
use crate::image::provision::{mount_read_only, stat_exists};
use fs_ext4::inode::Inode;
use std::io::Write;
use std::os::unix::fs::MetadataExt;

/// The e2fsprogs tools the differential oracle test needs. They are
/// not a runtime dependency; when they are absent the oracle test
/// says so and returns.
fn have_e2fsprogs() -> bool {
    crate::utils::find_tool("e2fsck").is_some() && crate::utils::find_tool("debugfs").is_some()
}

/// A tarball with one root-owned directory and a file owned by uid
/// 104, the way distro archives record ownership. Gzip when the
/// name says so, so both dispatch paths get exercised.
fn fixture(tarball: &Path) {
    let file = std::fs::File::create(tarball).unwrap();
    let name = tarball.file_name().and_then(|n| n.to_str()).unwrap_or("");
    // The erased writer keeps one build path; the compression
    // comes from the name, exactly like the reader dispatches.
    let mut builder = tar::Builder::new(Box::new(if name.ends_with(".tar.gz") {
        Box::new(flate2::write::GzEncoder::new(
            file,
            flate2::Compression::default(),
        )) as Box<dyn std::io::Write>
    } else {
        Box::new(file) as Box<dyn std::io::Write>
    }));

    let mut dir = tar::Header::new_gnu();
    dir.set_size(0);
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_mode(0o755);
    dir.set_uid(0);
    dir.set_gid(0);
    builder
        .append_data(&mut dir, "etc", std::io::empty())
        .unwrap();

    let mut file = tar::Header::new_gnu();
    file.set_size(2);
    file.set_entry_type(tar::EntryType::Regular);
    file.set_mode(0o644);
    file.set_uid(104);
    file.set_gid(104);
    builder
        .append_data(&mut file, "etc/marker", b"hi" as &[u8])
        .unwrap();

    builder.finish().unwrap();
}

/// A builder over a plain or gzipped file, the fixture pattern.
fn tar_builder(tarball: &Path) -> tar::Builder<Box<dyn Write>> {
    let file = std::fs::File::create(tarball).unwrap();
    let name = tarball.file_name().and_then(|n| n.to_str()).unwrap_or("");
    tar::Builder::new(Box::new(if name.ends_with(".tar.gz") {
        Box::new(flate2::write::GzEncoder::new(
            file,
            flate2::Compression::default(),
        )) as Box<dyn Write>
    } else {
        Box::new(file) as Box<dyn Write>
    }))
}

fn header(kind: tar::EntryType, mode: u32, uid: u32, data: &[u8]) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_entry_type(kind);
    header.set_mode(mode);
    header.set_uid(u64::from(uid));
    header.set_gid(u64::from(uid));
    header.set_mtime(1_600_000_000);
    header
}

fn add(
    builder: &mut tar::Builder<Box<dyn Write>>,
    mut header: tar::Header,
    path: &str,
    data: &[u8],
) {
    builder.append_data(&mut header, path, data).unwrap();
}

fn build(tarball: &Path, image: &Path) {
    build_rootfs_image(tarball, image, &crate::progress::NoProgress).unwrap();
}

/// The inode a guest path resolves to, read through the crate that
/// wrote it (the debugfs oracle lives in its own test).
fn ino_at(image: &Path, guest: &str, follow_final: bool) -> (u32, Inode) {
    let fs = mount_read_only(image).unwrap();
    let comps = path_components(guest.as_bytes()).unwrap();
    let ino = resolve_path(&fs, &comps, follow_final).unwrap().unwrap();
    (ino, fs.stat_ino(ino).unwrap())
}

fn ino_of(image: &Path, guest: &str) -> (u32, Inode) {
    ino_at(image, guest, true)
}

fn stat_of(image: &Path, guest: &str) -> Inode {
    ino_of(image, guest).1
}

/// Run debugfs's single-command mode and drop the banner. The
/// path comes from find_tool, because Homebrew's e2fsprogs is
/// keg-only and its sbin never reaches PATH.
fn debugfs(image: &Path, command: &str) -> String {
    let tool = crate::utils::find_tool("debugfs").expect("debugfs is installed");
    let out = std::process::Command::new(tool)
        .arg("-R")
        .arg(command)
        .arg(image)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.starts_with("debugfs"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One line of a debugfs stat, e.g. the User: line.
fn stat_line(image: &Path, path: &str, needle: &str) -> String {
    debugfs(image, &format!("stat {path}"))
        .lines()
        .find(|l| l.contains(needle))
        .map(str::to_string)
        .unwrap_or_default()
}

#[test]
fn a_file_without_the_magic_is_not_an_image() {
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("img");
    // Freshly truncated: allocated but never populated.
    std::fs::write(&path, vec![0u8; 4096]).unwrap();
    assert!(!looks_like_ext4(&path));
    // Too short to hold a superblock at all.
    std::fs::write(&path, vec![0u8; 512]).unwrap();
    assert!(!looks_like_ext4(&path));
    // The magic, in place and little-endian.
    let mut bytes = vec![0u8; 4096];
    bytes[1024] = 0x00;
    bytes[1025] = 0x08;
    bytes[1080] = 0x53;
    bytes[1081] = 0xEF;
    std::fs::write(&path, bytes).unwrap();
    assert!(looks_like_ext4(&path));
    // Absent files are not images either.
    assert!(!looks_like_ext4(&work.path().join("absent")));
}

#[test]
fn the_image_carries_the_tarball_ownership() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar.gz");
    fixture(&tarball);
    let image = work.path().join("rootfs.img");
    build(&tarball, &image);

    // A finished build publishes an ext4 image and leaves no
    // staging file behind.
    assert!(looks_like_ext4(&image), "the built image lacks the magic");
    assert!(!work.path().join("rootfs.part").exists());

    // The tarball's owners and mode reach the inode unchanged: no
    // host chown sits in between, and none is needed.
    let marker = stat_of(&image, "/etc/marker");
    assert_eq!(marker.uid, 104);
    assert_eq!(marker.gid, 104);
    assert_eq!(marker.mode, 0o100644);
    // The fixture leaves the header's mtime at zero; the builder
    // copies it rather than stamping a build time.
    assert_eq!(marker.mtime, 0);
}

#[test]
fn provisioning_writes_files_and_modes() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    fixture(&tarball);
    let image = work.path().join("rootfs.img");
    build(&tarball, &image);

    let script = work.path().join("ecrou-init");
    std::fs::write(&script, "#!/bin/sh\necho one\n").unwrap();
    let secret = work.path().join("secret");
    std::fs::write(&secret, "shh").unwrap();

    // The unlink of an absent path is noise: resolv.conf does not
    // exist in this fixture, /.ecrou-exit does not either.
    provision(
        &image,
        &["/.ecrou-exit", "/etc/resolv.conf"],
        &[(&script, "/ecrou-init", 0o755), (&secret, "/secret", 0o600)],
    )
    .unwrap();

    // The trailing newline is dropped, as the debugfs cat dropped
    // it: the exit-code reader was written against that shape.
    assert_eq!(
        read_file(&image, "/ecrou-init").unwrap(),
        "#!/bin/sh\necho one"
    );
    assert!(stat_exists(&image, "/ecrou-init").unwrap());
    assert!(!stat_exists(&image, "/etc/marker-does-not-exist").unwrap());

    // sif set the whole mode, regular-file type bit included.
    assert_eq!(stat_of(&image, "/ecrou-init").mode, 0o100755);
    assert_eq!(stat_of(&image, "/secret").mode, 0o100600);
    assert_eq!(read_file(&image, "/secret").unwrap(), "shh");
}

#[test]
fn unlinks_run_without_files() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    fixture(&tarball);
    let image = work.path().join("rootfs.img");
    build(&tarball, &image);
    assert!(stat_exists(&image, "/etc/marker").unwrap());

    // No files staged: the unlink set still runs. This is the
    // control-file path, a stale /.ecrou-exit must die even when
    // a run provisions nothing else.
    provision(&image, &["/etc/marker"], &[]).unwrap();
    assert!(!stat_exists(&image, "/etc/marker").unwrap());
}

#[test]
fn a_plain_tarball_builds_the_same_way() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    fixture(&tarball);
    let image = work.path().join("rootfs.img");
    build(&tarball, &image);
    assert_eq!(read_file(&image, "/etc/marker").unwrap(), "hi");
}

#[test]
fn a_missing_file_reads_back_empty() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    fixture(&tarball);
    let image = work.path().join("rootfs.img");
    build(&tarball, &image);
    assert_eq!(read_file(&image, "/.ecrou-exit").unwrap(), "");
}

#[test]
fn the_shell_probe_finds_what_the_image_ships() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    fixture(&tarball);
    let image = work.path().join("rootfs.img");
    build(&tarball, &image);
    // The fixture ships no shell: the fallback, not a probe hit.
    assert_eq!(detect_shell(&image).unwrap(), "/bin/sh");
}

#[test]
fn the_shell_probe_resolves_a_symlink() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    let mut builder = tar_builder(&tarball);
    add(
        &mut builder,
        header(tar::EntryType::Directory, 0o755, 0, b""),
        "bin",
        b"",
    );
    add(
        &mut builder,
        header(tar::EntryType::Regular, 0o755, 0, b"busybox"),
        "bin/busybox",
        b"busybox",
    );
    let mut link = header(tar::EntryType::Symlink, 0o777, 0, b"");
    link.set_link_name("busybox").unwrap();
    add(&mut builder, link, "bin/sh", b"");
    let mut dangling = header(tar::EntryType::Symlink, 0o777, 0, b"");
    dangling.set_link_name("missing").unwrap();
    add(&mut builder, dangling, "bin/dangling", b"");
    builder.finish().unwrap();

    let image = work.path().join("rootfs.img");
    build(&tarball, &image);
    // /bin/sh is a symlink; the probe follows it and reports the
    // path the guest will exec.
    assert_eq!(detect_shell(&image).unwrap(), "/bin/sh");
    assert!(stat_exists(&image, "/bin/sh").unwrap());
    // A dangling symlink is not an existing file once followed.
    assert!(!stat_exists(&image, "/bin/dangling").unwrap());
}

#[test]
fn a_small_tree_keeps_links_and_devices() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    let mut builder = tar_builder(&tarball);
    add(
        &mut builder,
        header(tar::EntryType::Directory, 0o755, 0, b""),
        "etc",
        b"",
    );
    add(
        &mut builder,
        header(tar::EntryType::Directory, 0o755, 0, b""),
        "dev",
        b"",
    );
    add(
        &mut builder,
        header(tar::EntryType::Directory, 0o755, 0, b""),
        "run",
        b"",
    );
    // The hard link comes before the file it names: the builder
    // resolves it in a second pass.
    let mut link = header(tar::EntryType::Link, 0o4755, 104, b"");
    link.set_link_name("etc/pinned").unwrap();
    add(&mut builder, link, "etc/hard", b"");
    let mut pinned = header(tar::EntryType::Regular, 0o4755, 104, b"cap");
    pinned.set_gid(105);
    add(&mut builder, pinned, "etc/pinned", b"cap");
    let mut symlink = header(tar::EntryType::Symlink, 0o777, 0, b"");
    symlink.set_link_name("pinned").unwrap();
    add(&mut builder, symlink, "etc/link", b"");
    let mut device = header(tar::EntryType::Char, 0o666, 0, b"");
    device.set_device_major(1).unwrap();
    device.set_device_minor(3).unwrap();
    add(&mut builder, device, "dev/null", b"");
    add(
        &mut builder,
        header(tar::EntryType::Fifo, 0o600, 0, b""),
        "run/fifo",
        b"",
    );
    builder.finish().unwrap();

    let image = work.path().join("rootfs.img");
    build(&tarball, &image);

    let (pinned_ino, pinned) = ino_of(&image, "/etc/pinned");
    assert_eq!(pinned.mode, 0o104755);
    assert_eq!(pinned.uid, 104);
    assert_eq!(pinned.gid, 105);
    assert_eq!(pinned.mtime, 1_600_000_000);
    assert_eq!(read_file(&image, "/etc/pinned").unwrap(), "cap");

    // Hard link identity: one inode, two names.
    let (hard_ino, hard) = ino_of(&image, "/etc/hard");
    assert_eq!(hard_ino, pinned_ino);
    assert_eq!(hard.links_count, 2);

    // The symlink keeps its target, and the chmod-less mode the
    // kernel gives every symlink.
    let (link_ino, link) = ino_at(&image, "/etc/link", false);
    assert_eq!(link.mode, 0o120777);
    let fs = mount_read_only(&image).unwrap();
    assert_eq!(fs.read_link_ino(link_ino).unwrap(), b"pinned");

    // Devices and fifos carry their type bits and device number.
    let (_, device) = ino_of(&image, "/dev/null");
    assert_eq!(device.mode, 0o020666);
    let old_dev = u32::from_le_bytes(device.block[..4].try_into().unwrap());
    assert_eq!(old_dev, (1 << 8) | 3);
    let (_, fifo) = ino_of(&image, "/run/fifo");
    assert_eq!(fifo.mode, 0o010600);
}

#[test]
fn a_later_duplicate_replaces_the_earlier_entry() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    let mut builder = tar_builder(&tarball);
    add(
        &mut builder,
        header(tar::EntryType::Directory, 0o755, 0, b""),
        "etc",
        b"",
    );
    add(
        &mut builder,
        header(tar::EntryType::Regular, 0o644, 0, b"one"),
        "etc/a",
        b"one",
    );
    add(
        &mut builder,
        header(tar::EntryType::Regular, 0o644, 0, b"two"),
        "etc/a",
        b"two",
    );
    // A layer that replaces a symlink with a regular file.
    let mut link = header(tar::EntryType::Symlink, 0o777, 0, b"");
    link.set_link_name("a").unwrap();
    add(&mut builder, link, "etc/b", b"");
    add(
        &mut builder,
        header(tar::EntryType::Regular, 0o600, 0, b"bee"),
        "etc/b",
        b"bee",
    );
    builder.finish().unwrap();

    let image = work.path().join("rootfs.img");
    build(&tarball, &image);
    assert_eq!(read_file(&image, "/etc/a").unwrap(), "two");
    assert_eq!(read_file(&image, "/etc/b").unwrap(), "bee");
    assert_eq!(stat_of(&image, "/etc/b").mode, 0o100600);
}

#[test]
fn an_acl_record_is_refused() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    let mut builder = tar_builder(&tarball);
    add(
        &mut builder,
        header(tar::EntryType::Directory, 0o755, 0, b""),
        "etc",
        b"",
    );
    builder
        .append_pax_extensions([(
            "SCHILY.acl.access",
            b"user::rwx,group::r-x,other::r-x".as_slice(),
        )])
        .unwrap();
    add(
        &mut builder,
        header(tar::EntryType::Regular, 0o640, 0, b"x"),
        "etc/acl",
        b"x",
    );
    builder.finish().unwrap();

    let image = work.path().join("rootfs.img");
    let err = build_rootfs_image(&tarball, &image, &crate::progress::NoProgress).unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("etc/acl"), "{text}");
    assert!(text.contains("ACL"), "{text}");
    assert!(!image.exists(), "a refused build must not publish");
}

#[test]
fn a_sparse_entry_is_refused() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    let mut builder = tar_builder(&tarball);
    let mut sparse = header(tar::EntryType::GNUSparse, 0o644, 0, b"data");
    // A well-formed old-GNU sparse header: the reader validates
    // the chunk map before the builder sees the entry, so the map
    // has to describe the four bytes that follow.
    let gnu = sparse.as_gnu_mut().unwrap();
    gnu.set_real_size(4);
    gnu.sparse[0].set_offset(0);
    gnu.sparse[0].set_length(4);
    add(&mut builder, sparse, "sparse", b"data");
    builder.finish().unwrap();

    let image = work.path().join("rootfs.img");
    let err = build_rootfs_image(&tarball, &image, &crate::progress::NoProgress).unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("sparse"), "{text}");
    assert!(text.contains("GNU sparse"), "{text}");
}

#[test]
fn an_xattr_value_with_a_newline_is_a_named_error() {
    // tar 0.4 splits PAX records on newlines, so such a value is
    // unreadable; the build must say so instead of writing a
    // truncated attribute.
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    let mut builder = tar_builder(&tarball);
    builder
        .append_pax_extensions([("SCHILY.xattr.user.line", b"a\nb".as_slice())])
        .unwrap();
    add(
        &mut builder,
        header(tar::EntryType::Regular, 0o644, 0, b"x"),
        "line",
        b"x",
    );
    builder.finish().unwrap();

    let image = work.path().join("rootfs.img");
    let err = build_rootfs_image(&tarball, &image, &crate::progress::NoProgress).unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("PAX"), "{text}");
}

#[test]
fn a_symlink_resolves_through_a_parent_step() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    let mut builder = tar_builder(&tarball);
    for dir in ["a", "a/b"] {
        add(
            &mut builder,
            header(tar::EntryType::Directory, 0o755, 0, b""),
            dir,
            b"",
        );
    }
    add(
        &mut builder,
        header(tar::EntryType::Regular, 0o644, 0, b"up"),
        "a/target",
        b"up",
    );
    let mut link = header(tar::EntryType::Symlink, 0o777, 0, b"");
    link.set_link_name("../target").unwrap();
    add(&mut builder, link, "a/b/link", b"");
    builder.finish().unwrap();

    let image = work.path().join("rootfs.img");
    build(&tarball, &image);
    assert_eq!(read_file(&image, "/a/b/link").unwrap(), "up");
    assert!(stat_exists(&image, "/a/b/link").unwrap());
}

#[test]
fn pax_uid_and_gid_override_the_header() {
    // tar-rs applies path, linkpath and size from PAX itself; the
    // numeric overrides are the builder's to read.
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    let mut builder = tar_builder(&tarball);
    builder
        .append_pax_extensions([("uid", b"1234".as_slice()), ("gid", b"5678".as_slice())])
        .unwrap();
    add(
        &mut builder,
        header(tar::EntryType::Regular, 0o644, 0, b"x"),
        "owned",
        b"x",
    );
    builder.finish().unwrap();

    let image = work.path().join("rootfs.img");
    build(&tarball, &image);
    let owned = stat_of(&image, "/owned");
    assert_eq!(owned.uid, 1234);
    assert_eq!(owned.gid, 5678);
}

#[test]
fn the_scratch_copy_stays_sparse() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    fixture(&tarball);
    let entry = work.path().join("entry.img");
    build(&tarball, &entry);
    // The headroom truncation is sparse: real blocks stay small.
    let real = entry.metadata().unwrap().blocks() * 512;
    let apparent = entry.metadata().unwrap().len();
    assert!(real < apparent / 2, "real {real}, apparent {apparent}");

    let scratch = work.path().join("scratch.img");
    copy_image(&entry, &scratch).unwrap();
    let copied = scratch.metadata().unwrap();
    assert_eq!(copied.len(), apparent);
    assert!(copied.blocks() * 512 < apparent / 2);
}

#[test]
fn long_names_arrive_whole() {
    // GNU long-name headers and a PAX path record both reach the
    // filesystem under their full name.
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    let mut builder = tar_builder(&tarball);
    let long_dir = "d".repeat(120);
    add(
        &mut builder,
        header(tar::EntryType::Directory, 0o755, 0, b""),
        &long_dir,
        b"",
    );
    let gnu_path = format!("{long_dir}/gnu.txt");
    add(
        &mut builder,
        header(tar::EntryType::Regular, 0o644, 0, b"gnu"),
        &gnu_path,
        b"gnu",
    );
    add(
        &mut builder,
        header(tar::EntryType::Directory, 0o755, 0, b""),
        "pax",
        b"",
    );
    let pax_path = format!("pax/{}", "p".repeat(120));
    builder
        .append_pax_extensions([("path", pax_path.as_bytes())])
        .unwrap();
    add(
        &mut builder,
        header(tar::EntryType::Regular, 0o644, 0, b"pax"),
        "short",
        b"pax",
    );
    builder.finish().unwrap();

    let image = work.path().join("rootfs.img");
    build(&tarball, &image);
    assert_eq!(read_file(&image, &format!("/{gnu_path}")).unwrap(), "gnu");
    assert_eq!(read_file(&image, &format!("/{pax_path}")).unwrap(), "pax");
    // The header's own name never became a file.
    assert!(!stat_exists(&image, "/short").unwrap());
}

#[test]
fn pax_mtime_keeps_its_nanoseconds() {
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    let mut builder = tar_builder(&tarball);
    builder
        .append_pax_extensions([("mtime", b"1600000000.250000000".as_slice())])
        .unwrap();
    add(
        &mut builder,
        header(tar::EntryType::Regular, 0o644, 0, b"x"),
        "stamped",
        b"x",
    );
    builder.finish().unwrap();

    let image = work.path().join("rootfs.img");
    build(&tarball, &image);
    let stamped = stat_of(&image, "/stamped");
    assert_eq!(stamped.mtime, 1_600_000_000);
    assert_eq!(stamped.mtime_nsec, 250_000_000);
}

#[test]
fn the_build_passes_the_e2fsprogs_oracle() {
    // The differential check against the tools the builder
    // replaced: e2fsck judges the volume, debugfs reads it back.
    if !have_e2fsprogs() {
        eprintln!("SKIP: no e2fsprogs for the oracle");
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let tarball = work.path().join("rootfs.tar");
    let mut builder = tar_builder(&tarball);
    builder
        .append_pax_extensions([("SCHILY.xattr.user.dir", b"yes".as_slice())])
        .unwrap();
    add(
        &mut builder,
        header(tar::EntryType::Directory, 0o755, 0, b""),
        "etc",
        b"",
    );
    add(
        &mut builder,
        header(tar::EntryType::Directory, 0o755, 0, b""),
        "dev",
        b"",
    );
    // PAX carries the nanosecond mtime and a binary
    // security.capability value.
    let capability: &[u8] = &[
        0x01, 0x00, 0x00, 0x02, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    builder
        .append_pax_extensions([
            ("mtime", b"1600000000.500000000".as_slice()),
            ("SCHILY.xattr.security.capability", capability),
        ])
        .unwrap();
    add(
        &mut builder,
        header(tar::EntryType::Regular, 0o4755, 104, b"pinned"),
        "etc/pinned",
        b"pinned",
    );
    let mut symlink = header(tar::EntryType::Symlink, 0o777, 0, b"");
    symlink.set_link_name("pinned").unwrap();
    add(&mut builder, symlink, "etc/link", b"");
    let mut hard = header(tar::EntryType::Link, 0o4755, 104, b"");
    hard.set_link_name("etc/pinned").unwrap();
    add(&mut builder, hard, "etc/hard", b"");
    let mut device = header(tar::EntryType::Char, 0o666, 0, b"");
    device.set_device_major(1).unwrap();
    device.set_device_minor(3).unwrap();
    add(&mut builder, device, "dev/null", b"");
    builder.finish().unwrap();

    let image = work.path().join("rootfs.img");
    build(&tarball, &image);

    let e2fsck = crate::utils::find_tool("e2fsck").expect("e2fsck is installed");
    let fsck = std::process::Command::new(e2fsck)
        .args(["-fn"])
        .arg(&image)
        .output()
        .expect("e2fsck runs");
    assert!(
        fsck.status.success(),
        "e2fsck -fn rejected the image:\n{}{}",
        String::from_utf8_lossy(&fsck.stdout),
        String::from_utf8_lossy(&fsck.stderr)
    );

    let user = stat_line(&image, "/etc/pinned", "User:");
    assert!(user.contains("104"), "{user}");
    let group = stat_line(&image, "/etc/pinned", "Group:");
    assert!(group.contains("104"), "{group}");
    let mode = stat_line(&image, "/etc/pinned", "Mode:");
    assert!(mode.contains("04755"), "{mode}");
    let mtime = stat_line(&image, "/etc/pinned", "mtime:");
    // debugfs prints the stored extra word, nanoseconds shifted
    // left two bits; 0.5 s is 0x77359400.
    assert!(mtime.contains("5f5e1000:77359400"), "{mtime}");

    // The xattrs, including the binary value; a directory's
    // records land on the directory inode.
    let xattrs = debugfs(&image, "ea_list /etc/pinned");
    assert!(xattrs.contains("security.capability"), "{xattrs}");
    assert!(xattrs.contains("01 00 00 02 00 20"), "{xattrs}");
    let dir_xattrs = debugfs(&image, "ea_list /etc");
    assert!(dir_xattrs.contains("user.dir"), "{dir_xattrs}");

    // Symlink target and hard-link identity.
    let link = debugfs(&image, "stat /etc/link");
    assert!(link.contains("Fast link dest: \"pinned\""), "{link}");
    let a = stat_line(&image, "/etc/pinned", "Inode:");
    let b = stat_line(&image, "/etc/hard", "Inode:");
    assert_eq!(a, b, "hard link and target are different inodes");

    // The device number, as the kernel reads it.
    let device = debugfs(&image, "stat /dev/null");
    assert!(
        device.contains("Device major/minor number: 01:03"),
        "{device}"
    );
}
