//! Builds the program Procmon leaves on the disk to run before an installer
//! starts (the `efi` folder), so the Windows build can carry it.
//!
//! It is a separate crate for a separate target, the firmware of a PC, and
//! needs that target's standard library, which `rust-toolchain.toml` asks
//! rustup to install.

use std::env;
use std::path::PathBuf;
use std::process::Command;

const TARGET: &str = "x86_64-unknown-uefi";

fn main() {
    for path in ["efi/src", "efi/Cargo.toml", "efi/Cargo.lock"] {
        println!("cargo::rerun-if-changed={path}");
    }
    // Only Procmon for Windows carries it, and only on PCs.
    let building = |name: &str, value: &str| env::var(name).is_ok_and(|found| found == value);
    if !building("CARGO_CFG_TARGET_OS", "windows") || !building("CARGO_CFG_TARGET_ARCH", "x86_64") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let built = out.join("efi");
    let mut cargo = Command::new(env::var_os("CARGO").expect("cargo sets CARGO"));
    cargo
        .current_dir("efi")
        .args(["build", "--release", "--locked", "--target", TARGET])
        .env("CARGO_TARGET_DIR", &built);
    // What cargo set for this build describes another crate and another
    // target. The toolchain rustup chose stays.
    for (name, _) in env::vars_os() {
        let name = name.to_string_lossy().into_owned();
        let leaked = (name.starts_with("CARGO_") && name != "CARGO_HOME")
            || name.starts_with("RUSTC")
            || [
                "RUSTFLAGS",
                "RUSTDOC",
                "TARGET",
                "HOST",
                "PROFILE",
                "OPT_LEVEL",
                "DEBUG",
            ]
            .contains(&name.as_str());
        if leaked {
            cargo.env_remove(&name);
        }
    }
    cargo.env("CARGO_TARGET_DIR", &built);
    let status = cargo
        .status()
        .expect("cargo runs to build the boot-time program");
    assert!(
        status.success(),
        "Procmon's boot-time program did not build. It needs the {TARGET} target: rustup target add {TARGET}"
    );
    let program = built.join(TARGET).join("release").join("procmon.efi");
    std::fs::copy(&program, out.join("procmon.efi")).expect("the boot-time program was built");
}
