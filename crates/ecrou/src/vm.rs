//! One-shot machines: prepare a rootfs, boot it on libkrun, run one
//! payload with live stdio, propagate its exit code, throw the machine
//! away.
//!
//! The flow is: hypervisor probe, rootfs prepare (cache-aware download and
//! extraction), guest init written into the scratch rootfs, libkrun
//! context wired to it, `krun_start_enter` blocking on this thread, then
//! the control file read back for the exit code. The VMM runs inside
//! this process, so a kill of the process is a kill of the machine (T4).

use std::path::PathBuf;

use anyhow::{anyhow, Context};

use crate::agent;
use crate::cache::RootfsCache;
use crate::control;
use crate::guest::{self, GuestShare};
use crate::krun::{self, Krun};
use crate::progress::Progress;
use crate::rootfs::{PrepareRequest, PreparedRootfs};
use crate::utils::{self, HOSTNAME_SUFFIX_LEN};
use crate::{Error, Result};

/// A directory crossing into the machine: host path, guest mount point,
/// and whether the guest may write.
#[derive(Debug, Clone, PartialEq)]
pub struct Share {
    pub host: PathBuf,
    pub guest: String,
    pub read_only: bool,
}

/// Everything a one-shot run needs. Defaults select sane behavior: host
/// arch, 1G of memory, the image's default shell, a generated hostname.
/// The host environment is never inherited; compose `env` instead.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub image: String,
    pub arch: String,
    pub memory: String,
    pub workspace: Option<Share>,
    pub shares: Vec<Share>,
    pub command: Vec<String>,
    pub workdir: String,
    pub env: Vec<(String, String)>,
    pub hostname: String,
    /// Keep the machine's stdin open: the host's stdin feeds the guest
    /// console, so a shell reads typed input and a payload reads a
    /// pipe. `tty` implies it.
    pub interactive: bool,
    /// Run the guest console on the host terminal: raw mode, live
    /// cursor, the guest sees a tty. Needs a terminal on the host's
    /// stdin and stdout; without one, run returns an error before any
    /// machine exists.
    pub tty: bool,
    /// How much of the engine's own logging reaches stderr
    pub log_level: LogLevel,
    pub no_cache: bool,
    /// When set, the payload's stdout and stderr are captured into
    /// files in this host directory (`stdout` and `stderr` under it):
    /// the run adds the directory as an internal read-write share,
    /// mounted in the guest at [`crate::guest::CAPTURE_DIR`], and the
    /// init points the payload's streams at it. The console stays on
    /// stdout for diagnostics; the files land host-side as the guest
    /// writes them and are simply there when `run` returns. A boot
    /// failure leaves them absent.
    pub capture: Option<std::path::PathBuf>,
    /// When set, the machine serves a control channel instead of
    /// running one command: the engine creates a Unix socket at this
    /// path (0700) and bridges each host connection to the guest's
    /// reserved vsock port, where the init's helper runs the request
    /// and streams its output back. The path must sit in an existing
    /// directory; a stale socket there is replaced, anything else is
    /// refused. Incompatible with a payload `command`, `tty`, and
    /// `capture`.
    pub control: Option<std::path::PathBuf>,
}

/// How much of the engine's own logging reaches stderr. The engine
/// logs through the `log` facade, so the consumer's sink decides where
/// lines land; this only picks the filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogLevel {
    /// Nothing from the engine; the consumer owns all output.
    Quiet,
    /// Warnings and errors. The default.
    #[default]
    Normal,
    /// Engine info as well: lifecycle lines, boot chatter.
    Verbose,
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions {
            image: String::new(),
            arch: String::new(),
            memory: "1G".to_string(),
            workspace: None,
            shares: Vec::new(),
            command: Vec::new(),
            workdir: "/".to_string(),
            env: Vec::new(),
            hostname: String::new(),
            interactive: false,
            tty: false,
            log_level: LogLevel::Normal,
            no_cache: false,
            capture: None,
            control: None,
        }
    }
}

/// Reject control-mode combinations before any machine exists. The
/// control helper replaces the payload, so a command, a payload tty,
/// the capture files, and a fixed workdir all have no meaning; a build
/// without the embedded Linux helper cannot serve the channel at all.
fn validate_control(options: &RunOptions) -> Result<()> {
    if options.control.is_none() {
        return Ok(());
    }
    if !options.command.is_empty() {
        return Err(Error::Other(anyhow!(
            "a control machine takes no payload command; exec requests arrive on the channel"
        )));
    }
    if options.tty {
        return Err(Error::Other(anyhow!(
            "a control machine has no payload console; drop --tty"
        )));
    }
    if options.capture.is_some() {
        return Err(Error::Other(anyhow!(
            "a control machine returns output on the channel; drop --capture"
        )));
    }
    if options.workdir != "/" {
        return Err(Error::Other(anyhow!(
            "each control request carries its own cwd; drop --workdir"
        )));
    }
    if !agent::agent_available() {
        return Err(Error::Other(anyhow!(
            "this build carries no guest control helper; control channels need a native Linux build"
        )));
    }
    Ok(())
}

/// Run one machine to completion and return the payload's exit code.
///
/// The machine is a forked child of this process, and the child never
/// execs: it configures libkrun in the same process image and enters
/// the VMM there. ecrou's own work (downloads, image builds) is done
/// before the fork; a consumer running other threads alongside `run`
/// should know the fork lands in their thread state, and a thread
/// holding the allocator or dynamic-loader lock at that instant can
/// deadlock the machine child.
pub fn run(options: &RunOptions, progress: &dyn Progress) -> Result<i32> {
    let mut request = PrepareRequest::new(options.image.clone());
    request.arch = options.arch.clone();
    request.no_cache = options.no_cache;
    let cache = RootfsCache::new(RootfsCache::default_dir()?);
    let rootfs = cache
        .prepare(&request, progress)
        .context("preparing the rootfs")?;
    run_prepared(&rootfs, options)
}

/// libkrun's vsock muxer holds a host descriptor for every live
/// channel and can keep a closed one until the muxer drains. The usual
/// soft limit of 1024 runs out once a few rooms are busy, and the
/// machine then stops accepting control channels. Raise it to 64k,
/// capped by the hard limit; a caller that already allows more keeps
/// its value.
fn raise_file_limit() {
    // SAFETY: getrlimit/setrlimit take valid pointers to a local struct.
    unsafe {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return;
        }
        if limit.rlim_max < 10_240 {
            log::warn!(
                "the open-file limit is {}; use at least 10240 for a busy machine",
                limit.rlim_max
            );
        }
        let want = limit.rlim_max.min(65_536);
        if limit.rlim_cur >= want {
            return;
        }
        limit.rlim_cur = want;
        let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
    }
}

/// Boot one machine over an already-prepared rootfs. This is the
/// boot half of [`run`]: prepare lands the tree, this boots it. The
/// machine is a forked child that never execs; see [`run`] for the
/// threading constraint that carries.
pub fn run_prepared(rootfs: &PreparedRootfs, options: &RunOptions) -> Result<i32> {
    raise_file_limit();
    if options.image.is_empty() {
        return Err(Error::Other(anyhow!("no image given")));
    }
    validate_control(options)?;
    // Interactive modes put the console on this process's own stdio;
    // a tty run additionally demands a real terminal, before any
    // machine exists to fail halfway into it.
    let interactive = options.interactive || options.tty;
    if options.tty {
        let istty = |fd| unsafe { libc::isatty(fd) } == 1;
        if !istty(libc::STDIN_FILENO) || !istty(libc::STDOUT_FILENO) {
            return Err(Error::Other(anyhow!(
                "a tty run needs a terminal on stdin and stdout"
            )));
        }
    }

    krun::hypervisor_probe()?;
    let krun = Krun::load()?;

    let ram_mib = parse_memory_mib(&options.memory).map_err(Error::Other)?;
    let vcpus = vcpus();

    let hostname = if options.hostname.is_empty() {
        format!("ecrou-vm-{}", utils::random_suffix(HOSTNAME_SUFFIX_LEN))
    } else {
        options.hostname.clone()
    };

    let capture_share = options
        .capture
        .as_ref()
        .map(|dir| {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creating the capture directory {}", dir.display()))?;
            Ok(Share {
                host: dir.clone(),
                guest: guest::CAPTURE_DIR.to_string(),
                read_only: false,
            })
        })
        .transpose()
        .map_err(Error::Other)?;
    let state = rootfs.dir().to_path_buf();
    let image = rootfs.image();
    let control_path = options.control.as_deref();
    if let Some(path) = control_path {
        control::prepare_socket_path(path).map_err(|err| Error::Other(err.into()))?;
    }
    let mounted = collect_shares(&state, options, capture_share).map_err(Error::Other)?;
    let shares = mounted.iter().map(|m| m.init.clone()).collect::<Vec<_>>();
    // The shell the image ships, probed in the image: with no
    // extracted tree, detection is a lookup in the image, not a file check.
    let shell = crate::image::detect_shell(&image).map_err(Error::Other)?;
    let payload = payload_command(options, shell);
    let env = compose_env(shell, options, &hostname);

    // The guest init is generated for every run: it is the exit-code
    // contract (it writes the control file), the share mounter, and the
    // hostname applier. It lands inside the image, at the fixed path
    // the init blob execs, through the image's ext4 driver.
    let init_path = state.join("ecrou-init");
    let capture = options.capture.as_ref().map(|_| guest::GuestCapture {
        stdout: guest::CAPTURE_STDOUT.to_string(),
        stderr: guest::CAPTURE_STDERR.to_string(),
    });
    // A tty machine keeps the payload on the console; an interactive
    // machine without a terminal has libkrun expose its pipe streams
    // as virtio ports, which the init wires onto the payload.
    let stdio = if interactive && !options.tty {
        guest::GuestStdio::HostPipes
    } else {
        guest::GuestStdio::Console
    };
    let script = if control_path.is_some() {
        guest::control_init_script(&shares, &hostname)
    } else {
        guest::init_script(
            &shares,
            &payload,
            &options.workdir,
            &hostname,
            stdio,
            capture.as_ref(),
        )
    };
    std::fs::write(&init_path, script)
        .with_context(|| format!("writing {}", init_path.display()))?;
    let control_agent = if control_path.is_some() {
        Some(agent::stage_agent(&state).map_err(|err| Error::Other(err.into()))?)
    } else {
        None
    };

    // Per-run surgery on the image copy: the init at its fixed guest
    // path, the host resolver over whatever the image shipped, and a
    // stale control file dropped. The unlink set is defensive: a
    // tarball can ship a /.ecrou-exit, and resolver-bearing images
    // ship /etc/resolv.conf as a symlink, which must go before the
    // regular file lands.
    let mut unlinks = vec![guest::EXIT_FILE];
    let mut provisioned: Vec<(&std::path::Path, &str, u32)> =
        vec![(&init_path, "/ecrou-init", 0o755)];
    if let Some(agent) = &control_agent {
        unlinks.push(guest::CONTROL_BIN);
        provisioned.push((agent, guest::CONTROL_BIN, 0o755));
    }
    let host_resolv = state.join("resolv.conf");
    if let Some(resolv) = crate::cache::host_resolver_content() {
        std::fs::write(&host_resolv, resolv)
            .with_context(|| format!("writing {}", host_resolv.display()))?;
        unlinks.push("/etc/resolv.conf");
        provisioned.push((&host_resolv, "/etc/resolv.conf", 0o644));
    }
    rootfs.provision(&unlinks, &provisioned)?;

    krun.set_log_level(match options.log_level {
        LogLevel::Quiet => 0,   // off
        LogLevel::Normal => 2,  // warn
        LogLevel::Verbose => 3, // info
    })?;
    let ctx = krun.create_ctx()?;
    krun.set_vm_config(ctx, vcpus, ram_mib)?;
    // The rootfs crosses as a virtio-blk disk: the init blob mounts
    // /dev/vda at /newroot, chroots, and execs the payload path from
    // there. No virtiofs root, no set_root; the workspace and any
    // named shares ride virtiofs as before.
    krun.add_disk(ctx, "root", &image, false)?;
    krun.set_root_disk_remount(ctx, "/dev/vda", "ext4")?;
    for m in &mounted {
        krun.add_virtiofs(ctx, &m.init.tag, &m.share.host)?;
    }
    // Explicit vsock with AF_INET hijacked: the implicit heuristics
    // mode proxies fine for plain HTTP but starves TLS.
    krun.add_vsock(ctx, 0b1)?;
    if let Some(path) = control_path {
        krun.add_vsock_port(ctx, guest::CONTROL_PORT, path, true)?;
    }
    // The blob chdirs from KRUN_WORKDIR before exec; the script's cd
    // stays as the fallback path.
    if !options.workdir.is_empty() && options.workdir != "/" {
        krun.set_workdir(ctx, &options.workdir)?;
    }
    krun.set_exec(
        ctx,
        "/ecrou-init",
        &[],
        &env.iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>(),
    )?;

    // Headless, the console goes through a file we stream to real
    // stdout: without a tty, libkrun would route guest output through
    // its logger, and with one, its terminal setup stops a background
    // process with SIGTTOU. Interactive modes skip the file: with no
    // console output set, libkrun wires the guest console to this
    // process's own stdin and stdout (raw mode and its restore are
    // libkrun's on a tty; pipe streams surface as virtio ports the
    // init wires). A killed parent kills the machine through PDEATHSIG.
    let console_path = state.join(".ecrou-console");
    if !interactive {
        std::fs::File::create(&console_path)
            .with_context(|| format!("creating {}", console_path.display()))?;
    }

    // The parent holds the terminal's mode across an interactive
    // machine: libkrun restores through the child's exit observers,
    // which a SIGKILLed machine never runs. The save happens before the
    // fork because the child can reach raw mode at any moment after it;
    // a save after the fork could capture libkrun's mode and restore
    // that. (Only a tty is saved, so a piped -i run is a no-op here.)
    let tty_restore = crate::supervise::TtyRestore::save(interactive);

    // Fork with no other threads alive: the child only touches libkrun
    // configuration before entering the VM loop, which never returns (a
    // normal payload exit ends the child through the VMM's own exit).
    let child = crate::supervise::spawn_machine(
        &krun,
        ctx,
        &console_path,
        interactive,
        control_path.is_some(),
    )?;

    // The control file lives inside the image now; the arbitration
    // read is a file read from the image after the machine has exited.
    let read_exit = {
        let image = image.clone();
        move || crate::image::read_file(&image, guest::EXIT_FILE).ok()
    };
    let result = if interactive {
        crate::supervise::wait_machine(child, &std::sync::atomic::AtomicI32::new(-1), &read_exit)
    } else {
        let reaped = std::sync::atomic::AtomicI32::new(-1);
        crate::supervise::stream_console(&console_path, child, &reaped)
            .and_then(|()| crate::supervise::wait_machine(child, &reaped, &read_exit))
    };
    // A parent-side failure (a console stat or read that went wrong, a
    // wait that could not complete) must not leave the machine booting
    // unattended: a library caller keeps running after a run error,
    // and the kill contract only reaches through their process exit.
    // On a run that failed after the child already exited this is a
    // no-op reaping.
    if result.is_err() {
        crate::supervise::kill_machine(child);
    }
    tty_restore.restore();
    if let Some(path) = control_path {
        control::remove_socket(path);
    }
    result
}

/// A share once tagged: the caller's view and the init's view of the
/// same mount, kept together so the script and the virtiofs setup read
/// the same list in the same order.
#[derive(Debug, Clone, PartialEq)]
struct MountedShare {
    /// Host directory, guest path and write policy, as the caller gave
    /// them.
    share: Share,
    /// The virtiofs tag and the mount the init makes of it.
    init: GuestShare,
}

/// Validate and tag the shares: the workspace first, then the named
/// ones, each with a stable virtiofs tag. Host paths must exist, and no
/// share may overlap the scratch rootfs, or the guest could rewrite its
/// own init.
fn collect_shares(
    rootfs_dir: &std::path::Path,
    options: &RunOptions,
    capture: Option<Share>,
) -> anyhow::Result<Vec<MountedShare>> {
    let mut all = Vec::new();
    if let Some(ws) = &options.workspace {
        all.push(ws.clone());
    }
    all.extend(options.shares.iter().cloned());
    let caller_count = all.len();
    // The capture share rides last, after every caller share.
    if let Some(cap) = capture {
        all.push(cap);
    }

    let mut out = Vec::with_capacity(all.len());
    for (i, share) in all.iter().enumerate() {
        if !share.host.is_dir() {
            return Err(anyhow!(
                "share host path does not exist: {}",
                share.host.display()
            ));
        }
        if rootfs_dir.starts_with(&share.host) || share.host.starts_with(rootfs_dir) {
            return Err(anyhow!(
                "share {} overlaps the scratch rootfs",
                share.host.display()
            ));
        }
        // The capture share owns the reserved namespace by design;
        // caller shares may not touch it, or a mount would shadow the
        // control paths the init and the exit handshake rely on.
        if i < caller_count {
            reject_reserved_namespace(&share.guest)?;
        }
        out.push(MountedShare {
            share: share.clone(),
            init: GuestShare {
                tag: format!("ecrou{i}"),
                target: share.guest.clone(),
                read_only: share.read_only,
            },
        });
    }
    Ok(out)
}

/// Reject a caller share whose guest target would shadow a reserved
/// guest path: the capture directory and the exit file. Equal to a
/// reserved path, inside one, or containing one (a share at `/`
/// shadows everything) are all refused.
fn reject_reserved_namespace(target: &str) -> anyhow::Result<()> {
    let reserved = [
        crate::guest::CAPTURE_DIR,
        crate::guest::EXIT_FILE,
        crate::guest::CONTROL_BIN,
    ];
    if target == "/" {
        return Err(anyhow!(
            "share target / is reserved by ecrou: it would shadow {}, {}, and {}",
            crate::guest::CAPTURE_DIR,
            crate::guest::EXIT_FILE,
            crate::guest::CONTROL_BIN
        ));
    }
    for path in reserved {
        if target == path
            || target.starts_with(&format!("{path}/"))
            || path.starts_with(&format!("{target}/"))
        {
            return Err(anyhow!(
                "share target {target} is reserved by ecrou ({path}); pick another guest path"
            ));
        }
    }
    Ok(())
}

/// The guest payload: the caller's argv, or the rootfs's default shell.
fn payload_command(options: &RunOptions, shell: &str) -> Vec<String> {
    let shell = shell.to_string();
    match options.command.as_slice() {
        // No command: the image's shell.
        [] => vec![shell],
        // One quoted shell line: `ecrou run alpine -- "apk add x && y"`.
        // The whole line would otherwise be execvp'd as one program
        // name; the consumer clearly asked for a shell line.
        [line] if line.contains(char::is_whitespace) => {
            vec![shell, "-c".to_string(), line.clone()]
        }
        // An argv vector, taken literally.
        cmd => cmd.to_vec(),
    }
}

/// The guest environment, composed from scratch: a usable base, the
/// workspace mount point, and the caller's pairs. Never the host
/// environment.
fn compose_env(shell: &str, options: &RunOptions, hostname: &str) -> Vec<(String, String)> {
    let host_term = std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".to_string());
    let mut env = vec![
        ("HOME".to_string(), "/root".to_string()),
        ("USER".to_string(), "root".to_string()),
        ("SHELL".to_string(), shell.to_string()),
        ("TERM".to_string(), host_term),
        ("HOSTNAME".to_string(), hostname.to_string()),
        (
            "PATH".to_string(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        ),
    ];
    if let Some(ws) = &options.workspace {
        env.push(("ECROU_WORKSPACE".to_string(), ws.guest.clone()));
    }
    for (k, v) in &options.env {
        env.push((k.clone(), v.clone()));
    }
    env
}

/// libkrun wants a vcpu count; all logical cpus is the sensible default
/// for a one-shot machine.
fn vcpus() -> u8 {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, u8::MAX as usize) as u8)
        .unwrap_or(1)
}

/// Parse "1G" / "512M" / "262144K" into MiB, rounding a fractional MiB
/// up (libkrun's config takes whole MiB; one MiB is the floor).
fn parse_memory_mib(s: &str) -> anyhow::Result<u32> {
    let trimmed = s.trim();
    let (digits, unit) = match trimmed.chars().last() {
        Some(c @ ('K' | 'k' | 'M' | 'm' | 'G' | 'g')) => {
            (&trimmed[..trimmed.len() - 1], c.to_ascii_lowercase())
        }
        Some(_) => (trimmed, 'm'),
        None => return Err(anyhow!("empty memory size")),
    };
    let n: u64 = digits
        .parse()
        .with_context(|| format!("invalid memory size {s:?}"))?;
    if n == 0 {
        return Err(anyhow!("memory size must be positive: {s:?}"));
    }
    let mib: u64 = match unit {
        'k' => n.div_ceil(1024),
        'm' => n,
        'g' => n
            .checked_mul(1024)
            .ok_or_else(|| anyhow!("memory size out of range: {s:?}"))?,
        _ => unreachable!("unit is one of k m g"),
    };
    u32::try_from(mib)
        .map(|m| m.max(1))
        .map_err(|_| anyhow!("memory size out of range: {s:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_shares_cannot_take_the_reserved_namespace() {
        let scratch = tempfile::tempdir().unwrap();
        let host = tempfile::tempdir().unwrap();

        let share = |guest: &str| Share {
            host: host.path().to_path_buf(),
            guest: guest.to_string(),
            read_only: true,
        };
        // Equal to a reserved path, inside one, or containing one.
        for guest in [
            crate::guest::CAPTURE_DIR,
            &format!("{}/stdout", crate::guest::CAPTURE_DIR),
            crate::guest::EXIT_FILE,
            "/",
        ] {
            let options = RunOptions {
                shares: vec![share(guest)],
                ..Default::default()
            };
            let err = format!(
                "{:#}",
                collect_shares(scratch.path(), &options, None).unwrap_err()
            );
            assert!(err.contains("reserved by ecrou"), "{err}");
        }
        // The workspace is a caller share like any other.
        let options = RunOptions {
            workspace: Some(share(crate::guest::CAPTURE_DIR)),
            ..Default::default()
        };
        let err = format!(
            "{:#}",
            collect_shares(scratch.path(), &options, None).unwrap_err()
        );
        assert!(err.contains("reserved by ecrou"), "{err}");
    }

    #[test]
    fn the_capture_share_may_use_the_reserved_namespace() {
        let scratch = tempfile::tempdir().unwrap();
        let host = tempfile::tempdir().unwrap();

        let options = RunOptions {
            workspace: Some(Share {
                host: host.path().to_path_buf(),
                guest: "/workspace".to_string(),
                read_only: false,
            }),
            ..Default::default()
        };
        let capture = Share {
            host: host.path().join("out"),
            guest: crate::guest::CAPTURE_DIR.to_string(),
            read_only: false,
        };
        std::fs::create_dir_all(host.path().join("out")).unwrap();
        let mounted = collect_shares(scratch.path(), &options, Some(capture)).unwrap();
        assert_eq!(mounted.len(), 2);
        assert_eq!(mounted[1].init.target, crate::guest::CAPTURE_DIR);
    }

    #[test]
    fn payload_defaults_to_the_image_shell() {
        let options = RunOptions::default();
        assert_eq!(
            payload_command(&options, "/bin/sh"),
            vec!["/bin/sh".to_string()]
        );
        // Whatever the probe found stands in verbatim.
        assert_eq!(
            payload_command(&options, "/bin/bash"),
            vec!["/bin/bash".to_string()]
        );
    }

    #[test]
    fn payload_argv_is_taken_literally() {
        let options = RunOptions {
            command: vec!["uname".to_string(), "-a".to_string()],
            ..RunOptions::default()
        };
        assert_eq!(
            payload_command(&options, "/bin/sh"),
            vec!["uname".to_string(), "-a".to_string()]
        );
        // Even when it looks like a shell invocation: the consumer
        // asked for argv.
        let options = RunOptions {
            command: vec!["sh".to_string(), "-c".to_string(), "exit 7".to_string()],
            ..RunOptions::default()
        };
        assert_eq!(
            payload_command(&options, "/bin/sh"),
            vec!["sh".to_string(), "-c".to_string(), "exit 7".to_string()]
        );
    }

    #[test]
    fn payload_single_quoted_line_runs_through_the_shell() {
        let options = RunOptions {
            command: vec!["apk add fastfetch && fastfetch".to_string()],
            ..RunOptions::default()
        };
        assert_eq!(
            payload_command(&options, "/bin/sh"),
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "apk add fastfetch && fastfetch".to_string()
            ]
        );
    }

    #[test]
    fn memory_parses_to_whole_mib() {
        assert_eq!(parse_memory_mib("1G").unwrap(), 1024);
        assert_eq!(parse_memory_mib("512M").unwrap(), 512);
        assert_eq!(parse_memory_mib("2048K").unwrap(), 2);
        assert_eq!(parse_memory_mib("4096").unwrap(), 4096);
        assert!(parse_memory_mib("0M").is_err());
        assert!(parse_memory_mib("").is_err());
        assert!(parse_memory_mib("lots").is_err());
        assert!(parse_memory_mib("9999999G").is_err());
    }

    #[test]
    fn control_rejects_payload_only_options() {
        let base = RunOptions {
            control: Some(std::path::PathBuf::from("/tmp/ecrou.sock")),
            ..RunOptions::default()
        };
        assert!(validate_control(&base).is_ok() || !agent::agent_available());

        let with_command = RunOptions {
            command: vec!["/bin/sh".to_string(), "-c".to_string(), "true".to_string()],
            ..base.clone()
        };
        let err = validate_control(&with_command).unwrap_err().to_string();
        assert!(err.contains("no payload command"), "{err}");

        let with_tty = RunOptions {
            tty: true,
            ..base.clone()
        };
        let err = validate_control(&with_tty).unwrap_err().to_string();
        assert!(err.contains("no payload console"), "{err}");

        let with_capture = RunOptions {
            capture: Some(std::path::PathBuf::from("/tmp/out")),
            ..base.clone()
        };
        let err = validate_control(&with_capture).unwrap_err().to_string();
        assert!(err.contains("drop --capture"), "{err}");

        let with_workdir = RunOptions {
            workdir: "/src".to_string(),
            ..base
        };
        let err = validate_control(&with_workdir).unwrap_err().to_string();
        assert!(err.contains("own cwd"), "{err}");
    }

    #[test]
    fn default_options_are_sane() {
        let o = RunOptions::default();
        assert_eq!(o.memory, "1G");
        assert_eq!(o.workdir, "/");
        assert!(o.command.is_empty());
        assert!(o.workspace.is_none());
        assert!(!o.no_cache);
    }

    #[test]
    fn ki_rounds_fractional_mib_up() {
        assert_eq!(parse_memory_mib("1K").unwrap(), 1);
        assert_eq!(parse_memory_mib("1024K").unwrap(), 1);
        assert_eq!(parse_memory_mib("1025K").unwrap(), 2);
    }

    #[test]
    fn compose_env_never_inherits_the_host() {
        // compose_env reads the host TERM and nothing else from the
        // process environment.
        let mut options = RunOptions::default();
        options
            .env
            .push(("ECROU_TEST_MARK".to_string(), "present".to_string()));
        let env = compose_env("/bin/sh", &options, "ecrou-vm-x");
        assert!(env
            .iter()
            .any(|(k, v)| k == "ECROU_TEST_MARK" && v == "present"));
        assert!(env.iter().all(|(k, _)| k != "ECROU_TEST_UNSET"));
        assert!(env
            .iter()
            .any(|(k, v)| k == "PATH" && v.contains("/usr/bin")));
    }
}
