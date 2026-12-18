//! The planner loop: context in, streamed command lines out, dispatched live.
pub mod chess;
pub mod foreman;
pub mod planned;
pub mod planner;
pub mod prompt;
pub mod system1;

pub use planner::{Brain, BrainConfig, PrintFn, RunResult, printer, timing_table};
pub use prompt::{build_context, system_prompt};
