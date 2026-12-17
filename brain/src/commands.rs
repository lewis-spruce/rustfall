//! Line-command grammar, incremental parser and validation.
//!
//! One command per line; a line is executed as soon as its newline arrives.
//!
//! ```text
//! move X Y            click X Y [left|right|middle] [xN]     double X Y
//! drag X1 Y1 X2 Y2    scroll X Y DX DY                        type "text"
//! press KEY[+KEY]     hold KEY | release KEY                  wait MS
//! hold mouse [left|right|middle] | release mouse
//! inspect X Y W H     say "short spoken reply"                done "summary"
//! task add "..." | task activate ID | task done ID | note "..."
//! point "Click the Apply button"   (hand one mouse step to the pointer lane)
//! open "Safari" | open "Downloads" | open "lichess.org"  (the client resolves the name)
//! press #N | click #N  type #N "text"  focus #N   (element N of the AX table)
//! point X Y ["label"] | point #N ["label"]        (Guide: show, never act)
//! circle X Y R    arrow X1 Y1 X2 Y2    highlight X Y W H    clear   (ink)
//! ```
//!
//! Coordinates are screenshot pixels. Element lines are valid only when the
//! parser has the element table the model was shown; the id must be in it.
//! The parser is lenient with what models actually write: bullets,
//! numbering, backticks, code fences, commas between numbers,
//! `click(10, 20)` and smart quotes are accepted. Prose lines that do not
//! start with a verb are ignored (kept in `LineParser::prose`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::act::keys::{is_modifier, normalize_key, parse_combo};
use crate::error::{Error, Result};
use crate::pyfmt::{char_len, is_printable, py_repr, py_round_int, py_split, take_chars};

pub const INK_VERBS: &[&str] = &["circle", "arrow", "highlight", "clear"];
pub const VERBS: &[&str] = &[
    "move",
    "click",
    "double",
    "drag",
    "scroll",
    "type",
    "press",
    "hold",
    "release",
    "wait",
    "inspect",
    "say",
    "done",
    "task",
    "note",
    "point",
    "focus",
    "open",
    "ink",
    "circle",
    "arrow",
    "highlight",
    "clear",
];
const VERB_ALIASES: &[(&str, &str)] = &[
    ("doubleclick", "double"),
    ("double_click", "double"),
    ("dblclick", "double"),
    ("rightclick", "click"),
    ("right_click", "click"),
    ("mouse_move", "move"),
    ("hover", "move"),
    ("key", "press"),
    ("hotkey", "press"),
    ("keypress", "press"),
    ("sleep", "wait"),
    ("finish", "done"),
    ("write", "type"),
];
/// Element commands (internal verbs; the wire line is `press #N`,
/// `type #N "..."`, `focus #N`).
pub const ELEMENT_VERBS: &[&str] = &["el_press", "el_type", "el_focus"];
/// Commands that change the outside world (used by safety and timing).
pub const MUTATING: &[&str] =
    &["click", "double", "drag", "type", "press", "hold", "scroll", "open", "el_press", "el_type", "el_focus"];
pub const POINTER: &[&str] = &["move", "click", "double", "drag", "scroll", "inspect"];
/// Guide mode shows, it never acts.
pub const SHOW_VERBS: &[&str] = &["point_at", "el_point", "circle", "arrow", "highlight", "clear"];
pub const ELEMENT_REF_VERBS: &[&str] = &["el_press", "el_type", "el_focus", "el_point"];
pub const COORD_VERBS: &[&str] =
    &["move", "click", "double", "drag", "scroll", "inspect", "point_at", "circle", "arrow", "highlight"];
/// Everything Guide mode lets through. Anything else (including `open`) is
/// refused, so a verb added later is refused until it is listed here.
pub const GUIDE_VERBS: &[&str] =
    &["say", "done", "note", "task", "wait", "inspect", "point_at", "el_point", "circle", "arrow", "highlight", "clear"];
pub const STRING_VERBS: &[&str] = &["type", "say", "done", "note", "point", "open"];
pub const MAX_WAIT_MS: i64 = 10_000;
pub const MAX_TYPE_CHARS: usize = 2_000;
pub const MAX_POINT_CHARS: usize = 200;
pub const MAX_OPEN_CHARS: usize = 200;
pub const MAX_LABEL_CHARS: usize = 120;
pub const MAX_ELEMENT_ID: i64 = 100_000;

pub fn is_mutating(verb: &str) -> bool {
    MUTATING.contains(&verb)
}

const NUM: &str = r"-?\d+(?:\.\d+)?";
static RE_ELEMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^#(\d{1,6})\b(.*)$").unwrap());
static RE_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(?:[-*•>]+\s*|\d+[.)]\s+|`+)?").unwrap());
static RE_CALL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z_]+)\((.*)\)\s*;?$").unwrap());
static RE_VERB: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z_]+)\b(.*)$").unwrap());
static RE_NUM_FULL: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("^{NUM}$")).unwrap());
static RE_NUM_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("^{NUM}")).unwrap());
static RE_POINT_XY: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"(?s)^({NUM})[\s,]+({NUM})(.*)$")).unwrap());
static RE_SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s,]+").unwrap());
static RE_CLICK_COUNT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^x[1-3]$").unwrap());
static RE_TASK_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]{1,18}$").unwrap());
static RE_FENCE_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]+$").unwrap());

/// An element of an accessibility table, as the client sent it.
pub type Element = Map<String, Value>;

/// The element table the model was shown this turn.
pub trait ElementLookup: Sync {
    fn element(&self, n: i64) -> Option<&Element>;
    fn table_id(&self) -> Option<&str> {
        None
    }
}

impl ElementLookup for std::collections::HashMap<i64, Element> {
    fn element(&self, n: i64) -> Option<&Element> {
        self.get(&n)
    }
}

/// Arguments of a parsed command, by shape.
#[derive(Debug, Clone, PartialEq)]
pub enum Args {
    /// clear
    None,
    /// move, double
    Xy {
        x: i64,
        y: i64,
    },
    Click {
        x: i64,
        y: i64,
        button: String,
        count: i64,
    },
    /// drag, arrow
    Line {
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
    /// inspect, highlight
    Rect {
        x: i64,
        y: i64,
        w: i64,
        h: i64,
    },
    Circle {
        x: i64,
        y: i64,
        r: i64,
    },
    /// type, say, done, note, point, open
    Text {
        text: String,
    },
    /// press
    Keys {
        keys: Vec<String>,
    },
    /// hold, release. `button` is set for `hold mouse` / `release mouse`;
    /// `modifier` is None for `release all`.
    Key {
        key: String,
        modifier: Option<bool>,
        button: Option<String>,
    },
    Wait {
        ms: i64,
    },
    TaskAdd {
        text: String,
    },
    /// task activate ID | task done ID
    TaskRef {
        op: String,
        id: i64,
    },
    /// point X Y ["label"]
    PointAt {
        x: i64,
        y: i64,
        label: String,
    },
    /// el_press, el_type, el_focus, el_point
    Element {
        el: i64,
        element: Element,
        table: Option<String>,
        text: Option<String>,
        label: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub verb: String,
    pub args: Args,
    pub raw: String,
    pub index: usize,
    /// The line as the model wrote it, when `raw` was rewritten (coordinates
    /// converted from the model's grid). Shown back to that model.
    pub source: Option<String>,
}

impl Command {
    pub fn new(verb: &str, args: Args, raw: impl Into<String>, index: usize) -> Self {
        Command { verb: verb.to_string(), args, raw: raw.into(), index, source: None }
    }

    pub fn summary(&self) -> &str {
        &self.raw
    }

    pub fn as_written(&self) -> &str {
        self.source.as_deref().unwrap_or(&self.raw)
    }

    /// The text of a text command (type, say, done, note, point, open,
    /// task add, el_type).
    pub fn text(&self) -> Option<&str> {
        match &self.args {
            Args::Text { text } | Args::TaskAdd { text } => Some(text),
            Args::Element { text: Some(t), .. } => Some(t),
            _ => None,
        }
    }

    pub fn keys(&self) -> &[String] {
        match &self.args {
            Args::Keys { keys } => keys,
            _ => &[],
        }
    }

    /// `hold`/`release` key name ("mouse" for the mouse button, "all").
    pub fn key(&self) -> Option<&str> {
        match &self.args {
            Args::Key { key, .. } => Some(key),
            _ => None,
        }
    }

    pub fn element(&self) -> Option<&Element> {
        match &self.args {
            Args::Element { element, .. } => Some(element),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rejected {
    pub raw: String,
    pub reason: String,
    pub index: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    Command(Command),
    Rejected(Rejected),
}

impl Parsed {
    pub fn raw(&self) -> &str {
        match self {
            Parsed::Command(c) => &c.raw,
            Parsed::Rejected(r) => &r.raw,
        }
    }
    pub fn command(&self) -> Option<&Command> {
        match self {
            Parsed::Command(c) => Some(c),
            Parsed::Rejected(_) => None,
        }
    }
    pub fn rejected(&self) -> Option<&Rejected> {
        match self {
            Parsed::Rejected(r) => Some(r),
            Parsed::Command(_) => None,
        }
    }
}

/// Double-quoted, with the escapes `unquote` (and the Swift parser) read.
pub fn quote(text: &str) -> String {
    let s = text.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\t', "\\t");
    format!("\"{s}\"")
}

/// The element's visible name: title, label, placeholder, then id.
pub fn element_name(el: &Element) -> String {
    for k in ["title", "label", "placeholder", "id"] {
        if let Some(Value::String(v)) = el.get(k) {
            let t = v.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    String::new()
}

/// AXButton -> button, AXTextField -> textfield.
pub fn element_role(el: &Element) -> String {
    let r = match el.get("role") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(Value::Bool(false)) => String::new(),
        Some(other) => other.to_string(),
    };
    let r = r.strip_prefix("AX").unwrap_or(&r).to_lowercase();
    if r.is_empty() { "element".into() } else { r }
}

/// What an element id stands for: `button "Send"` (name capped at 80
/// characters), or "" for other commands. Untrusted app text.
pub fn element_text(cmd: &Command) -> String {
    if !ELEMENT_REF_VERBS.contains(&cmd.verb.as_str()) {
        return String::new();
    }
    let Some(el) = cmd.element() else { return String::new() };
    if el.is_empty() {
        return String::new();
    }
    let name = element_name(el);
    let mut out = element_role(el);
    if !name.is_empty() {
        out.push(' ');
        out.push_str(&quote(take_chars(&name, 80)));
    }
    out
}

/// The line plus what an element id stands for: `press #12 (button "Send")`.
pub fn describe_command(cmd: &Command) -> String {
    let what = element_text(cmd);
    if what.is_empty() { cmd.raw.clone() } else { format!("{} ({})", cmd.raw, what) }
}

fn smart_translate(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '“' | '”' | '„' => '"',
            '‘' | '’' => '\'',
            c => c,
        })
        .collect()
}

fn is_quote(c: char) -> bool {
    c == '"' || c == '\''
}

fn first_last(s: &str) -> Option<(char, char)> {
    let mut it = s.chars();
    let first = it.next()?;
    let last = s.chars().next_back()?;
    Some((first, last))
}

/// A string of at least two characters that starts and ends with the same quote.
fn is_quoted(s: &str) -> bool {
    char_len(s) >= 2 && first_last(s).is_some_and(|(a, b)| is_quote(a) && a == b)
}

pub fn unquote(text: &str) -> String {
    let s = text.trim();
    if is_quoted(s) {
        let chars: Vec<char> = s.chars().collect();
        let inner = &chars[1..chars.len() - 1];
        let mut out = String::new();
        let mut i = 0;
        while i < inner.len() {
            let ch = inner[i];
            if ch == '\\' && i + 1 < inner.len() {
                let nxt = inner[i + 1];
                match nxt {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    '\\' => out.push('\\'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                i += 2;
                continue;
            }
            out.push(ch);
            i += 1;
        }
        return out;
    }
    s.to_string()
}

/// True when `text` opens a quote that never closes (a cut-off line).
fn unterminated_quote(text: &str) -> bool {
    let s: Vec<char> = text.trim().chars().collect();
    if s.is_empty() || !is_quote(s[0]) {
        return false;
    }
    let mut i = 1;
    while i < s.len() {
        if s[i] == '\\' {
            i += 2;
            continue;
        }
        if s[i] == s[0] {
            return false;
        }
        i += 1;
    }
    true
}

fn clean(line: &str) -> String {
    let s = smart_translate(line);
    let s = s.trim();
    let s = RE_PREFIX.replace(s, "");
    let s = s.trim_end_matches('`').trim();
    // click(10, 20) / click 10,20 -> click 10 20
    RE_CALL.replace(s, "$1 $2").into_owned()
}

fn nums(tokens: &[&str], n: usize) -> Option<Vec<i64>> {
    if tokens.len() < n {
        return None;
    }
    let mut out = Vec::with_capacity(n);
    for t in &tokens[..n] {
        if !RE_NUM_FULL.is_match(t) {
            return None;
        }
        let value: f64 = t.parse().ok()?;
        if !(-(2f64.powi(31))..=2f64.powi(31) - 1.0).contains(&value) {
            return None;
        }
        out.push(py_round_int(value));
    }
    Some(out)
}

/// An optional quoted label after a point: Some("") when absent, None when
/// the tail is not one short quoted string.
fn label(tail: &str) -> Option<String> {
    let mut tail = tail.trim();
    if let Some(rest) = tail.strip_prefix(':') {
        tail = rest.trim();
    }
    if tail.is_empty() {
        return Some(String::new());
    }
    if !is_quoted(tail) {
        return None;
    }
    let text = py_split(&unquote(tail)).join(" ");
    if char_len(&text) > MAX_LABEL_CHARS || !is_printable(&text) {
        return None;
    }
    Some(text)
}

fn first_upper(word: &str) -> bool {
    word.chars().next().is_some_and(|c| c.is_uppercase())
}

fn split_tokens(rest: &str) -> Vec<&str> {
    RE_SPLIT.split(rest).filter(|t| !t.is_empty()).collect()
}

struct Ctx<'a> {
    raw: &'a str,
    index: usize,
    width: Option<i64>,
    height: Option<i64>,
}

impl Ctx<'_> {
    fn bad(&self, reason: impl Into<String>) -> Option<Parsed> {
        Some(Parsed::Rejected(Rejected { raw: self.raw.to_string(), reason: reason.into(), index: self.index }))
    }
    fn ok(&self, verb: &str, args: Args) -> Option<Parsed> {
        Some(Parsed::Command(Command::new(verb, args, self.raw, self.index)))
    }
    fn in_bounds(&self, x: i64, y: i64) -> bool {
        match (self.width, self.height) {
            (Some(w), Some(h)) => 0 <= x && x < w && 0 <= y && y < h,
            _ => x >= 0 && y >= 0,
        }
    }
}

fn element_line(
    cx: &Ctx,
    verb: &str,
    verb_raw: &str,
    verb_word: &str,
    rest: &str,
    elements: Option<&dyn ElementLookup>,
) -> Option<Parsed> {
    let Some(m) = RE_ELEMENT.captures(rest) else {
        return if first_upper(verb_word) { None } else { cx.bad(format!("{verb} needs #N (an element id from the table)")) };
    };
    let n: i64 = m[1].parse().unwrap_or(0);
    let mut tail = m[2].trim().to_string();
    if !(1..=MAX_ELEMENT_ID).contains(&n) {
        return cx.bad(format!("no element #{n} in the table"));
    }
    let mut text: Option<String> = None;
    let mut lab: Option<String> = None;
    let kind;
    if verb == "point" {
        match label(&tail) {
            Some(l) => lab = Some(l),
            None => return cx.bad("point #N takes an optional quoted label: point #N \"label\""),
        }
        kind = "el_point";
    } else if verb == "press" || verb == "click" {
        if verb_raw == "rightclick" || verb_raw == "right_click" || !tail.is_empty() {
            return cx.bad("press #N takes no options; use coordinates for right or multiple clicks");
        }
        kind = "el_press";
    } else if verb == "focus" {
        if !tail.is_empty() {
            return cx.bad("focus #N takes no options");
        }
        kind = "el_focus";
    } else {
        if let Some(r) = tail.strip_prefix(':') {
            tail = r.trim().to_string();
        }
        if !is_quoted(&tail) {
            return cx.bad("type #N needs quoted text: type #N \"text\"");
        }
        let t = unquote(&tail);
        if t.is_empty() {
            return cx.bad("type needs text");
        }
        if char_len(&t) > MAX_TYPE_CHARS {
            return cx.bad(format!("type text longer than {MAX_TYPE_CHARS} chars"));
        }
        text = Some(t);
        kind = "el_type";
    }
    let Some(elements) = elements else {
        return cx.bad("no element table this turn; use coordinates");
    };
    let Some(el) = elements.element(n) else {
        return cx.bad(format!("no element #{n} in the table"));
    };
    if kind != "el_focus" && kind != "el_point" && el.get("enabled") == Some(&Value::Bool(false)) {
        return cx.bad(format!("element #{n} is disabled"));
    }
    let table = elements.table_id().map(str::to_string);
    let (line, args) = if kind == "el_point" {
        let l = lab.unwrap_or_default();
        let shown = if l.is_empty() { take_chars(&element_name(el), MAX_LABEL_CHARS).to_string() } else { l.clone() };
        let line = format!("point #{n}") + &(if l.is_empty() { String::new() } else { format!(" {}", quote(&l)) });
        (line, Args::Element { el: n, element: el.clone(), table, text: None, label: Some(shown) })
    } else if let Some(t) = text {
        (format!("type #{n} {}", quote(&t)), Args::Element { el: n, element: el.clone(), table, text: Some(t), label: None })
    } else {
        let word = if kind == "el_focus" { "focus" } else { "press" };
        (format!("{word} #{n}"), Args::Element { el: n, element: el.clone(), table, text: None, label: None })
    };
    let source = if cx.raw != line { Some(cx.raw.to_string()) } else { None };
    Some(Parsed::Command(Command { verb: kind.into(), args, raw: line, index: cx.index, source }))
}

fn ink_line(cx: &Ctx, verb: &str, rest: &str) -> Option<Parsed> {
    if verb == "clear" {
        return if rest.is_empty() { cx.ok("clear", Args::None) } else { None };
    }
    let tokens = split_tokens(rest);
    if tokens.is_empty() || !RE_NUM_PREFIX.is_match(tokens[0]) {
        return None;
    }
    let n = match verb {
        "circle" => 3,
        _ => 4,
    };
    let v = match nums(&tokens, n) {
        Some(v) if tokens.len() == n => v,
        _ => {
            return cx.bad(match verb {
                "circle" => "circle needs X Y R",
                "arrow" => "arrow needs X1 Y1 X2 Y2",
                _ => "highlight needs X Y W H",
            });
        }
    };
    match verb {
        "circle" => {
            if !cx.in_bounds(v[0], v[1]) {
                return cx.bad(format!("circle centre {},{} outside screenshot", v[0], v[1]));
            }
            if v[2] <= 0 {
                return cx.bad("circle needs a positive R");
            }
            cx.ok("circle", Args::Circle { x: v[0], y: v[1], r: v[2] })
        }
        "arrow" => {
            if !(cx.in_bounds(v[0], v[1]) && cx.in_bounds(v[2], v[3])) {
                return cx.bad("arrow point outside screenshot");
            }
            if (v[0], v[1]) == (v[2], v[3]) {
                return cx.bad("arrow needs two different points");
            }
            cx.ok("arrow", Args::Line { x1: v[0], y1: v[1], x2: v[2], y2: v[3] })
        }
        _ => {
            if !cx.in_bounds(v[0], v[1]) {
                return cx.bad(format!("highlight corner {},{} outside screenshot", v[0], v[1]));
            }
            if v[2] <= 0 || v[3] <= 0 {
                return cx.bad("highlight needs positive W H");
            }
            cx.ok("highlight", Args::Rect { x: v[0], y: v[1], w: v[2], h: v[3] })
        }
    }
}

/// Options for `parse_line`.
#[derive(Default, Clone, Copy)]
pub struct LineOpts<'a> {
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub index: usize,
    /// The element table the model was shown this turn. Without it, element
    /// lines are rejected so the model falls back to coordinates.
    pub elements: Option<&'a dyn ElementLookup>,
}

impl<'a> LineOpts<'a> {
    pub fn size(width: i64, height: i64) -> Self {
        LineOpts { width: Some(width), height: Some(height), ..Default::default() }
    }
}

/// Parse one line. None for blank lines and prose.
pub fn parse_line(line: &str, opts: LineOpts) -> Option<Parsed> {
    let s = clean(line);
    if s.is_empty() || s.starts_with('#') || s.starts_with("//") {
        return None;
    }
    let m = RE_VERB.captures(&s)?;
    let verb_word = m.get(1).unwrap().as_str();
    let mut rest = m.get(2).unwrap().as_str().trim().to_string();
    let verb_raw = verb_word.to_lowercase();
    let mut verb = VERB_ALIASES.iter().find(|(a, _)| *a == verb_raw).map(|(_, v)| v.to_string()).unwrap_or(verb_raw.clone());
    if !VERBS.contains(&verb.as_str()) {
        return None;
    }
    let cx = Ctx { raw: &s, index: opts.index, width: opts.width, height: opts.height };

    if verb == "ink" {
        let sub = RE_VERB.captures(&rest);
        match sub {
            Some(sub) if INK_VERBS.contains(&sub[1].to_lowercase().as_str()) => {
                let v = sub[1].to_lowercase();
                let r = sub[2].trim().to_string();
                verb = v;
                rest = r;
            }
            _ => {
                return if first_upper(verb_word) { None } else { cx.bad("ink needs circle, arrow, highlight or clear") };
            }
        }
    }

    if verb == "focus" || (["press", "click", "type", "point"].contains(&verb.as_str()) && rest.starts_with('#')) {
        return element_line(&cx, &verb, &verb_raw, verb_word, &rest, opts.elements);
    }

    if verb == "point" && RE_NUM_PREFIX.is_match(&rest) {
        let pm = RE_POINT_XY.captures(&rest);
        let xy = pm.as_ref().and_then(|pm| nums(&[pm.get(1).unwrap().as_str(), pm.get(2).unwrap().as_str()], 2));
        let Some(xy) = xy else {
            return cx.bad("point needs X Y: point X Y \"label\"");
        };
        if !cx.in_bounds(xy[0], xy[1]) {
            return cx.bad(format!("point {},{} outside screenshot", xy[0], xy[1]));
        }
        let Some(lab) = label(pm.unwrap().get(3).unwrap().as_str()) else {
            return cx.bad("point X Y takes an optional quoted label: point X Y \"label\"");
        };
        return cx.ok("point_at", Args::PointAt { x: xy[0], y: xy[1], label: lab });
    }

    if INK_VERBS.contains(&verb.as_str()) {
        return ink_line(&cx, &verb, &rest);
    }

    if STRING_VERBS.contains(&verb.as_str()) {
        let quoted = is_quoted(&rest);
        if !quoted && first_upper(verb_word) {
            return None; // "Type the query into..." is prose, not a command
        }
        if let Some(r) = rest.strip_prefix(':') {
            rest = r.trim().to_string();
        }
        if unterminated_quote(&rest) {
            return cx.bad("unterminated quoted string");
        }
        let text = unquote(&rest);
        if verb == "type" && text.is_empty() {
            return cx.bad("type needs text");
        }
        if verb == "type" && char_len(&text) > MAX_TYPE_CHARS {
            return cx.bad(format!("type text longer than {MAX_TYPE_CHARS} chars"));
        }
        if verb == "point" && !(!text.trim().is_empty() && char_len(&text) <= MAX_POINT_CHARS && is_printable(&text)) {
            return cx.bad(format!("point needs one short instruction (1-{MAX_POINT_CHARS} printable chars)"));
        }
        if verb == "open" && !(!text.trim().is_empty() && char_len(&text) <= MAX_OPEN_CHARS && is_printable(&text)) {
            return cx.bad(format!("open needs an app, folder or web address (1-{MAX_OPEN_CHARS} printable chars)"));
        }
        return cx.ok(&verb, Args::Text { text });
    }

    let tokens = split_tokens(&rest);
    let starts_num = tokens.first().is_some_and(|t| RE_NUM_PREFIX.is_match(t));

    match verb.as_str() {
        "move" | "double" => {
            let Some(xy) = nums(&tokens, 2) else {
                return if starts_num { cx.bad(format!("{verb} needs X Y")) } else { None };
            };
            if !cx.in_bounds(xy[0], xy[1]) {
                return cx.bad(format!("point {},{} outside screenshot", xy[0], xy[1]));
            }
            cx.ok(&verb, Args::Xy { x: xy[0], y: xy[1] })
        }
        "click" => {
            let Some(xy) = nums(&tokens, 2) else {
                return if starts_num { cx.bad("click needs X Y") } else { None };
            };
            if !cx.in_bounds(xy[0], xy[1]) {
                return cx.bad(format!("point {},{} outside screenshot", xy[0], xy[1]));
            }
            let mut button = if verb_raw == "rightclick" || verb_raw == "right_click" { "right" } else { "left" }.to_string();
            let mut count = 1;
            for t in &tokens[2..] {
                let tl = t.to_lowercase();
                if ["left", "right", "middle"].contains(&tl.as_str()) {
                    button = tl;
                } else if RE_CLICK_COUNT.is_match(&tl) {
                    count = tl[1..].parse().unwrap_or(1);
                } else {
                    return cx.bad(format!("unknown click option {}", py_repr(t)));
                }
            }
            if !(1..=3).contains(&count) {
                return cx.bad("click count must be 1-3");
            }
            cx.ok("click", Args::Click { x: xy[0], y: xy[1], button, count })
        }
        "drag" => {
            let Some(v) = nums(&tokens, 4) else { return cx.bad("drag needs X1 Y1 X2 Y2") };
            if !(cx.in_bounds(v[0], v[1]) && cx.in_bounds(v[2], v[3])) {
                return cx.bad("drag point outside screenshot");
            }
            cx.ok("drag", Args::Line { x1: v[0], y1: v[1], x2: v[2], y2: v[3] })
        }
        "scroll" => {
            let Some(v) = nums(&tokens, 4) else { return cx.bad("scroll needs X Y DX DY") };
            if !cx.in_bounds(v[0], v[1]) {
                return cx.bad("scroll point outside screenshot");
            }
            cx.ok("scroll", Args::Scroll { x: v[0], y: v[1], dx: v[2], dy: v[3] })
        }
        "inspect" => {
            let Some(v) = nums(&tokens, 4) else { return cx.bad("inspect needs X Y W H") };
            if v[2] <= 0 || v[3] <= 0 {
                return cx.bad("inspect needs positive W H");
            }
            cx.ok("inspect", Args::Rect { x: v[0], y: v[1], w: v[2], h: v[3] })
        }
        "press" => {
            if tokens.is_empty() {
                return cx.bad("press needs KEY[+KEY]");
            }
            let combo = if rest.contains('+') { parse_combo(&rest.replace(' ', "")) } else { parse_combo(tokens[0]) };
            match combo {
                Some(keys) => cx.ok("press", Args::Keys { keys }),
                None => cx.bad(format!("unknown key in {}", py_repr(&rest))),
            }
        }
        "hold" | "release" => {
            if tokens.is_empty() {
                return cx.bad(format!("{verb} needs KEY"));
            }
            if tokens[0].to_lowercase() == "mouse" {
                let button = tokens.get(1).map(|t| t.to_lowercase()).unwrap_or_else(|| "left".into());
                if !["left", "right", "middle"].contains(&button.as_str()) {
                    return cx.bad(format!("unknown mouse button {}", py_repr(tokens[1])));
                }
                return cx.ok(&verb, Args::Key { key: "mouse".into(), modifier: Some(false), button: Some(button) });
            }
            match normalize_key(tokens[0]) {
                Some(key) => {
                    let modifier = is_modifier(&key);
                    cx.ok(&verb, Args::Key { key, modifier: Some(modifier), button: None })
                }
                None => {
                    if verb == "release" && tokens[0].to_lowercase() == "all" {
                        return cx.ok("release", Args::Key { key: "all".into(), modifier: None, button: None });
                    }
                    cx.bad(format!("unknown key {}", py_repr(tokens[0])))
                }
            }
        }
        "wait" => {
            let Some(v) = nums(&tokens, 1) else { return cx.bad("wait needs MS") };
            if !(0..=MAX_WAIT_MS).contains(&v[0]) {
                return cx.bad(format!("wait must be 0-{MAX_WAIT_MS} ms"));
            }
            cx.ok("wait", Args::Wait { ms: v[0] })
        }
        "task" => {
            let (sub, tail) = match rest.split_once(' ') {
                Some((a, b)) => (a.to_lowercase(), b.to_string()),
                None => (rest.to_lowercase(), String::new()),
            };
            if sub == "add" {
                if unterminated_quote(&tail) {
                    return cx.bad("unterminated quoted string");
                }
                let text = unquote(&tail);
                if text.is_empty() {
                    return cx.bad("task add needs text");
                }
                return cx.ok("task", Args::TaskAdd { text });
            }
            if sub == "activate" || sub == "done" {
                let tid = tail.trim().trim_matches('"');
                if !RE_TASK_ID.is_match(tid) {
                    return cx.bad(format!("task {sub} needs a numeric ID"));
                }
                return cx.ok("task", Args::TaskRef { op: sub, id: tid.parse().unwrap_or(0) });
            }
            cx.bad("task needs add|activate|done")
        }
        _ => None,
    }
}

// ---------------------------------------------------------------- coordinates
// "pixels": screenshot pixels (the grammar's native space). "norm1000": a
// 0-1000 grid over the screenshot, which Gemini models use whatever the
// prompt says. Grid lines are validated on the grid, then converted to the
// frame's pixels and rewritten, so the gate, the logs and the client only
// ever see pixels.
pub const PIXELS: &str = "pixels";
pub const NORM1000: &str = "norm1000";
pub const COORDINATE_SPACES: [&str; 2] = [PIXELS, NORM1000];
pub const GRID: i64 = 1000;

/// 0-1000 grid -> [0, size - 1] pixels (same rule as Gemini computer use).
pub fn grid_to_px(value: i64, size: i64) -> i64 {
    let v = value.clamp(0, GRID - 1);
    ((v as f64 / GRID as f64 * size as f64) as i64).clamp(0, (size - 1).max(0))
}

/// A width or height on the grid -> pixels, at least 1.
pub fn grid_len_to_px(value: i64, size: i64) -> i64 {
    py_round_int(value.clamp(0, GRID) as f64 / GRID as f64 * size as f64).max(1)
}

/// Canonical line for a coordinate command (used after a coordinate change).
pub fn format_command(cmd: &Command) -> String {
    match (&cmd.args, cmd.verb.as_str()) {
        (Args::Xy { x, y }, v) => format!("{v} {x} {y}"),
        (Args::Click { x, y, button, count }, _) => {
            let tail = format!(" {button}") + &(if *count > 1 { format!(" x{count}") } else { String::new() });
            format!("click {x} {y}{tail}")
        }
        (Args::Line { x1, y1, x2, y2 }, v) => format!("{v} {x1} {y1} {x2} {y2}"),
        (Args::Scroll { x, y, dx, dy }, _) => format!("scroll {x} {y} {dx} {dy}"),
        (Args::Rect { x, y, w, h }, v) => format!("{v} {x} {y} {w} {h}"),
        (Args::PointAt { x, y, label }, _) => {
            format!("point {x} {y}") + &(if label.is_empty() { String::new() } else { format!(" {}", quote(label)) })
        }
        (Args::Circle { x, y, r }, _) => format!("circle {x} {y} {r}"),
        _ => cmd.raw.clone(),
    }
}

/// Convert a command written on the 0-1000 grid to frame pixels. Scroll
/// amounts stay as they are; a circle's radius scales by the mean size.
pub fn grid_to_frame(cmd: &Command, width: i64, height: i64) -> Command {
    if !COORD_VERBS.contains(&cmd.verb.as_str()) {
        return cmd.clone();
    }
    let gx = |v: i64| grid_to_px(v, width);
    let gy = |v: i64| grid_to_px(v, height);
    let args = match &cmd.args {
        Args::Xy { x, y } => Args::Xy { x: gx(*x), y: gy(*y) },
        Args::Click { x, y, button, count } => Args::Click { x: gx(*x), y: gy(*y), button: button.clone(), count: *count },
        Args::Line { x1, y1, x2, y2 } => Args::Line { x1: gx(*x1), y1: gy(*y1), x2: gx(*x2), y2: gy(*y2) },
        Args::Scroll { x, y, dx, dy } => Args::Scroll { x: gx(*x), y: gy(*y), dx: *dx, dy: *dy },
        Args::Rect { x, y, w, h } => {
            Args::Rect { x: gx(*x), y: gy(*y), w: grid_len_to_px(*w, width), h: grid_len_to_px(*h, height) }
        }
        Args::PointAt { x, y, label } => Args::PointAt { x: gx(*x), y: gy(*y), label: label.clone() },
        Args::Circle { x, y, r } => {
            Args::Circle { x: gx(*x), y: gy(*y), r: grid_len_to_px(*r, py_round_int((width + height) as f64 / 2.0)) }
        }
        other => other.clone(),
    };
    let mut out = Command { verb: cmd.verb.clone(), args, raw: cmd.raw.clone(), index: cmd.index, source: Some(cmd.raw.clone()) };
    out.raw = format_command(&out);
    out
}

/// Feed streamed text; get complete, validated commands back immediately.
/// With `space = norm1000` the model's numbers are read on a 0-1000 grid and
/// converted to the frame size.
pub struct LineParser<'a> {
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub buffer: String,
    pub count: usize,
    pub in_fence: bool,
    pub prose: Vec<String>,
    pub space: String,
    pub elements: Option<&'a dyn ElementLookup>,
}

impl<'a> LineParser<'a> {
    pub fn new(width: Option<i64>, height: Option<i64>, space: &str, elements: Option<&'a dyn ElementLookup>) -> Result<Self> {
        if !COORDINATE_SPACES.contains(&space) {
            return Err(Error::value(format!("unknown coordinate space {}; use one of ('pixels', 'norm1000')", py_repr(space))));
        }
        if space == NORM1000 && !matches!((width, height), (Some(w), Some(h)) if w > 0 && h > 0) {
            // Without the frame size, grid points cannot be converted and
            // would reach the client as if they were pixels.
            let f = |v: Option<i64>| v.map(|x| x.to_string()).unwrap_or_else(|| "None".into());
            return Err(Error::value(format!("{NORM1000} needs the frame width and height, got {}x{}", f(width), f(height))));
        }
        Ok(LineParser {
            width,
            height,
            buffer: String::new(),
            count: 0,
            in_fence: false,
            prose: Vec::new(),
            space: space.to_string(),
            elements,
        })
    }

    pub fn pixels(width: Option<i64>, height: Option<i64>) -> Self {
        Self::new(width, height, PIXELS, None).expect("pixels parser")
    }

    pub fn feed(&mut self, chunk: &str) -> Vec<Parsed> {
        self.buffer.push_str(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buffer.find('\n') {
            let line = self.buffer[..pos].to_string();
            self.buffer.drain(..=pos);
            for part in unglue(&line) {
                out.extend(self.line(part));
            }
        }
        out
    }

    pub fn flush(&mut self) -> Vec<Parsed> {
        let line = std::mem::take(&mut self.buffer);
        if line.trim().is_empty() { Vec::new() } else { unglue(&line).into_iter().flat_map(|p| self.line(p)).collect() }
    }

    fn line(&mut self, line: &str) -> Vec<Parsed> {
        let stripped = line.trim().to_string();
        let mut line = line.to_string();
        if stripped.starts_with("```") {
            self.in_fence = !self.in_fence;
            let rest = stripped.trim_start_matches('`').trim().to_string();
            // ```text  -> language tag, ignore; ```click 1 2``` -> command
            if rest.is_empty() || (RE_FENCE_TAG.is_match(&rest) && !VERBS.contains(&rest.to_lowercase().as_str())) {
                return Vec::new();
            }
            line = rest;
        }
        let p = if self.space == NORM1000 {
            // Validate on the grid (0..1000 inclusive), then convert.
            let opts = LineOpts { width: Some(GRID + 1), height: Some(GRID + 1), index: self.count, elements: self.elements };
            match parse_line(&line, opts) {
                Some(Parsed::Command(c)) => {
                    Some(Parsed::Command(grid_to_frame(&c, self.width.unwrap_or(1), self.height.unwrap_or(1))))
                }
                other => other,
            }
        } else {
            parse_line(&line, LineOpts { width: self.width, height: self.height, index: self.count, elements: self.elements })
        };
        match p {
            None => {
                if !stripped.is_empty() {
                    self.prose.push(stripped);
                }
                Vec::new()
            }
            Some(p) => {
                self.count += 1;
                vec![p]
            }
        }
    }
}

/// Split lines a model glued together without a newline: after a closing
/// quote (`open "Slack"say "Hi"` -> `open "Slack"`, `say "Hi"`, or the rest
/// would become part of the quoted text), after a number (`wait 7000press
/// return`) and after a key name (`press returntype "x"`).
pub fn unglue(line: &str) -> Vec<&str> {
    unglue_quotes(line).into_iter().flat_map(unglue_bare).collect()
}

/// Lines whose arguments are numbers and key names only, so a verb right
/// behind a digit or a key name cannot be part of them.
const BARE_ARG_VERBS: &[&str] =
    &["move", "click", "double", "drag", "scroll", "wait", "press", "hold", "release", "inspect", "focus"];
/// Key names a model glues the next verb to (`press returnwait 500`).
const GLUE_KEYS: &[&str] = &[
    "return",
    "enter",
    "tab",
    "escape",
    "space",
    "delete",
    "backspace",
    "up",
    "down",
    "left",
    "right",
    "pageup",
    "pagedown",
    "home",
    "end",
];

/// `wait 7000press return` -> `wait 7000`, `press return`; `press returntype
/// "x"` -> `press return`, `type "x"`. Only on lines of bare arguments, and
/// only where a whole verb follows.
fn unglue_bare(line: &str) -> Vec<&str> {
    let first = line.trim_start().split([' ', '"']).next().unwrap_or("");
    if !BARE_ARG_VERBS.contains(&first) {
        return vec![line];
    }
    // The arguments are bare up to the first quote; what follows belongs to the glued verb.
    let bare_end = line.find('"').unwrap_or(line.len());
    let lower = line.to_ascii_lowercase();
    let mut parts = Vec::new();
    let mut start = 0;
    for (i, _) in line.char_indices().skip(1).take_while(|(i, _)| *i < bare_end) {
        if i <= start {
            continue;
        }
        let rest = &line[i..];
        let Some(verb) = VERBS.iter().filter(|v| rest.starts_with(**v)).max_by_key(|v| v.len()) else { continue };
        let after = &rest[verb.len()..];
        if !(after.is_empty() || after.starts_with(' ') || after.starts_with('"')) {
            continue;
        }
        let before = &lower[start..i];
        let digit = before.ends_with(|c: char| c.is_ascii_digit());
        let key = GLUE_KEYS.iter().any(|k| {
            before.ends_with(k)
                && before[..before.len() - k.len()].ends_with([' ', '+'])
                && before.trim_start().starts_with("press ")
        });
        if digit || key {
            parts.push(&line[start..i]);
            start = i;
        }
    }
    parts.push(&line[start..]);
    parts
}

fn unglue_quotes(line: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quotes = 0;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => {
                quotes += 1;
                let rest = &line[i + 1..];
                let verb = rest.split([' ', '"']).next().unwrap_or("");
                let after = rest.get(verb.len()..).unwrap_or("");
                if quotes % 2 == 0
                    && VERBS.contains(&verb)
                    && (after.is_empty() || after.starts_with(' ') || after.starts_with('"'))
                {
                    parts.push(&line[start..=i]);
                    start = i + 1;
                    quotes = 0;
                }
            }
            _ => {}
        }
    }
    parts.push(&line[start..]);
    parts
}

pub fn parse_all(
    text: &str,
    width: Option<i64>,
    height: Option<i64>,
    space: &str,
    elements: Option<&dyn ElementLookup>,
) -> Result<Vec<Parsed>> {
    let mut p = LineParser::new(width, height, space, elements)?;
    let mut out = p.feed(text);
    out.extend(p.flush());
    Ok(out)
}

/// The space a planner writes coordinates in: `override_` (config) when it
/// names a space, else the provider's own space, else pixels.
pub fn coordinate_space(provider_space: &str, override_: Option<&str>) -> Result<String> {
    if let Some(o) = override_ {
        if o != "auto" && !o.is_empty() {
            if !COORDINATE_SPACES.contains(&o) {
                return Err(Error::value(format!(
                    "unknown coordinate space {}; use auto or one of ('pixels', 'norm1000')",
                    py_repr(o)
                )));
            }
            return Ok(o.to_string());
        }
    }
    Ok(if COORDINATE_SPACES.contains(&provider_space) { provider_space } else { PIXELS }.to_string())
}

/// Convention by model id, for adapters that serve many vendors' models.
pub fn model_space(model: &str) -> &'static str {
    if model.to_lowercase().contains("gemini") { NORM1000 } else { PIXELS }
}
