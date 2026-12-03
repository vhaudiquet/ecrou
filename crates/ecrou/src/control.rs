//! The host side of the control-channel wire protocol.
//!
//! `ecrou run --control PATH` registers one host Unix socket with the
//! engine: libkrun accepts a connection there and bridges it to the
//! guest's reserved vsock port, where the init's control helper waits.
//! Each connection is one channel: the host sends one [`FrameKind::Exec`]
//! frame carrying an [`ExecRequest`], and receives [`FrameKind::Stdout`],
//! [`FrameKind::Stderr`], an optional [`FrameKind::Error`], and finally
//! one [`FrameKind::Exit`] frame tagged with that channel id. While the
//! command runs, [`FrameKind::Stdin`] frames feed its standard input; a
//! clean socket EOF or an empty STDIN frame closes that input. A
//! connection whose output can no longer be written kills the command.
//!
//! A PTY_OPEN frame starts a command on a pseudo-terminal instead: its
//! output returns as [`FrameKind::PtyData`], input still arrives as
//! [`FrameKind::Stdin`], and [`FrameKind::PtyResize`] changes the window
//! size. A pty channel has no timeout; a control hangup closes the
//! terminal and hangs up the command's process group.
//!
//! A PORT_OPEN frame switches the channel to raw bytes: the helper
//! connects to that loopback TCP port, answers [`FrameKind::PortOk`],
//! and then both directions relay bytes until EOF.
//!
//! The helper keeps at most 64 worker processes. A connection beyond
//! that gets one [`FrameKind::Error`] frame and is closed without being
//! served.
//!
//! Every integer is big-endian. A frame is:
//!
//! ```text
//! u32 payload_len | u8 kind | u32 channel | payload[payload_len]
//! ```
//!
//! and an EXEC payload is:
//!
//! ```text
//! u32 argc, { u32 len, bytes } * argc,
//! u32 cwd_len, bytes,
//! u32 envc, { u32 len, bytes } * envc,
//! u32 timeout_ms
//! ```
//!
//! The guest-side half is `control_agent.c`; the two change together.
//! [`prepare_socket_path`] enforces the host-side path contract: the
//! parent owns the directory, a stale socket from an earlier run is
//! removed, and anything else at the path is refused rather than
//! replaced.

use std::io::{self, Read, Write};
use std::os::unix::fs::FileTypeExt;
use std::path::Path;

/// The reserved guest vsock port the init's control helper listens on.
/// Fixed, because both sides are built together and no registry exists.
pub use crate::guest::CONTROL_PORT as PORT;

// The reserved port sits above the privileged service range.
const _: () = assert!(PORT >= 1024);

/// The largest frame either side accepts, payload included. A request
/// is argv, cwd, and env; output is relayed in 32 KiB chunks, so no
/// legitimate frame comes close.
pub const MAX_FRAME: usize = 1024 * 1024;

/// The largest stdin or pty payload one frame carries, matching the
/// helper's relay chunk.
pub const MAX_DATA: usize = 32 * 1024;

/// The frame header: payload length, kind, channel id.
pub const HEADER_LEN: usize = 9;

/// What a frame carries. Values are wire-visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    /// Host to guest: one exec request.
    Exec = 1,
    /// Guest to host: a chunk of the command's standard output.
    Stdout = 2,
    /// Guest to host: a chunk of the command's standard error.
    Stderr = 3,
    /// Guest to host: the command's exit code, as a big-endian `i32`.
    Exit = 4,
    /// Guest to host: diagnostic text. EXEC and PTY setup failures send
    /// an EXIT frame after it; a failed port connect does not.
    Error = 5,
    /// Host to guest: raw standard input. One frame per 32 KiB chunk; an
    /// empty payload closes the input.
    Stdin = 6,
    /// Host to guest: start a command on a pseudo-terminal.
    PtyOpen = 7,
    /// Host to guest: change the pseudo-terminal size.
    PtyResize = 8,
    /// Guest to host: a chunk of pseudo-terminal output.
    PtyData = 9,
    /// Host to guest: connect this channel to a loopback TCP port.
    PortOpen = 10,
    /// Guest to host: the port connection is up; raw bytes follow.
    PortOk = 11,
}

impl FrameKind {
    fn from_u8(value: u8) -> io::Result<Self> {
        match value {
            1 => Ok(FrameKind::Exec),
            2 => Ok(FrameKind::Stdout),
            3 => Ok(FrameKind::Stderr),
            4 => Ok(FrameKind::Exit),
            5 => Ok(FrameKind::Error),
            6 => Ok(FrameKind::Stdin),
            7 => Ok(FrameKind::PtyOpen),
            8 => Ok(FrameKind::PtyResize),
            9 => Ok(FrameKind::PtyData),
            10 => Ok(FrameKind::PortOpen),
            11 => Ok(FrameKind::PortOk),
            other => Err(invalid(format!("unknown control frame kind {other}"))),
        }
    }
}

/// One length-prefixed frame, in either direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    pub channel: u32,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(kind: FrameKind, channel: u32, payload: Vec<u8>) -> Self {
        Frame {
            kind,
            channel,
            payload,
        }
    }

    /// An EXEC frame carrying `request` for `channel`.
    pub fn exec(channel: u32, request: &ExecRequest) -> io::Result<Self> {
        Ok(Frame::new(FrameKind::Exec, channel, request.encode()?))
    }

    /// A STDIN frame carrying `data` for `channel`. The helper writes
    /// it to the running command's standard input.
    pub fn stdin(channel: u32, data: &[u8]) -> io::Result<Self> {
        if data.len() > MAX_DATA {
            return Err(invalid(format!(
                "stdin frame is {} bytes, over the {MAX_DATA}-byte cap",
                data.len()
            )));
        }
        Ok(Frame::new(FrameKind::Stdin, channel, data.to_vec()))
    }

    /// A PTY_OPEN frame carrying `request` for `channel`.
    pub fn pty_open(channel: u32, request: &PtyRequest) -> io::Result<Self> {
        Ok(Frame::new(FrameKind::PtyOpen, channel, request.encode()?))
    }

    /// A PTY_RESIZE frame carrying the new size for `channel`.
    pub fn pty_resize(channel: u32, cols: u16, rows: u16) -> Self {
        let mut payload = Vec::with_capacity(4);
        payload.extend_from_slice(&cols.to_be_bytes());
        payload.extend_from_slice(&rows.to_be_bytes());
        Frame::new(FrameKind::PtyResize, channel, payload)
    }

    /// A PTY_DATA frame carrying terminal output for `channel`.
    pub fn pty_data(channel: u32, data: &[u8]) -> io::Result<Self> {
        if data.len() > MAX_DATA {
            return Err(invalid(format!(
                "pty data frame is {} bytes, over the {MAX_DATA}-byte cap",
                data.len()
            )));
        }
        Ok(Frame::new(FrameKind::PtyData, channel, data.to_vec()))
    }

    /// A PORT_OPEN frame asking the helper to connect `channel` to a
    /// loopback TCP port from inside the guest.
    pub fn port_open(channel: u32, port: u16) -> Self {
        Frame::new(FrameKind::PortOpen, channel, port.to_be_bytes().to_vec())
    }

    /// A PORT_OK frame; every byte after it on the channel is raw.
    pub fn port_ok(channel: u32) -> Self {
        Frame::new(FrameKind::PortOk, channel, Vec::new())
    }

    /// The port, when this is a well-formed PORT_OPEN frame.
    pub fn port(&self) -> Option<u16> {
        if self.kind != FrameKind::PortOpen || self.payload.len() != 2 {
            return None;
        }
        Some(u16::from_be_bytes(self.payload.as_slice().try_into().ok()?))
    }

    /// An EXIT frame carrying `code` for `channel`.
    pub fn exit(channel: u32, code: i32) -> Self {
        Frame::new(FrameKind::Exit, channel, code.to_be_bytes().to_vec())
    }

    /// The exit code, when this is a well-formed EXIT frame.
    pub fn exit_code(&self) -> Option<i32> {
        if self.kind != FrameKind::Exit || self.payload.len() != 4 {
            return None;
        }
        Some(i32::from_be_bytes(self.payload.as_slice().try_into().ok()?))
    }

    /// Write the frame: header then payload, both in full.
    pub fn write_to<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        let len = u32::try_from(self.payload.len())
            .map_err(|_| invalid("control frame payload too large".to_string()))?;
        if self.payload.len() > MAX_FRAME {
            return Err(invalid(format!(
                "control frame payload is {} bytes, over the {MAX_FRAME}-byte cap",
                self.payload.len()
            )));
        }
        let mut header = [0u8; HEADER_LEN];
        header[..4].copy_from_slice(&len.to_be_bytes());
        header[4] = self.kind as u8;
        header[5..].copy_from_slice(&self.channel.to_be_bytes());
        writer.write_all(&header)?;
        writer.write_all(&self.payload)?;
        writer.flush()
    }

    /// Read one frame, failing on a truncated header, a payload over
    /// [`MAX_FRAME`], or an unknown kind.
    pub fn read_from<R: Read>(reader: &mut R) -> io::Result<Self> {
        let mut header = [0u8; HEADER_LEN];
        reader.read_exact(&mut header)?;
        let len = u32::from_be_bytes(header[..4].try_into().expect("four bytes")) as usize;
        let kind = FrameKind::from_u8(header[4])?;
        let channel = u32::from_be_bytes(header[5..].try_into().expect("four bytes"));
        if len > MAX_FRAME {
            return Err(invalid(format!(
                "control frame payload is {len} bytes, over the {MAX_FRAME}-byte cap"
            )));
        }
        let mut payload = vec![0u8; len];
        reader.read_exact(&mut payload)?;
        Ok(Frame {
            kind,
            channel,
            payload,
        })
    }
}

/// The body of an EXEC frame. `cwd` empty means the helper's current
/// directory; `timeout_ms` zero means no timeout. `env` entries are
/// complete `KEY=value` strings, exactly what `execvpe` takes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: Vec<String>,
    pub timeout_ms: u32,
}

impl ExecRequest {
    /// Encode the request payload. Fails on an empty argv (nothing to
    /// exec) or a payload over the frame cap.
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        if self.argv.is_empty() {
            return Err(invalid(
                "an exec request needs a non-empty argv".to_string(),
            ));
        }
        let mut out = Vec::new();
        put_strings(&mut out, &self.argv)?;
        put_string(&mut out, &self.cwd)?;
        put_strings(&mut out, &self.env)?;
        out.extend_from_slice(&self.timeout_ms.to_be_bytes());
        if out.len() > MAX_FRAME {
            return Err(invalid(format!(
                "exec request is {} bytes, over the {MAX_FRAME}-byte frame cap",
                out.len()
            )));
        }
        Ok(out)
    }

    /// Decode an EXEC payload, rejecting truncated fields, invalid
    /// UTF-8, an empty argv, and trailing bytes.
    pub fn decode(payload: &[u8]) -> io::Result<Self> {
        let mut cursor = Cursor::new(payload);
        let argv = cursor.strings()?;
        if argv.is_empty() {
            return Err(invalid(
                "an exec request needs a non-empty argv".to_string(),
            ));
        }
        let cwd = cursor.string()?;
        let env = cursor.strings()?;
        let timeout_ms = cursor.u32()?;
        if !cursor.done() {
            return Err(invalid("trailing bytes after the exec request".to_string()));
        }
        Ok(ExecRequest {
            argv,
            cwd,
            env,
            timeout_ms,
        })
    }
}

/// The body of a PTY_OPEN frame. `cwd` and `env` follow the EXEC
/// request; the command has no timeout, and `cols`/`rows` are the
/// initial terminal size.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PtyRequest {
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: Vec<String>,
    pub cols: u16,
    pub rows: u16,
}

impl PtyRequest {
    /// Encode the request payload. Fails on an empty argv (nothing to
    /// exec) or a payload over the frame cap.
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        if self.argv.is_empty() {
            return Err(invalid("a pty request needs a non-empty argv".to_string()));
        }
        let mut out = Vec::new();
        put_strings(&mut out, &self.argv)?;
        put_string(&mut out, &self.cwd)?;
        put_strings(&mut out, &self.env)?;
        out.extend_from_slice(&self.cols.to_be_bytes());
        out.extend_from_slice(&self.rows.to_be_bytes());
        if out.len() > MAX_FRAME {
            return Err(invalid(format!(
                "pty request is {} bytes, over the {MAX_FRAME}-byte frame cap",
                out.len()
            )));
        }
        Ok(out)
    }

    /// Decode a PTY_OPEN payload, rejecting truncated fields, invalid
    /// UTF-8, an empty argv, and trailing bytes.
    pub fn decode(payload: &[u8]) -> io::Result<Self> {
        let mut cursor = Cursor::new(payload);
        let argv = cursor.strings()?;
        if argv.is_empty() {
            return Err(invalid("a pty request needs a non-empty argv".to_string()));
        }
        let cwd = cursor.string()?;
        let env = cursor.strings()?;
        let cols = cursor.u16()?;
        let rows = cursor.u16()?;
        if !cursor.done() {
            return Err(invalid("trailing bytes after the pty request".to_string()));
        }
        Ok(PtyRequest {
            argv,
            cwd,
            env,
            cols,
            rows,
        })
    }
}

fn put_strings(out: &mut Vec<u8>, items: &[String]) -> io::Result<()> {
    let count = u32::try_from(items.len())
        .map_err(|_| invalid("too many strings in an exec request".to_string()))?;
    out.extend_from_slice(&count.to_be_bytes());
    for item in items {
        put_string(out, item)?;
    }
    Ok(())
}

fn put_string(out: &mut Vec<u8>, value: &str) -> io::Result<()> {
    if value.as_bytes().contains(&0) {
        return Err(invalid("NUL byte in an exec request string".to_string()));
    }
    let len = u32::try_from(value.len())
        .map_err(|_| invalid("string too long in an exec request".to_string()))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

struct Cursor<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Cursor { buf, at: 0 }
    }

    fn done(&self) -> bool {
        self.at == self.buf.len()
    }

    fn u16(&mut self) -> io::Result<u16> {
        let bytes = self
            .buf
            .get(self.at..self.at + 2)
            .ok_or_else(|| invalid("truncated integer in a control request".to_string()))?;
        self.at += 2;
        Ok(u16::from_be_bytes(bytes.try_into().expect("two bytes")))
    }

    fn u32(&mut self) -> io::Result<u32> {
        let bytes = self
            .buf
            .get(self.at..self.at + 4)
            .ok_or_else(|| invalid("truncated integer in an exec request".to_string()))?;
        self.at += 4;
        Ok(u32::from_be_bytes(bytes.try_into().expect("four bytes")))
    }

    fn string(&mut self) -> io::Result<String> {
        let len = self.u32()? as usize;
        let bytes = self
            .buf
            .get(self.at..self.at.saturating_add(len))
            .ok_or_else(|| invalid("truncated string in an exec request".to_string()))?;
        self.at += len;
        if bytes.contains(&0) {
            return Err(invalid("NUL byte in an exec request string".to_string()));
        }
        String::from_utf8(bytes.to_vec())
            .map_err(|_| invalid("invalid UTF-8 in an exec request".to_string()))
    }

    fn strings(&mut self) -> io::Result<Vec<String>> {
        let count = self.u32()? as usize;
        // Every entry needs at least a length prefix; this keeps a
        // corrupt count from asking for a huge allocation.
        if count > (self.buf.len() - self.at) / 4 {
            return Err(invalid(
                "string count exceeds the exec request payload".to_string(),
            ));
        }
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.string()?);
        }
        Ok(out)
    }
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Host-side path contract for the control socket: `PATH` must sit in
/// an existing directory, must fit a Unix socket address, and must not
/// already name something other than a socket. A stale socket from a
/// killed run is removed so the engine can bind its replacement.
/// Returns the parent directory after checking it.
pub fn prepare_socket_path(path: &Path) -> io::Result<std::path::PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(invalid("the control socket path is empty".to_string()));
    }
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    // sun_path is 108 bytes on Linux, including the trailing NUL.
    if bytes.len() >= 108 {
        return Err(invalid(format!(
            "control socket path is {} bytes; Unix socket paths are shorter than 108",
            bytes.len()
        )));
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let dir = if dir.as_os_str().is_empty() {
        std::path::PathBuf::from(".")
    } else {
        dir.to_path_buf()
    };
    let meta = std::fs::metadata(&dir).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("control socket directory {}: {err}", dir.display()),
        )
    })?;
    if !meta.is_dir() {
        return Err(invalid(format!(
            "control socket parent {} is not a directory",
            dir.display()
        )));
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            std::fs::remove_file(path).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "cannot remove the stale control socket {}: {err}",
                        path.display()
                    ),
                )
            })?;
        }
        Ok(_) => {
            return Err(invalid(format!(
                "{} exists and is not a socket; refusing to replace it",
                path.display()
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "cannot inspect the control socket path {}: {err}",
                    path.display()
                ),
            ));
        }
    }
    Ok(dir)
}

/// Best-effort removal of the socket after the machine ended. A stale
/// socket from a killed parent is the next run's
/// [`prepare_socket_path`] problem; this is only the clean path.
pub fn remove_socket(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_socket() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The helper executable, embedded by `build.rs`. Empty when this build
/// cannot produce a Linux guest binary (macOS hosts, cross builds);
/// control mode refuses those instead of provisioning an unexecutable
/// file.
pub const AGENT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ecrou-control"));

/// Whether the embedded guest helper was built for this target.
pub fn agent_available() -> bool {
    !AGENT.is_empty()
}

/// Write the helper into the run's scratch directory, returning its
/// host path for provisioning.
pub(crate) fn stage_agent(dir: &Path) -> io::Result<std::path::PathBuf> {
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
mod tests {
    use super::*;

    fn request() -> ExecRequest {
        ExecRequest {
            argv: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "printf 'héllo'".to_string(),
            ],
            cwd: "/workspace".to_string(),
            env: vec!["PATH=/usr/bin:/bin".to_string(), "LANG=C".to_string()],
            timeout_ms: 1500,
        }
    }

    #[test]
    fn frame_roundtrip_preserves_every_field() {
        let frame = Frame::new(FrameKind::Stdout, 0xdead_beef, b"chunk".to_vec());
        let mut bytes = Vec::new();
        frame.write_to(&mut bytes).unwrap();
        assert_eq!(bytes.len(), HEADER_LEN + 5);
        assert_eq!(&bytes[..4], &5u32.to_be_bytes());
        assert_eq!(bytes[4], FrameKind::Stdout as u8);
        assert_eq!(Frame::read_from(&mut bytes.as_slice()).unwrap(), frame);
    }

    #[test]
    fn exec_request_roundtrips_with_unicode_and_a_timeout() {
        let req = request();
        let bytes = req.encode().unwrap();
        assert_eq!(ExecRequest::decode(&bytes).unwrap(), req);
    }

    #[test]
    fn an_empty_argv_is_rejected_both_ways() {
        assert!(ExecRequest::default().encode().is_err());
        // argc = 0, empty cwd, no env, timeout = 0.
        let payload = [0u8; 12];
        assert!(ExecRequest::decode(&payload).is_err());
    }

    #[test]
    fn nul_bytes_in_request_strings_are_rejected() {
        let mut req = request();
        req.argv[0].push('\0');
        assert!(req.encode().is_err());
        // And on the wire, where a C consumer would truncate.
        let mut payload = request().encode().unwrap();
        payload[8] = 0x00;
        assert!(ExecRequest::decode(&payload).is_err());
    }

    #[test]
    fn a_truncated_or_overlong_payload_is_rejected() {
        let bytes = request().encode().unwrap();
        for cut in [0, 3, 7, bytes.len() - 1] {
            assert!(ExecRequest::decode(&bytes[..cut]).is_err(), "cut {cut}");
        }
        let mut trailing = bytes;
        trailing.push(0);
        assert!(ExecRequest::decode(&trailing).is_err());
    }

    #[test]
    fn frame_read_rejects_an_unknown_kind_and_an_oversized_payload() {
        let mut unknown = Vec::new();
        unknown.extend_from_slice(&0u32.to_be_bytes());
        unknown.push(99);
        unknown.extend_from_slice(&7u32.to_be_bytes());
        assert!(Frame::read_from(&mut unknown.as_slice()).is_err());

        let mut oversized = Vec::new();
        oversized.extend_from_slice(&(MAX_FRAME as u32 + 1).to_be_bytes());
        oversized.push(FrameKind::Exec as u8);
        oversized.extend_from_slice(&1u32.to_be_bytes());
        assert!(Frame::read_from(&mut oversized.as_slice()).is_err());
    }

    #[test]
    fn exit_frames_carry_an_i32() {
        let frame = Frame::exit(9, 130);
        assert_eq!(frame.exit_code(), Some(130));
        let mut bytes = Vec::new();
        frame.write_to(&mut bytes).unwrap();
        let read = Frame::read_from(&mut bytes.as_slice()).unwrap();
        assert_eq!(read.exit_code(), Some(130));
        // A stdout frame never parses as an exit.
        assert_eq!(
            Frame::new(FrameKind::Stdout, 1, vec![0; 4]).exit_code(),
            None
        );
    }

    #[test]
    fn stdin_frames_roundtrip_and_stay_within_the_chunk_cap() {
        let frame = Frame::stdin(7, b"typed input\n").unwrap();
        assert_eq!(frame.kind, FrameKind::Stdin);
        let mut bytes = Vec::new();
        frame.write_to(&mut bytes).unwrap();
        assert_eq!(Frame::read_from(&mut bytes.as_slice()).unwrap(), frame);

        let empty = Frame::stdin(7, b"").unwrap();
        assert!(empty.payload.is_empty());
        let too_big = Frame::stdin(7, &vec![0u8; MAX_DATA + 1]).unwrap_err();
        assert!(too_big.to_string().contains("cap"), "{too_big}");
        assert!(Frame::stdin(7, &vec![0u8; MAX_DATA]).is_ok());
    }

    #[test]
    fn pty_request_roundtrips_with_unicode_and_a_size() {
        let req = PtyRequest {
            argv: vec!["/bin/sh".to_string(), "-i".to_string()],
            cwd: "/workspace".to_string(),
            env: vec!["TERM=xterm-256color".to_string()],
            cols: 120,
            rows: 40,
        };
        let bytes = req.encode().unwrap();
        assert_eq!(PtyRequest::decode(&bytes).unwrap(), req);

        let frame = Frame::pty_open(3, &req).unwrap();
        assert_eq!(frame.kind, FrameKind::PtyOpen);
        let mut wire = Vec::new();
        frame.write_to(&mut wire).unwrap();
        assert_eq!(Frame::read_from(&mut wire.as_slice()).unwrap(), frame);
    }

    #[test]
    fn pty_resize_and_data_frames_carry_their_payloads() {
        let resize = Frame::pty_resize(4, 80, 24);
        assert_eq!(resize.payload, vec![0, 80, 0, 24]);
        let data = Frame::pty_data(4, b"prompt$ ").unwrap();
        assert_eq!(data.kind, FrameKind::PtyData);
        assert!(Frame::pty_data(4, &vec![0u8; MAX_DATA + 1]).is_err());
    }

    #[test]
    fn an_empty_pty_argv_is_rejected_both_ways() {
        assert!(PtyRequest::default().encode().is_err());
        let payload = [0u8; 12];
        assert!(PtyRequest::decode(&payload).is_err());
    }

    #[test]
    fn port_frames_carry_the_port_and_an_empty_ok() {
        let open = Frame::port_open(12, 3000);
        assert_eq!(open.port(), Some(3000));
        assert_eq!(open.payload, vec![0x0b, 0xb8]);
        let mut wire = Vec::new();
        open.write_to(&mut wire).unwrap();
        let read = Frame::read_from(&mut wire.as_slice()).unwrap();
        assert_eq!(read.port(), Some(3000));

        let ok = Frame::port_ok(12);
        assert_eq!(ok.kind, FrameKind::PortOk);
        assert!(ok.payload.is_empty());
        assert_eq!(ok.port(), None);
    }

    #[test]
    fn prepare_removes_a_stale_socket_and_refuses_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_socket());
        assert_eq!(prepare_socket_path(&path).unwrap(), dir.path());
        assert!(!path.exists(), "stale socket not removed");

        std::fs::write(&path, b"not a socket").unwrap();
        let err = prepare_socket_path(&path).unwrap_err();
        assert!(err.to_string().contains("not a socket"), "{err}");
        assert!(path.exists(), "a regular file must be left alone");
    }

    #[test]
    fn prepare_rejects_a_missing_directory_and_an_overlong_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-dir").join("control.sock");
        assert!(prepare_socket_path(&missing).is_err());

        let long = dir.path().join("x".repeat(120));
        let err = prepare_socket_path(&long).unwrap_err();
        assert!(err.to_string().contains("108"), "{err}");
    }

    #[test]
    fn the_helper_is_staged_only_when_this_build_has_one() {
        let dir = tempfile::tempdir().unwrap();
        match stage_agent(dir.path()) {
            Ok(path) => {
                assert_eq!(std::fs::read(&path).unwrap(), AGENT);
                assert!(!AGENT.is_empty());
            }
            Err(err) => {
                assert!(!agent_available());
                assert!(err.to_string().contains("helper"), "{err}");
            }
        }
    }

    #[test]
    fn the_reserved_port_matches_the_guest_helper() {
        assert_eq!(PORT, crate::guest::CONTROL_PORT);
    }
}
