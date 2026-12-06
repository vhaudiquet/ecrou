//! Formatting the volume and driving the build
//!
//! Part of the ext4 image pipeline; see [`crate::image`] for the whole.

use std::path::Path;
use std::sync::Arc;

use anyhow::bail;
use anyhow::Context;
use fs_ext4::block_io::BlockDevice;
use fs_ext4::block_io::FileDevice;
use fs_ext4::features::FsFlavor;
use fs_ext4::mkfs::format_filesystem_with_flavor;
use fs_ext4::mkfs::DEFAULT_BLOCK_SIZE;
use fs_ext4::Filesystem;
use fs_ext4::Superblock;

use super::populate::populate;

/// The filesystem block size: 4 KiB, the formatter's default and the
/// host page size.
const BLOCK_SIZE: u32 = DEFAULT_BLOCK_SIZE;

/// Bytes in one block group at [`BLOCK_SIZE`]: the block bitmap's bits.
/// The formatter lays the volume out in whole groups and refuses a
/// trailing group too small to hold its own inode table, so volumes
/// are sized in multiples of this.
const GROUP_BYTES: u64 = 8 * BLOCK_SIZE as u64 * BLOCK_SIZE as u64;

/// Build the entry image into a sibling file and publish it with one
/// rename.
pub(super) fn build_from_tar(tarball: &Path, image: &Path) -> anyhow::Result<()> {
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
