//! Input: key tables, event planning and the executor. Posting real input is
//! the OS clients' job (`crate::host` on this computer); the brain only plans.
pub mod ax;
pub mod events;
pub mod executor;
pub mod keys;
pub mod mapping;

use crate::act::executor::{DryRunBackend, InputBackend};
use crate::error::Result;

/// Dry-run records events; live posts them through this computer's client backend.
pub fn make_input_backend(live: bool) -> Result<Box<dyn InputBackend>> {
    if !live {
        return Ok(Box::new(DryRunBackend::new()));
    }
    crate::host::live_input()
}
