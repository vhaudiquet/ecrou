# ecrou - contracts and invariants

The code is the source of truth for how ecrou works. This document
holds what the code cannot carry: the founding rule and the
confinement budget, the run contracts, the trust model, and the
falsification tests that keep them honest. Anything descriptive of the
current code lives with the code.

## What ecrou is

Resolve an image reference, boot it as a one-shot microVM on libkrun,
run one command with live stdio, propagate its exit code, keep
whatever crossed a share, throw the machine away. A control mode runs
the same machine as a server: exec requests arrive over a host Unix
socket, several at once, while the machine stays up.

The split is library-first and enforced by the dependency edges: the
library links no clap and no rendering crate, and never writes to the
terminal. Diagnostics go through the `log` facade, filtered by
`RunOptions::log_level`; long operations report through the `Progress`
sink; in-process failures come back as typed errors. The one exception
is the forked machine child's last-gasp diagnostics, which land in the
console file the parent streams. The CLI owns clap, rendering, log
output, and exit codes. A consumer embeds the library exactly the way
the CLI does: a `RootfsCache` to prepare a rootfs, then `run` to boot
it. The first consumer shells out to the binary the way it shells out
to `docker`; the API must let a second consumer arrive without forking
the runtime.

## The engine

One engine, libkrun, driven through its stable C ABI (the
`stable-1.19.8` headers; the main branch is mid-rewrite to a vtable
API and is not the target). ecrou `dlopen`s `libkrun.so.1` at runtime
and fails with a remediation message naming the install when it is
missing; nothing links at build time, and the snap bundles the library
plus libkrunfw next to itself. The Linux tarball does the same under
`lib/ecrou`, and its libkrun carries a `$ORIGIN` runpath, so the
`libkrunfw.so.5` load finds the copy beside it and the extracted tree
boots with no `LD_LIBRARY_PATH`.

KVM is required on Linux, Hypervisor.framework on macOS; there is no
TCG fallback. A machine without working KVM is `Error::KvmUnavailable`
with the remediation text, and `ecrou probe` reports it before any
run (on macOS the probe goes further: it checks the hypervisor
entitlement too, see the macOS section). The VMM runs inside the machine
child, not on the caller's thread (see Cancellation).

libkrun's mapped-volumes entry point is explicitly unsupported on
Linux — its header asks for user namespaces and bind mounts, precisely
what ecrou cannot do — so persistence crosses a virtiofs share mounted
by the guest init instead.

## The founding rule

ecrou's host process never mounts a filesystem and never creates or
enters a namespace. Every boundary crossing is a file or a socket. This
is the property that lets ecrou run inside a strict snap's default-deny
seccomp allowlist, where every namespace-based runtime, runc, crun,
podman, and ecr's own chroot mode, dies at `mount`.

The rule is enforced by audit, not by trust: test T6 straces a full run
and fails on a single hit from the denied set. It runs in CI.

Guest-side mounts are not host mounts. Confinement binds the host
process; the guest kernel may mount proc, devtmpfs, and the shares
inside the machine, and nothing a guest does lands on the host beyond
what the shares expose.

### Confinement budget

Everything the host process may do, and nothing else:

- fs: read, write, stat, rename, unlink, mkdir, fallocate under the
  cache directory and the share roots it was given, plus the scratch
  directory holding the run's image copy, plus the control socket's
  parent directory (the engine binds the socket there; the run removes
  a stale socket first)
- exec: itself; libraries via `dlopen` (`libkrun.so.1`, libkrunfw)
- `/dev/kvm`: open, ioctl, mmap
- net: TCP and UDP client sockets; with TSI these carry the guest's
  connections too, proxied host-side
- process: threads, futexes, eventfds, timers; one forked child, the
  machine, carrying PR_SET_PDEATHSIG

Denied by design: `mount`, `umount2`, `unshare`, `setns`, `pivot_root`,
`open_tree`, `move_mount`, `mount_setattr`, `fsopen`, `fsmount`,
`ptrace`, kernel module loading, keyring calls. All absent from snapd's
seccomp allowlist, which is where the allowed list above is drawn from.
Two absences need a spike-time check because VMMs plausibly touch them:
`sched_setaffinity` and `openat2` (T1). The spike straces for EPERM on
allowed-looking calls, and anything libkrun genuinely needs that the
allowlist denies goes on a snapd issue, never into a workaround.

## Execution model

One-shot machines. `ecrou run IMAGE -- CMD` prepares a rootfs, boots
one VM whose payload is CMD, streams its stdio, and exits with CMD's
code when the machine powers off. Without `--control` there is no exec
into a running machine: no engine in the family has that API, and
per-command boots are the shape.

**Control channels.** `ecrou run --control PATH IMAGE` replaces the
payload with a control server. The parent chooses `PATH` in its own
runtime directory; the machine child pins umask 077 before the engine
starts, so the engine's `bind` creates the Unix socket 0700. The engine
accepts connections there and bridges each one to the reserved vsock
port (60417) in the guest, where the init's helper listens. The
guest-originated direction is closed by the engine (EACCES), so the
channel is host to guest only.

An EXEC channel carries one EXEC frame: argv, cwd, env, and a timeout.
While the command runs, STDIN frames carry raw input for its standard
input; a clean socket EOF or an empty STDIN frame closes that pipe. The
command's stdout and stderr return as frames tagged with the channel
id, followed by its exit code on that channel. Several channels run at
once; a connection dropped before the exit frame kills the process
group that channel started.

A PTY_OPEN channel runs the command on a pseudo-terminal: output
returns as PTY_DATA, input still uses STDIN, PTY_RESIZE changes the
window size, and EXIT carries the code. It has no timeout, and a
control hangup closes the master, which hangs up the foreground group.
A PORT_OPEN channel carries a u16 port; the helper connects to it on
loopback, answers PORT_OK, and then relays raw bytes in both directions
until EOF, with no further framing.

The machine's own status is not the command's: channels come and go
while the helper keeps waiting. No
registry, name, or state file exists - the parent spawned the process,
so it knows the path, and the machine dies with the process. The helper
is provisioned into the image beside the init (a static Linux binary,
no image-side dependency), not started as a host service. It keeps at
most 64 live workers; a connection past the cap gets ERROR and closes.
The same binary takes `--unix PATH` and listens on a Unix socket
instead of the vsock port, which is how the crate's tests drive it with
no machine in between.
Control mode
is Linux-only: the helper is compiled natively at build time, and a
macOS host has no Linux cross toolchain, so the run refuses rather than
provisioning an unexecutable file.

Wire format: every integer is big-endian; a frame is `u32 payload_len |
u8 kind | u32 channel | payload`; the EXEC payload is `u32 argc,
{u32 len, bytes}*, u32 cwd_len, bytes, u32 envc, {u32 len, bytes}*,
u32 timeout_ms`; kind 1 is EXEC, 2 stdout, 3 stderr, 4 exit (i32), 5
error text, 6 stdin (raw bytes, at most 32 KiB), 7 PTY_OPEN, 8
PTY_RESIZE (u16 cols, u16 rows), 9 PTY_DATA (raw bytes, at most 32
KiB), 10 PORT_OPEN (u16 port), 11 PORT_OK (empty). The PTY_OPEN payload
is the EXEC payload without the timeout, with u16 cols and u16 rows
appended. `ecrou::control` is the host-side codec.

Ephemeral rootfs, durable workspace. The base system is a scratch copy
of the image; it exists only for the run and dies with it. Persistence
crosses a share or it does not happen. The rootfs crosses as a raw
ext4 image: the image builder writes a cache image straight from the
image tarball, the run copies it into a scratch directory, and the
engine attaches it as a virtio-blk disk the init blob mounts at
`/`. No initramfs and no cpio builder, and no extraction to a host
tree —
an unprivileged extract cannot preserve a tar's owners, and the
tarball-to-image pipeline never needs one.

**The image builder.** `rust-fs-ext4` writes the volume in process:
it formats an ext4 filesystem (extents, 64-bit block groups, metadata
checksums, no journal), then applies the tar entries with their
recorded uid, gid, mode, mtime and xattrs, including device nodes,
FIFOs and hard links. The same driver serves the per-run provisioning
and the exit-code read, so no image step shells out. e2fsprogs is not
a runtime dependency; the tests use `e2fsck` as an oracle when it is
installed. The image is disposable, so a journal is not worth its
write cost: a corrupt image is rebuilt from the tarball, and the init
blob syncs before it exits, which keeps the control file durable.

**Workspace shares.** `-v HOST:GUEST[:ro]`, one virtiofs share per
entry. The host side is plain fs; the guest init mounts each share at
its guest path. There is no implicit share: an empty machine is the
default, and the consumer chooses what crosses — a sandbox runtime
does not silently attach the caller's cwd.

Ownership is real inside the machine. The image bakes the uid and
gid the archive records, and the guest runs as root on a real
filesystem, so `chown` inside the machine works, including recursive
ones that a virtiofs share owned by the host user refuses with EPERM.
Shares remain the honest exception: the host side belongs to the host
user, so writes through a share land owned by the host user and a
guest chown there fails exactly as it would on the host.

**The guest init.** A small script written into the image copy by the
image builder for every run: it mounts each share, cds to the
workdir, runs the
payload, and writes the exit code to the control file. It never execs
— the init must outlive the payload to report it — and has no
share-less special case: the same contract covers a bare shell run.
The payload is an argv vector taken literally; a single argument
containing whitespace is a quoted shell line (`apk add x && y`) and
runs through the image's shell as `sh -c`. Ending the machine is not
the script's job: when it exits, the init blob reports the code and
the VMM powers the machine off.

**Exit codes.** Only the guest init can mint a guest exit code, and
the control file is how: the init writes the payload's code before it
exits, and the run reads it back out of the image after the machine
dies. The file outranks the machine child's own exit code — with a
block root the engine's exit-code channel (an ioctl through the
virtiofs root device) never fires, so the child's code is machinery
talk, not a report. A signal on the machine child means the VMM or the
engine died — the payload never reported — and `run` fails with
an engine-failure error, never a 128+signal guess at a guest code.
125 and 126 are reserved by the machinery itself: the child bails
with 125 on a boot failure and the init refuses with 126 when a share
would not mount or the workdir is missing. Ending on either without a
control-file code is an error naming the cause. The control file
remains the boot diagnostic in every other death.

**Cancellation is a kill.** The VMM lives in a child of the ecrou
process carrying PR_SET_PDEATHSIG, so a killed consumer kills the
machine with it. No orphan survives. This is stronger than `docker
exec`'s cancel, which kills only the local client (T4).

**Console.** Three wirings, chosen by the run's flags.

Headless (the default): guest output reaches real stdout through a
console file the parent streams while the machine runs, with a final
drain after the reap. The child unwires fd 0 to `/dev/null`: with a
tty on fd 0 libkrun's terminal setup stops a background caller with
SIGTTOU, and /dev/null keeps the console plain while still forwarding
a Ctrl-C sent to the process group into the guest.

`-t`: the machine owns the terminal. The guest console rides the
process's own stdin and stdout, the tty goes raw, and the parent saves
and restores the termios around the run — libkrun's exit observers do
not run in a SIGKILLed machine. Input is the typed keyboard; Ctrl-C
reaches the guest as a byte (raw mode has no ISIG) and the guest's
line discipline signals its own foreground job. The run refuses to
start without a terminal on stdin and stdout, and `--capture` is
refused with `-t`: the payload's streams cannot land in files and on
the terminal at once.

`-i` without `-t`: pipes. libkrun exposes the run's non-tty stdio
streams as virtio console ports (`krun-stdin`, `krun-stdout`,
`krun-stderr` under `/dev/virtio-ports`), and the guest init points
the payload's stdio onto whichever port nodes exist, so
`echo hi | ecrou run -i alpine -- cat` crosses the machine. A stream
the host left on a tty has no port node and stays on the console.

**Capture.** The console is one stream, kernel and guest mixed, and a
consumer that needs the payload's streams apart cannot read it. With
`--capture DIR` the run adds the directory as an internal rw share at
the reserved guest path `/.ecrou-io`, and the init wraps the payload
so its stdout and stderr land host-side as `<DIR>/stdout` and
`<DIR>/stderr`, written live and simply there when `run` returns. The
console stays on stdout for diagnostics, which is what makes capture
and a nulled stdout composable. A boot failure leaves the files
absent. No caller share may take the reserved guest paths.

**Networking.** TSI, libkrun's default, pinned explicitly instead of
the heuristics mode: the guest has no interface, and its socket calls
are proxied on the host's stack by the VMM process. The guest resolver
is the host's uplink config with loopback nameservers stripped (loopback
never crosses the proxy); DNS is proxied with the rest. Known upstream
limitation: per-stream throughput in this generation of the ln driver
is tens of KB/s against a CDN, TLS included; workable, not fast, and
worth re-measuring on every engine update. No tap, no bridges, ever:
they need host setup the budget cannot afford. Port publishing remains
how a guest service would reach the host (Later).

**Memory and CPUs.** Default 1G and all logical CPUs; `-m` overrides.
Without control, each command gets its own machine; a control consumer
runs several machines concurrently and many channels inside each.

## Trust model

What a downloaded image is trusted to be, and where the guarantees
stop:

- Every fetch rides TLS; the trust anchor is the host CA set. There is
  no signature pinning, so a hostile CA or a local interceptor holding
  a trusted certificate is outside what the download code defends
  against.
- OCI layers are content-addressed: each blob is hashed as it streams
  and verified against the digest in the architecture manifest, and
  the architecture manifest is verified against its digest entry in
  the manifest list. The list itself is only TLS-authenticated, the
  same as a plain `docker pull`.
- Direct distro tarballs are checked against the checksum the distro
  publishes next to them. When the checksum artifact cannot be fetched
  the download proceeds unverified with a warning instead of
  hard-failing. That is a deliberate trade, not an oversight. Where the
  distro also publishes the file's *name*, the name and the checksum
  come from the same index: ubuntu-base names each tarball after its
  point release (`ubuntu-base-24.04.5-base-…`), and its `SHA256SUMS` is
  the only place that says which point releases exist, so a missing
  index is an error — there is no file name to guess at.
- The cache trusts its own entries, and `run` never contacts a
  registry or a distro CDN on a cache hit: a present entry is booted
  as-is, the way `docker run` uses the local image. A reference that
  names one entry exactly — an Ubuntu YY.MM series or point release, a
  full Alpine X.Y.Z — resolves offline. So does an Ubuntu codename,
  through the `meta-release` codename ↔ series list the cache keeps; an
  unknown codename or a floating alias (`latest`, `lts`, `edge`, an
  Alpine `X.Y` series) boots the newest cached entry for the distro,
  matching the series or the edge flavor it floats in, and needs the
  network only on a miss. No codename, release or point release is
  compiled into the binary: the list of what exists is the publisher's,
  fetched and cached, so a release newer than the build resolves the
  day Ubuntu announces it. A missing index is a slow path, not a wrong
  answer.
- The freshness operation is `pull` (the CLI command and the library's
  `RootfsCache::pull`): it re-checks every unpinned OCI tag against the
  registry digest, and every distro reference against the digest the
  distro publishes for the file it names today, then downloads only
  what moved — `docker pull` semantics, so `ubuntu:24.04` follows its
  series to a new point release instead of pinning the one first
  downloaded. Digest pins are immutable to both. On a network error
  `pull` keeps the cached image with a warning. `--no-cache` is the
  force-redownload escape hatch, and it resolves upstream like a pull.
  The trade: a stale `:latest`, alias or distro series boots until
  someone pulls, exactly as in docker.
- Concurrent runs of the same image are safe, not efficient: each
  writes its own partial file and the last atomic rename wins, so two
  racers download twice rather than corrupt anything.

## Falsification tests

- **T1, confinement.** The spike snap runs `ecrou run alpine -- uname
  -a` under strict confinement. The guest kernel version differing from
  the host is the microVM proof, the same check crun's krun man page
  prescribes. The same run straces for EPERM on plausible VMM calls
  (`sched_setaffinity`, `openat2`) and reports findings to the snapd
  issue list.
- **T2, workspace coherence.** In a shared workspace, the guest runs
  git init, add, commit, status; the host sees the commits; a second
  machine sees the first's writes. Git's mmap'd index is the trap this
  test exists for, and libkrun's virtiofs DAX windows are exactly where
  it bites.
- **T3, exit codes.** `ecrou run alpine -- sh -c "exit 7"` exits 7.
  A guest signal death exits 128+signal (the shell convention crosses
  the control file). A failed VMM reports an engine failure, never a
  guest code.
- **T4, kill chain.** SIGKILL ecrou-cli mid-run; the VM is gone with
  the process, no stray threads or KVM VMs, verified by scanning the
  process table and `/dev/kvm` users.
- **T5, boot economics.** Alpine, cache-warm: image copy plus boot
  lands under 1.5 s to first guest output. Larger images report their
  numbers unblocked; the shared-ro-rootfs row in Later is the fix if
  they hurt.
- **T6, no-mount audit.** `strace -f -e trace=mount,umount2,unshare,
  setns,pivot_root,open_tree,move_mount,fsopen,fsmount` over a full run
  with shares: zero hits. This test is the founding rule.
- **T7, guest network.** An https fetch from the guest succeeds, DNS
  included; a published port is reachable from the host.
- **T8, snap e2e.** CI builds the snap and runs `ecrou run --quiet -e
  DEBIAN_FRONTEND=noninteractive ubuntu -- "apt update && apt install
  -y fastfetch && fastfetch --pipe --logo none"` inside it: strict
  confinement, KVM through the plug, apt across the TSI proxy, and
  the payload's exit code back through the control
  file. `--pipe --logo none` keeps the receipt greppable; the console
  is a serial port and fastfetch decorates a tty with cursor escapes.
  A boot of alpine (`uname -r` differing from the host's) runs before
  it so a broken environment fails fast. The apt wall time is the
  standing re-measurement of the ln driver's throughput. First data
  point: 24 s end to end, boot and apt included, cache-warm (snap
  0.1.0 engine, October 2026).

- **T9, control channel.** `--control PATH` binds a socket at mode
  0700. A channel runs its argv in the requested cwd and env, returns
  tagged stdout and stderr, and reports the command's code without
  ending the machine; two channels overlap; closing a channel during a
  command leaves its child unable to write through a share. The machine
  outlives every channel and dies with the parent.

## macOS

The same ABI, a different host. The engine is dlopen'd from the
release tarball's `lib/ecrou` when the binary runs from an extracted
tree, and from the Homebrew kegs (`libkrun` from the
`libkrun/homebrew-krun` tap, which builds the HVF backend and links
Hypervisor.framework) for a source build. The keg path is a search
fallback, not a hard-coded prefix, and the run fails with a
remediation naming the tap when neither is present. macOS needs no
snap: no store sandbox, no staged libraries. The release tarball
carries the engine, and Homebrew pours that tarball. There is no
riscv64 or amd64 build; libkrun supports Hypervisor.framework on
arm64 only.

Two macOS facts shape the code:

**Bare-soname dlopens.** The engine loads `libkrunfw.5.dylib` by bare
soname at `krun_start_enter`. dyld never searches the brew prefix or
the directory holding the loaded library, and it reads
`DYLD_FALLBACK_LIBRARY_PATH` once, at process startup, so a setenv
afterwards is invisible to it. The CLI therefore re-execs itself once
(exec restarts dyld) with the directories beside the executable
first and any value the caller had after them; an `ECROU_DYLD_REEXEC`
marker stops a second pass. Library consumers must set the variable
themselves before their process starts.

**The hypervisor entitlement.** Hypervisor.framework grants VM
creation only to binaries signed with the
`com.apple.security.hypervisor` entitlement — current macOS enforces
this for ad-hoc-signed binaries too, where older releases granted the
framework implicitly. The denial surfaces as `hv_vm_create` returning
`HV_DENIED` (0xfae94007), which without a probe showed up only as an
opaque `krun_start_enter` EINVAL after a full image build. `probe` now
creates and destroys a real framework VM (dlopen'd, no link-time
dependency) so the denial is reported with the re-sign remediation
before any image work. Packaging signs at install (the Homebrew
formula, the same pattern krunkit's formula carries, and the release
tarball's codesign step); a `cargo build` developer re-signs after
each build, per the README snippet.

The ext4 image is built the same way as on Linux: the binary writes
it itself, so macOS needs no e2fsprogs and there is no per-host
tarball fallback to pick. The T6 strace audit
and the `/dev/kvm` gating stay Linux-only: strace does not exist on
macOS and the hypervisor gate is the entitlement probe instead. CI
runs the whole gate on a `macos-26` runner; hosted macOS runners
expose no Hypervisor.framework, so the boot e2e is the Linux snap
e2e and any real Mac — CI only asserts that the probe loads the
engine from the krun tap and reports the HVF absence. The release
workflow ships a signed darwin-arm64 tarball with the engine in
`lib/ecrou` (build and sign only, no boot).

## Homebrew

`packaging/homebrew/Formula/ecrou.rb` installs into a
`vhaudiquet/homebrew-ecrou` tap — the repo name is what makes
`brew install vhaudiquet/ecrou/ecrou` resolve without an explicit
`brew tap`. The formula pours the darwin tarball the release
workflow signs and attaches to the GitHub release: no local compile,
and the entitlement signature survives, which a rebuild here would
strip. The tap repo is a publish target, not the source of
truth: the release workflow rewrites the formula's url/sha256 for
the release tarball and pushes it (gated on a `HOMEBREW_TAP_TOKEN`
PAT; without the secret the job no-ops). The formula has no runtime
dependencies: the tarball carries the engine in `lib/ecrou` and the
binary builds its images itself. It pours `bin/ecrou` and `lib/ecrou`
as they are, so the entitlement signature CI applied is the one that
runs. The in-repo formula's tag pin is a placeholder:
the release workflow rewrites url and sha256 (of the release asset,
not the source archive — they are different files) when it pushes
the formula to the tap. Homebrew's tap-trust gate refuses dependencies
from third-party taps until their tap is trusted, so CI still trusts
the krun tap before installing libkrun for the source path and the
probe. A tarball install depends on no tap but the ecrou one, so the
tax is gone from the user's install.

## Snap packaging

Confinement: strict. Plugs: `network`, `home`, `kvm`. The manual
`snap connect` for kvm is accepted until auto-connect is a store
request and a later product decision.

The snap stages `libkrun.so.1` (built with the `blk` feature: the
virtio-blk device is what carries the rootfs) and libkrunfw next to
the binary. The kernel ships inside libkrunfw, so there is nothing
else to fetch or stage, and the image builder is in the binary, so
e2fsprogs is not staged either. No Ubuntu release publishes a
`libkrun.so.1` package today, and libkrunfw5 exists only in the
current development series' universe, not in any LTS the snap bases
ship from, so one part builds libkrun from source and one fetches the
libkrunfw5 .deb from the Ubuntu archives, per architecture (the main
archive for amd64 and arm64, the ports archive for riscv64), each
pinned by digest. snapcraft puts staged libraries on
`LD_LIBRARY_PATH` at runtime, and krun.rs also looks for them through
the executable-relative candidates (`$SNAP/lib`); there is no
ldconfig and no host dependency. When an LTS base archive ships both
packages, both parts shrink to `stage-packages` entries and the
from-source build is deleted.

## Later

- **QEMU engine.** The TCG fallback for machines without KVM. The
  `RunOptions` API does not change; the engine choice is the probe's.
- **Shared read-only rootfs.** Serve the cache image directly, ro,
  with a guest-side overlay for writes: no copy per run. The
  copy-and-throw-away v1 posture graduates into this.
- **A build story for hosts that cannot build.** Provision was cut
  from 0.1: a runtime that also builds images is two products, and
  the OCI ecosystem already builds images — CI, digests, scanning.
  What has no answer yet is the locked-down host with no daemon, no
  namespaces, no way to run a builder. There, provision by booting —
  the guest installs, the host stays confined, the artifact is a
  keyed cache entry. Waits on TSI throughput and on someone actually
  needing it.
- **passt** (`krun_set_passt_fd`) if TSI throughput or UDP listening
  ever matters.
- **An agent in the guest** over port publishing: an http backend
  pointed into a machine.
