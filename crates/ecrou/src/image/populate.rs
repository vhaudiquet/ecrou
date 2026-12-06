//! Tar entries into ext4 inodes
//!
//! Part of the ext4 image pipeline; see [`crate::image`] for the whole.

use std::io::Read;
use std::path::Path;

use anyhow::anyhow;
use anyhow::bail;
use anyhow::Context;
use fs_ext4::inode::S_IFBLK;
use fs_ext4::inode::S_IFCHR;
use fs_ext4::inode::S_IFIFO;
use fs_ext4::inode::S_IFSOCK;
use fs_ext4::Error as Ext4Error;
use fs_ext4::Filesystem;

use super::paths::ensure_absent;
use super::paths::ensure_dir;
use super::paths::path_components;
use super::paths::path_text;
use super::paths::resolve_path;
use super::paths::split_entry;
use super::ROOT_INO;
use super::WRITE_CHUNK;

/// One tar entry's metadata, as the filesystem needs it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Meta {
    mode: u16,
    uid: u32,
    gid: u32,
    mtime: Times,
}

/// A timestamp with the nanosecond precision the tar's PAX records may
/// carry. The header field alone has seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Times {
    secs: i64,
    nsec: u32,
}

/// A hard link whose target had not been created when the entry was
/// read: tar permits the link before the file it names.
struct PendingLink {
    target: Vec<Vec<u8>>,
    parent: u32,
    name: Vec<u8>,
    entry: String,
}

/// The PAX records this builder consumes.
#[derive(Default)]
pub(super) struct Pax {
    uid: Option<u32>,
    gid: Option<u32>,
    mtime: Option<Times>,
    xattrs: Vec<(String, Vec<u8>)>,
}

/// Write every entry of `tarball` into `fs`.
///
/// Directory timestamps are applied in a second pass: creating a child
/// updates its parent's mtime, so a directory named before its
/// contents cannot keep the archive's time until the tree is complete.
pub(super) fn populate(fs: &Filesystem, tarball: &Path) -> anyhow::Result<()> {
    let mut archive = crate::extract::tar_decoder(tarball)?;
    let mut dir_times: Vec<(Vec<Vec<u8>>, Times)> = Vec::new();
    let mut links: Vec<PendingLink> = Vec::new();

    for entry in archive.entries().context("reading the archive")? {
        let mut entry = entry.context("reading an archive entry")?;
        let path = entry.path_bytes().into_owned();
        let display = String::from_utf8_lossy(&path).into_owned();
        let kind = entry.header().entry_type();

        // extension headers are consumed by the reader; a stray one
        // carries no filesystem object.
        if kind.is_gnu_longname()
            || kind.is_gnu_longlink()
            || kind.is_pax_local_extensions()
            || kind.is_pax_global_extensions()
        {
            continue;
        }
        if kind.is_gnu_sparse() {
            bail!(
                "{display}: GNU sparse files are not supported; the image would carry \
                 the wrong contents"
            );
        }

        let pax = read_pax(&mut entry, &display)?;
        let meta = metadata(&mut entry, &pax, &display)?;
        let comps = path_components(&path)
            .with_context(|| format!("{display}: path cannot be represented"))?;

        if kind.is_dir() {
            apply_dir(fs, &comps, &meta, &pax.xattrs, &mut dir_times, &display)?;
        } else if kind.is_file() || kind.is_contiguous() {
            apply_file(fs, &mut entry, &comps, &meta, &pax.xattrs, &display)?;
        } else if kind.is_symlink() {
            apply_symlink(fs, &mut entry, &comps, &meta, &pax.xattrs, &display)?;
        } else if kind.is_hard_link() {
            queue_hard_link(fs, &mut entry, &comps, &mut links, &display)?;
        } else if kind.is_character_special() {
            apply_mknod(
                fs,
                &mut entry,
                &comps,
                &meta,
                S_IFCHR,
                &pax.xattrs,
                &display,
            )?;
        } else if kind.is_block_special() {
            apply_mknod(
                fs,
                &mut entry,
                &comps,
                &meta,
                S_IFBLK,
                &pax.xattrs,
                &display,
            )?;
        } else if kind.is_fifo() {
            apply_mknod(
                fs,
                &mut entry,
                &comps,
                &meta,
                S_IFIFO,
                &pax.xattrs,
                &display,
            )?;
        } else if kind.as_byte() == b's' {
            apply_mknod(
                fs,
                &mut entry,
                &comps,
                &meta,
                S_IFSOCK,
                &pax.xattrs,
                &display,
            )?;
        } else {
            bail!(
                "{display}: unsupported tar entry type {:?}; refusing rather than \
                 skipping an object",
                kind.as_byte() as char
            );
        }
    }

    resolve_hard_links(fs, links)?;
    for (comps, times) in dir_times {
        let Some(ino) = resolve_path(fs, &comps, true)? else {
            continue;
        };
        if fs.stat_ino(ino)?.is_dir() {
            apply_times(fs, ino, times)?;
        }
    }
    Ok(())
}

/// Read the PAX records of `entry` and refuse the ones that cannot be
/// represented faithfully.
fn read_pax<R: Read>(entry: &mut tar::Entry<'_, R>, display: &str) -> anyhow::Result<Pax> {
    let mut pax = Pax::default();
    let Some(records) = entry
        .pax_extensions()
        .with_context(|| format!("{display}: reading the PAX header"))?
    else {
        return Ok(pax);
    };
    for record in records {
        let record = record.with_context(|| {
            format!(
                "{display}: cannot parse the PAX header; tar splits records on newlines, \
                 so an extended-attribute value containing one is unreadable"
            )
        })?;
        let key = record
            .key()
            .map_err(|_| anyhow!("{display}: PAX record key is not UTF-8"))?;
        let value = record.value_bytes();
        if key.starts_with("SCHILY.acl.") || key.starts_with("LIBARCHIVE.acl.") {
            bail!(
                "{display}: {key} carries a POSIX ACL, which this builder cannot \
                 represent; refusing rather than dropping it"
            );
        }
        if key.starts_with("GNU.sparse.") {
            bail!("{display}: GNU sparse metadata ({key}) is not supported");
        }
        if let Some(name) = key.strip_prefix("SCHILY.xattr.") {
            pax.xattrs.push((name.to_string(), value.to_vec()));
        } else if key == "uid" {
            pax.uid = Some(
                std::str::from_utf8(value)
                    .ok()
                    .and_then(|text| text.parse().ok())
                    .with_context(|| format!("{display}: malformed PAX uid"))?,
            );
        } else if key == "gid" {
            pax.gid = Some(
                std::str::from_utf8(value)
                    .ok()
                    .and_then(|text| text.parse().ok())
                    .with_context(|| format!("{display}: malformed PAX gid"))?,
            );
        } else if key == "mtime" {
            pax.mtime = Some(
                parse_pax_time(value).with_context(|| format!("{display}: malformed PAX mtime"))?,
            );
        }
    }
    Ok(pax)
}

/// Parse a PAX time: decimal seconds with an optional fractional part,
/// the POSIX form (`1461500000.500000000`).
fn parse_pax_time(value: &[u8]) -> anyhow::Result<Times> {
    let text = std::str::from_utf8(value).context("not UTF-8")?;
    let (secs, frac) = match text.split_once('.') {
        Some((secs, frac)) => (secs, frac),
        None => (text, ""),
    };
    let mut secs: i64 = secs.trim().parse().context("not a signed decimal")?;
    let mut nsec_text = frac.to_string();
    nsec_text.truncate(9);
    while nsec_text.len() < 9 {
        nsec_text.push('0');
    }
    let mut nsec: u32 = nsec_text.parse().context("bad fractional part")?;
    // "-1.5" is 1500 ms before the epoch, not -1s plus half a second.
    if secs < 0 && nsec != 0 {
        secs -= 1;
        nsec = 1_000_000_000 - nsec;
    }
    Ok(Times { secs, nsec })
}

/// The metadata of an entry: the header fields, with the PAX overrides
/// the tar crate does not apply itself.
pub(super) fn metadata<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    pax: &Pax,
    display: &str,
) -> anyhow::Result<Meta> {
    let header = entry.header();
    let mode = (header.mode().with_context(|| format!("{display}: mode"))? & 0o7777) as u16;
    // tar applies path, linkpath and size itself; uid, gid and mtime
    // arrive only through the PAX records.
    let uid = match pax.uid {
        Some(uid) => uid,
        None => u32::try_from(header.uid().with_context(|| format!("{display}: uid"))?)
            .map_err(|_| anyhow!("{display}: uid does not fit in 32 bits"))?,
    };
    let gid = match pax.gid {
        Some(gid) => gid,
        None => u32::try_from(header.gid().with_context(|| format!("{display}: gid"))?)
            .map_err(|_| anyhow!("{display}: gid does not fit in 32 bits"))?,
    };
    let mtime = match pax.mtime {
        Some(times) => times,
        None => Times {
            secs: header
                .mtime()
                .with_context(|| format!("{display}: mtime"))? as i64,
            nsec: 0,
        },
    };
    Ok(Meta {
        mode,
        uid,
        gid,
        mtime,
    })
}

/// Create or reuse the directory `comps` and apply its metadata.
fn apply_dir(
    fs: &Filesystem,
    comps: &[Vec<u8>],
    meta: &Meta,
    xattrs: &[(String, Vec<u8>)],
    dir_times: &mut Vec<(Vec<Vec<u8>>, Times)>,
    display: &str,
) -> anyhow::Result<()> {
    let ino = if comps.is_empty() {
        ROOT_INO
    } else {
        let (base, parents) = comps.split_last().unwrap();
        let parent = ensure_dir(fs, parents)?;
        match fs.lookup_at(parent, base) {
            Ok(ino) => {
                if fs.stat_ino(ino)?.is_dir() {
                    ino
                } else {
                    // A later layer replaced something with a directory.
                    ensure_absent(fs, parent, base, display)?;
                    fs.apply_mkdir_at(parent, base, meta.mode)
                        .with_context(|| format!("{display}: creating the directory"))?
                }
            }
            Err(Ext4Error::NotFound) => fs
                .apply_mkdir_at(parent, base, meta.mode)
                .with_context(|| format!("{display}: creating the directory"))?,
            Err(e) => return Err(e).with_context(|| format!("{display}: looking up the path")),
        }
    };
    fs.apply_chown_ino(ino, meta.uid, meta.gid)
        .with_context(|| format!("{display}: setting ownership"))?;
    fs.apply_chmod_ino(ino, meta.mode)
        .with_context(|| format!("{display}: setting the mode"))?;
    apply_xattrs(fs, comps, xattrs, display)?;
    dir_times.push((comps.to_vec(), meta.mtime));
    Ok(())
}

/// Create a regular file with the entry's contents and metadata.
fn apply_file<R: Read>(
    fs: &Filesystem,
    entry: &mut tar::Entry<'_, R>,
    comps: &[Vec<u8>],
    meta: &Meta,
    xattrs: &[(String, Vec<u8>)],
    display: &str,
) -> anyhow::Result<()> {
    let (parent, base) = split_entry(fs, comps, display)?;
    ensure_absent(fs, parent, base, display)?;
    let ino = fs
        .apply_create_at(parent, base, meta.mode)
        .with_context(|| format!("{display}: creating the file"))?;
    write_contents(fs, ino, entry).with_context(|| format!("{display}: writing the contents"))?;
    finish_inode(fs, ino, meta, xattrs, comps, display)
}

/// Create a symbolic link and apply its metadata.
///
/// The mode is not applied: Linux gives every symlink 0777, and an
/// ext4 chmod on a symlink inode is not a POSIX operation.
fn apply_symlink<R: Read>(
    fs: &Filesystem,
    entry: &mut tar::Entry<'_, R>,
    comps: &[Vec<u8>],
    meta: &Meta,
    xattrs: &[(String, Vec<u8>)],
    display: &str,
) -> anyhow::Result<()> {
    let target = entry
        .link_name_bytes()
        .ok_or_else(|| anyhow!("{display}: symlink without a target"))?;
    let (parent, base) = split_entry(fs, comps, display)?;
    ensure_absent(fs, parent, base, display)?;
    let ino = fs
        .apply_symlink_at(parent, base, &target)
        .with_context(|| format!("{display}: creating the symlink"))?;
    fs.apply_chown_ino(ino, meta.uid, meta.gid)
        .with_context(|| format!("{display}: setting ownership"))?;
    apply_times(fs, ino, meta.mtime).with_context(|| format!("{display}: setting the mtime"))?;
    apply_xattrs(fs, comps, xattrs, display)
}

/// Record a hard link for the second pass: its target may be named
/// later in the archive.
fn queue_hard_link<R: Read>(
    fs: &Filesystem,
    entry: &mut tar::Entry<'_, R>,
    comps: &[Vec<u8>],
    links: &mut Vec<PendingLink>,
    display: &str,
) -> anyhow::Result<()> {
    let target = entry
        .link_name_bytes()
        .ok_or_else(|| anyhow!("{display}: hard link without a target"))?;
    let target = path_components(&target)
        .with_context(|| format!("{display}: hard link target cannot be represented"))?;
    if target.is_empty() {
        bail!("{display}: hard link target is the archive root");
    }
    let (parent, base) = split_entry(fs, comps, display)?;
    ensure_absent(fs, parent, base, display)?;
    links.push(PendingLink {
        target,
        parent,
        name: base.to_vec(),
        entry: display.to_string(),
    });
    Ok(())
}

/// Create the hard links whose targets exist, repeatedly, until none is
/// left to retry. A link to a target the archive never creates fails
/// the build, named.
fn resolve_hard_links(fs: &Filesystem, mut links: Vec<PendingLink>) -> anyhow::Result<()> {
    while !links.is_empty() {
        let before = links.len();
        let mut still: Vec<PendingLink> = Vec::with_capacity(before);
        for link in links {
            match resolve_path(fs, &link.target, false)
                .with_context(|| format!("{}: resolving the hard link target", link.entry))?
            {
                Some(ino) => fs
                    .apply_link_at(ino, link.parent, &link.name)
                    .with_context(|| format!("{}: creating the hard link", link.entry))?,
                None => still.push(link),
            }
        }
        if still.len() == before {
            let link = &still[0];
            bail!(
                "{}: hard link target /{} does not exist in the archive",
                link.entry,
                String::from_utf8_lossy(&link.target.join(&b'/'))
            );
        }
        links = still;
    }
    Ok(())
}

/// Create a special file and apply its metadata.
fn apply_mknod<R: Read>(
    fs: &Filesystem,
    entry: &mut tar::Entry<'_, R>,
    comps: &[Vec<u8>],
    meta: &Meta,
    kind: u16,
    xattrs: &[(String, Vec<u8>)],
    display: &str,
) -> anyhow::Result<()> {
    let (major, minor) = if kind == S_IFCHR || kind == S_IFBLK {
        let header = entry.header();
        (
            header
                .device_major()
                .with_context(|| format!("{display}: device major"))?
                .unwrap_or(0),
            header
                .device_minor()
                .with_context(|| format!("{display}: device minor"))?
                .unwrap_or(0),
        )
    } else {
        (0, 0)
    };
    let (parent, base) = split_entry(fs, comps, display)?;
    ensure_absent(fs, parent, base, display)?;
    let ino = fs
        .apply_mknod_at(parent, base, kind | meta.mode, major, minor)
        .with_context(|| format!("{display}: creating the special file"))?;
    finish_inode(fs, ino, meta, xattrs, comps, display)
}

/// Apply the metadata every finished inode takes: ownership, mode,
/// mtime, xattrs.
fn finish_inode(
    fs: &Filesystem,
    ino: u32,
    meta: &Meta,
    xattrs: &[(String, Vec<u8>)],
    comps: &[Vec<u8>],
    display: &str,
) -> anyhow::Result<()> {
    fs.apply_chown_ino(ino, meta.uid, meta.gid)
        .with_context(|| format!("{display}: setting ownership"))?;
    fs.apply_chmod_ino(ino, meta.mode)
        .with_context(|| format!("{display}: setting the mode"))?;
    apply_times(fs, ino, meta.mtime).with_context(|| format!("{display}: setting the mtime"))?;
    apply_xattrs(fs, comps, xattrs, display)
}

fn apply_times(fs: &Filesystem, ino: u32, times: Times) -> anyhow::Result<()> {
    // The archive carries one time; the inode has three. mtime is the
    // one a build consumes; atime takes the same value rather than a
    // build-time clock reading.
    fs.apply_utimens_ino(ino, times.secs, times.nsec, times.secs, times.nsec)?;
    Ok(())
}

/// Set the entry's extended attributes. A path the filesystem APIs
/// cannot name as text is refused when it carries xattrs, not silently
/// stripped of them.
fn apply_xattrs(
    fs: &Filesystem,
    comps: &[Vec<u8>],
    xattrs: &[(String, Vec<u8>)],
    display: &str,
) -> anyhow::Result<()> {
    if xattrs.is_empty() {
        return Ok(());
    }
    let path = path_text(comps).ok_or_else(|| {
        anyhow!("{display}: carries extended attributes but its path is not UTF-8")
    })?;
    for (name, value) in xattrs {
        fs.apply_setxattr(&path, name, value)
            .with_context(|| format!("{display}: setting xattr {name}"))?;
    }
    Ok(())
}

/// Copy the entry's data into the file `ino` names.
fn write_contents<R: Read>(
    fs: &Filesystem,
    ino: u32,
    entry: &mut tar::Entry<'_, R>,
) -> anyhow::Result<()> {
    let mut buf = vec![0u8; WRITE_CHUNK];
    let mut offset = 0u64;
    loop {
        let read = entry.read(&mut buf)?;
        if read == 0 {
            break;
        }
        fs.apply_pwrite_ino(ino, offset, &buf[..read])?;
        offset += read as u64;
    }
    Ok(())
}
