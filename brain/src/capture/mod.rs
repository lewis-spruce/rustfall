//! Screen capture: continuous, change-gated, downscaled, timestamped frames.
pub mod backends;
pub mod capturer;
pub mod displays;
pub mod gate;
pub mod ring;

pub use gate::{ChangeGate, diff_score, downscale, encode_jpeg, fit_size};
pub use ring::{FrameRing, FrameSource};
