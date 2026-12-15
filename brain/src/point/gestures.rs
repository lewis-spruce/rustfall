//! Dexter step rows to Freefall command lines (pure, no I/O).
//!
//! A Dexter step is a few mouse rows 33 ms apart, all aimed at one cursor
//! target: (x, y) in 0..1 of the capture, left and right button levels, and a
//! scroll level. The model picks one gesture per step (move, hold, click,
//! double click, right click, scroll up, scroll down); `classify` reads it
//! back from the rows. `Lane` turns gestures into ordinary Freefall lines
//! (`move`, `click`, `double`, `click X Y right`, `scroll`, `drag`), so they go
//! through the same safety gate, modes and client executor as any planner line.
//!
//! A hold is never sent as a raw button press. It is remembered and sent as
//! one `drag X1 Y1 X2 Y2` when Dexter lets go (or a `click` when it did not
//! move), so a run that stops mid-hold leaves no button down in the target app.

use super::wire::{Rect, Row};

/// smaller moves are not worth a command
pub const MOVE_MIN_PX: i64 = 3;
/// a hold released closer than this is a click
pub const DRAG_MIN_PX: i64 = 4;
/// one wheel line in Freefall's scroll grammar
pub const SCROLL_PX: i64 = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GestureKind {
    Move,
    Hold,
    Release,
    Click,
    Double,
    Right,
    Scroll,
}

impl GestureKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            GestureKind::Move => "move",
            GestureKind::Hold => "hold",
            GestureKind::Release => "release",
            GestureKind::Click => "click",
            GestureKind::Double => "double",
            GestureKind::Right => "right",
            GestureKind::Scroll => "scroll",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gesture {
    pub kind: GestureKind,
    /// 0..1 of the capture
    pub x: f64,
    pub y: f64,
    /// scroll: + up, - down (wheel lines)
    pub ticks: i64,
}

impl Gesture {
    pub fn new(kind: GestureKind, x: f64, y: f64) -> Self {
        Gesture { kind, x, y, ticks: 0 }
    }
    pub fn scroll(x: f64, y: f64, ticks: i64) -> Self {
        Gesture { kind: GestureKind::Scroll, x, y, ticks }
    }
}

/// Count rising edges of `levels`, starting from `before`.
fn rising(before: bool, levels: &[bool]) -> usize {
    let mut prev = before;
    let mut n = 0;
    for &now in levels {
        if now && !prev {
            n += 1;
        }
        prev = now;
    }
    n
}

/// The gesture one step's rows perform, given whether left was held before.
/// `rows` must not be empty (the wire decoder guarantees 1..64 rows).
pub fn classify(rows: &[Row], held: bool, button_threshold: f64, scroll_threshold: f64, scroll_gain: f64) -> Gesture {
    let last = rows[rows.len() - 1];
    let (x, y) = (last[0], last[1]);
    let left: Vec<bool> = rows.iter().map(|r| r[2] > button_threshold).collect();
    if rows.iter().any(|r| r[3] > button_threshold) {
        return Gesture::new(GestureKind::Right, x, y);
    }
    let scroll: f64 = rows.iter().filter(|r| r[4].abs() >= scroll_threshold).map(|r| r[4]).sum::<f64>() * scroll_gain;
    if scroll != 0.0 {
        let t = scroll.trunc() as i64;
        let ticks = if t != 0 {
            t
        } else if scroll > 0.0 {
            1
        } else {
            -1
        };
        return Gesture::scroll(x, y, ticks);
    }
    let presses = rising(held, &left);
    if presses >= 2 {
        return Gesture::new(GestureKind::Double, x, y);
    }
    if left.iter().all(|&l| l) {
        return Gesture::new(GestureKind::Hold, x, y);
    }
    if held {
        return Gesture::new(GestureKind::Release, x, y);
    }
    if left[0] || presses > 0 {
        return Gesture::new(GestureKind::Click, x, y);
    }
    Gesture::new(GestureKind::Move, x, y)
}

/// `classify` with Dexter's default thresholds.
pub fn classify_default(rows: &[Row], held: bool) -> Gesture {
    classify(rows, held, 0.5, 0.5, 1.0)
}

/// 0..1 of the capture to frame pixels (same rule as Dexter's own client).
pub fn to_px(x: f64, y: f64, capture: Rect) -> (i64, i64) {
    let px = (capture.x as f64 + x.clamp(0.0, 1.0) * capture.w as f64).round_ties_even() as i64;
    let py = (capture.y as f64 + y.clamp(0.0, 1.0) * capture.h as f64).round_ties_even() as i64;
    (px.min(capture.x + capture.w - 1), py.min(capture.y + capture.h - 1))
}

/// Gesture to command lines, with the hold and last-commanded-point state.
#[derive(Debug, Clone, PartialEq)]
pub struct Lane {
    pub capture: Rect,
    /// last commanded point, frame px
    pub cursor: Option<(i64, i64)>,
    pub hold_from: Option<(i64, i64)>,
    pub sent: Vec<String>,
}

impl Lane {
    pub fn new(capture: Rect) -> Self {
        Lane { capture, cursor: None, hold_from: None, sent: Vec::new() }
    }

    pub fn held(&self) -> bool {
        self.hold_from.is_some()
    }

    pub fn lines(&mut self, g: Gesture) -> Vec<String> {
        let (x, y) = to_px(g.x, g.y, self.capture);
        let mut out = Vec::new();
        match g.kind {
            GestureKind::Hold => {
                if self.hold_from.is_none() {
                    self.hold_from = Some((x, y));
                }
            }
            GestureKind::Release => {
                let (sx, sy) = self.hold_from.take().unwrap_or((x, y));
                if (sx - x).abs() + (sy - y).abs() < DRAG_MIN_PX {
                    out.push(format!("click {sx} {sy}"));
                } else {
                    out.push(format!("drag {sx} {sy} {x} {y}"));
                }
            }
            // Any other gesture while a hold is pending: Dexter changed its
            // mind. Drop the hold (nothing was pressed) and do the gesture.
            _ => self.hold_from = None,
        }
        match g.kind {
            GestureKind::Click => out.push(format!("click {x} {y}")),
            GestureKind::Double => out.push(format!("double {x} {y}")),
            GestureKind::Right => out.push(format!("click {x} {y} right")),
            GestureKind::Scroll => out.push(format!("scroll {x} {y} 0 {}", -g.ticks * SCROLL_PX)),
            GestureKind::Move if self.cursor.is_none_or(|(lx, ly)| (lx - x).abs() + (ly - y).abs() >= MOVE_MIN_PX) => {
                out.push(format!("move {x} {y}"));
            }
            _ => {}
        }
        self.cursor = Some((x, y));
        self.sent.extend(out.iter().cloned());
        out
    }
}

/// A double click: wait for the whole step before asking again.
pub fn presses_twice(rows: &[Row], threshold: f64) -> bool {
    [2, 3].iter().any(|&col| {
        let down: Vec<bool> = rows.iter().map(|r| r[col] >= threshold).collect();
        rising(false, &down) >= 2
    })
}
