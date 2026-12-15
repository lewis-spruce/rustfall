//! Shared core of the Freefall clients (macOS, Windows, Linux).
//!
//! Everything here is OS-neutral and runs on any machine: the wire protocol,
//! the session, the command grammar and event planning, the safety and
//! privacy rules, the UI seam, and fake OS backends. The `freefall-macos`,
//! `freefall-windows` and `freefall-linux` crates add the real capture,
//! accessibility and input backends behind the traits in [`backend`].

pub mod backend;
pub mod fakes;
pub mod lines;
pub mod media;
pub mod plan;
pub mod privacy;
pub mod protocol;
pub mod runner;
pub mod safety;
pub mod session;
pub mod transport;
pub mod ui;

pub use session::{Client, ClientConfig};
