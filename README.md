<p align="center">
  <img src=".github/img/logo.svg" width="150" alt="écrou logo">
</p>
<h1 align="center">ecrou</h1>
<p align="center">a small microVM runtime based on <a href="https://github.com/libkrun/libkrun">libkrun</a></p>

## Try ecrou in the terminal

### Installation

Linux (strictly confined snap, KVM required):
```
sudo snap install ecrou
sudo snap connect ecrou:kvm
```

macOS (Apple Silicon, Homebrew):
```
brew install vhaudiquet/ecrou/ecrou
```

Any Linux or Apple Silicon macOS can use the self-contained tarball
instead. The engine rides in `lib/ecrou`, so nothing else needs
installing (KVM on Linux, Hypervisor.framework on macOS):

```
v=0.3.0
curl -LO "https://github.com/vhaudiquet/ecrou/releases/download/v$v/ecrou-v$v-linux-amd64.tar.gz"
mkdir -p ~/.local
tar -C ~/.local -xzf "ecrou-v$v-linux-amd64.tar.gz" --strip-components=1
~/.local/bin/ecrou run --quiet alpine -- uname -r
```

`ecrou-v$v-linux-arm64.tar.gz` and `ecrou-v$v-darwin-arm64.tar.gz` are
the other two assets. Extracting the tarball anywhere works too:
`bin/ecrou` looks for the engine next to itself, so a symlink in
`~/.local/bin` pointing into the extracted tree resolves as well.

### Usage

```
$ ecrou run -it ubuntu
root@ecrou-vm-m2glhl:/# 
```

A long-lived machine can serve exec channels on a host Unix socket
instead of running one command:

```
$ ecrou run --control /run/user/$(id -u)/ecrou.sock alpine
```

Each connection is a channel: send an EXEC frame (argv, cwd, env,
timeout), read stdout and stderr frames tagged with the channel id,
then the command's exit frame. STDIN frames feed the command; an empty
one closes its input. A PTY_OPEN channel runs the command on a
pseudo-terminal, with PTY_DATA output and PTY_RESIZE. A PORT_OPEN
channel connects a loopback TCP port and then relays raw bytes in both
directions. At most 64 channels run at once. The machine stays up
between channels. (Control channels are Linux-only: the guest helper is
a static Linux binary the build compiles.)

## Embed ecrou into your project

ecrou is both a library and a tiny CLI frontend around it. The library is embeddable into any project, allowing to use microVMs easily.

### Rust

ecrou is a Rust library, which can just be called:
```rust
use ecrou::vm::RunOptions;
use ecrou::NoProgress;

fn main() -> ecrou::Result<std::process::ExitCode> {
    let code = ecrou::vm::run(
        &RunOptions {
            image: "ubuntu:resolute".into(),
            command: vec!["uname".into(), "-a".into()],
            ..RunOptions::default()
        },
        &NoProgress,
    )?;
    Ok(std::process::ExitCode::from(code.clamp(0, 255) as u8))
}
```

