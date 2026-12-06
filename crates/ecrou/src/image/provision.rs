//! Mounting an image read-only: provisioning and reads
//!
//! Part of the ext4 image pipeline; see [`crate::image`] for the whole.

use std::path::Path;
use std::sync::Arc;

use anyhow::anyhow;
use anyhow::Context;
use fs_ext4::block_io::FileDevice;
use fs_ext4::Error as Ext4Error;
use fs_ext4::Filesystem;

use super::paths::path_components;
use super::paths::resolve_path;
use super::WRITE_CHUNK;

/// Open `image` read-only and mount it.
pub(super) fn mount_read_only(image: &Path) -> anyhow::Result<Filesystem> {
    let dev =
        FileDevice::open_path(image).with_context(|| format!("opening {}", image.display()))?;
    Filesystem::mount(Arc::new(dev)).with_context(|| format!("mounting {}", image.display()))
}

/// Write files into an image: guest paths unlinked first (a stale
/// control file, a symlink standing where a regular file must), then
/// host files copied in and their modes pinned. One mount of the image
/// does all of it; no process runs and no host filesystem mounts.
///
/// An unlink of an absent path is noise, not an error: the link set is
/// defensive. Every provisioned file is regular, so its mode carries
/// the regular-file type bit on top of the permission bits.
pub(crate) fn provision(
    image: &Path,
    unlinks: &[&str],
    files: &[(&Path, &str, u32)],
) -> anyhow::Result<()> {
    if files.is_empty() && unlinks.is_empty() {
        return Ok(());
    }
    let dev =
        FileDevice::open_path_rw(image).with_context(|| format!("opening {}", image.display()))?;
    let fs = Filesystem::mount(Arc::new(dev))
        .with_context(|| format!("mounting {}", image.display()))?;

    for guest in unlinks {
        let comps =
            path_components(guest.as_bytes()).with_context(|| format!("unlinking {guest}"))?;
        let Some((base, parents)) = comps.split_last() else {
            continue;
        };
        let dir = match resolve_path(&fs, parents, true) {
            Ok(Some(dir)) => dir,
            // An absent parent holds nothing to unlink.
            Ok(None) => continue,
            Err(e) => return Err(e).with_context(|| format!("unlinking {guest}")),
        };
        match fs.lookup_at(dir, base) {
            Ok(ino) if fs.stat_ino(ino)?.is_dir() => {
                fs.apply_rmdir_at(dir, base)
                    .with_context(|| format!("unlinking {guest}"))?;
            }
            Ok(_) => {
                fs.apply_unlink_at(dir, base)
                    .with_context(|| format!("unlinking {guest}"))?;
            }
            Err(Ext4Error::NotFound) => {}
            Err(e) => return Err(e).with_context(|| format!("unlinking {guest}")),
        }
    }

    for (host, guest, mode) in files {
        let bytes = std::fs::read(host).with_context(|| format!("reading {}", host.display()))?;
        let comps =
            path_components(guest.as_bytes()).with_context(|| format!("provisioning {guest}"))?;
        let (base, parents) = comps
            .split_last()
            .ok_or_else(|| anyhow!("{guest}: the guest root cannot be a file"))?;
        let dir = resolve_path(&fs, parents, true)
            .with_context(|| format!("provisioning {guest}"))?
            .ok_or_else(|| anyhow!("{guest}: the parent directory does not exist"))?;
        match fs.lookup_at(dir, base) {
            Ok(ino) if fs.stat_ino(ino)?.is_dir() => {
                fs.apply_rmdir_at(dir, base)
                    .with_context(|| format!("replacing {guest}"))?;
            }
            Ok(_) => {
                fs.apply_unlink_at(dir, base)
                    .with_context(|| format!("replacing {guest}"))?;
            }
            Err(Ext4Error::NotFound) => {}
            Err(e) => return Err(e).with_context(|| format!("provisioning {guest}")),
        }
        let ino = fs
            .apply_create_at(dir, base, (mode & 0o7777) as u16)
            .with_context(|| format!("creating {guest}"))?;
        let mut offset = 0u64;
        for chunk in bytes.chunks(WRITE_CHUNK) {
            fs.apply_pwrite_ino(ino, offset, chunk)
                .with_context(|| format!("writing {guest}"))?;
            offset += chunk.len() as u64;
        }
        // sif set the whole i_mode, type bits included. Every
        // provisioned file is regular, and chmod completes the mode.
        fs.apply_chmod_ino(ino, (mode & 0o7777) as u16)
            .with_context(|| format!("setting the mode of {guest}"))?;
    }

    fs.finish()
        .with_context(|| format!("flushing {}", image.display()))
}

/// A file's content out of the image. An absent file reads back empty.
///
/// The return value keeps the shape the debugfs cat had: the text split
/// into lines, the trailing newline dropped, CRLF folded, and lines
/// starting with "debugfs" dropped, which is what the one reader (the
/// exit-code control file) was written against.
pub(crate) fn read_file(image: &Path, guest: &str) -> anyhow::Result<String> {
    let fs = mount_read_only(image)?;
    let comps = path_components(guest.as_bytes())?;
    let Some(ino) = resolve_path(&fs, &comps, true)? else {
        return Ok(String::new());
    };
    let inode = fs.stat_ino(ino)?;
    if !inode.is_file() {
        return Ok(String::new());
    }
    let size = usize::try_from(inode.size)
        .map_err(|_| anyhow!("{guest}: the file is larger than the host can address"))?;
    let mut data = vec![0u8; size];
    let mut offset = 0usize;
    while offset < data.len() {
        let read = fs
            .read_ino(ino, offset as u64, &mut data[offset..])
            .with_context(|| format!("reading {guest}"))?;
        if read == 0 {
            break;
        }
        offset += read;
    }
    data.truncate(offset);
    let text = String::from_utf8_lossy(&data);
    Ok(text
        .lines()
        .filter(|l| !l.starts_with("debugfs"))
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Whether a guest path exists in the image, following symlinks: what
/// the guest would find when it opens the path.
pub(crate) fn stat_exists(image: &Path, guest: &str) -> anyhow::Result<bool> {
    let fs = mount_read_only(image)?;
    let comps = path_components(guest.as_bytes())?;
    Ok(resolve_path(&fs, &comps, true)?.is_some())
}

/// Which shell the image ships, probed in the image: bash before sh,
/// /bin before /usr/bin. The final fallback fails in the guest with a
/// clear exec error if the image ships no shell at all.
pub(crate) fn detect_shell(image: &Path) -> anyhow::Result<&'static str> {
    for shell in ["/bin/bash", "/bin/sh", "/usr/bin/bash", "/usr/bin/sh"] {
        if stat_exists(image, shell)? {
            return Ok(shell);
        }
    }
    Ok("/bin/sh")
}
