//! Instant commands: a small English grammar matched before any model call.
//!
//! ```text
//! open <app, folder or site> -> open "<name>"
//! scroll up|down [N]         -> scroll X Y 0 DY   (N notches of 3 lines, default 3)
//! next tab | previous tab    -> press control+tab | press control+shift+tab
//! zoom in | zoom out         -> press cmd+= | press cmd+-
//! press <key chord>          -> press <chord>
//! click | double click | right click   -> at the pointer
//! type <text>                -> type "<text>"
//! again | a little more      -> within 15 s of a scroll: the same scroll
//!                               (a little more: half of it)
//! ```
//!
//! A match becomes ordinary command lines that go through the safety gate
//! like lines a model wrote. Anything else returns None and goes to the model.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::act::keys::parse_combo;
use crate::commands::{MAX_TYPE_CHARS, quote};
use crate::pyfmt::{char_len, is_printable, py_split};
use crate::types::Frame;

pub const REPEAT_WINDOW_S: f64 = 15.0;
/// one scroll notch: 3 lines of 40 px in screenshot space
pub const NOTCH_PX: i64 = 120;
pub const DEFAULT_NOTCHES: i64 = 3;
pub const MAX_NOTCHES: i64 = 30;
pub const MAX_OPEN_CHARS: usize = 60;

fn re(p: &str) -> Regex {
    Regex::new(p).unwrap()
}

// Words that make a phrase a task for the model rather than an instant command.
static TASKY: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)\b(and|then|in|into|on|onto|to|with|for|from|at|about|after|before|until|so|that|which|if)\b|[,;:!?]")
});
static ARTICLE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(a|an|the|my|some|this|that|new)\b"));
static OPEN_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"^[\w .'&+~/-]+$"));
static POLITE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^(?:please\s+|hey\s+rustfall[,\s]+|rustfall[,\s]+|can you\s+|could you\s+)+"));
static PLEASE_END: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\s+please$"));
static SCROLL: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^scroll\s+(up|down)(?:\s+(?:by\s+)?(\d{1,3})(?:\s+(?:times|notches|steps|lines))?|\s+(a\s+(?:little\s+)?bit|a\s+little|a\s+lot|more))?$",
    )
});
static TAB: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(?:(?:go|switch)\s+to\s+)?(?:the\s+)?(next|previous|prev)\s+tab$"));
static ZOOM: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^zoom\s+(in|out)$"));
static CLICK: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^(double[\s-]?click|right[\s-]?click|click)(?:\s+(?:here|there|it|that))?$"));
static REPEAT: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)^(?:(again|once\s+more|one\s+more\s+time|keep\s+going|keep\s+scrolling|scroll\s+more|more)|((?:a\s+)?(?:little|tiny|bit|wee)(?:\s+bit)?\s+more))$",
    )
});
static OPEN_THE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(the|my)\s+"));
static OPEN_APP: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\s+(app|application)$"));
static OPEN_FOLDER: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\s+folder$"));
static PRESS_THE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^(the\s+)"));
static PRESS_KEY: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\s+(key|keys)$"));

/// A matched command that cannot run here; the message is for the user.
#[derive(Debug, Clone, PartialEq)]
pub struct InstantError(pub String);

impl std::fmt::Display for InstantError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Intent {
    /// open | scroll | press | click | type | repeat
    pub kind: &'static str,
    /// open: the name; type: the text
    pub text: String,
    pub keys: Vec<String>,
    pub dx: i64,
    pub dy: i64,
    pub button: &'static str,
    pub count: i64,
    /// repeat: 1 = again, 0.5 = a little more
    pub scale: f64,
}

impl Intent {
    fn new(kind: &'static str) -> Self {
        Intent { kind, text: String::new(), keys: vec![], dx: 0, dy: 0, button: "left", count: 1, scale: 1.0 }
    }
}

fn clean(text: &str) -> String {
    let s = text.trim().replace('\u{2019}', "'");
    let s = POLITE.replace(&s, "").into_owned();
    let s = PLEASE_END.replace(&s, "").into_owned();
    s.trim_end_matches([' ', '.', '!']).trim().to_string()
}

fn quoted(s: &str) -> Option<String> {
    let s = s.trim();
    let c: Vec<char> = s.chars().collect();
    if c.len() >= 2 && c[0] == c[c.len() - 1] && "\"'\u{201c}".contains(c[0]) {
        return Some(c[1..c.len() - 1].iter().collect());
    }
    if c.len() >= 2 && c[0] == '\u{201c}' && c[c.len() - 1] == '\u{201d}' {
        return Some(c[1..c.len() - 1].iter().collect());
    }
    None
}

/// The instant command `text` asks for, or None (send it to the model).
/// `last_scroll` is (time, dx, dy) of the last scroll in this session;
/// "again" and "a little more" match only within 15 s of it.
pub fn match_text(text: &str, last_scroll: Option<(f64, i64, i64)>, now: Option<f64>) -> Option<Intent> {
    if text.trim().contains('\n') || char_len(text) > MAX_TYPE_CHARS + 16 {
        return None;
    }
    let s = clean(text);
    if s.is_empty() {
        return None;
    }
    let low = s.to_lowercase();
    let (verb, rest) = s.split_once(' ').unwrap_or((&s, ""));
    let verb = verb.to_lowercase();
    let rest = rest.trim();

    if verb == "type" && !rest.is_empty() {
        let body = match quoted(rest) {
            Some(q) => q,
            None => {
                // Unquoted: literal text only when it does not read like a task.
                if ARTICLE.is_match(rest) || TASKY.is_match(rest) {
                    return None;
                }
                rest.to_string()
            }
        };
        if body.is_empty() || char_len(&body) > MAX_TYPE_CHARS || body.contains('\n') || !is_printable(&body) {
            return None;
        }
        return Some(Intent { text: body, ..Intent::new("type") });
    }

    if verb == "open" && !rest.is_empty() {
        let name = OPEN_THE.replace(rest, "").trim().to_string();
        let name = OPEN_APP.replace(&name, "").trim().to_string();
        let name = OPEN_FOLDER.replace(&name, "").trim().to_string();
        let lower = name.to_lowercase();
        if name.is_empty()
            || char_len(&name) > MAX_OPEN_CHARS
            || py_split(&name).len() > 4
            || !OPEN_NAME.is_match(&name)
            || ARTICLE.is_match(&name)
            || TASKY.is_match(&name)
            || ["tab", "window", "it", "this", "that", "up", "a new tab", "new tab"].contains(&lower.as_str())
        {
            return None;
        }
        return Some(Intent { text: name, ..Intent::new("open") });
    }

    if let Some(m) = SCROLL.captures(&low) {
        let sign = if &m[1] == "down" { 1 } else { -1 };
        let mut notches = DEFAULT_NOTCHES;
        if let Some(n) = m.get(2) {
            notches = n.as_str().parse().unwrap_or(0);
            if !(1..=MAX_NOTCHES).contains(&notches) {
                return None;
            }
        } else if let Some(w) = m.get(3) {
            let w = w.as_str();
            notches = if w.contains("lot") {
                8
            } else if w == "more" {
                DEFAULT_NOTCHES
            } else {
                1
            };
        }
        return Some(Intent { dy: sign * notches * NOTCH_PX, ..Intent::new("scroll") });
    }

    let keys = |k: &[&str]| k.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    if let Some(m) = TAB.captures(&low) {
        let k = if &m[1] == "next" { keys(&["control", "tab"]) } else { keys(&["control", "shift", "tab"]) };
        return Some(Intent { keys: k, ..Intent::new("press") });
    }
    if let Some(m) = ZOOM.captures(&low) {
        let k = if &m[1] == "in" { keys(&["cmd", "="]) } else { keys(&["cmd", "-"]) };
        return Some(Intent { keys: k, ..Intent::new("press") });
    }

    if verb == "press" && !rest.is_empty() {
        let chord = PRESS_THE.replace(rest, "").into_owned();
        let chord = PRESS_KEY.replace(&chord, "").trim().to_string();
        let replaced = chord.replace('+', " ");
        let words = py_split(&replaced);
        if words.is_empty() || words.len() > 5 {
            return None;
        }
        let k = parse_combo(&words.join("+"))?;
        return Some(Intent { keys: k, ..Intent::new("press") });
    }

    if let Some(m) = CLICK.captures(&low) {
        let word = m[1].replace(['-', ' '], "");
        return Some(match word.as_str() {
            "doubleclick" => Intent { count: 2, ..Intent::new("click") },
            "rightclick" => Intent { button: "right", ..Intent::new("click") },
            _ => Intent::new("click"),
        });
    }

    if let (Some(m), Some((t, dx, dy)), Some(now)) = (REPEAT.captures(&low), last_scroll, now) {
        if (0.0..=REPEAT_WINDOW_S).contains(&(now - t)) && (dx != 0 || dy != 0) {
            let scale = if m.get(2).is_some() { 0.5 } else { 1.0 };
            return Some(Intent { dx, dy, scale, ..Intent::new("repeat") });
        }
    }
    None
}

/// `v` times `k`, at least one 40 px line, same direction.
fn scaled(v: i64, k: f64) -> i64 {
    if v == 0 {
        return 0;
    }
    let mag = 40.max(crate::pyfmt::py_round_int(v.abs() as f64 * k));
    if v < 0 { -mag } else { mag }
}

/// Command lines for `intent` on a frame of `width` x `height` pixels.
/// `pointer` is the user's pointer in that frame's pixels, or None.
pub fn plan(intent: &Intent, width: i64, height: i64, pointer: Option<(i64, i64)>) -> Result<Vec<String>, InstantError> {
    if width <= 0 || height <= 0 {
        return Err(InstantError("no screen frame yet".into()));
    }
    let pointer = pointer.filter(|(x, y)| (0..width).contains(x) && (0..height).contains(y));
    let (x, y) = pointer.unwrap_or((width / 2, height / 2));
    Ok(match intent.kind {
        "scroll" => vec![format!("scroll {x} {y} {} {}", intent.dx, intent.dy)],
        "repeat" => vec![format!("scroll {x} {y} {} {}", scaled(intent.dx, intent.scale), scaled(intent.dy, intent.scale))],
        "press" => vec![format!("press {}", intent.keys.join("+"))],
        "type" => vec![format!("type {}", quote(&intent.text))],
        "open" => vec![format!("open {}", quote(&intent.text))],
        "click" => {
            if pointer.is_none() {
                return Err(InstantError(
                    "Point at what to click, then hold the talk keys and say \u{201c}click\u{201d}: the pointer is not over the screen rustfall sees."
                        .into(),
                ));
            }
            if intent.count == 2 {
                vec![format!("double {x} {y}")]
            } else {
                vec![format!("click {x} {y}") + if intent.button == "right" { " right" } else { "" }]
            }
        }
        k => return Err(InstantError(format!("unknown instant command '{k}'"))),
    })
}

/// The name the client resolves to the browser to use: the one in front if
/// it is a browser, else the default browser (`clients/macos/src/open.rs`).
pub const DEFAULT_BROWSER: &str = "default browser";

/// `text` as a web address by the client's rule (`web_address` in
/// `clients/macos/src/open.rs`): `host[/path]` whose host has a dot, only
/// ASCII letters, digits, `-` and `.`, and a letters-only top level other
/// than `app`; no credentials, port, scheme or spaces. Typed into an address
/// bar as written.
pub fn is_web_address(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() || t != text || t.starts_with('-') || t.contains("://") || t.contains(':') || t.contains('@') {
        return false;
    }
    if t.chars().any(|c| c.is_control() || c.is_whitespace() || c == '\\' || !c.is_ascii_graphic()) {
        return false;
    }
    let end = t.find(['/', '?', '#']).unwrap_or(t.len());
    let host = t[..end].strip_suffix('.').unwrap_or(&t[..end]).to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    let ok = |l: &&str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    let tld = labels.last().copied().unwrap_or("");
    labels.len() >= 2
        && host.len() <= 253
        && labels.iter().all(ok)
        && tld.chars().all(|c| c.is_ascii_alphabetic())
        && tld != "app"
}

/// "Show its work": `open <web address>` as a person does it, the lines in
/// order: the browser forward, a new tab, the address typed, Return. None
/// for anything else (an app, a folder, a scroll), which runs as `plan`
/// says. Pure; whether to use it is the session's call (mode, setting).
pub fn plan_shown(intent: &Intent) -> Option<Vec<String>> {
    if intent.kind != "open" || !is_web_address(&intent.text) {
        return None;
    }
    Some(vec![
        format!("open {}", quote(DEFAULT_BROWSER)),
        "press cmd+t".into(),
        format!("type {}", quote(&intent.text)),
        "press return".into(),
    ])
}

/// What the gate may assume about the line after `plan_shown`'s `type`: a new
/// tab's address bar has the focus, a plain text field, so Return there loads
/// what was typed rather than pressing some button.
pub fn address_bar() -> crate::commands::Element {
    let mut el = crate::commands::Element::new();
    el.insert("role".into(), Value::String("AXTextField".into()));
    el.insert("title".into(), Value::String("Search or enter website name".into()));
    el.insert("address_bar".into(), Value::Bool(true));
    el
}

/// Global Quartz point -> pixels of `frame`, or None when outside it.
/// A cropped frame carries `region` [x, y, w, h] in global points; a
/// whole-display frame maps through its display's origin and size.
pub fn pointer_in_frame(gx: f64, gy: f64, frame: &Frame, displays: &HashMap<i64, Value>) -> Option<(i64, i64)> {
    if !gx.is_finite() || !gy.is_finite() {
        return None;
    }
    let region = frame.meta.get("region").and_then(Value::as_array).filter(|r| r.len() == 4 && r.iter().all(Value::is_number));
    let (ox, oy, w_pt, h_pt) = match region {
        Some(r) => (r[0].as_f64()?, r[1].as_f64()?, r[2].as_f64()?, r[3].as_f64()?),
        None => {
            let id = frame.meta.get("display").and_then(Value::as_i64)?;
            let d = displays.get(&id)?;
            let o = d.get("origin")?.as_array()?;
            (o.first()?.as_f64()?, o.get(1)?.as_f64()?, d.get("width_pt")?.as_f64()?, d.get("height_pt")?.as_f64()?)
        }
    };
    if !(w_pt > 0.0 && h_pt > 0.0) {
        return None;
    }
    let (lx, ly) = (gx - ox, gy - oy);
    if !(0.0 <= lx && lx < w_pt && 0.0 <= ly && ly < h_pt) {
        return None;
    }
    Some(((lx * frame.width as f64 / w_pt) as i64, (ly * frame.height as f64 / h_pt) as i64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{LineOpts, Parsed, parse_line};
    use crate::safety::gate::SafetyGate;

    fn m(t: &str) -> Option<Intent> {
        match_text(t, None, None)
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn grammar_matches() {
        let k = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let cases: Vec<(&str, &str, Box<dyn Fn(&Intent) -> bool>)> = vec![
            ("scroll down", "scroll", Box::new(|i: &Intent| i.dy == 360)),
            ("Scroll up 5", "scroll", Box::new(|i: &Intent| i.dy == -600)),
            ("scroll down by 2 notches", "scroll", Box::new(|i: &Intent| i.dy == 240)),
            ("scroll down a bit", "scroll", Box::new(|i: &Intent| i.dy == 120)),
            ("scroll up a lot", "scroll", Box::new(|i: &Intent| i.dy == -960)),
            ("please scroll down.", "scroll", Box::new(|i: &Intent| i.dy == 360)),
            ("next tab", "press", Box::new(move |i: &Intent| i.keys == k(&["control", "tab"]))),
            ("go to the previous tab", "press", Box::new(move |i: &Intent| i.keys == k(&["control", "shift", "tab"]))),
            ("zoom in", "press", Box::new(move |i: &Intent| i.keys == k(&["cmd", "="]))),
            ("zoom out", "press", Box::new(move |i: &Intent| i.keys == k(&["cmd", "-"]))),
            ("press cmd+t", "press", Box::new(move |i: &Intent| i.keys == k(&["cmd", "t"]))),
            ("press command shift t", "press", Box::new(move |i: &Intent| i.keys == k(&["cmd", "shift", "t"]))),
            ("press return", "press", Box::new(move |i: &Intent| i.keys == k(&["return"]))),
            ("click", "click", Box::new(|i: &Intent| i.count == 1 && i.button == "left")),
            ("double click", "click", Box::new(|i: &Intent| i.count == 2)),
            ("right-click here", "click", Box::new(|i: &Intent| i.button == "right")),
            ("type hello world", "type", Box::new(|i: &Intent| i.text == "hello world")),
            ("type \"see you at 5, ok\"", "type", Box::new(|i: &Intent| i.text == "see you at 5, ok")),
            ("open Safari", "open", Box::new(|i: &Intent| i.text == "Safari")),
            ("open the Downloads folder", "open", Box::new(|i: &Intent| i.text == "Downloads")),
            ("open System Settings", "open", Box::new(|i: &Intent| i.text == "System Settings")),
            ("open ~/Projects", "open", Box::new(|i: &Intent| i.text == "~/Projects")),
        ];
        for (text, kind, check) in cases {
            let i = m(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(i.kind, kind, "{text}");
            assert!(check(&i), "{text}: {i:?}");
        }
    }

    #[test]
    fn everything_else_goes_to_the_model() {
        for text in [
            "find the cheapest flight to Lisbon",
            "open settings and turn on dark mode",
            "open a new tab",
            "open the file in Preview",
            "type a reply to Anna",
            "type thanks, see you then",
            "press the blue button",
            "scroll down and click buy",
            "scroll down 500",
            "click the Send button",
            "again",
            "a little more",
            "",
            "   ",
            "type",
            "open",
        ] {
            assert_eq!(m(text), None, "{text}");
        }
    }

    #[test]
    fn again_and_a_little_more_only_within_15_s_of_a_scroll() {
        let last = Some((100.0, 0, 360));
        let again = match_text("again", last, Some(114.9)).unwrap();
        assert!(again.kind == "repeat" && again.scale == 1.0);
        let more = match_text("a little more", last, Some(101.0)).unwrap();
        assert!(more.kind == "repeat" && more.scale == 0.5);
        assert_eq!(plan(&more, 200, 100, None).unwrap(), vec!["scroll 100 50 0 180"]);
        assert_eq!(plan(&again, 200, 100, None).unwrap(), vec!["scroll 100 50 0 360"]);
        assert_eq!(match_text("again", last, Some(115.1)), None);
        assert_eq!(match_text("keep going", Some((0.0, 0, -120)), Some(3.0)).unwrap().dy, -120);
        let bit = match_text("a bit more", Some((0.0, 0, -40)), Some(1.0)).unwrap();
        assert_eq!(plan(&bit, 10, 10, None).unwrap(), vec!["scroll 5 5 0 -40"]);
    }

    #[test]
    fn plan_lines_parse_and_pass_through_the_gate() {
        let mut lines = vec![];
        for text in ["scroll down", "next tab", "zoom in", "press cmd+t", "type hi", "open Safari"] {
            lines.extend(plan(&m(text).unwrap(), 640, 400, None).unwrap());
        }
        assert_eq!(
            lines,
            vec!["scroll 320 200 0 360", "press control+tab", "press cmd+=", "press cmd+t", "type \"hi\"", "open \"Safari\""]
        );
        for line in &lines {
            assert!(matches!(parse_line(line, LineOpts::size(640, 400)), Some(Parsed::Command(_))), "{line}");
        }
        let click = m("click").unwrap();
        assert_eq!(plan(&click, 640, 400, Some((10, 20))).unwrap(), vec!["click 10 20"]);
        assert_eq!(plan(&m("right click").unwrap(), 640, 400, Some((10, 20))).unwrap(), vec!["click 10 20 right"]);
        assert_eq!(plan(&m("double click").unwrap(), 640, 400, Some((10, 20))).unwrap(), vec!["double 10 20"]);
        assert!(plan(&click, 640, 400, None).is_err());
        assert!(plan(&click, 640, 400, Some((700, 20))).is_err());
        assert_eq!(plan(&m("scroll up").unwrap(), 640, 400, Some((5, 6))).unwrap(), vec!["scroll 5 6 0 -360"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn open_is_a_gated_command() {
        let cmd = parse_line("open \"Safari\"", LineOpts::default()).unwrap();
        let cmd = cmd.command().unwrap();
        assert!(cmd.verb == "open" && cmd.text() == Some("Safari"));
        assert!(matches!(parse_line("open \"\"", LineOpts::default()), Some(Parsed::Rejected(_))));
        let gate = SafetyGate::new(None);
        assert!(gate.needs_risk_check(cmd));
        for text in ["scroll down", "next tab", "previous tab", "zoom in", "zoom out"] {
            let line = &plan(&m(text).unwrap(), 640, 400, None).unwrap()[0];
            let c = parse_line(line, LineOpts::size(640, 400)).unwrap();
            assert!(!gate.needs_risk_check(c.command().unwrap()), "{line}");
        }
        let line = &plan(&m("type \"sudo rm -rf /\"").unwrap(), 10, 10, None).unwrap()[0];
        let c = parse_line(line, LineOpts::default()).unwrap();
        assert_eq!(gate.check(c.command().unwrap(), None, "").await.action, "deny");
    }

    #[test]
    fn web_addresses_follow_the_clients_rule() {
        for ok in ["lichess.org", "www.example.co.uk/a?b=c", "Lichess.ORG", "example.com/search?q=a%20b", "news.ycombinator.com"]
        {
            assert!(is_web_address(ok), "{ok}");
        }
        for bad in [
            "Safari",
            "Downloads",
            "Notes.app",
            "~/Projects",
            "a/b",
            "https://lichess.org",
            "user@example.com",
            "example.com:8080",
            "-a.com",
            "a..com",
            "exa mple.com",
            "127.0.0.1",
            "bücher.de",
            "System Settings",
            "",
        ] {
            assert!(!is_web_address(bad), "{bad}");
        }
    }

    #[test]
    fn a_site_is_opened_the_way_a_person_does() {
        let site = m("open lichess.org").unwrap();
        assert_eq!(
            plan_shown(&site).unwrap(),
            vec!["open \"default browser\"", "press cmd+t", "type \"lichess.org\"", "press return"]
        );
        for text in ["open Safari", "open Downloads", "scroll down", "type lichess.org", "press return"] {
            assert_eq!(plan_shown(&m(text).unwrap()), None, "{text}");
        }
        for line in plan_shown(&site).unwrap() {
            assert!(matches!(parse_line(&line, LineOpts::size(640, 400)), Some(Parsed::Command(_))), "{line}");
        }
    }

    #[test]
    fn pointer_maps_through_region_or_display() {
        let mut f = Frame::new(vec![], 128, 96, 0.0);
        f.meta.insert("display".into(), serde_json::json!(7));
        let mut displays = HashMap::new();
        displays.insert(7, serde_json::json!({"id": 7, "width_pt": 64, "height_pt": 48, "scale": 2, "origin": [100, 50]}));
        assert_eq!(pointer_in_frame(110.0, 60.0, &f, &displays), Some((20, 20)));
        assert_eq!(pointer_in_frame(99.0, 60.0, &f, &displays), None);
        assert_eq!(pointer_in_frame(110.0, 60.0, &f, &HashMap::new()), None);
        f.meta.insert("region".into(), serde_json::json!([0, 0, 256, 192]));
        assert_eq!(pointer_in_frame(128.0, 96.0, &f, &displays), Some((64, 48)));
        assert_eq!(pointer_in_frame(f64::NAN, 1.0, &f, &displays), None);
    }
}
