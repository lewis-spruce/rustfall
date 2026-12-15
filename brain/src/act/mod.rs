//! Input: key tables, event planning, the executor and the OS backends.
pub mod ax;
pub mod events;
pub mod executor;
pub mod interrupt;
pub mod keys;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod mapping;
pub mod quartz;
pub mod windows;

use crate::act::executor::{DryRunBackend, InputBackend};
use crate::error::Result;

/// Dry-run records events; live posts them with the OS backend.
pub fn make_input_backend(live: bool) -> Result<Box<dyn InputBackend>> {
    if !live {
        return Ok(Box::new(DryRunBackend::new()));
    }
    live_backend()
}

#[cfg(target_os = "macos")]
fn live_backend() -> Result<Box<dyn InputBackend>> {
    Ok(Box::new(quartz::QuartzBackend::new()?))
}

#[cfg(windows)]
fn live_backend() -> Result<Box<dyn InputBackend>> {
    windows::live_backend()
}

#[cfg(not(any(target_os = "macos", windows)))]
fn live_backend() -> Result<Box<dyn InputBackend>> {
    Err(crate::error::Error::runtime("live input is supported on macOS only in this build"))
}
