//! The ext4 rootfs image: a pure-Rust builder writes the archive's
//! entries into a fresh ext4 volume, and per-run provisioning and the
//! exit-code read ride the same in-process driver. e2fsprogs is not a
//! runtime dependency, and nothing mounts.
//!
//! Building from the tarball instead of an extracted tree keeps
//! ownership honest: each entry's recorded uid, gid and mode go
//! straight into the new filesystem, with no host-side chown in
//! between. An unprivileged extract cannot preserve a tar's owners
//! (chown to an arbitrary uid is root's alone); this pipeline never
//! needs one.
//!
//! The formatter writes extents, 64-bit block groups and metadata
//! checksums, and no journal. The image is disposable: a bad one is
//! rebuilt from the tarball, and the guest kernel mounts ext4 without
//! needing a log to replay.
//!
//! Tar coverage: ustar, PAX (path, linkpath, size, uid, gid, mtime to
//! the nanosecond, `SCHILY.xattr.*`) and GNU long names and long
//! links. Refused with the entry's name: PAX ACL records
//! (`SCHILY.acl.*`), GNU sparse files, and PAX headers the tar crate
//! cannot parse (it splits records on newlines, so an xattr value
//! holding one is unreadable).

use std::io::Read;
use std::path::{Path, PathBuf};

use crate::progress::Progress;

mod build;
mod copy;
mod paths;
mod populate;
mod provision;

pub(crate) use copy::copy_image;
pub(crate) use provision::{detect_shell, provision, read_file};

/// The root directory inode, fixed by the ext2 family.
const ROOT_INO: u32 = 2;

/// Size of the chunks the entry contents are written in: one MiB bounds
/// the memory a single large file costs.
const WRITE_CHUNK: usize = 1024 * 1024;

/// Build the rootfs image at `image` from `tarball`.
///
/// An OCI layer bundle merges into one plain tar first, so the whiteout
/// bookkeeping and the verbatim headers happen in one place; a bundle
/// that turns out to carry no manifest builds directly, like any other
/// archive. The decoder accepts gz, xz and zst tarballs.
pub(crate) fn build_rootfs_image(
    tarball: &Path,
    image: &Path,
    progress: &dyn Progress,
) -> anyhow::Result<()> {
    progress.message("Building the rootfs image");
    let name = tarball
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let mut merged: Option<PathBuf> = None;
    if name.starts_with("oci-") {
        let side = image.with_extension("oci.tar");
        if crate::extract::merge_oci_tarball(tarball, &side, progress)? {
            merged = Some(side);
        }
    }
    let source: &Path = merged.as_deref().unwrap_or(tarball);
    let result = build::build_from_tar(source, image);
    if let Some(side) = merged {
        // The merged archive has value only until the builder consumes
        // it; a failure to clean up must not mask the build's own error.
        let _ = std::fs::remove_file(side);
    }
    result
}

/// Whether `image` carries an ext4 superblock: the superblock starts
/// at byte 1024 of the file and s_magic sits 56 bytes into it, so the
/// pair is at byte 1080, little-endian. Anything else is the remains
/// of an interrupted or failed build, and the freshness check
/// rebuilds over it instead of booting zeros.
pub(crate) fn looks_like_ext4(image: &Path) -> bool {
    use std::io::Seek;
    let mut magic = [0u8; 2];
    std::fs::File::open(image)
        .and_then(|mut f| {
            f.seek(std::io::SeekFrom::Start(1080))?;
            f.read_exact(&mut magic)?;
            Ok(magic)
        })
        .map(|m| m == [0x53, 0xEF])
        .unwrap_or(false)
}

#[cfg(test)]
mod tests;
