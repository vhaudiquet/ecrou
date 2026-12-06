//! Copying an image, reflink when the filesystem allows it
//!
//! Part of the ext4 image pipeline; see [`crate::image`] for the whole.

use std::io::Read;
use std::path::Path;

use anyhow::Context;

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
