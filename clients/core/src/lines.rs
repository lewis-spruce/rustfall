//! The command lines the brain sends in `computer.commands` (canonical form,
//! the same grammar as the Python and Swift parsers):
//!
//! ```text
//! move X Y            click X Y [left|right|middle] [xN]    double X Y
//! drag X1 Y1 X2 Y2    scroll X Y DX DY                       type "text"
//! press KEY[+KEY]     hold KEY | release KEY | release all   wait MS
//! hold mouse [left|right|middle]    release mouse
//! press #N            type #N "text"                         focus #N
//! open "Safari"       open "Downloads"                       (an app or a folder)
//! point X Y ["label"] point #N ["label"]                     (show, never act)
//! circle X Y R        arrow X1 Y1 X2 Y2   highlight X Y W H  clear
//!                                         (overlay ink; an `ink ` prefix is accepted)
//! inspect/say/done/note/task ...   (no input: acknowledged as noop)
//! ```

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    Move {
        x: i64,
        y: i64,
    },
    Click {
        x: i64,
        y: i64,
        button: Button,
        count: u32,
    },
    Double {
        x: i64,
        y: i64,
    },
    Drag {
        x1: i64,
        y1: i64,
        x2: i64,
        y2: i64,
    },
    Scroll {
        x: i64,
        y: i64,
        dx: i64,
        dy: i64,
    },
    Type {
        text: String,
    },
    Press {
        keys: Vec<String>,
    },
    Hold {
        key: String,
    },
    Release {
        key: String,
    },
    /// Let go of every held key and button.
    ReleaseAll,
    HoldMouse {
        button: Button,
    },
    ReleaseMouse,
    Wait {
        ms: u64,
    },
    PressElement {
        n: u32,
    },
    TypeElement {
        n: u32,
        text: String,
    },
    FocusElement {
        n: u32,
    },
    /// Open (or bring forward) an app, or open a folder, by name. Posts no
    /// input but acts: refused in Guide.
    Open {
        name: String,
    },
    /// Show a place and an optional label on the overlay. Never acts.
    PointAt {
        x: i64,
        y: i64,
        label: String,
    },
    PointElement {
        n: u32,
        label: String,
    },
    /// Overlay ink. Never acts.
    Circle {
        x: i64,
        y: i64,
        r: i64,
    },
    Arrow {
        x1: i64,
        y1: i64,
        x2: i64,
        y2: i64,
    },
    Highlight {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
    },
    ClearInk,
    /// say, done, note, task, inspect: nothing is posted.
    NoInput {
        verb: String,
    },
}

pub const MAX_TYPE_CHARS: usize = 2_000;
pub const MAX_WAIT_MS: u64 = 10_000;
pub const MAX_OPEN_CHARS: usize = 200;
pub const MAX_LABEL_CHARS: usize = 120;

impl Line {
    /// Element lines that act (press, type, focus); `point #N` only shows.
    pub fn is_element(&self) -> bool {
        matches!(
            self,
            Line::PressElement { .. } | Line::TypeElement { .. } | Line::FocusElement { .. }
        )
    }
    /// Point and ink lines: drawn on the overlay, nothing else.
    pub fn is_show(&self) -> bool {
        matches!(
            self,
            Line::PointAt { .. }
                | Line::PointElement { .. }
                | Line::Circle { .. }
                | Line::Arrow { .. }
                | Line::Highlight { .. }
                | Line::ClearInk
        )
    }
    /// What Guide mode lets through: speech, notes, waits, looks, points and
    /// ink. Anything else would post input or change the app. A variant added
    /// later is refused in Guide until it is listed here.
    pub fn guide_safe(&self) -> bool {
        matches!(self, Line::NoInput { .. } | Line::Wait { .. }) || self.is_show()
    }
    /// The frame-pixel point a pointer line acts on (first point for drag).
    pub fn point(&self) -> Option<(i64, i64)> {
        match *self {
            Line::Move { x, y }
            | Line::Click { x, y, .. }
            | Line::Double { x, y }
            | Line::Scroll { x, y, .. } => Some((x, y)),
            Line::Drag { x1, y1, .. } => Some((x1, y1)),
            _ => None,
        }
    }
    /// Lines that go to the input backend or accessibility (`open` acts
    /// through the opener, points and ink through the UI).
    pub fn posts_input(&self) -> bool {
        !(matches!(
            self,
            Line::NoInput { .. } | Line::Wait { .. } | Line::Open { .. }
        ) || self.is_show())
    }
}

fn button(tok: &str) -> Result<Button, String> {
    match tok {
        "left" => Ok(Button::Left),
        "right" => Ok(Button::Right),
        "middle" => Ok(Button::Middle),
        other => Err(format!("unknown mouse button {other}")),
    }
}

/// An optional quoted label after a point: "" when absent. Whitespace runs
/// collapse to one space; control characters and long labels are refused.
fn label(rest: &str) -> Result<String, String> {
    if rest.trim().is_empty() {
        return Ok(String::new());
    }
    let (text, tail) = unquote(rest)?;
    if !tail.trim().is_empty() {
        return Err("text after the closing quote".into());
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > MAX_LABEL_CHARS || text.chars().any(char::is_control) {
        return Err("bad point label".into());
    }
    Ok(text)
}

fn ints<const N: usize>(rest: &str) -> Result<[i64; N], String> {
    let toks: Vec<&str> = rest.split_whitespace().collect();
    if toks.len() != N {
        return Err(format!("needs {N} numbers"));
    }
    let mut out = [0; N];
    for (o, t) in out.iter_mut().zip(toks) {
        *o = int(Some(t))?;
    }
    Ok(out)
}

fn int(tok: Option<&str>) -> Result<i64, String> {
    tok.ok_or("missing number")?
        .parse::<i64>()
        .map_err(|_| "not a number".to_string())
}

fn element_id(tok: &str) -> Option<Result<u32, String>> {
    let digits = tok.strip_prefix('#')?;
    Some(match digits.parse::<u32>() {
        Ok(n) if (1..=100_000).contains(&n) => Ok(n),
        _ => Err("bad element id".into()),
    })
}

/// Parse one double-quoted string with `\\ \" \n \t` escapes. Returns (text, rest).
pub fn unquote(s: &str) -> Result<(String, &str), String> {
    let s = s.trim_start();
    let mut chars = s.char_indices();
    if !matches!(chars.next(), Some((_, '"'))) {
        return Err("expected a quoted string".into());
    }
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Ok((out, &s[i + 1..])),
            '\\' => match chars.next() {
                Some((_, 'n')) => out.push('\n'),
                Some((_, 't')) => out.push('\t'),
                Some((_, c @ ('"' | '\\'))) => out.push(c),
                _ => return Err("bad escape".into()),
            },
            c => out.push(c),
        }
    }
    Err("unterminated string".into())
}

pub fn parse(line: &str) -> Result<Line, String> {
    let line = line.trim();
    let (verb, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let rest = rest.trim();
    let mut toks = rest.split_whitespace();
    let parsed = match verb {
        "move" => Line::Move {
            x: int(toks.next())?,
            y: int(toks.next())?,
        },
        "click" => {
            if let Some(n) = toks.clone().next().and_then(element_id) {
                return Ok(Line::PressElement { n: n? });
            }
            let (x, y) = (int(toks.next())?, int(toks.next())?);
            let mut button = Button::Left;
            let mut count = 1;
            for t in toks.by_ref() {
                match t {
                    "left" => button = Button::Left,
                    "right" => button = Button::Right,
                    "middle" => button = Button::Middle,
                    t if t.starts_with('x') => {
                        count = t[1..].parse::<u32>().map_err(|_| "bad click count")?;
                        if !(1..=3).contains(&count) {
                            return Err("click count must be 1 to 3".into());
                        }
                    }
                    _ => return Err(format!("unknown click option {t}")),
                }
            }
            Line::Click {
                x,
                y,
                button,
                count,
            }
        }
        "double" => Line::Double {
            x: int(toks.next())?,
            y: int(toks.next())?,
        },
        "drag" => Line::Drag {
            x1: int(toks.next())?,
            y1: int(toks.next())?,
            x2: int(toks.next())?,
            y2: int(toks.next())?,
        },
        "scroll" => Line::Scroll {
            x: int(toks.next())?,
            y: int(toks.next())?,
            dx: int(toks.next())?,
            dy: int(toks.next())?,
        },
        "type" => {
            if let Some(first) = rest.split_whitespace().next()
                && let Some(n) = element_id(first)
            {
                let (text, tail) = unquote(&rest[first.len()..])?;
                if !tail.trim().is_empty() {
                    return Err("text after the closing quote".into());
                }
                return check_len(Line::TypeElement { n: n?, text });
            }
            let (text, tail) = unquote(rest)?;
            if !tail.trim().is_empty() {
                return Err("text after the closing quote".into());
            }
            return check_len(Line::Type { text });
        }
        "press" => {
            let combo = toks.next().ok_or("missing key")?;
            if let Some(n) = element_id(combo) {
                return Ok(Line::PressElement { n: n? });
            }
            let keys: Vec<String> = combo.split('+').map(|k| k.to_ascii_lowercase()).collect();
            if keys.iter().any(String::is_empty) {
                return Err("empty key in combo".into());
            }
            Line::Press { keys }
        }
        "focus" => match toks.next().and_then(element_id) {
            Some(n) => Line::FocusElement { n: n? },
            None => return Err("focus needs #N".into()),
        },
        "hold" => match toks
            .next()
            .ok_or("missing key")?
            .to_ascii_lowercase()
            .as_str()
        {
            "mouse" => Line::HoldMouse {
                button: toks.next().map(button).transpose()?.unwrap_or(Button::Left),
            },
            key => Line::Hold {
                key: key.to_string(),
            },
        },
        "release" => match toks
            .next()
            .ok_or("missing key")?
            .to_ascii_lowercase()
            .as_str()
        {
            "mouse" => Line::ReleaseMouse,
            "all" => Line::ReleaseAll,
            key => Line::Release {
                key: key.to_string(),
            },
        },
        "open" => {
            let (name, tail) = unquote(rest)?;
            if !tail.trim().is_empty() {
                return Err("text after the closing quote".into());
            }
            if name.trim().is_empty()
                || name.chars().count() > MAX_OPEN_CHARS
                || name.chars().any(char::is_control)
            {
                return Err(format!(
                    "open needs an app or folder name (1-{MAX_OPEN_CHARS} printable chars)"
                ));
            }
            return Ok(Line::Open { name });
        }
        "point" => {
            let first = toks.next().ok_or("point needs X Y or #N")?;
            if let Some(n) = element_id(first) {
                return Ok(Line::PointElement {
                    n: n?,
                    label: label(&rest[first.len()..])?,
                });
            }
            let tail = rest[first.len()..].trim_start();
            let (second, tail) = tail.split_once(char::is_whitespace).unwrap_or((tail, ""));
            return Ok(Line::PointAt {
                x: int(Some(first))?,
                y: int(Some(second))?,
                label: label(tail)?,
            });
        }
        "ink" => {
            let (sub, _) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            if !matches!(sub, "circle" | "arrow" | "highlight" | "clear") {
                return Err("ink needs circle, arrow, highlight or clear".into());
            }
            return parse(rest);
        }
        "circle" => {
            let [x, y, r] = ints::<3>(rest)?;
            if r <= 0 {
                return Err("circle needs a positive R".into());
            }
            return Ok(Line::Circle { x, y, r });
        }
        "arrow" => {
            let [x1, y1, x2, y2] = ints::<4>(rest)?;
            if (x1, y1) == (x2, y2) {
                return Err("arrow needs two different points".into());
            }
            return Ok(Line::Arrow { x1, y1, x2, y2 });
        }
        "highlight" => {
            let [x, y, w, h] = ints::<4>(rest)?;
            if w <= 0 || h <= 0 {
                return Err("highlight needs positive W H".into());
            }
            return Ok(Line::Highlight { x, y, w, h });
        }
        "clear" if rest.is_empty() => return Ok(Line::ClearInk),
        "wait" => {
            let ms = int(toks.next())?;
            if !(0..=MAX_WAIT_MS as i64).contains(&ms) {
                return Err("wait out of range".into());
            }
            return Ok(Line::Wait { ms: ms as u64 });
        }
        "inspect" | "say" | "done" | "note" | "task" => {
            return Ok(Line::NoInput { verb: verb.into() });
        }
        "" => return Err("empty line".into()),
        other => return Err(format!("unknown verb {other}")),
    };
    if toks.next().is_some() {
        return Err("too many arguments".into());
    }
    Ok(parsed)
}

fn check_len(line: Line) -> Result<Line, String> {
    match &line {
        Line::Type { text } | Line::TypeElement { text, .. }
            if text.chars().count() > MAX_TYPE_CHARS =>
        {
            Err("text too long".into())
        }
        _ => Ok(line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_demo_script_and_elements() {
        assert_eq!(
            parse("move 640 360").unwrap(),
            Line::Move { x: 640, y: 360 }
        );
        assert_eq!(
            parse("click 640 360 right x2").unwrap(),
            Line::Click {
                x: 640,
                y: 360,
                button: Button::Right,
                count: 2
            }
        );
        assert_eq!(
            parse(r#"type "hello \"you\"\n""#).unwrap(),
            Line::Type {
                text: "hello \"you\"\n".into()
            }
        );
        assert_eq!(
            parse("press cmd+Space").unwrap(),
            Line::Press {
                keys: vec!["cmd".into(), "space".into()]
            }
        );
        assert_eq!(parse("press #3").unwrap(), Line::PressElement { n: 3 });
        assert_eq!(parse("click #3").unwrap(), Line::PressElement { n: 3 });
        assert_eq!(
            parse(r#"type #2 "Jev""#).unwrap(),
            Line::TypeElement {
                n: 2,
                text: "Jev".into()
            }
        );
        assert_eq!(parse("focus #9").unwrap(), Line::FocusElement { n: 9 });
        assert_eq!(
            parse(r#"say "This is a dry run.""#).unwrap(),
            Line::NoInput { verb: "say".into() }
        );
        assert_eq!(parse("drag 1 2 3 4").unwrap().point(), Some((1, 2)));
    }

    #[test]
    fn parses_mouse_holds_open_points_and_ink() {
        assert_eq!(
            parse("hold mouse").unwrap(),
            Line::HoldMouse {
                button: Button::Left
            }
        );
        assert_eq!(
            parse("hold mouse right").unwrap(),
            Line::HoldMouse {
                button: Button::Right
            }
        );
        assert_eq!(parse("release mouse").unwrap(), Line::ReleaseMouse);
        assert_eq!(parse("release all").unwrap(), Line::ReleaseAll);
        assert_eq!(
            parse("release shift").unwrap(),
            Line::Release {
                key: "shift".into()
            }
        );
        assert_eq!(
            parse(r#"open "Safari""#).unwrap(),
            Line::Open {
                name: "Safari".into()
            }
        );
        assert_eq!(
            parse("point 10 20").unwrap(),
            Line::PointAt {
                x: 10,
                y: 20,
                label: String::new()
            }
        );
        assert_eq!(
            parse(r#"point 10 20 "the   Search box""#).unwrap(),
            Line::PointAt {
                x: 10,
                y: 20,
                label: "the Search box".into()
            }
        );
        assert_eq!(
            parse(r#"point #4 "here""#).unwrap(),
            Line::PointElement {
                n: 4,
                label: "here".into()
            }
        );
        assert_eq!(
            parse("circle 5 6 7").unwrap(),
            Line::Circle { x: 5, y: 6, r: 7 }
        );
        assert_eq!(
            parse("ink arrow 1 2 3 4").unwrap(),
            Line::Arrow {
                x1: 1,
                y1: 2,
                x2: 3,
                y2: 4
            }
        );
        assert_eq!(
            parse("highlight 1 2 3 4").unwrap(),
            Line::Highlight {
                x: 1,
                y: 2,
                w: 3,
                h: 4
            }
        );
        assert_eq!(parse("clear").unwrap(), Line::ClearInk);
        assert_eq!(parse("ink clear").unwrap(), Line::ClearInk);
        for l in ["point 1 2", "circle 1 2 3", "clear", "say \"hi\"", "wait 5"] {
            let l = parse(l).unwrap();
            assert!(l.guide_safe() && !l.posts_input(), "{l:?}");
        }
        for l in [
            "click 1 2",
            "type \"x\"",
            "press #1",
            "open \"Safari\"",
            "hold mouse",
            "release all",
            "scroll 1 1 0 40",
        ] {
            assert!(!parse(l).unwrap().guide_safe(), "{l}");
        }
    }

    #[test]
    fn rejects_malformed_lines() {
        for bad in [
            "",
            "click",
            "click 1",
            "click 1 2 sideways",
            "click 1 2 x9",
            "type hello",
            r#"type "a" b"#,
            "press",
            "press a++b",
            "focus 3",
            "press #0",
            "wait 99999",
            "rm -rf /",
            "move 1 2 3",
            "hold mouse sideways",
            "open \"\"",
            "open Safari",
            "point 1",
            "point 1 2 label",
            "circle 1 2 0",
            "arrow 1 1 1 1",
            "highlight 1 1 0 4",
            "clear now",
            "ink move 1 2",
            "circle 1 2",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let long = format!("type \"{}\"", "a".repeat(MAX_TYPE_CHARS + 1));
        assert!(parse(&long).is_err());
    }
}
