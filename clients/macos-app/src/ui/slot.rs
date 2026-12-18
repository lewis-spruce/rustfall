//! The Ember cursor resting in the composer's slot: drawn by the overlay on
//! top of the page's empty well, so the cursor that pops out and flies back
//! is one thing with one drawing. A gentle breath at rest; nothing round the
//! well, which stays a clean indent (the Stop disc and the pill say it works).

use super::dock;
use crate::model::buddy::{ARROW_HEIGHT, Buddy, State, tip_for};

/// Breathing at rest: a slow swell of 2.5 percent.
pub fn breath(t: f64) -> f64 {
    1.0 + 0.025 * (std::f64::consts::TAU * t / 3.8).sin()
}

/// The cursor at home in a view whose points `local` maps from global.
/// `still`: Reduce Motion, so no breath.
pub fn draw_docked(b: &Buddy, local: impl Fn((f64, f64)) -> (f64, f64), still: bool) {
    let Some(home) = b.home else { return };
    let c = local(home.center);
    let at_rest = !matches!(b.state, State::Thinking | State::Working | State::Listening);
    let mut s = b.scale(b.time);
    if at_rest && !still {
        s *= breath(b.time);
    }
    // The arrow itself: flat in its well, no depth.
    let tip = tip_for((c.0, c.1), s);
    dock::draw_arrow(tip, ARROW_HEIGHT * s, 0.0, 1.0, (1.0, 0.0), 0.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breath_stays_small() {
        assert!((0..400).all(|i| (0.97..=1.03).contains(&breath(i as f64 * 0.05))));
        assert_eq!(breath(0.0), 1.0);
    }
}
