use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=podman-helper");
    println!("cargo:rerun-if-changed=src/core/client/podman_cleanup/protocol.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }

    // Compile for the consumer, not for the build host. No nested Cargo,
    // runtime PATH lookup, installed binary, or execution during cross builds.
    let mut compiler = Command::new(env::var_os("RUSTC").unwrap());
    compiler.args(["--edition=2021", "--crate-name=podman_cleanup", "--target"]);
    compiler.arg(env::var_os("TARGET").unwrap());
    if let Some(linker) = env::var_os("RUSTC_LINKER") {
        compiler
            .arg("-C")
            .arg(format!("linker={}", linker.to_string_lossy()));
    }
    let status = compiler
        .args([
            "-Copt-level=s",
            "-Cstrip=symbols",
            "podman-helper/main.rs",
            "-o",
        ])
        .arg(PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("podman-cleanup"))
        .status()
        .expect("compile Podman cleanup helper");
    assert!(status.success(), "Podman cleanup helper compilation failed");
}
