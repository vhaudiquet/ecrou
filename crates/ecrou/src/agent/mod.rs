//! The guest end of the control channel: a static Linux helper built
//! from `control_agent.c`.
//!
//! The helper is a separate program, not a Rust module: it runs inside
//! the image, which carries no vsock client and whose shell cannot open
//! an `AF_VSOCK` listener. `build.rs` compiles it for the host
//! architecture and this crate embeds the bytes, so a control run
//! provisions the helper from the library itself and no install step
//! has to carry it.
//!
//! The host side of the same wire format is [`crate::control`]; the two
//! change together. The C file is not a cargo target and nothing here
//! parses it: this module owns only the artifact, its availability, and
//! the write into the run's scratch directory.

use std::io;
use std::path::{Path, PathBuf};

/// The helper executable, embedded by `build.rs`. Empty when this build
/// cannot produce a Linux guest binary (macOS hosts, cross builds);
/// control mode refuses those instead of provisioning an unexecutable
/// file.
pub(crate) const AGENT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ecrou-control"));

/// Whether the embedded guest helper was built for this target.
pub fn agent_available() -> bool {
    !AGENT.is_empty()
}

/// Write the helper into the run's scratch directory, returning its
/// host path for provisioning.
pub(crate) fn stage_agent(dir: &Path) -> io::Result<PathBuf> {
    if !agent_available() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this build carries no guest control helper; control channels need a native Linux build",
        ));
    }
    let path = dir.join("ecrou-control");
    std::fs::write(&path, AGENT)?;
    Ok(path)
}

#[cfg(test)]
mod tests;
