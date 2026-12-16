//! Safety: allow/deny rules, decider risk scores, confirmations, kill switch.
pub mod gate;
pub mod killswitch;
pub mod names;
pub mod shell;

pub use gate::{Hints, SafetyGate, Verdict, terminal_confirm};
pub use killswitch::KillSwitch;
