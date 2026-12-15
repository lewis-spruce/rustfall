//! Helpers shared by the safety, provider and invariant tests.
#![allow(dead_code)]

use std::path::PathBuf;

use freefall_brain::commands::{Command, LineOpts, Parsed, parse_line};

/// A fresh, unique temp directory (left for the OS to clean).
pub fn tmp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ff-{tag}-{}", freefall_brain::telemetry::random_hex(8)));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// `parse_line(line)` that must give a command.
pub fn cmd(line: &str) -> Command {
    match parse_line(line, LineOpts::default()) {
        Some(Parsed::Command(c)) => c,
        other => panic!("{line}: {:?}", other.map(|p| p.raw().to_string())),
    }
}

#[cfg(unix)]
pub fn mode(p: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}
