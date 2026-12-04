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
use std::sync::Arc;

use anyhow::{anyhow, bail, Context};
use fs_ext4::block_io::{BlockDevice, FileDevice};
use fs_ext4::features::FsFlavor;
use fs_ext4::inode::{S_IFBLK, S_IFCHR, S_IFIFO, S_IFSOCK};
use fs_ext4::mkfs::{format_filesystem_with_flavor, DEFAULT_BLOCK_SIZE};
use fs_ext4::{Error as Ext4Error, Filesystem, Superblock};

use crate::progress::Progress;

/// The filesystem block size: 4 KiB, the formatter's default and the
/// host page size.
const BLOCK_SIZE: u32 = DEFAULT_BLOCK_SIZE;

/// The root directory inode, fixed by the ext2 family.
const ROOT_INO: u32 = 2;

/// The mode a parent directory takes when the archive does not name it.
const DEFAULT_DIR_MODE: u16 = 0o755;

/// How many symlinks one path walk may follow before giving up, as
/// Linux's `MAXSYMLINKS`.
const MAX_SYMLINK_HOPS: usize = 40;

/// Size of the chunks the entry contents are written in: one MiB bounds
/// the memory a single large file costs.
const WRITE_CHUNK: usize = 1024 * 1024;

/// Bytes in one block group at [`BLOCK_SIZE`]: the block bitmap's bits.
/// The formatter lays the volume out in whole groups and refuses a
/// trailing group too small to hold its own inode table, so volumes
/// are sized in multiples of this.
const GROUP_BYTES: u64 = 8 * BLOCK_SIZE as u64 * BLOCK_SIZE as u64;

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
    let result = build_from_tar(source, image);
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

/// Build the entry image into a sibling file and publish it with one
/// rename.
fn build_from_tar(tarball: &Path, image: &Path) -> anyhow::Result<()> {
    // The build lands in a sibling file first and renames over the
    // image only on success. A failed build would otherwise leave a
    // recent-looking file full of zeros at the final name, newer than
    // the tarball it came from and trusted by the freshness check
    // forever after.
    let staging = image.with_extension("part");
    let built = build_ext4(tarball, &staging);
    if built.is_ok() {
        std::fs::rename(&staging, image)
            .with_context(|| format!("publishing {}", image.display()))?;
    } else {
        let _ = std::fs::remove_file(&staging);
    }
    built
}

/// Create `image`, size it from a scan of the archive, format it, and
/// write every entry into it.
fn build_ext4(tarball: &Path, image: &Path) -> anyhow::Result<()> {
    let (bytes, entries) = tar_scan(tarball)?;
    // Headroom for the inode tables, the block rounding and a guest
    // that installs packages. The file is created sparse, so generous
    // headroom costs nothing on disk.
    let fs_bytes = bytes + bytes / 8 + 512 * 1024 * 1024;
    // Whole block groups only: the formatter gives every group its own
    // inode table, and a final group shorter than that table is an
    // error rather than a small tail.
    let fs_bytes = fs_bytes.div_ceil(GROUP_BYTES) * GROUP_BYTES;
    // The formatter's equivalent of mke2fs -N: it fixes the inode
    // count at 8192 per block group, and groups are 128 MiB, so the
    // only lever is the volume size. The archive's entry count plus a
    // quarter is what the old -N formula asked for; grow the volume
    // until its groups hold that many inodes.
    let inodes = entries + entries / 4 + 2048;

    let mut size = fs_bytes;
    let mut dev = format_sized(image, size)?;
    let mut rounds = 0;
    loop {
        let sb = Superblock::read(&dev).with_context(|| format!("reading {}", image.display()))?;
        let needed = inodes.div_ceil(u64::from(sb.inodes_per_group));
        let have = sb.blocks_count.div_ceil(u64::from(sb.blocks_per_group));
        if needed <= have {
            break;
        }
        rounds += 1;
        if rounds > 4 {
            bail!(
                "{}: the formatter will not lay out {inodes} inodes for {entries} entries",
                image.display()
            );
        }
        size += (needed - have) * u64::from(sb.blocks_per_group) * u64::from(sb.block_size());
        dev = format_sized(image, size)?;
    }
    advertise_ext_attr(&dev).with_context(|| format!("updating {}", image.display()))?;
    drop(dev);

    let dev = Arc::new(
        FileDevice::open_path_rw(image).with_context(|| format!("opening {}", image.display()))?,
    );
    let fs = Filesystem::mount(Arc::new(DeferredFlush {
        inner: Arc::clone(&dev),
    }))
    .with_context(|| format!("mounting {}", image.display()))?;
    populate(&fs, tarball)?;
    fs.finish()
        .with_context(|| format!("finishing {}", image.display()))?;
    // One sync for the whole build, after every write landed. The
    // staging file is the only thing that could be lost, and a build
    // that fails publishes nothing.
    dev.flush()
        .with_context(|| format!("syncing {}", image.display()))
}

/// A write-back view of the image during the build.
///
/// The driver flushes the device after every commit, which is right for
/// a live filesystem and wrong for one that does not exist yet: the
/// build writes under a staging name and publishes with a rename, so a
/// crash part way loses the whole file and the order of its blocks does
/// not matter. Passing those flushes through cost one fsync per
/// operation, about a minute for a distro image; the single sync after
/// the last write is all the durability a disposable image needs.
struct DeferredFlush {
    inner: Arc<FileDevice>,
}

impl BlockDevice for DeferredFlush {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_ext4::Result<()> {
        self.inner.read_at(offset, buf)
    }

    fn size_bytes(&self) -> u64 {
        self.inner.size_bytes()
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_ext4::Result<()> {
        self.inner.write_at(offset, buf)
    }

    fn is_writable(&self) -> bool {
        true
    }

    fn flush(&self) -> fs_ext4::Result<()> {
        Ok(())
    }
}

/// Create or grow `image` to `size` and format it as ext4.
fn format_sized(image: &Path, size: u64) -> anyhow::Result<FileDevice> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(image)
        .with_context(|| format!("creating {}", image.display()))?;
    file.set_len(size)
        .with_context(|| format!("sizing {}", image.display()))?;
    drop(file);

    let dev =
        FileDevice::open_path_rw(image).with_context(|| format!("opening {}", image.display()))?;
    format_filesystem_with_flavor(&dev, None, None, size, BLOCK_SIZE, FsFlavor::Ext4)
        .with_context(|| format!("formatting {}", image.display()))?;
    Ok(dev)
}

/// Set `COMPAT_EXT_ATTR` on the fresh volume.
///
/// The formatter sets the bit only when an xattr overflows into an
/// external block. An xattr that fits in the inode body is written
/// either way, but e2fsprogs reads extended attributes only on a
/// volume that advertises the feature, and mke2fs sets it on every
/// volume it makes.
fn advertise_ext_attr(dev: &dyn BlockDevice) -> anyhow::Result<()> {
    const COMPAT_EXT_ATTR: u32 = 0x0008;
    // s_feature_compat at 0x5C of the superblock, the checksum in the
    // last word of its first 1024 bytes.
    const COMPAT_OFF: usize = 0x5C;
    const CSUM_OFF: usize = 0x3FC;

    let mut sb = vec![0u8; 1024];
    dev.read_at(fs_ext4::superblock::SUPERBLOCK_OFFSET, &mut sb)?;
    let compat = u32::from_le_bytes(sb[COMPAT_OFF..COMPAT_OFF + 4].try_into().unwrap());
    if compat & COMPAT_EXT_ATTR != 0 {
        return Ok(());
    }
    sb[COMPAT_OFF..COMPAT_OFF + 4].copy_from_slice(&(compat | COMPAT_EXT_ATTR).to_le_bytes());
    let csum = fs_ext4::checksum::linux_crc32c(!0, &sb[..CSUM_OFF]);
    sb[CSUM_OFF..CSUM_OFF + 4].copy_from_slice(&csum.to_le_bytes());
    dev.write_at(fs_ext4::superblock::SUPERBLOCK_OFFSET, &sb)?;
    dev.flush()?;
    Ok(())
}

/// The uncompressed byte total and entry count of an image tarball.
fn tar_scan(tarball: &Path) -> anyhow::Result<(u64, u64)> {
    let mut archive = crate::extract::tar_decoder(tarball)?;
    let mut bytes = 0u64;
    let mut entries = 0u64;
    for entry in archive.entries().context("reading the archive")? {
        let entry = entry.context("reading an archive entry")?;
        entries += 1;
        // The PAX size wins over the header's when both are present,
        // which is what `entry.size` reports.
        bytes += entry.size();
    }
    Ok((bytes, entries))
}

/// One tar entry's metadata, as the filesystem needs it.
#[derive(Clone, Copy, Debug)]
struct Meta {
    mode: u16,
    uid: u32,
    gid: u32,
    mtime: Times,
}

/// A timestamp with the nanosecond precision the tar's PAX records may
/// carry. The header field alone has seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Times {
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
struct Pax {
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
fn populate(fs: &Filesystem, tarball: &Path) -> anyhow::Result<()> {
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
fn metadata<R: Read>(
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

/// The parent inode and final name of an archive entry, creating any
/// parent the archive did not name at 0755.
fn split_entry<'a>(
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
fn ensure_absent(fs: &Filesystem, dir: u32, name: &[u8], display: &str) -> anyhow::Result<()> {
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
fn ensure_dir(fs: &Filesystem, comps: &[Vec<u8>]) -> anyhow::Result<u32> {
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
fn resolve_path(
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
fn path_components(path: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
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
fn path_text(comps: &[Vec<u8>]) -> Option<String> {
    let mut text = String::from("/");
    for (index, part) in comps.iter().enumerate() {
        if index > 0 {
            text.push('/');
        }
        text.push_str(std::str::from_utf8(part).ok()?);
    }
    Some(text)
}

/// Open `image` read-only and mount it.
fn mount_read_only(image: &Path) -> anyhow::Result<Filesystem> {
    let dev =
        FileDevice::open_path(image).with_context(|| format!("opening {}", image.display()))?;
    Filesystem::mount(Arc::new(dev)).with_context(|| format!("mounting {}", image.display()))
}

/// Copy the cache entry image into the scratch directory. The image is
/// sparse: the formatter leaves the unused space unwritten, so the
/// copy must not materialize it. On macOS `std::fs::copy` clones
/// through `fclonefileat` on APFS. On Linux the copy is a reflink where
/// the filesystem supports one (`FICLONE`), and otherwise writes only
/// the data extents, so the scratch file keeps the cache entry's block
/// count rather than its apparent size.
pub(crate) fn copy_image(src: &Path, dst: &Path) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::fs::copy(src, dst)
            .with_context(|| format!("copying {} to {}", src.display(), dst.display()))?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        clone_or_copy_extents(src, dst)
            .with_context(|| format!("copying {} to {}", src.display(), dst.display()))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        std::fs::copy(src, dst)
            .with_context(|| format!("copying {} to {}", src.display(), dst.display()))?;
        Ok(())
    }
}

/// Reflink `src` to `dst`, or write only its data extents. The image
/// is mostly holes, so a dense copy would turn a 19 MiB scratch file
/// into a 640 MiB one on every run.
#[cfg(target_os = "linux")]
fn clone_or_copy_extents(src: &Path, dst: &Path) -> anyhow::Result<()> {
    use std::io::{Seek, SeekFrom, Write};

    let mut input = std::fs::File::open(src)?;
    let mut output = std::fs::File::create(dst)?;
    let size = input.metadata()?.len();
    output.set_len(size)?;

    // An unsupported filesystem, a cross-device target or a filesystem
    // without reflinks all land in the extent walk below, so only
    // success matters here.
    if rustix::fs::ioctl_ficlone(&output, &input).is_ok() {
        return Ok(());
    }

    let mut buf = vec![0u8; 1 << 20];
    let mut pos = 0u64;
    while pos < size {
        let data = match rustix::fs::seek(&input, rustix::fs::SeekFrom::Data(pos)) {
            Ok(offset) => offset,
            // Nothing but holes from here to the end.
            Err(e) if e == rustix::io::Errno::NXIO => break,
            // The filesystem cannot report extents: copy it whole.
            Err(e) if e == rustix::io::Errno::INVAL || e == rustix::io::Errno::NOTSUP => {
                input.seek(SeekFrom::Start(0))?;
                output.seek(SeekFrom::Start(0))?;
                output.set_len(0)?;
                std::io::copy(&mut input, &mut output)?;
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        let hole = rustix::fs::seek(&input, rustix::fs::SeekFrom::Hole(data))?.min(size);
        if hole <= data {
            anyhow::bail!("the image copy found no data past offset {data}");
        }
        // SEEK_HOLE left the cursor at the hole; copy from the start of
        // the extent instead.
        input.seek(SeekFrom::Start(data))?;
        output.seek(SeekFrom::Start(data))?;
        let mut remaining = hole - data;
        while remaining > 0 {
            let want = remaining.min(buf.len() as u64) as usize;
            let n = input.read(&mut buf[..want])?;
            if n == 0 {
                anyhow::bail!("the image copy stopped inside the extent at offset {data}");
            }
            output.write_all(&buf[..n])?;
            remaining -= n as u64;
        }
        pos = hole;
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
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
            0x01, 0x00, 0x00, 0x02, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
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
}
