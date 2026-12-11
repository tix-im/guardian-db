//! Records build facts that are not available at run time: the compiler version, the
//! target triple, and the version of the guardian-db crate being measured.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../Cargo.toml");

    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let rustc_version = Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=GUARDIAN_BENCH_RUSTC={rustc_version}");

    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    println!("cargo:rustc-env=GUARDIAN_BENCH_TARGET={target}");

    // Results describe the library, so they carry its version rather than this tool's.
    let library_version = std::fs::read_to_string("../Cargo.toml")
        .ok()
        .and_then(|manifest| package_version(&manifest))
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=GUARDIAN_BENCH_LIBRARY_VERSION={library_version}");
}

/// The first `version = "..."` line, which in the root manifest is the package's.
fn package_version(manifest: &str) -> Option<String> {
    manifest
        .lines()
        .find_map(|line| line.trim().strip_prefix("version = \""))
        .and_then(|rest| rest.split('"').next())
        .map(str::to_string)
}
