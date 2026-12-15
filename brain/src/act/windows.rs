//! Windows input, display and input-monitor backends: not ported yet. Each
//! entry point returns a clear error so callers fall back or stop.

#[cfg(windows)]
use crate::error::{Error, Result};

#[cfg(windows)]
pub fn live_backend() -> Result<Box<dyn crate::act::executor::InputBackend>> {
    Err(Error::runtime("Windows live input is not ported to the Rust brain yet"))
}

#[cfg(windows)]
pub fn list_displays() -> Result<Vec<crate::types::DisplayGeometry>> {
    Err(Error::runtime("Windows display enumeration is not ported to the Rust brain yet"))
}

#[cfg(windows)]
pub fn cursor_position() -> Result<(f64, f64)> {
    Err(Error::runtime("Windows cursor position is not ported to the Rust brain yet"))
}

#[cfg(windows)]
pub fn run_hook() -> Result<()> {
    Err(Error::runtime("Windows input monitor is not ported to the Rust brain yet"))
}
