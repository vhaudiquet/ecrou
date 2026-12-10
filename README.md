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
installing:

```
v=0.3.1
curl -LO "https://github.com/vhaudiquet/ecrou/releases/download/v$v/ecrou-v$v-linux-amd64.tar.gz"
mkdir -p ~/.local
tar -C ~/.local -xzf "ecrou-v$v-linux-amd64.tar.gz" --strip-components=1
```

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

