//! The client's UI seam: what the session tells the user, and the one thing
//! it asks them (confirmations). A client without UI uses [`NoUi`]: every
//! `confirm.request` is denied, nothing is shown or played.
//!
//! Calls come from the session thread. A UI that answers a confirmation
//! later (an overlay with a countdown) returns None from [`Ui::confirm`] and
//! hands the answer to `Client::reply_confirm`; no answer in time is a denial.

use crate::lines::Line;
use crate::plan::Mapping;
use crate::protocol::*;

/// What a point or ink line shows, in global points (Swift `GuideMark`).
#[derive(Debug, Clone, PartialEq)]
pub struct GuideMark {
    pub kind: GuideKind,
    /// Where the pointer overlay flies (point, circle centre, arrow head).
    pub point: Option<(f64, f64)>,
    /// `[x, y, w, h]`: the element or area outlined, or the arrow from its tail.
    pub rect: Option<[f64; 4]>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuideKind {
    Point,
    Circle,
    Arrow,
    Highlight,
    Clear,
}

impl GuideMark {
    /// The mark for a pixel point or ink line on `m`'s frame. `point #N`
    /// is built by the session from the element's rect instead.
    pub fn of(line: &Line, m: &Mapping) -> Result<GuideMark, String> {
        let g = |x: i64, y: i64| m.to_global(x, y);
        let mark = |kind, point, rect, label| GuideMark {
            kind,
            point,
            rect,
            label,
        };
        Ok(match line {
            Line::PointAt { x, y, label } => {
                let p = g(*x, *y)?;
                mark(
                    GuideKind::Point,
                    Some(p),
                    Some([p.0, p.1, 0.0, 0.0]),
                    Some(label.clone()).filter(|l| !l.is_empty()),
                )
            }
            Line::Circle { x, y, r } => {
                let p = g(*x, *y)?;
                let rad = *r as f64 * m.points_per_pixel();
                mark(
                    GuideKind::Circle,
                    Some(p),
                    Some([p.0 - rad, p.1 - rad, 2.0 * rad, 2.0 * rad]),
                    None,
                )
            }
            Line::Arrow { x1, y1, x2, y2 } => {
                let (a, b) = (g(*x1, *y1)?, g(*x2, *y2)?);
                mark(
                    GuideKind::Arrow,
                    Some(b),
                    Some([a.0, a.1, b.0 - a.0, b.1 - a.1]),
                    None,
                )
            }
            Line::Highlight { x, y, w, h } => {
                // The far corner may lie off the frame: outline what is on it.
                let (fx, fy) = m.clamp(x + w - 1, y + h - 1);
                let (a, b) = (g(*x, *y)?, g(fx, fy)?);
                mark(
                    GuideKind::Highlight,
                    None,
                    Some([a.0, a.1, b.0 - a.0, b.1 - a.1]),
                    None,
                )
            }
            Line::ClearInk => mark(GuideKind::Clear, None, None, None),
            _ => return Err("bad_command: not a point or ink line".into()),
        })
    }
}

/// What the session tells the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    Say(String),
    Label(LabelUpdated),
    Task(TaskUpdated),
    Error(ErrorEvent),
    /// A command's result, as sent to the brain.
    Result(CommandResult),
    /// Show a point or ink line on the overlay. The real pointer never moves.
    Guide(GuideMark),
    /// Brain ink (`ink.draw`); its params are pixels of `mapping`'s frame.
    Ink {
        ink: InkDraw,
        mapping: Option<Mapping>,
    },
    /// Agent voice, PCM16 24 kHz mono little endian.
    Voice(Vec<u8>),
    /// Drop queued voice (barge-in, Live off, Esc).
    VoiceFlush,
    Live(LiveState),
    Transcript(LiveTranscript),
    Activity(LiveActivity),
    /// The user pressed Esc once: stop speaking, wipe the drawings.
    Escape,
    /// The user took over (`UserInput`) or stopped everything (`Escape`);
    /// `released` names the keys and buttons let go.
    Interrupted {
        scope: NackScope,
        released: Vec<String>,
    },
    /// Local-only note for the user; may name another app, never sent.
    Note(String),
    /// A command is about to run; `at` is where a pointer command acts, in
    /// global points.
    Command {
        cmd_id: String,
        line: String,
        at: Option<(f64, f64)>,
    },
}

pub trait Ui {
    /// `confirm.request`: Some(answer) now, or None when the user answers
    /// later through `Client::reply_confirm`. The default denies.
    fn confirm(&mut self, _request: &ConfirmRequest) -> Option<bool> {
        Some(false)
    }
    fn event(&mut self, _event: UiEvent) {}
    /// Whether agent voice is played: the session then advertises `live`
    /// and `voice.out`.
    fn plays_voice(&self) -> bool {
        false
    }
}

/// No UI: denies every confirmation, shows nothing.
pub struct NoUi;

impl Ui for NoUi {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lines::parse;

    const MAP: Mapping = Mapping {
        region: [100.0, 50.0, 640.0, 400.0],
        frame: [1280, 800],
    };

    #[test]
    fn marks_are_in_global_points_and_clipped_to_the_frame() {
        let p = GuideMark::of(&parse(r#"point 0 0 "here""#).unwrap(), &MAP).unwrap();
        assert_eq!(
            (p.point, p.label.as_deref()),
            (Some((100.25, 50.25)), Some("here"))
        );
        let c = GuideMark::of(&parse("circle 640 400 20").unwrap(), &MAP).unwrap();
        assert_eq!(c.rect, Some([410.25, 240.25, 20.0, 20.0]));
        // A highlight reaching past the frame outlines the part on it.
        let h = GuideMark::of(&parse("highlight 1270 790 50 50").unwrap(), &MAP).unwrap();
        assert_eq!(h.rect, Some([735.25, 445.25, 4.5, 4.5]));
        assert!(
            GuideMark::of(&parse("arrow 0 0 5000 5").unwrap(), &MAP).is_err(),
            "an arrow head off the frame"
        );
        assert!(GuideMark::of(&parse("click 1 1").unwrap(), &MAP).is_err());
    }
}
