//! Guest path walking and lookup
//!
//! Part of the ext4 image pipeline; see [`crate::image`] for the whole.

use anyhow::anyhow;
use anyhow::bail;
use anyhow::Context;
use fs_ext4::Error as Ext4Error;
use fs_ext4::Filesystem;

use super::ROOT_INO;

/// The mode a parent directory takes when the archive does not name it.
const DEFAULT_DIR_MODE: u16 = 0o755;

/// How many symlinks one path walk may follow before giving up, as
/// Linux's `MAXSYMLINKS`.
const MAX_SYMLINK_HOPS: usize = 40;

/// The parent inode and final name of an archive entry, creating any
/// parent the archive did not name at 0755.
pub(super) fn split_entry<'a>(
    fs: &Filesystem,
    comps: &'a [Vec<u8>],
    display: &str,
) -> anyhow::Result<(u32, &'a [u8])> {
    let (base, parents) = comps
        .split_last()
        .ok_or_else(|| anyhow!("{display}: the archive root cannot be a file"))?;
    let parent = ensure_dir(fs, parents)?;
    Ok((parent, base))
}

/// Remove whatever occupies `name` in `dir`, so a later tar entry can
/// replace an earlier one. A directory is removed only when empty,
/// which is the same refusal a tar extraction makes.
pub(super) fn ensure_absent(
    fs: &Filesystem,
    dir: u32,
    name: &[u8],
    display: &str,
) -> anyhow::Result<()> {
    match fs.lookup_at(dir, name) {
        Ok(ino) => {
            if fs.stat_ino(ino)?.is_dir() {
                fs.apply_rmdir_at(dir, name)
                    .with_context(|| format!("{display}: replacing the existing directory"))?;
            } else {
                fs.apply_unlink_at(dir, name)
                    .with_context(|| format!("{display}: replacing the existing entry"))?;
            }
        }
        Err(Ext4Error::NotFound) => {}
        Err(e) => return Err(e).with_context(|| format!("{display}: looking up the path")),
    }
    Ok(())
}

/// The inode of the directory `comps` names, created at 0755 where the
/// archive has not named it yet.
pub(super) fn ensure_dir(fs: &Filesystem, comps: &[Vec<u8>]) -> anyhow::Result<u32> {
    // The whole path, symlinks included, may already be there.
    if let Some(ino) = resolve_path(fs, comps, true)? {
        if fs.stat_ino(ino)?.is_dir() {
            return Ok(ino);
        }
    }
    let mut cur = ROOT_INO;
    for (index, name) in comps.iter().enumerate() {
        match fs.lookup_at(cur, name) {
            Ok(ino) => {
                if fs.stat_ino(ino)?.is_symlink() {
                    // A parent that is a symlink (a usr-merged rootfs
                    // has several) resolves through the general walk;
                    // the rest of the path must then exist.
                    return match resolve_path(fs, comps, true)? {
                        Some(ino) if fs.stat_ino(ino)?.is_dir() => Ok(ino),
                        _ => bail!(
                            "{}: parent of the entry resolves through a symlink to a path \
                             that is not a directory",
                            path_text(&comps[..=index]).unwrap_or_default()
                        ),
                    };
                }
                if !fs.stat_ino(ino)?.is_dir() {
                    bail!(
                        "{}: a path component is not a directory",
                        path_text(&comps[..=index]).unwrap_or_default()
                    );
                }
                cur = ino;
            }
            Err(Ext4Error::NotFound) => {
                cur = fs
                    .apply_mkdir_at(cur, name, DEFAULT_DIR_MODE)
                    .with_context(|| {
                        format!(
                            "{}: creating the parent directory",
                            path_text(&comps[..=index]).unwrap_or_default()
                        )
                    })?;
            }
            Err(e) => return Err(e).context("resolving a parent directory"),
        }
    }
    Ok(cur)
}

/// Resolve `comps` under `fs`, following symlinks, and report the inode
/// when every component exists.
///
/// `follow_final` says whether a symlink in the last position is
/// followed. Reads and existence checks follow it, the way the guest
/// sees the path; a hard link's target is the link itself.
pub(super) fn resolve_path(
    fs: &Filesystem,
    comps: &[Vec<u8>],
    follow_final: bool,
) -> anyhow::Result<Option<u32>> {
    use std::collections::VecDeque;

    let mut queue: VecDeque<Vec<u8>> = comps.iter().cloned().collect();
    let mut cur = ROOT_INO;
    let mut stack = vec![ROOT_INO];
    let mut hops = 0usize;

    while let Some(name) = queue.pop_front() {
        let last = queue.is_empty();
        match name.as_slice() {
            b"" | b"." => continue,
            b".." => {
                if stack.len() > 1 {
                    stack.pop();
                    cur = *stack.last().unwrap();
                }
                continue;
            }
            _ => {}
        }
        let ino = match fs.lookup_at(cur, &name) {
            Ok(ino) => ino,
            Err(Ext4Error::NotFound) => return Ok(None),
            Err(e) => return Err(e).context("resolving a path"),
        };
        let inode = fs.stat_ino(ino)?;
        if inode.is_symlink() && (follow_final || !last) {
            hops += 1;
            if hops > MAX_SYMLINK_HOPS {
                bail!(
                    "too many levels of symbolic links resolving /{}",
                    comps
                        .iter()
                        .map(|c| String::from_utf8_lossy(c).into_owned())
                        .collect::<Vec<_>>()
                        .join("/")
                );
            }
            let target = fs.read_link_ino(ino)?;
            if target.first() == Some(&b'/') {
                cur = ROOT_INO;
                stack = vec![ROOT_INO];
            }
            let targets = symlink_target_components(&target);
            for part in targets.into_iter().rev() {
                queue.push_front(part);
            }
            continue;
        }
        cur = ino;
        if last {
            return Ok(Some(ino));
        }
        stack.push(ino);
    }
    Ok(Some(cur))
}

/// Split a tar or guest path into names. A leading slash, `./` and
/// repeated slashes are dropped; `..` is refused, because a path that
/// climbs out of the archive is never part of a rootfs.
pub(super) fn path_components(path: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    for part in path.split(|&b| b == b'/') {
        match part {
            b"" | b"." => continue,
            b".." => bail!("path climbs with '..': {}", String::from_utf8_lossy(path)),
            _ => out.push(part.to_vec()),
        }
    }
    Ok(out)
}

/// Split a symlink target into names. Unlike an archive path, `..` is
/// legitimate here: the walk pops its directory stack for it, clamped
/// at the root. `path_components` refuses it because a tar entry that
/// climbs out of the archive is never part of a rootfs.
fn symlink_target_components(target: &[u8]) -> Vec<Vec<u8>> {
    target
        .split(|&b| b == b'/')
        .filter(|part| !part.is_empty() && *part != b".")
        .map(<[u8]>::to_vec)
        .collect()
}

/// A component path as text, or None when a name is not UTF-8.
pub(super) fn path_text(comps: &[Vec<u8>]) -> Option<String> {
    let mut text = String::from("/");
    for (index, part) in comps.iter().enumerate() {
        if index > 0 {
            text.push('/');
        }
        text.push_str(std::str::from_utf8(part).ok()?);
    }
    Some(text)
}
