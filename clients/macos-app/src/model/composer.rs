//! The composer: one slim capsule at the top of the screen holding the
//! draft, a mic and (while working) Stop, and a smaller activity pill below
//! it only while something is happening. Placement, what the page may
//! ask for, and what the pill says. Pure and unit tested.

use serde_json::Value;

use super::flow::{Action, End, Ending, Feedback};

/// Editor size (points), its gap below the visible top and the side margin
/// it keeps on a narrow screen.
pub const WIDTH: f64 = 300.0;
pub const HEIGHT: f64 = 40.0;
/// The composer's width as it starts to open (and ends folding): the
/// capsule the launch arrow melts into.
pub const START_WIDTH: f64 = 40.0;
pub const TOP: f64 = 12.0;
/// Clear room round the capsule's top and sides, inside the panel: the
/// hover close button sits over the capsule's corner and would be cut off
/// at the panel's edge without it.
pub const MARGIN: f64 = 6.0;
/// The panel's full width: the capsule and its margin either side.
pub const PANEL_WIDTH: f64 = WIDTH + 2.0 * MARGIN;
pub const SIDES: f64 = 24.0;
/// The pill row below the editor: its gap and height.
pub const PILL_GAP: f64 = 6.0;
pub const PILL_HEIGHT: f64 = 24.0;
/// The cursor's slot, a round well at the left end of the capsule: its
/// diameter and its gap to the capsule's edge (the page lays out the same
/// numbers, so the overlay can find the slot without asking it).
pub const SLOT_SIZE: f64 = 30.0;
pub const SLOT_INSET: f64 = 5.0;
/// Longest request the page may send.
pub const MAX_TEXT: usize = 4000;

/// Panel height with or without the pill row.
pub fn height(pill: bool) -> f64 {
    MARGIN + if pill { HEIGHT + PILL_GAP + PILL_HEIGHT } else { HEIGHT }
}

/// How open the capsule is (0 folded, 1 open) at `u` (0..1) through an
/// open or a close. A close is the open played backwards: it holds, then
/// folds faster and faster into the capsule the arrow leaves from.
pub fn fold(u: f64, opening: bool) -> f64 {
    let u = u.clamp(0.0, 1.0);
    if opening { 1.0 - (1.0 - u).powi(3) } else { 1.0 - u.powi(3) }
}

/// The panel frame `[x, y, w, h]` (Cocoa, y up) for a screen's visible
/// frame: centred, the capsule `TOP` below the visible top, no wider than
/// the visible width minus `SIDES`. The top edge stays put whatever `h` is.
pub fn place(visible: [f64; 4], h: f64) -> [f64; 4] {
    let [vx, vy, vw, vh] = visible;
    let w = PANEL_WIDTH.min(vw - SIDES).max(0.0);
    [(vx + vw / 2.0 - w / 2.0).round(), (vy + vh - (TOP - MARGIN) - h).round(), w, h]
}

/// The glass behind the editor and the pill, in the panel's view
/// (y up, origin bottom-left) for a panel `w` wide: the editor at the top,
/// the pill (when `pill_w` is given) centred below it.
pub fn surfaces(w: f64, pill_w: Option<f64>) -> ([f64; 4], Option<[f64; 4]>) {
    let total = height(pill_w.is_some());
    let inner = (w - 2.0 * MARGIN).max(0.0);
    let shell = [MARGIN, total - MARGIN - HEIGHT, inner, HEIGHT];
    let pill = pill_w.map(|p| {
        let p = p.clamp(PILL_HEIGHT.min(inner), inner);
        [((w - p) / 2.0).round(), 0.0, p, PILL_HEIGHT]
    });
    (shell, pill)
}

/// The slot's middle in Quartz global points (y down) and the capsule's
/// middle and bottom, for a panel `frame` (Cocoa, y up) on a main screen
/// `main_h` tall. `width` is the page's own width: the panel narrows while
/// it opens, but the page keeps its width and stays centred.
pub fn slot_home(frame: [f64; 4], width: f64, main_h: f64) -> ((f64, f64), f64, f64) {
    let [x, y, w, h] = frame;
    let mid_x = x + w / 2.0;
    let top = main_h - (y + h);
    let capsule = top + MARGIN;
    ((mid_x - width / 2.0 + MARGIN + SLOT_INSET + SLOT_SIZE / 2.0, capsule + HEIGHT / 2.0), mid_x, capsule + HEIGHT)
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
    /// The pill's width in points, for the glass behind it.
    Pill(f64),
    /// The pill's button after a run ended: carry on, or ask again.
    Continue,
    Retry,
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
        "pill" => {
            let w = msg.get("w")?.as_f64()?;
            (w > 0.0 && w <= WIDTH).then_some(Cmd::Pill(w))
        }
        "pillAct" => match msg.get("id")?.as_str()? {
            "continue" => Some(Cmd::Continue),
            "retry" => Some(Cmd::Retry),
            _ => None,
        },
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
    /// Text typed during a run was added to it or queued.
    pub feedback: Option<Feedback>,
    /// How the last run ended, when it did not finish.
    pub ending: Option<Ending>,
    /// Tasks waiting behind the running one.
    pub waiting: usize,
}

/// The control on the pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillControl {
    None,
    /// End voice.
    End,
    /// Continue or Retry.
    Act(Action),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pill {
    pub text: String,
    pub control: PillControl,
    /// Error or approval: shown in the notice colour.
    pub notice: bool,
    /// A run ended or text was taken: said quietly, not as a problem.
    pub calm: bool,
}

impl Activity {
    /// Stop shows while a request is queued or running.
    pub fn busy(&self) -> bool {
        self.queued || self.working.is_some() || self.phase.is_some() || self.approval.is_some()
    }

    /// The pill, or none when there is nothing to say. Error or approval
    /// first, then Listening, Connecting, then the current action.
    pub fn pill(&self) -> Option<Pill> {
        let pill = |text: String, control, notice| Some(Pill { text, control, notice, calm: false });
        let calm = |text: String, control| Some(Pill { text, control, notice: false, calm: true });
        if let Some(e) = self.error.as_ref().filter(|e| !e.is_empty()) {
            return pill(e.clone(), PillControl::None, true);
        }
        if let Some(a) = &self.approval {
            return pill(format!("Waiting for you: {a}"), PillControl::None, true);
        }
        if let Some(f) = self.feedback {
            return calm(f.text(), PillControl::None);
        }
        if self.listening {
            return pill("Listening".into(), PillControl::End, false);
        }
        if let Some(e) = &self.ending {
            let control = e.action().map_or(PillControl::None, PillControl::Act);
            if matches!(e.end, End::Failed(_)) {
                return pill(e.line(), control, true);
            }
            return calm(e.line(), control);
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
        assert_eq!(place(v, height(false)), [600.0, 945.0 - 12.0 - 40.0, 312.0, 46.0]);
        let tall = place(v, height(true));
        assert_eq!(tall[3], 6.0 + 40.0 + 6.0 + 24.0);
        assert_eq!(tall[1] + tall[3], 945.0 - TOP + MARGIN, "growing keeps the top edge");
        assert_eq!(tall[0], 600.0);
    }

    #[test]
    fn clamps_to_narrow_screens_and_negative_origins() {
        let p = place([-800.0, -300.0, 300.0, 600.0], HEIGHT);
        assert_eq!(p[2], 276.0);
        assert_eq!(p[0], -800.0 + 12.0);
        assert_eq!(p[1] + p[3], -300.0 + 600.0 - TOP + MARGIN);
        assert_eq!(place([0.0, 0.0, 10.0, 100.0], HEIGHT)[2], 0.0);
    }

    #[test]
    fn glass_sits_behind_the_editor_and_the_centred_pill() {
        let (shell, pill) = surfaces(400.0, None);
        assert_eq!((shell, pill), ([6.0, 0.0, 388.0, 40.0], None));
        let (shell, pill) = surfaces(400.0, Some(180.0));
        assert_eq!(shell, [6.0, 30.0, 388.0, 40.0]);
        assert_eq!(pill, Some([110.0, 0.0, 180.0, 24.0]));
        assert_eq!(surfaces(300.0, Some(900.0)).1, Some([6.0, 0.0, 288.0, 24.0]));
    }

    #[test]
    fn the_slot_is_where_the_page_lays_it_out() {
        // Panel on a 982 pt main screen, 12 pt below a 945 pt visible top.
        let frame = place([0.0, 0.0, 1512.0, 945.0], height(false));
        let (centre, mid, bottom) = slot_home(frame, PANEL_WIDTH, 982.0);
        assert_eq!(centre, (606.0 + 5.0 + 15.0, 37.0 + 12.0 + 20.0));
        assert_eq!((mid, bottom), (756.0, 37.0 + 12.0 + 40.0));
        // The page is as wide as the shell's full size, whatever the panel is
        // now: opening, the panel is narrow and centred, the slot stays put.
        let narrow = [756.0 - START_WIDTH / 2.0, frame[1], START_WIDTH, frame[3]];
        assert_eq!(slot_home(narrow, PANEL_WIDTH, 982.0).0, centre);
        // The pill row grows the panel downward: the slot keeps its place.
        let tall = [frame[0], frame[1] - PILL_GAP - PILL_HEIGHT, PANEL_WIDTH, height(true)];
        assert_eq!(slot_home(tall, PANEL_WIDTH, 982.0).0, centre);
    }

    #[test]
    fn closing_is_opening_played_backwards() {
        for i in 0..=20 {
            let u = i as f64 / 20.0;
            assert!((fold(u, false) - fold(1.0 - u, true)).abs() < 1e-12);
        }
        assert_eq!((fold(0.0, true), fold(1.0, true), fold(0.0, false), fold(1.0, false)), (0.0, 1.0, 1.0, 0.0));
        assert!(fold(0.2, false) > 0.99, "a close holds at first");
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
        for (a, c) in [("ready", Cmd::Ready), ("talk", Cmd::Talk), ("stop", Cmd::Stop), ("hide", Cmd::Hide)] {
            assert_eq!(parse(&json!({ "action": a })), Some(c));
        }
        for a in
            ["menu", "lines", "quit", "set", "saveKey", "open", "accept", "permission", "finish", "replay", "demo", "copy", ""]
        {
            assert_eq!(parse(&json!({ "action": a, "key": "mode", "value": "drive" })), None, "{a}");
        }
        assert_eq!(parse(&json!("ask")), None);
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

    #[test]
    fn coworker_lines_are_calm_and_come_in_order() {
        use crate::model::flow::{End, Ending};
        let busy = Activity { working: Some("Pressing Search".into()), ..Activity::default() };
        let added = Activity { feedback: Some(Feedback::Steered), ..busy.clone() };
        let p = added.pill().unwrap();
        assert_eq!((p.text.as_str(), p.calm, p.notice), ("Added", true, false), "over the working line");
        let queued = Activity { feedback: Some(Feedback::Queued(Some(2))), waiting: 2, ..busy.clone() };
        assert_eq!(queued.pill().unwrap().text, "Queued · 2nd");
        let approval = Activity { approval: Some("Send".into()), ..added };
        assert!(approval.pill().unwrap().text.starts_with("Waiting for you"), "a question outranks the thanks");
        let ending = |end, task: Option<&str>| Activity {
            ending: Some(Ending { end, task: task.map(String::from) }),
            ..Activity::default()
        };
        let stuck = ending(End::Stuck, Some("4")).pill().unwrap();
        assert_eq!(
            (stuck.text.as_str(), stuck.control, stuck.calm),
            ("Got stuck — tell me how to go on", PillControl::None, true)
        );
        let late = ending(End::OutOfTime, Some("4")).pill().unwrap();
        assert_eq!((late.text.as_str(), late.control), ("Ran out of time — Continue?", PillControl::Act(Action::Continue)));
        let failed = ending(End::Failed("The model did not answer".into()), None).pill().unwrap();
        assert_eq!((failed.control, failed.notice, failed.calm), (PillControl::Act(Action::Retry), true, false));
        assert_eq!(ending(End::Declined, None).pill().unwrap().text, "Cancelled — you said no");
        let talking = Activity { listening: true, ..ending(End::Stuck, None) };
        assert_eq!(talking.pill().unwrap().text, "Listening", "voice first, then the ending again");
    }

    #[test]
    fn the_pill_button_can_only_continue_or_retry() {
        assert_eq!(parse(&json!({"action": "pillAct", "id": "continue"})), Some(Cmd::Continue));
        assert_eq!(parse(&json!({"action": "pillAct", "id": "retry"})), Some(Cmd::Retry));
        for id in [json!("quit"), json!(3), Value::Null] {
            assert_eq!(parse(&json!({"action": "pillAct", "id": id})), None);
        }
        assert_eq!(parse(&json!({"action": "pillAct"})), None);
    }
}
