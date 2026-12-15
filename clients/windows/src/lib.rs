//! Freefall client for Windows.
//!
//! The session, protocol, safety and privacy rules come from
//! `freefall-client-core`. This crate adds the Windows backends:
//!
//! - capture: Windows.Graphics.Capture. Full screen: one monitor item.
//!   Private mode: one item per top-level window of the bound process
//!   (pid plus creation time), composited and masked; no window, no frame.
//! - accessibility: UI Automation, scoped to the target's windows ([`uia`]).
//! - input: UIA patterns (Invoke, Value, Focus) on the target in background
//!   mode, without the pointer; SendInput ([`keys`]) only in drive mode.
//!
//! The real backends are not built yet: [`real_backends`] says so, and the
//! binary runs with `--fake` until they are.

pub mod keys;
pub mod uia;

use freefall_client_core::runner::{Args, Setup};

pub const CLIENT_NAME: &str = "freefall-windows/0.1";

/// The Windows backends. Not built yet: the Windows client's first task.
/// They must resolve `--private` to a running app instance (pid plus start
/// time) on the display its window is on.
pub fn real_backends(_args: &Args) -> Result<Setup, String> {
    Err("the real Windows backends are not built yet; run with --fake".into())
}
