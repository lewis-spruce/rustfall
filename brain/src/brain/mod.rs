//! The planner loop: context in, streamed command lines out, dispatched live.
pub mod decided;
pub mod planned;
pub mod planner;
pub mod prompt;

pub use planner::{Brain, BrainConfig, PrintFn, RunResult, printer, timing_table};
pub use prompt::{build_context, system_prompt};
