//! Frame pixels to global points, and a parsed line to the OS-neutral events
//! an input backend posts. Dry-run reports these as `observed.planned`.

use std::fmt;

use crate::lines::{Button, Line};

/// How the pixels of one frame map to global points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapping {
    /// Area the frame shows, `[x, y, w, h]` in global points.
    pub region: [f64; 4],
    /// `[width, height]` of the frame in pixels.
    pub frame: [u32; 2],
}

impl Mapping {
    pub fn to_global(&self, px: i64, py: i64) -> Result<(f64, f64), String> {
        let [w, h] = self.frame;
        if px < 0 || py < 0 || px >= w as i64 || py >= h as i64 {
            return Err("bad_command: point outside the frame".into());
        }
        let sx = self.region[2] / w as f64;
        let sy = self.region[3] / h as f64;
        Ok((
            self.region[0] + (px as f64 + 0.5) * sx,
            self.region[1] + (py as f64 + 0.5) * sy,
        ))
    }

    /// The nearest pixel of the frame to `(px, py)`.
    pub fn clamp(&self, px: i64, py: i64) -> (i64, i64) {
        let [w, h] = self.frame;
        (
            px.clamp(0, (w as i64 - 1).max(0)),
            py.clamp(0, (h as i64 - 1).max(0)),
        )
    }

    /// Global points per frame pixel, horizontally.
    pub fn points_per_pixel(&self) -> f64 {
        self.region[2] / self.frame[0].max(1) as f64
    }

    /// A rect in global points to frame pixels, clipped to the frame. None
    /// when nothing of it is in the frame.
    pub fn rect_to_frame(&self, r: [f64; 4]) -> Option<[i64; 4]> {
        let [fw, fh] = [self.frame[0] as f64, self.frame[1] as f64];
        let sx = fw / self.region[2];
        let sy = fh / self.region[3];
        let x0 = ((r[0] - self.region[0]) * sx).max(0.0);
        let y0 = ((r[1] - self.region[1]) * sy).max(0.0);
        let x1 = ((r[0] + r[2] - self.region[0]) * sx).min(fw);
        let y1 = ((r[1] + r[3] - self.region[1]) * sy).min(fh);
        (x1 > x0 && y1 > y0).then(|| {
            let (x, y) = (x0.round() as i64, y0.round() as i64);
            [x, y, x1.round() as i64 - x, y1.round() as i64 - y]
        })
    }
}

/// Frame pixels per scroll line, as the Python and Swift planners use.
pub const SCROLL_PX_PER_LINE: i64 = 40;

/// A scroll distance in frame pixels (positive = down or right, as the
/// grammar's DX DY) to wheel lines in the CGEvent sense: positive = up or
/// left. Never rounds a non-zero distance to zero.
pub fn scroll_lines(px: i64) -> i64 {
    if px == 0 {
        return 0;
    }
    let l = -((px as f64) / SCROLL_PX_PER_LINE as f64).round() as i64;
    if l != 0 {
        l
    } else if px > 0 {
        -1
    } else {
        1
    }
}

/// The button in a held list (`mouse_left`, `mouse_right`, `mouse_middle`).
pub fn held_button(held: &[String]) -> Option<Button> {
    held.iter().find_map(|h| match h.as_str() {
        "mouse_left" => Some(Button::Left),
        "mouse_right" => Some(Button::Right),
        "mouse_middle" => Some(Button::Middle),
        _ => None,
    })
}

/// Events that let go of everything in `held`: the button first, then keys
/// in reverse press order.
pub fn release_all(held: &[String]) -> Vec<PlannedEvent> {
    let button = held_button(held).map(|button| PlannedEvent::MouseUp { button });
    let keys = held
        .iter()
        .rev()
        .filter(|h| !h.starts_with("mouse_"))
        .map(|k| PlannedEvent::KeyUp { key: k.clone() });
    button.into_iter().chain(keys).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlannedEvent {
    MouseMove {
        x: f64,
        y: f64,
    },
    MouseDown {
        button: Button,
    },
    MouseUp {
        button: Button,
    },
    /// Distances in frame pixels, positive = down or right (see [`scroll_lines`]).
    Scroll {
        dx: i64,
        dy: i64,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    /// Text typed as Unicode (no clipboard, no layout dependence).
    Unicode {
        text: String,
    },
    Sleep {
        ms: u64,
    },
}

impl fmt::Display for PlannedEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = |b: &Button| match b {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
        };
        match self {
            PlannedEvent::MouseMove { x, y } => write!(f, "mouse_move {x:.1} {y:.1}"),
            PlannedEvent::MouseDown { button } => write!(f, "mouse_down {}", b(button)),
            PlannedEvent::MouseUp { button } => write!(f, "mouse_up {}", b(button)),
            PlannedEvent::Scroll { dx, dy } => write!(f, "scroll {dx} {dy}"),
            PlannedEvent::KeyDown { key } => write!(f, "key_down {key}"),
            PlannedEvent::KeyUp { key } => write!(f, "key_up {key}"),
            PlannedEvent::Unicode { text } => write!(f, "unicode {} chars", text.chars().count()),
            PlannedEvent::Sleep { ms } => write!(f, "sleep {ms}"),
        }
    }
}

/// Events for a pixel line with nothing held. Element lines go through
/// accessibility instead.
pub fn plan(line: &Line, map: &Mapping) -> Result<Vec<PlannedEvent>, String> {
    plan_held(line, map, &[])
}

/// Events for a pixel line, given what the input backend holds now (names as
/// in `computer.input.nack.released`). `hold mouse` with a button already
/// down and `release mouse` with none plan nothing.
pub fn plan_held(line: &Line, map: &Mapping, held: &[String]) -> Result<Vec<PlannedEvent>, String> {
    use PlannedEvent::*;
    let at = |x, y| map.to_global(x, y).map(|(x, y)| MouseMove { x, y });
    let click = |button: Button, n: u32| {
        (0..n).flat_map(move |_| [MouseDown { button }, MouseUp { button }])
    };
    Ok(match line {
        Line::Move { x, y } => vec![at(*x, *y)?],
        Line::Click {
            x,
            y,
            button,
            count,
        } => std::iter::once(at(*x, *y)?)
            .chain(click(*button, *count))
            .collect(),
        Line::Double { x, y } => std::iter::once(at(*x, *y)?)
            .chain(click(Button::Left, 2))
            .collect(),
        Line::Drag { x1, y1, x2, y2 } => vec![
            at(*x1, *y1)?,
            MouseDown {
                button: Button::Left,
            },
            at(*x2, *y2)?,
            MouseUp {
                button: Button::Left,
            },
        ],
        Line::Scroll { x, y, dx, dy } => vec![at(*x, *y)?, Scroll { dx: *dx, dy: *dy }],
        Line::Type { text } => vec![Unicode { text: text.clone() }],
        Line::Press { keys } => keys
            .iter()
            .map(|k| KeyDown { key: k.clone() })
            .chain(keys.iter().rev().map(|k| KeyUp { key: k.clone() }))
            .collect(),
        Line::Hold { key } => vec![KeyDown { key: key.clone() }],
        Line::Release { key } => vec![KeyUp { key: key.clone() }],
        Line::HoldMouse { button } if held_button(held).is_none() => {
            vec![MouseDown { button: *button }]
        }
        Line::HoldMouse { .. } => vec![],
        Line::ReleaseMouse => held_button(held)
            .map(|button| MouseUp { button })
            .into_iter()
            .collect(),
        Line::ReleaseAll => release_all(held),
        Line::Wait { ms } => vec![Sleep { ms: *ms }],
        // Accessibility, the opener and the overlay do these: never OS input.
        Line::PressElement { .. }
        | Line::TypeElement { .. }
        | Line::FocusElement { .. }
        | Line::Open { .. }
        | Line::PointAt { .. }
        | Line::PointElement { .. }
        | Line::Circle { .. }
        | Line::Arrow { .. }
        | Line::Highlight { .. }
        | Line::ClearInk
        | Line::NoInput { .. } => vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lines::parse;

    const MAP: Mapping = Mapping {
        region: [100.0, 50.0, 640.0, 400.0],
        frame: [1280, 800],
    };

    #[test]
    fn maps_frame_pixels_into_the_region() {
        assert_eq!(MAP.to_global(0, 0).unwrap(), (100.25, 50.25));
        assert_eq!(MAP.to_global(1279, 799).unwrap(), (739.75, 449.75));
        assert!(MAP.to_global(1280, 0).is_err());
        assert!(MAP.to_global(-1, 0).is_err());
    }

    #[test]
    fn plans_clicks_combos_and_text() {
        let click = plan(&parse("click 640 360").unwrap(), &MAP).unwrap();
        assert_eq!(
            click.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["mouse_move 420.2 230.2", "mouse_down left", "mouse_up left"]
        );
        let combo = plan(&parse("press cmd+shift+t").unwrap(), &MAP).unwrap();
        assert_eq!(
            combo.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "key_down cmd",
                "key_down shift",
                "key_down t",
                "key_up t",
                "key_up shift",
                "key_up cmd"
            ]
        );
        // The plan never carries typed text into logs, only its length.
        let typed = plan(&parse(r#"type "secret words""#).unwrap(), &MAP).unwrap();
        assert_eq!(typed[0].to_string(), "unicode 12 chars");
        assert!(plan(&parse("click 5000 5").unwrap(), &MAP).is_err());
    }

    #[test]
    fn mouse_holds_and_release_all_follow_what_is_held() {
        let held = vec![
            "shift".to_string(),
            "cmd".to_string(),
            "mouse_right".to_string(),
        ];
        let p = |l: &str, h: &[String]| {
            plan_held(&parse(l).unwrap(), &MAP, h)
                .unwrap()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(p("hold mouse", &[]), ["mouse_down left"]);
        assert!(p("hold mouse", &held).is_empty());
        assert_eq!(p("release mouse", &held), ["mouse_up right"]);
        assert!(p("release mouse", &[]).is_empty());
        assert_eq!(
            p("release all", &held),
            ["mouse_up right", "key_up cmd", "key_up shift"]
        );
        assert!(p(r#"open "Safari""#, &held).is_empty() && p("point 1 1", &held).is_empty());
    }

    #[test]
    fn scroll_pixels_become_wheel_lines() {
        assert_eq!(
            [
                scroll_lines(0),
                scroll_lines(40),
                scroll_lines(-80),
                scroll_lines(5),
                scroll_lines(-5)
            ],
            [0, -1, 2, -1, 1]
        );
        assert_eq!(
            MAP.rect_to_frame([100.0, 50.0, 320.0, 200.0]),
            Some([0, 0, 640, 400])
        );
        assert_eq!(MAP.rect_to_frame([0.0, 0.0, 10.0, 10.0]), None);
        assert_eq!(
            MAP.rect_to_frame([700.0, 400.0, 500.0, 500.0]),
            Some([1200, 700, 80, 100])
        );
    }
}
