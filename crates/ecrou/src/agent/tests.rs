//! The helper is a program, not a module: these tests run it for real,
//! over a Unix socket (`--unix PATH`), and speak the wire format that
//! [`crate::control`] encodes. A build with no helper (macOS, cross
//! builds) has nothing to drive and skips.
//!
//! `ECROU_CONTROL_AGENT` points the tests at a different binary; CI
//! uses it for a sanitizer build of the same C file.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::{stage_agent, AGENT};
use crate::control::{ExecRequest, Frame, FrameKind, PtyRequest, HEADER_LEN, MAX_DATA, MAX_FRAME};

/// A helper listening on its own socket, killed on drop.
struct Helper {
    // Owns the directory the socket lives in.
    _dir: tempfile::TempDir,
    socket: PathBuf,
    child: Child,
}

impl Helper {
    /// `None` when this build carries no guest helper.
    fn start() -> Option<Helper> {
        Helper::start_in(tempfile::tempdir().expect("tempdir"))
    }

    /// Start on `dir/control.sock`, which may already hold a stale
    /// socket file.
    fn start_in(dir: tempfile::TempDir) -> Option<Helper> {
        let bin = &staged_helper()?.path;
        let socket = dir.path().join("control.sock");
        let child = Command::new(bin)
            .arg("--unix")
            .arg(&socket)
            .stdin(Stdio::null())
            .spawn()
            .expect("spawning the helper");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !socket.exists() {
            assert!(
                Instant::now() < deadline,
                "the helper never bound {:?}",
                socket
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        Some(Helper {
            _dir: dir,
            socket,
            child,
        })
    }

    /// One connection is one channel. The bind happens first and the
    /// listen second, so an immediate connect can find the socket file
    /// before the listener exists; retry briefly.
    fn connect(&self) -> UnixStream {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match UnixStream::connect(&self.socket) {
                Ok(stream) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .expect("read timeout");
                    stream
                        .set_write_timeout(Some(Duration::from_secs(10)))
                        .expect("write timeout");
                    return stream;
                }
                Err(err) => {
                    assert!(
                        Instant::now() < deadline,
                        "connecting to {:?}: {err}",
                        self.socket
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One copy of the helper for the whole test process. Staging per test
/// would write and exec the same path from several threads at once,
/// and a sibling thread's fork can inherit the write descriptor and
/// turn the exec into ETXTBSY.
struct Staged {
    // Keeps the directory alive for the process.
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn staged_helper() -> Option<&'static Staged> {
    static STAGED: OnceLock<Option<Staged>> = OnceLock::new();
    STAGED
        .get_or_init(|| {
            let dir = tempfile::tempdir().ok()?;
            let path = install_helper(dir.path())?;
            Some(Staged { _dir: dir, path })
        })
        .as_ref()
}

fn install_helper(dir: &Path) -> Option<PathBuf> {
    let source = std::env::var_os("ECROU_CONTROL_AGENT");
    let path = dir.join("ecrou-control");
    match source {
        Some(source) => {
            std::fs::copy(&source, &path)
                .unwrap_or_else(|err| panic!("copying {}: {err}", source.to_string_lossy()));
        }
        None => {
            stage_agent(dir).ok()?;
        }
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .expect("marking the helper executable");
    Some(path)
}

/// What a channel sent back before its EXIT frame.
#[derive(Default)]
struct Outcome {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    pty: Vec<u8>,
    errors: Vec<String>,
    exit: i32,
}

impl Outcome {
    fn stdout(&self) -> String {
        String::from_utf8(self.stdout.clone()).expect("stdout is UTF-8")
    }

    fn stderr(&self) -> String {
        String::from_utf8(self.stderr.clone()).expect("stderr is UTF-8")
    }

    fn text(&self, bytes: &[u8]) -> String {
        String::from_utf8(bytes.to_vec()).expect("terminal output is UTF-8")
    }
}

fn drain(stream: &mut UnixStream, channel: u32) -> Outcome {
    let mut out = Outcome::default();
    loop {
        let frame = Frame::read_from(stream).expect("reading a frame");
        assert_eq!(
            frame.channel, channel,
            "frame tagged with the wrong channel"
        );
        match frame.kind {
            FrameKind::Stdout => out.stdout.extend_from_slice(&frame.payload),
            FrameKind::Stderr => out.stderr.extend_from_slice(&frame.payload),
            FrameKind::PtyData => out.pty.extend_from_slice(&frame.payload),
            FrameKind::Error => out
                .errors
                .push(String::from_utf8_lossy(&frame.payload).into_owned()),
            FrameKind::Exit => {
                out.exit = frame.exit_code().expect("EXIT carries an i32");
                return out;
            }
            other => panic!("unexpected frame {other:?}"),
        }
    }
}

fn request(argv: &[&str]) -> ExecRequest {
    ExecRequest {
        argv: argv.iter().map(|arg| arg.to_string()).collect(),
        ..ExecRequest::default()
    }
}

fn exec(stream: &mut UnixStream, channel: u32, request: &ExecRequest) -> Outcome {
    Frame::exec(channel, request)
        .expect("encoding the request")
        .write_to(stream)
        .expect("sending the request");
    drain(stream, channel)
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
            assert!(!super::agent_available());
            assert!(err.to_string().contains("helper"), "{err}");
        }
    }
}

#[test]
fn exec_returns_stdout_and_the_exit_code() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut stream = helper.connect();
    let out = exec(&mut stream, 1, &request(&["/bin/sh", "-c", "printf hello"]));
    assert_eq!(out.stdout(), "hello");
    assert!(out.stderr.is_empty(), "{:?}", out.stderr());
    assert_eq!(out.exit, 0);
}

#[test]
fn exec_keeps_the_two_streams_apart() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut stream = helper.connect();
    let req = request(&["/bin/sh", "-c", "printf out; printf err >&2; exit 3"]);
    let out = exec(&mut stream, 2, &req);
    assert_eq!(out.stdout(), "out");
    assert_eq!(out.stderr(), "err");
    assert_eq!(out.exit, 3);
}

#[test]
fn exec_preserves_each_argument_whole() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut stream = helper.connect();
    let req = request(&[
        "/bin/sh",
        "-c",
        "printf '%s\\n' \"$@\"",
        "sh",
        "a b",
        "-n",
        "quote's",
    ]);
    let out = exec(&mut stream, 3, &req);
    assert_eq!(out.stdout(), "a b\n-n\nquote's\n");
    assert_eq!(out.exit, 0);
}

#[test]
fn exec_changes_directory_and_environment() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut stream = helper.connect();
    let pwd = ExecRequest {
        cwd: "/".into(),
        ..request(&["/bin/pwd"])
    };
    assert_eq!(exec(&mut stream, 4, &pwd).stdout(), "/\n");

    // One connection carries one operation, so the env probe is a
    // channel of its own.
    let mut stream = helper.connect();

    // The helper hands the child exactly this environment: HOME is not
    // inherited from the test process.
    let env = ExecRequest {
        env: vec!["FOO=bar".into()],
        ..request(&["/bin/sh", "-c", "printf '%s|%s' \"$FOO\" \"${HOME-unset}\""])
    };
    assert_eq!(exec(&mut stream, 5, &env).stdout(), "bar|unset");
}

#[test]
fn exec_reports_a_missing_command_as_127() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut stream = helper.connect();
    let out = exec(&mut stream, 6, &request(&["/no-such-ecrou-command"]));
    assert_eq!(out.exit, 127);
    assert!(out.errors.is_empty(), "{:?}", out.errors);
}

#[test]
fn exec_feeds_stdin_and_an_empty_frame_closes_it() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut stream = helper.connect();
    Frame::exec(7, &request(&["/bin/cat"]))
        .unwrap()
        .write_to(&mut stream)
        .unwrap();
    Frame::stdin(7, b"piped")
        .unwrap()
        .write_to(&mut stream)
        .unwrap();
    Frame::stdin(7, b"").unwrap().write_to(&mut stream).unwrap();
    let out = drain(&mut stream, 7);
    assert_eq!(out.stdout(), "piped");
    assert_eq!(out.exit, 0);
}

#[test]
fn exec_times_out_with_124_and_says_why() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut stream = helper.connect();
    let req = ExecRequest {
        timeout_ms: 200,
        ..request(&["/bin/sh", "-c", "sleep 30"])
    };
    let started = Instant::now();
    let out = exec(&mut stream, 8, &req);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the request outlived its timeout"
    );
    assert_eq!(out.exit, 124);
    assert!(
        out.errors
            .iter()
            .any(|e| e.contains("timed out after 200 ms")),
        "{:?}",
        out.errors
    );
}

#[test]
fn a_malformed_exec_frame_is_an_error_and_the_machine_survives_it() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut stream = helper.connect();
    Frame::new(FrameKind::Exec, 9, b"garbage".to_vec())
        .write_to(&mut stream)
        .unwrap();
    let out = drain(&mut stream, 9);
    assert_eq!(out.exit, 126);
    assert!(
        out.errors
            .iter()
            .any(|e| e.contains("malformed EXEC frame")),
        "{:?}",
        out.errors
    );

    // The listener outlived the rejected channel.
    let mut next = helper.connect();
    assert_eq!(exec(&mut next, 10, &request(&["/bin/true"])).exit, 0);
}

#[test]
fn a_channel_whose_first_frame_is_not_an_operation_is_refused() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut stream = helper.connect();
    Frame::new(FrameKind::Stdin, 11, b"early".to_vec())
        .write_to(&mut stream)
        .unwrap();
    let out = drain(&mut stream, 11);
    assert_eq!(out.exit, 126);
    assert!(
        out.errors.iter().any(|e| e.contains("expected an EXEC")),
        "{:?}",
        out.errors
    );
}

/// Write a header that promises more than follows, then close: the
/// helper must drop the channel rather than answer or hang.
fn a_truncated_frame_closes_the_channel(header_len: u32) {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut stream = helper.connect();
    let mut raw = Vec::new();
    raw.extend_from_slice(&header_len.to_be_bytes());
    raw.push(FrameKind::Exec as u8);
    raw.extend_from_slice(&12u32.to_be_bytes());
    raw.extend_from_slice(b"short");
    stream.write_all(&raw).unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let mut buf = [0u8; 1];
    // Bytes the helper never consumed make the close a reset; either
    // way no frame comes back.
    match stream.read(&mut buf) {
        Ok(0) => {}
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("a truncated channel answered {other:?}"),
    }
}

#[test]
fn a_truncated_payload_closes_the_channel() {
    a_truncated_frame_closes_the_channel(64);
}

#[test]
fn an_oversized_length_closes_the_channel() {
    a_truncated_frame_closes_the_channel(MAX_FRAME as u32 + 1);
}

#[test]
fn a_pty_channel_runs_on_a_terminal() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut stream = helper.connect();
    let req = PtyRequest {
        argv: ["/bin/sh", "-c", "test -t 0 && test -t 1 && printf tty"]
            .iter()
            .map(|arg| arg.to_string())
            .collect(),
        ..PtyRequest::default()
    };
    Frame::pty_open(13, &req)
        .unwrap()
        .write_to(&mut stream)
        .unwrap();
    let out = drain(&mut stream, 13);
    assert_eq!(out.text(&out.pty), "tty");
    assert_eq!(out.exit, 0);
}

#[test]
fn pty_resize_reaches_the_command() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut stream = helper.connect();
    let req = PtyRequest {
        argv: ["/bin/sh", "-c", "sleep 0.3; stty size"]
            .iter()
            .map(|arg| arg.to_string())
            .collect(),
        cols: 80,
        rows: 24,
        ..PtyRequest::default()
    };
    Frame::pty_open(14, &req)
        .unwrap()
        .write_to(&mut stream)
        .unwrap();
    // The sleep in the command keeps the resize ahead of the read.
    Frame::pty_resize(14, 100, 40)
        .write_to(&mut stream)
        .unwrap();
    let out = drain(&mut stream, 14);
    assert!(
        out.text(&out.pty).contains("40 100"),
        "{:?}",
        out.text(&out.pty)
    );
    assert_eq!(out.exit, 0);
}

#[test]
fn a_port_channel_relays_raw_bytes() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let server = TcpListener::bind("127.0.0.1:0").expect("binding a loopback port");
    let port = server.local_addr().unwrap().port();
    let echo = std::thread::spawn(move || {
        let (mut conn, _) = server.accept().expect("accepting the helper");
        let mut buf = [0u8; 4];
        conn.read_exact(&mut buf).expect("reading the payload");
        conn.write_all(&buf).expect("echoing the payload");
        buf
    });

    let mut stream = helper.connect();
    Frame::port_open(15, port).write_to(&mut stream).unwrap();
    let ok = Frame::read_from(&mut stream).expect("reading the port answer");
    assert_eq!(ok.kind, FrameKind::PortOk);
    assert_eq!(ok.channel, 15);

    // Past PORT_OK the channel carries no frames.
    stream.write_all(b"ping").unwrap();
    let mut back = [0u8; 4];
    stream.read_exact(&mut back).expect("reading the echo");
    assert_eq!(&back, b"ping");
    assert_eq!(&echo.join().unwrap(), b"ping");
}

#[test]
fn channels_run_at_the_same_time() {
    let Some(helper) = Helper::start() else {
        return;
    };
    let mut slow = helper.connect();
    let mut fast = helper.connect();
    Frame::exec(16, &request(&["/bin/sh", "-c", "sleep 0.3; printf slow"]))
        .unwrap()
        .write_to(&mut slow)
        .unwrap();
    Frame::exec(17, &request(&["/bin/sh", "-c", "printf fast"]))
        .unwrap()
        .write_to(&mut fast)
        .unwrap();
    // The fast channel answers while the slow one still sleeps.
    assert_eq!(drain(&mut fast, 17).stdout(), "fast");
    assert_eq!(drain(&mut slow, 16).stdout(), "slow");
}

/// The two halves carry one wire format and nothing else ties them
/// together: this reads the C file's defines and compares them with
/// the host codec, so a renumbered or resized constant fails a test
/// instead of a run.
#[test]
fn the_c_header_agrees_with_the_host_codec() {
    let source = include_str!("control_agent.c");

    let define = |name: &str| -> u32 {
        let line = source
            .lines()
            .find_map(|line| line.strip_prefix(&format!("#define {name} ")))
            .unwrap_or_else(|| panic!("{name} is not defined in control_agent.c"));
        // Enough for the sizes here: integers and products of them.
        line.split('*')
            .map(|part| -> u32 {
                let digits: String = part.chars().filter(char::is_ascii_digit).collect();
                digits
                    .parse()
                    .unwrap_or_else(|_| panic!("{name} is not a number: {part:?}"))
            })
            .product()
    };

    assert_eq!(define("FRAME_HEADER"), HEADER_LEN as u32);
    assert_eq!(define("FRAME_EXEC"), FrameKind::Exec as u32);
    assert_eq!(define("FRAME_STDOUT"), FrameKind::Stdout as u32);
    assert_eq!(define("FRAME_STDERR"), FrameKind::Stderr as u32);
    assert_eq!(define("FRAME_EXIT"), FrameKind::Exit as u32);
    assert_eq!(define("FRAME_ERROR"), FrameKind::Error as u32);
    assert_eq!(define("FRAME_STDIN"), FrameKind::Stdin as u32);
    assert_eq!(define("FRAME_PTY_OPEN"), FrameKind::PtyOpen as u32);
    assert_eq!(define("FRAME_PTY_RESIZE"), FrameKind::PtyResize as u32);
    assert_eq!(define("FRAME_PTY_DATA"), FrameKind::PtyData as u32);
    assert_eq!(define("FRAME_PORT_OPEN"), FrameKind::PortOpen as u32);
    assert_eq!(define("FRAME_PORT_OK"), FrameKind::PortOk as u32);
    assert_eq!(define("MAX_FRAME"), MAX_FRAME as u32);
    assert_eq!(define("MAX_DATA"), MAX_DATA as u32);
    // control.rs documents the cap; the helper defines it.
    assert_eq!(define("MAX_CHANNELS"), 64);
}

#[test]
fn a_stale_socket_at_the_path_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("control.sock");
    {
        // Dropping a listener leaves the socket file behind, which is
        // what a killed run leaves.
        let _listener = UnixListener::bind(&path).unwrap();
    }
    assert!(path.exists(), "the test needs a stale socket file");

    let Some(helper) = Helper::start_in(dir) else {
        return;
    };
    let mut stream = helper.connect();
    assert_eq!(exec(&mut stream, 18, &request(&["/bin/true"])).exit, 0);
}
