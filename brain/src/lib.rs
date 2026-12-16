//! rustfall brain: planner, decision model, safety gate, task list and servers.
//!
//! Module map (each mirrors the module of the same name in the Python brain):
//! commands (line grammar), safety (gate, kill switch), decide (deciders),
//! providers (model adapters), brain (prompt, planner loop), capture and act
//! (frames and input planning), host (this computer, through the OS client
//! backends), telemetry (JSONL run logs), cli.

pub mod act;
pub mod audio;
pub mod bench_live;
pub mod brain;
pub mod capture;
pub mod cli;
pub mod clock;
pub mod commands;
pub mod config;
pub mod decide;
pub mod elements;
pub mod env;
pub mod error;
pub mod host;
pub(crate) mod instant;
pub mod live;
pub mod mcp;
pub mod memory;
pub mod point;
pub mod privacy;
pub mod providers;
pub mod pyfmt;
pub mod redact;
pub mod safety;
pub mod server;
pub mod tasks;
pub mod telemetry;
pub(crate) mod tls;
pub mod types;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
