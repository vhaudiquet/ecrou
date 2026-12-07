//! Build the guest-side control helper.
//!
//! The helper is a static Linux executable the run provisions into the
//! image; images carry no vsock client of their own, and a shell has
//! no way to open an AF_VSOCK listener. It is compiled here, once, for
//! the host architecture, and embedded in the library. Control mode is
//! refused when the target is not a native Linux one (macOS hosts and
//! cross builds): the guest runs Linux, and a Mach-O or foreign-arch
//! binary cannot be provisioned into it.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let helper = out_dir.join("ecrou-control");
    let source = PathBuf::from("src/agent/control_agent.c");
    println!("cargo:rerun-if-changed={}", source.display());
    println!("cargo:rerun-if-env-changed=CC");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let host = env::var("HOST").unwrap_or_default();
    let host_arch = host.split('-').next().unwrap_or_default();
    // A native Linux build is the only one whose C compiler produces
    // the guest's binary; a same-arch musl target is still a Linux
    // ELF, so the static helper is valid there too. A foreign arch or
    // a non-Linux host gets the empty marker, keeping include_bytes!
    // valid; control mode reports the missing helper instead of
    // failing the build.
    if target_os != "linux" || target_arch != host_arch {
        std::fs::write(&helper, []).expect("writing the empty helper marker");
        return;
    }

    let compiler = env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let status = match Command::new(&compiler)
        .args(["-O2", "-static", "-s", "-o"])
        .arg(&helper)
        .arg(&source)
        .arg("-lutil")
        .status()
    {
        Ok(status) => status,
        Err(err) => {
            // No C toolchain is not this crate's failure: control mode
            // refuses at run time through agent_available(), and a
            // consumer that never uses it keeps building.
            println!(
                "cargo:warning=cannot run {compiler} for the guest control helper ({err}); \
                 control mode will be unavailable"
            );
            std::fs::write(&helper, []).expect("writing the empty helper marker");
            return;
        }
    };
    if !status.success() {
        panic!(
            "{compiler} failed to build the guest control helper; \
             a static libc is required (libc6-dev on Debian/Ubuntu)"
        );
    }
}
