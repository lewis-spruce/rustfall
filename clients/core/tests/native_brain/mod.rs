// The native brain binary for client tests: `RUSTFALL_BRAIN_BIN`, else
// `rustfall` built by cargo into the target directory these tests run from.
// Shared with the macOS crate's tests (`#[path]` and `include!`).

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

/// The brain to run as `rustfall serve --test-brain`. `None` only off macOS
/// without `RUSTFALL_BRAIN_BIN` (the Linux and Windows CI jobs do not build
/// the brain); on macOS a missing or broken build fails the test.
pub fn brain_bin() -> Option<PathBuf> {
    static BIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(p) = std::env::var_os("RUSTFALL_BRAIN_BIN") {
            return Some(PathBuf::from(p));
        }
        if !cfg!(target_os = "macos") {
            eprintln!("skipped: set RUSTFALL_BRAIN_BIN to run the brain end-to-end tests off macOS");
            return None;
        }
        // <target>/<profile>/deps/<test binary> -> <target>/<profile>/rustfall
        let exe = std::env::current_exe().expect("test binary path");
        let profile = exe.parent().and_then(|d| d.parent()).expect("target profile dir").to_path_buf();
        let target = profile.parent().expect("target dir").to_path_buf();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut cargo = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        cargo
            .args(["build", "--quiet", "--locked", "-p", "rustfall-brain", "--bin", "rustfall"])
            .env("CARGO_TARGET_DIR", &target)
            .current_dir(&root);
        if profile.file_name().is_some_and(|n| n == "release") {
            cargo.arg("--release");
        }
        let built = cargo.status().is_ok_and(|s| s.success());
        let bin = profile.join("rustfall");
        assert!(built && bin.exists(), "could not build the brain at {}; set RUSTFALL_BRAIN_BIN", bin.display());
        Some(bin)
    })
    .clone()
}
