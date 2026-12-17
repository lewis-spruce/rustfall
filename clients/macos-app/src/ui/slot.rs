//! The Ember cursor resting in the composer's slot: drawn by the overlay on
//! top of the page's empty well, so the cursor that pops out and flies back
//! is one thing with one drawing. A gentle breath at rest, a soft glow and a
//! turning arc round the well's rim while the model thinks or a step runs.

use objc2::AllocAnyThread;
use objc2_app_kit::{NSBezierPath, NSGradient, NSGradientDrawingOptions, NSLineCapStyle};
use objc2_foundation::NSPoint;

use super::dock;
use super::overlay::{CANOPY, hex};
use crate::model::buddy::{ARROW_HEIGHT, Buddy, State, tip_for};
use crate::model::composer::SLOT_SIZE;

/// Radius of the arc on the well's rim.
const ORBIT: f64 = SLOT_SIZE / 2.0 - 3.5;

/// Breathing at rest: a slow swell of 2.5 percent.
pub fn breath(t: f64) -> f64 {
    1.0 + 0.025 * (std::f64::consts::TAU * t / 3.8).sin()
}

/// How strongly the glow pulses at `t` (0..1), a soft beat every 1.4 s.
pub fn pulse(t: f64) -> f64 {
    0.5 + 0.5 * (std::f64::consts::TAU * t / 1.4).sin()
}

/// The cursor at home in a view whose points `local` maps from global.
/// `still`: Reduce Motion, so no breath, pulse or turning.
pub fn draw_docked(b: &Buddy, local: impl Fn((f64, f64)) -> (f64, f64), still: bool) {
    let Some(home) = b.home else { return };
    let c = local(home.center);
    let busy = matches!(b.state, State::Thinking | State::Working);
    let at_rest = !busy && b.state != State::Listening;
    let mut s = b.scale(b.time);
    if at_rest && !still {
        s *= breath(b.time);
    }
    if busy {
        draw_busy(b, c, still);
    } else if b.state == State::Listening {
        for (i, a) in [(0.0, 0.5), (1.0, 0.2)] {
            let ring = circle(c, ORBIT - 2.0 + (b.mic_level * 3.0 + i * 1.5).min(5.0));
            ring.setLineWidth(1.4);
            hex(CANOPY, a).setStroke();
            ring.stroke();
        }
    }
    // The arrow itself: flat in its well, no depth.
    let tip = tip_for((c.0, c.1), s);
    dock::draw_arrow(tip, ARROW_HEIGHT * s, 0.0, 1.0, (1.0, 0.0), 0.0);
}

/// A task is running: a warm glow and a turning arc round the slot's rim,
/// at `c` (local). Stays in the slot while the cursor works out on screen.
pub fn draw_busy(b: &Buddy, c: (f64, f64), still: bool) {
    // A warm light in the well, beating softly.
    let k = if still { 0.5 } else { pulse(b.time) };
    if let Some(g) =
        NSGradient::initWithStartingColor_endingColor(NSGradient::alloc(), &hex(0xFF7A45, 0.16 + 0.20 * k), &hex(0xFF7A45, 0.0))
    {
        let p = NSPoint::new(c.0, c.1);
        g.drawFromCenter_radius_toCenter_radius_options(p, 0.0, p, ORBIT + 2.0, NSGradientDrawingOptions::empty());
    }
    let track = circle(c, ORBIT);
    track.setLineWidth(1.6);
    hex(CANOPY, 0.16).setStroke();
    track.stroke();
    let spin = if still { 40.0 } else { (b.time * 300.0) % 360.0 };
    let arc = NSBezierPath::bezierPath();
    arc.appendBezierPathWithArcWithCenter_radius_startAngle_endAngle_clockwise(
        NSPoint::new(c.0, c.1),
        ORBIT,
        -spin,
        -spin + 84.0,
        false,
    );
    arc.setLineWidth(1.9);
    arc.setLineCapStyle(NSLineCapStyle::Round);
    hex(CANOPY, 0.95).setStroke();
    arc.stroke();
}

fn circle(c: (f64, f64), r: f64) -> objc2::rc::Retained<NSBezierPath> {
    NSBezierPath::bezierPathWithOvalInRect(objc2_foundation::NSRect::new(
        NSPoint::new(c.0 - r, c.1 - r),
        objc2_foundation::NSSize::new(2.0 * r, 2.0 * r),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breath_and_pulse_stay_small_and_in_range() {
        assert!((0..400).all(|i| (0.97..=1.03).contains(&breath(i as f64 * 0.05))));
        assert!((0..400).all(|i| (0.0..=1.0).contains(&pulse(i as f64 * 0.05))));
        assert_eq!(breath(0.0), 1.0);
    }
}
