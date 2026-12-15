//! Safety: allow/deny rules, decider risk scores, confirmations, kill switch.
pub mod gate;
pub mod killswitch;

pub use gate::{SafetyGate, Verdict, terminal_confirm};
pub use killswitch::KillSwitch;
