//! Frames: the ring the planner reads, and the image helpers and change gate.
//! Grabbing the screen is the OS clients' job (`crate::host` on this computer).
pub mod gate;
pub mod ring;

pub use gate::{ChangeGate, diff_score, downscale, encode_jpeg, fit_size};
pub use ring::{FrameRing, FrameSource};
