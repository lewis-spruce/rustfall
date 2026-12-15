//! The composer: a small editor at the top of the screen, with a mic and a
//! Stop button, and an activity pill below it. Placement, what the page may
//! ask for, and what the pill says. Pure and unit tested.

use serde_json::Value;

/// Editor size (points), its gap below the visible top and the side margin
/// it keeps on a narrow screen.
pub const WIDTH: f64 = 400.0;
pub const HEIGHT: f64 = 58.0;
pub const TOP: f64 = 12.0;
pub const SIDES: f64 = 24.0;
/// Each extra line of a long draft; the editor grows to `MAX_LINES`, then scrolls.
pub const LINE: f64 = 24.0;
pub const MAX_LINES: u8 = 3;
/// The pill row below the editor: its gap and height.
pub const PILL_GAP: f64 = 6.0;
pub const PILL_HEIGHT: f64 = 28.0;
/// Longest request the page may send.
pub const MAX_TEXT: usize = 4000;

/// Panel height for a draft of `lines` lines, with or without the pill row.
pub fn height(lines: u8, pill: bool) -> f64 {
    let editor = HEIGHT + LINE * f64::from(lines.clamp(1, MAX_LINES) - 1);
    if pill { editor + PILL_GAP + PILL_HEIGHT } else { editor }
}

/// The panel frame `[x, y, w, h]` (Cocoa, y up) for a screen's visible
/// frame: centred, `TOP` below the visible top, no wider than the visible
/// width minus `SIDES`. The top edge stays put whatever `h` is.
pub fn place(visible: [f64; 4], h: f64) -> [f64; 4] {
    let [vx, vy, vw, vh] = visible;
    let w = WIDTH.min(vw - SIDES).max(0.0);
    [(vx + vw / 2.0 - w / 2.0).round(), (vy + vh - TOP - h).round(), w, h]
}

/// The glass behind the editor and the pill, in the panel's view
/// (y up, origin bottom-left) for a panel `w` wide: the editor at the top,
/// the pill (when `pill_w` is given) centred below it.
pub fn surfaces(w: f64, lines: u8, pill_w: Option<f64>) -> ([f64; 4], Option<[f64; 4]>) {
    let editor = height(lines, false);
    let total = height(lines, pill_w.is_some());
    let shell = [0.0, total - editor, w, editor];
    let pill = pill_w.map(|p| {
        let p = p.clamp(PILL_HEIGHT, w);
        [((w - p) / 2.0).round(), 0.0, p, PILL_HEIGHT]
    });
    (shell, pill)
}

/// What the composer page may ask for. Anything else is dropped.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// The page loaded: render it again.
    Ready,
    Ask(String),
    /// Mic button or the pill's End: start or end listening.
    Talk,
    Stop,
    /// Escape: hide, keeping the draft.
    Hide,
    /// The "…" button: the History / Settings / Stop / Quit menu.
    Menu,
    /// The draft now takes this many lines (1 to `MAX_LINES`).
    Lines(u8),
    /// The pill's width in points, for the glass behind it.
    Pill(f64),
}

/// Parse one action from the composer page.
pub fn parse(msg: &Value) -> Option<Cmd> {
    match msg.get("action")?.as_str()? {
        "ready" => Some(Cmd::Ready),
        "ask" => {
            let text = msg.get("text")?.as_str()?;
            let composing = msg.get("composing").and_then(Value::as_bool).unwrap_or(false);
            submit(text, composing).map(Cmd::Ask)
        }
        "talk" => Some(Cmd::Talk),
        "stop" => Some(Cmd::Stop),
        "hide" => Some(Cmd::Hide),
        "menu" => Some(Cmd::Menu),
        "lines" => {
            let n = msg.get("n")?.as_u64()?;
            (1..=u64::from(MAX_LINES)).contains(&n).then_some(Cmd::Lines(n as u8))
        }
        "pill" => {
            let w = msg.get("w")?.as_f64()?;
            (w > 0.0 && w <= WIDTH).then_some(Cmd::Pill(w))
        }
        _ => None,
    }
}

/// The request to send, if any: never while an input method is composing,
/// never blank, never longer than `MAX_TEXT`.
pub fn submit(text: &str, composing: bool) -> Option<String> {
    let t = text.trim();
    (!composing && !t.is_empty() && t.chars().count() <= MAX_TEXT).then(|| t.to_string())
}

/// What the composer shows besides the draft.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Activity {
    pub listening: bool,
    /// A request waits for the session.
    pub queued: bool,
    pub connecting: bool,
    /// Acting: the short current action (may be empty).
    pub working: Option<String>,
    /// Another busy phase in a word (Thinking, Paused).
    pub phase: Option<String>,
    pub dry_run: bool,
    /// Waiting for an approval: its summary.
    pub approval: Option<String>,
    pub error: Option<String>,
}

/// The control on the pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillControl {
    None,
    /// End voice.
    End,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pill {
    pub text: String,
    pub control: PillControl,
    /// Error or approval: shown in the notice colour.
    pub notice: bool,
}

impl Activity {
    /// Stop shows while a request is queued or running.
    pub fn busy(&self) -> bool {
        self.queued || self.working.is_some() || self.phase.is_some() || self.approval.is_some()
    }

    /// The pill, or none when there is nothing to say. Error or approval
    /// first, then Listening, Connecting, then the current action.
    pub fn pill(&self) -> Option<Pill> {
        let pill = |text: String, control, notice| Some(Pill { text, control, notice });
        if let Some(e) = self.error.as_ref().filter(|e| !e.is_empty()) {
            return pill(e.clone(), PillControl::None, true);
        }
        if let Some(a) = &self.approval {
            return pill(format!("Waiting for you: {a}"), PillControl::None, true);
        }
        if self.listening {
            return pill("Listening".into(), PillControl::End, false);
        }
        if self.connecting && self.queued {
            return pill("Connecting".into(), PillControl::None, false);
        }
        let head = if self.dry_run { "Dry run" } else { "Working" };
        let text = match (&self.working, &self.phase) {
            (Some(l), _) if l.is_empty() || l == "Working" => head.to_string(),
            (Some(l), _) => format!("{head}: {l}"),
            (None, Some(p)) if self.dry_run => format!("Dry run: {p}"),
            (None, Some(p)) => p.clone(),
            (None, None) => return None,
        };
        pill(text, PillControl::None, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn centred_below_the_visible_top_and_top_anchored() {
        // 1512 x 982 screen, 37 pt menu bar: visible frame [0, 0, 1512, 945].
        let v = [0.0, 0.0, 1512.0, 945.0];
        assert_eq!(place(v, height(1, false)), [556.0, 945.0 - 12.0 - 58.0, 400.0, 58.0]);
        let tall = place(v, height(3, true));
        assert_eq!(tall[3], 58.0 + 48.0 + 6.0 + 28.0);
        assert_eq!(tall[1] + tall[3], 945.0 - TOP, "growing keeps the top edge");
        assert_eq!(tall[0], 556.0);
        assert_eq!(height(9, false), height(3, false));
        assert_eq!(height(0, false), HEIGHT);
    }

    #[test]
    fn clamps_to_narrow_screens_and_negative_origins() {
        let p = place([-800.0, -300.0, 300.0, 600.0], HEIGHT);
        assert_eq!(p[2], 276.0);
        assert_eq!(p[0], -800.0 + 12.0);
        assert_eq!(p[1] + p[3], -300.0 + 600.0 - TOP);
        assert_eq!(place([0.0, 0.0, 10.0, 100.0], HEIGHT)[2], 0.0);
    }

    #[test]
    fn glass_sits_behind_the_editor_and_the_centred_pill() {
        let (shell, pill) = surfaces(400.0, 1, None);
        assert_eq!((shell, pill), ([0.0, 0.0, 400.0, 58.0], None));
        let (shell, pill) = surfaces(400.0, 2, Some(180.0));
        assert_eq!(shell, [0.0, 34.0, 400.0, 82.0]);
        assert_eq!(pill, Some([110.0, 0.0, 180.0, 28.0]));
        assert_eq!(surfaces(300.0, 1, Some(900.0)).1, Some([0.0, 0.0, 300.0, 28.0]));
    }

    #[test]
    fn submit_ignores_blank_composing_and_oversized_text() {
        assert_eq!(submit("  open Mail \n", false), Some("open Mail".into()));
        assert_eq!(submit(" \n\t", false), None);
        assert_eq!(submit("にほん", true), None);
        assert_eq!(submit(&"a".repeat(MAX_TEXT), false).map(|s| s.len()), Some(MAX_TEXT));
        assert_eq!(submit(&"a".repeat(MAX_TEXT + 1), false), None);
    }

    #[test]
    fn only_the_composer_actions_pass() {
        assert_eq!(parse(&json!({"action": "ask", "text": "scroll down"})), Some(Cmd::Ask("scroll down".into())));
        assert_eq!(parse(&json!({"action": "ask", "text": "x", "composing": true})), None);
        assert_eq!(parse(&json!({"action": "ask", "text": 5})), None);
        assert_eq!(parse(&json!({"action": "ask"})), None);
        for (a, c) in [("ready", Cmd::Ready), ("talk", Cmd::Talk), ("stop", Cmd::Stop), ("hide", Cmd::Hide), ("menu", Cmd::Menu)]
        {
            assert_eq!(parse(&json!({ "action": a })), Some(c));
        }
        for a in ["quit", "set", "saveKey", "open", "accept", "permission", "finish", "replay", "demo", "copy", ""] {
            assert_eq!(parse(&json!({ "action": a, "key": "mode", "value": "drive" })), None, "{a}");
        }
        assert_eq!(parse(&json!("ask")), None);
        assert_eq!(parse(&json!({"action": "lines", "n": 2})), Some(Cmd::Lines(2)));
        for n in [json!(0), json!(4), json!(-1), json!(1.5), json!("2"), Value::Null] {
            assert_eq!(parse(&json!({"action": "lines", "n": n})), None);
        }
        assert_eq!(parse(&json!({"action": "pill", "w": 180.5})), Some(Cmd::Pill(180.5)));
        for w in [json!(0), json!(-3), json!(WIDTH + 1.0), json!("90"), Value::Null] {
            assert_eq!(parse(&json!({"action": "pill", "w": w})), None);
        }
    }

    #[test]
    fn pill_says_one_thing_in_order() {
        let idle = Activity::default();
        assert_eq!(idle.pill(), None);
        assert!(!idle.busy());
        let text = |a: &Activity| a.pill().map(|p| p.text);
        let working = Activity { working: Some("Pressing Search".into()), ..idle.clone() };
        assert_eq!(text(&working), Some("Working: Pressing Search".into()));
        assert!(working.busy());
        let dry = Activity { dry_run: true, ..working.clone() };
        assert_eq!(text(&dry), Some("Dry run: Pressing Search".into()));
        assert_eq!(text(&Activity { working: Some(String::new()), ..idle.clone() }), Some("Working".into()));
        let thinking = Activity { phase: Some("Thinking".into()), ..idle.clone() };
        assert_eq!(text(&thinking), Some("Thinking".into()));
        assert!(thinking.busy());
        assert_eq!(text(&Activity { dry_run: true, ..thinking }), Some("Dry run: Thinking".into()));
        let queued = Activity { queued: true, connecting: true, ..idle.clone() };
        assert_eq!(text(&queued), Some("Connecting".into()));
        assert!(queued.busy());
        assert_eq!(text(&Activity { connecting: true, ..idle.clone() }), None, "connecting with nothing asked is quiet");
        let listening = Activity { listening: true, ..queued.clone() };
        let p = listening.pill().unwrap();
        assert_eq!((p.text.as_str(), p.control, p.notice), ("Listening", PillControl::End, false));
        let approval = Activity { approval: Some("Send the email".into()), ..listening.clone() };
        let p = approval.pill().unwrap();
        assert_eq!((p.text.as_str(), p.notice), ("Waiting for you: Send the email", true));
        let error = Activity { error: Some("Microphone unavailable".into()), ..approval };
        assert_eq!(text(&error), Some("Microphone unavailable".into()));
    }
}
