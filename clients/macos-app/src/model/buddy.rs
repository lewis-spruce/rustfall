//! The companion: where the Ember cursor is, what it says, the label and
//! confirmation pills and Guide marks. Positions are Quartz global points
//! (y down). Advanced at 60 Hz by the overlay; pure and unit tested.
//! Ported from `BuddyModel.swift` and `Flight.swift`.

use crate::cursors;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum State {
    #[default]
    Idle,
    Listening,
    Thinking,
    Working,
    Waiting,
    Paused,
    Error,
    Done,
}

impl State {
    /// One mapping from protocol labels.
    pub fn from_label(label: &str) -> State {
        match label {
            "Listening" => State::Listening,
            "Thinking" => State::Thinking,
            "Working" => State::Working,
            "Paused" => State::Paused,
            "Waiting for you" => State::Waiting,
            _ => State::Idle,
        }
    }
    pub fn word(self) -> &'static str {
        match self {
            State::Idle => "",
            State::Listening => "Listening",
            State::Thinking => "Thinking",
            State::Working => "Working",
            State::Waiting => "Waiting for you",
            State::Paused => "Paused",
            State::Error => "Error",
            State::Done => "Done",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Listening => "listening",
            State::Thinking => "thinking",
            State::Working => "working",
            State::Waiting => "waiting",
            State::Paused => "paused",
            State::Error => "error",
            State::Done => "done",
        }
    }
}

// ------------------------------------------------------------- Ember cursor

/// Logical size of the Ember cursor (points).
pub const CURSOR_SIZE: f64 = cursors::SIZE as f64;

/// Top-left of the cursor image so its hotspot sits exactly on `target`.
pub fn ember_origin(target: (f64, f64)) -> (f64, f64) {
    (target.0 - cursors::HOTSPOT.0 as f64, target.1 - cursors::HOTSPOT.1 as f64)
}

/// Which PNG to use for a backing scale factor: 1x, 2x or 3x.
pub fn ember_index(backing_scale: f64) -> usize {
    if backing_scale > 2.0 {
        2
    } else if backing_scale > 1.0 {
        1
    } else {
        0
    }
}

pub fn ember_png(backing_scale: f64) -> &'static [u8] {
    cursors::EMBER[ember_index(backing_scale)]
}

// ------------------------------------------------------------------ flight

/// A flight from S to T: a quadratic Bezier that arcs up the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Flight {
    pub start: (f64, f64),
    pub control: (f64, f64),
    pub end: (f64, f64),
    pub duration: f64,
    pub start_time: f64,
}

impl Flight {
    pub fn plan(s: (f64, f64), t: (f64, f64), at: f64) -> Flight {
        let (dx, dy) = (t.0 - s.0, t.1 - s.1);
        let d = dx.hypot(dy).max(0.001);
        let mid = ((s.0 + t.0) / 2.0, (s.1 + t.1) / 2.0);
        let mut n = (-dy / d, dx / d);
        if n.1 > 0.0 || (n.1 == 0.0 && n.0 > 0.0) {
            n = (-n.0, -n.1);
        }
        let lift = (d * 0.22).min(110.0);
        Flight {
            start: s,
            control: (mid.0 + n.0 * lift, mid.1 + n.1 * lift),
            end: t,
            // A hand's pace: a short hop in ~0.26 s, across the screen in
            // ~0.42 s, inside the session's travel wait (Pace::HUMAN, 0.45 s).
            duration: (d / 2600.0).clamp(0.26, 0.42),
            start_time: at,
        }
    }

    /// Speed up, then settle onto the target, like a hand.
    fn ease(u: f64) -> f64 {
        if u < 0.5 { 4.0 * u * u * u } else { 1.0 - (-2.0 * u + 2.0).powi(3) / 2.0 }
    }

    /// Fading particles behind the cursor at `t`: (point, strength 0..1),
    /// newest first. Empty once the flight has landed and the tail caught up.
    pub fn trail(&self, t: f64) -> Vec<((f64, f64), f64)> {
        const N: usize = 9;
        const STEP: f64 = 0.011;
        (1..=N)
            .map(|i| (t - i as f64 * STEP, 1.0 - i as f64 / (N + 1) as f64))
            .filter(|(at, _)| *at > self.start_time && *at < self.start_time + self.duration)
            .map(|(at, k)| (self.point(at), k))
            .collect()
    }

    pub fn finished(&self, t: f64) -> bool {
        t >= self.start_time + self.duration
    }

    pub fn point(&self, t: f64) -> (f64, f64) {
        let u = ((t - self.start_time) / self.duration).clamp(0.0, 1.0);
        let e = Self::ease(u);
        let (a, b, c) = ((1.0 - e) * (1.0 - e), 2.0 * (1.0 - e) * e, e * e);
        (a * self.start.0 + b * self.control.0 + c * self.end.0, a * self.start.1 + b * self.control.1 + c * self.end.1)
    }
}

// ------------------------------------------------------------------- model

#[derive(Debug, Clone, PartialEq)]
pub struct Bubble {
    pub text: String,
    pub start: f64,
    /// A live transcript stays until replaced; a `say` fades.
    pub transcript: bool,
}

impl Bubble {
    pub fn expired(&self, t: f64) -> bool {
        let words = self.text.split_whitespace().count() as f64;
        !self.transcript && t > self.start + 3.9 + 0.04 * words
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Confirm {
    pub id: String,
    pub summary: String,
    pub total: f64,
    pub start: f64,
}

impl Confirm {
    pub fn remaining(&self, t: f64) -> f64 {
        (self.total - (t - self.start)).max(0.0)
    }
}

/// A Guide mark: a point (with label), circle, arrow or highlight.
#[derive(Debug, Clone, PartialEq)]
pub struct Mark {
    /// point | circle | arrow | highlight
    pub kind: &'static str,
    pub rect: [f64; 4],
    pub label: Option<String>,
    pub until: f64,
}

/// What the overlay must pass on after a step.
#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    /// The user's (or the timeout's) answer to a confirmation.
    Confirm { id: String, approved: bool },
    /// The Stop button on the label pill.
    Stop,
    /// A Dock launch landed: the composer opens (true) or the cursor is
    /// back in the Dock icon (false).
    Landed { opening: bool },
}

/// The big cursor between the Dock icon and the composer: it leaves the
/// icon when the composer opens and flies back in when it closes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Launch {
    pub flight: Flight,
    /// Arrow height in points at the start and at the end.
    pub sizes: (f64, f64),
    pub opening: bool,
}

/// The composer's fold into its capsule (ui/composer.rs ANIM_SECONDS).
pub const FOLD_SECONDS: f64 = 0.3;

impl Launch {
    pub const SECONDS: f64 = 0.68;

    pub fn new(from: (f64, f64), to: (f64, f64), sizes: (f64, f64), opening: bool, at: f64) -> Launch {
        // Closing waits for the composer to fold into its capsule first.
        let at = if opening { at } else { at + FOLD_SECONDS };
        let mut flight = Flight::plan(from, to, at);
        flight.duration = Self::SECONDS;
        Launch { flight, sizes, opening }
    }

    /// Progress 0..1 at `t`, eased like the path.
    pub fn progress(&self, t: f64) -> f64 {
        Flight::ease(((t - self.flight.start_time) / self.flight.duration).clamp(0.0, 1.0))
    }

    /// Arrow height at `t`.
    pub fn size(&self, t: f64) -> f64 {
        let k = self.progress(t);
        self.sizes.0 + (self.sizes.1 - self.sizes.0) * k
    }

    /// Tilt in degrees at `t`: leans into the climb, level on landing; a
    /// little wobble reads as depth.
    pub fn tilt(&self, t: f64) -> f64 {
        let k = self.progress(t);
        let lean = if self.opening { -24.0 } else { 18.0 };
        lean * (std::f64::consts::PI * k).sin()
    }

    /// Raw time progress 0..1 (before easing).
    fn raw(&self, t: f64) -> f64 {
        ((t - self.flight.start_time) / self.flight.duration).clamp(0.0, 1.0)
    }

    /// Whether anything is drawn yet (a closing launch waits for the fold).
    pub fn started(&self, t: f64) -> bool {
        t >= self.flight.start_time
    }

    /// How far the arrow has become the composer's capsule, 0..1: at the end
    /// of an opening, at the start of a closing.
    pub fn morph(&self, t: f64) -> f64 {
        let smooth = |a: f64, b: f64, x: f64| {
            let u = ((x - a) / (b - a)).clamp(0.0, 1.0);
            u * u * (3.0 - 2.0 * u)
        };
        let u = self.raw(t);
        if self.opening { smooth(0.7, 1.0, u) } else { 1.0 - smooth(0.0, 0.3, u) }
    }

    /// Squash and stretch along the motion: (stretch factor >= 1, heading
    /// in degrees). Fast in mid-flight, round at rest.
    pub fn stretch(&self, t: f64) -> (f64, f64) {
        let dt = 0.008;
        let (a, b) = (self.flight.point(t - dt), self.flight.point(t + dt));
        let (vx, vy) = ((b.0 - a.0) / (2.0 * dt), (b.1 - a.1) / (2.0 * dt));
        let (dx, dy) = (self.flight.end.0 - self.flight.start.0, self.flight.end.1 - self.flight.start.1);
        let peak = 1.9 * dx.hypot(dy) / self.flight.duration;
        let speed = if peak > 0.0 { (vx.hypot(vy) / peak).clamp(0.0, 1.0) } else { 0.0 };
        (1.0 + 0.28 * speed, vy.atan2(vx).to_degrees())
    }

    /// Fading copies behind the arrow (motion blur): (tip, size, strength),
    /// newest first.
    pub fn ghosts(&self, t: f64) -> Vec<((f64, f64), f64, f64)> {
        const N: usize = 28;
        (1..=N)
            .map(|i| (t - i as f64 * 0.0045, 1.0 - i as f64 / (N + 1) as f64))
            .filter(|(at, _)| *at > self.flight.start_time && *at < self.flight.start_time + self.flight.duration)
            .map(|(at, k)| (self.flight.point(at), self.size(at), k))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Buddy {
    pub state: State,
    pub label: String,
    pub tip: (f64, f64),
    /// The user's master switch.
    pub visible: bool,
    /// Acting on screen since the last Idle.
    pub acting: bool,
    acted_at: f64,
    pub flight: Option<Flight>,
    pub bubble: Option<Bubble>,
    pub confirm: Option<Confirm>,
    pub marks: Vec<Mark>,
    pub ripple: Option<((f64, f64), f64)>,
    pub launch: Option<Launch>,
    pub mic_level: f64,
    pub time: f64,
    reset_at: Option<f64>,
    hold_until: Option<f64>,
    out: Vec<Out>,
}

/// Where the cursor appears relative to the pointer.
pub const REST_OFFSET: (f64, f64) = (24.0, 20.0);
/// How long Guide marks stay up.
pub const GUIDE_SECONDS: f64 = 6.0;

impl Buddy {
    pub fn new(pointer: (f64, f64)) -> Buddy {
        Buddy { tip: (pointer.0 + REST_OFFSET.0, pointer.1 + REST_OFFSET.1), visible: true, ..Default::default() }
    }

    pub fn set_label(&mut self, label: &str, detail: Option<&str>) {
        let s = State::from_label(label);
        let text = match s {
            // The brain's bare "Working" before each step keeps the step's own words.
            State::Working if detail.is_none() && self.state == State::Working => self.label.clone(),
            State::Working => detail.unwrap_or(label).chars().take(28).collect(),
            State::Idle => String::new(),
            _ => label.to_string(),
        };
        self.set(s, Some(text));
    }

    pub fn set(&mut self, s: State, text: Option<String>) {
        self.state = s;
        match s {
            State::Idle => self.acting = false,
            // A label alone moves nothing on screen; a confirm needs its pill.
            State::Waiting => self.touch(),
            _ => {}
        }
        self.label = text.unwrap_or_else(|| s.word().to_string());
        self.reset_at = matches!(s, State::Error | State::Done).then_some(self.time + 4.0);
        // Never drop a pending confirmation silently: leaving Waiting answers no.
        if s != State::Waiting
            && let Some(c) = self.confirm.take()
        {
            self.out.push(Out::Confirm { id: c.id, approved: false });
        }
    }

    pub fn error(&mut self, text: &str) {
        self.set(State::Error, Some(text.chars().take(40).collect()));
    }

    pub fn say(&mut self, text: &str) {
        self.bubble = Some(Bubble { text: text.into(), start: self.time, transcript: false });
    }

    pub fn transcript(&mut self, text: &str) {
        self.bubble = Some(Bubble { text: text.into(), start: self.time, transcript: true });
    }

    pub fn request_confirm(&mut self, id: &str, summary: &str, countdown: f64) {
        self.set(State::Waiting, None);
        self.confirm = Some(Confirm { id: id.into(), summary: summary.into(), total: countdown.max(1.0), start: self.time });
    }

    pub fn answer_confirm(&mut self, approved: bool) {
        if let Some(c) = self.confirm.take() {
            self.out.push(Out::Confirm { id: c.id, approved });
            self.set(if approved { State::Working } else { State::Idle }, None);
        }
    }

    /// Fly the hotspot to a global point.
    pub fn fly(&mut self, target: (f64, f64)) {
        self.hold_until = None;
        self.touch();
        self.flight = Some(Flight::plan(self.tip, target, self.time));
    }

    /// Guide: fly there and stay, with a mark.
    pub fn point(&mut self, target: (f64, f64), mark: Option<Mark>) {
        self.fly(target);
        let d = self.flight.map_or(0.0, |f| f.duration);
        self.hold_until = Some(self.time + GUIDE_SECONDS + d);
        if let Some(m) = mark {
            self.marks.push(m);
            if self.marks.len() > 24 {
                self.marks.remove(0);
            }
        }
    }

    pub fn press_stop(&mut self) {
        self.out.push(Out::Stop);
    }

    pub fn clear_marks(&mut self) {
        self.marks.clear();
        self.hold_until = None;
    }

    /// Something happened on screen now.
    pub fn touch(&mut self) {
        self.acting = true;
        self.acted_at = self.time;
    }

    /// Seconds the cursor lingers after its last action: short once the
    /// task is over, longer while it is still thinking about the next step.
    fn linger(&self) -> f64 {
        if matches!(self.state, State::Working | State::Thinking | State::Paused) { 20.0 } else { 4.0 }
    }

    /// Drawn while a task is under way (thinking or acting), never at rest.
    pub fn shown(&self) -> bool {
        let busy = matches!(self.state, State::Thinking | State::Working);
        self.visible && (self.acting || busy || self.flight.is_some() || !self.marks.is_empty())
    }

    /// Waiting on the model: the cursor spins by the pointer.
    pub fn thinking(&self) -> bool {
        self.state == State::Thinking
    }

    /// Fly the big cursor between the Dock and the composer.
    pub fn launch(&mut self, from: (f64, f64), to: (f64, f64), sizes: (f64, f64), opening: bool) {
        self.launch = Some(Launch::new(from, to, sizes, opening, self.time));
    }

    /// One frame at time `t` with the real pointer at `pointer`.
    pub fn advance(&mut self, pointer: (f64, f64), t: f64) -> Vec<Out> {
        self.time = t;
        if let Some(l) = self.launch.filter(|l| l.flight.finished(t)) {
            self.launch = None;
            self.out.push(Out::Landed { opening: l.opening });
        }
        if let Some(f) = self.flight {
            self.tip = f.point(t);
            if f.finished(t) && self.ripple.is_none_or(|(p, _)| p != f.end) {
                self.acted_at = t;
                self.ripple = Some((f.end, t));
            }
            if f.finished(t) && f.trail(t).is_empty() {
                self.flight = None;
            }
        } else if !self.acting {
            // Hidden or thinking: wait by the pointer so the next flight starts there.
            self.tip = (pointer.0 + REST_OFFSET.0, pointer.1 + REST_OFFSET.1);
        }
        // Never left standing: hide some time after the last action.
        if self.acting
            && self.state != State::Waiting
            && self.confirm.is_none()
            && self.flight.is_none()
            && self.marks.is_empty()
            && t - self.acted_at > self.linger()
        {
            self.acting = false;
        }
        if self.reset_at.is_some_and(|r| t > r) {
            self.set(State::Idle, Some(String::new()));
        }
        if self.bubble.as_ref().is_some_and(|b| b.expired(t)) {
            self.bubble = None;
        }
        if self.confirm.as_ref().is_some_and(|c| c.remaining(t) <= 0.0) {
            self.answer_confirm(false); // time-out means no
        }
        self.marks.retain(|m| m.until > t);
        if self.ripple.is_some_and(|(_, at)| t - at > 0.6) {
            self.ripple = None;
        }
        std::mem::take(&mut self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ember_hotspot_sits_on_the_target() {
        assert_eq!(cursors::HOTSPOT, (3, 3));
        assert_eq!(ember_origin((100.0, 50.0)), (97.0, 47.0));
        let (ox, oy) = ember_origin((10.5, 20.25));
        assert_eq!((ox + 3.0, oy + 3.0), (10.5, 20.25));
        assert_eq!(CURSOR_SIZE, 32.0);
        assert_eq!([ember_index(1.0), ember_index(2.0), ember_index(3.0)], [0, 1, 2]);
        assert!(ember_png(2.0).starts_with(b"\x89PNG"));
    }

    #[test]
    fn flight_arcs_up_and_lands() {
        let f = Flight::plan((0.0, 500.0), (400.0, 500.0), 0.0);
        assert!(f.control.1 < 500.0, "arcs up the screen");
        assert_eq!(f.point(0.0), (0.0, 500.0));
        assert_eq!(f.point(f.duration), (400.0, 500.0));
        assert!((0.26..=0.42).contains(&f.duration));
        assert!(f.trail(f.start_time).is_empty());
        let mid = f.trail(f.start_time + f.duration / 2.0);
        assert!(!mid.is_empty() && mid.windows(2).all(|w| w[0].1 > w[1].1), "fades along the tail");
        assert!(f.trail(f.start_time + f.duration + 0.2).is_empty());
        let mut b = Buddy::new((0.0, 0.0));
        b.fly((300.0, 300.0));
        b.advance((0.0, 0.0), 0.01);
        b.advance((0.0, 0.0), 5.0);
        assert_eq!(b.tip, (300.0, 300.0));
        assert!(b.ripple.is_some());
    }

    #[test]
    fn confirm_times_out_as_no_and_never_drops_silently() {
        let mut b = Buddy::new((0.0, 0.0));
        b.advance((0.0, 0.0), 1.0);
        b.request_confirm("c1", "Press Search", 3.0);
        assert!(b.advance((0.0, 0.0), 2.0).is_empty());
        assert_eq!(b.advance((0.0, 0.0), 4.5), [Out::Confirm { id: "c1".into(), approved: false }]);
        b.request_confirm("c2", "Send", 3.0);
        b.set_label("Thinking", None);
        assert_eq!(b.advance((0.0, 0.0), 4.6), [Out::Confirm { id: "c2".into(), approved: false }]);
        b.request_confirm("c3", "Send", 3.0);
        b.answer_confirm(true);
        assert_eq!(b.state, State::Working);
        assert_eq!(b.advance((0.0, 0.0), 4.7), [Out::Confirm { id: "c3".into(), approved: true }]);
    }

    #[test]
    fn labels_map_and_done_resets() {
        let mut b = Buddy::new((0.0, 0.0));
        b.set_label("Working", Some("Typing in the search field now please"));
        assert_eq!(b.state, State::Working);
        assert_eq!(b.label.chars().count(), 28);
        b.set(State::Done, None);
        b.advance((0.0, 0.0), 10.0);
        assert_eq!(b.state, State::Idle);
    }

    #[test]
    fn a_launch_shrinks_on_the_way_up_and_lands_once() {
        let mut b = Buddy::new((0.0, 0.0));
        b.launch((500.0, 1400.0), (900.0, 40.0), (64.0, 26.0), true);
        let l = b.launch.unwrap();
        assert_eq!(l.size(0.0), 64.0);
        assert!((l.size(Launch::SECONDS) - 26.0).abs() < 1e-9);
        assert!(l.tilt(Launch::SECONDS / 2.0) < -20.0, "leans into the climb");
        assert!(l.tilt(Launch::SECONDS).abs() < 1e-6, "level on landing");
        assert_eq!(l.morph(0.1), 0.0, "an arrow on the way");
        assert_eq!(l.morph(Launch::SECONDS), 1.0, "the composer's capsule on landing");
        assert!(l.stretch(Launch::SECONDS / 2.0).0 > 1.15, "stretched mid-flight");
        assert!(l.stretch(0.0).0 < 1.05, "round at rest");
        assert!(!l.ghosts(Launch::SECONDS / 2.0).is_empty() && l.ghosts(0.0).is_empty());
        assert!(b.advance((0.0, 0.0), 0.3).is_empty());
        assert_eq!(b.advance((0.0, 0.0), 0.7), [Out::Landed { opening: true }]);
        assert!(b.advance((0.0, 0.0), 0.8).is_empty() && b.launch.is_none());
        b.launch((900.0, 40.0), (500.0, 1400.0), (26.0, 64.0), false);
        let l = b.launch.unwrap();
        assert!(!l.started(0.8 + FOLD_SECONDS / 2.0), "waits for the fold");
        assert_eq!(l.morph(l.flight.start_time), 1.0, "leaves as the capsule");
    }

    #[test]
    fn shown_only_while_acting() {
        let mut b = Buddy::new((0.0, 0.0));
        b.advance((100.0, 100.0), 1.0);
        assert!(!b.shown(), "idle stays hidden");
        assert_eq!(b.tip, (100.0 + REST_OFFSET.0, 100.0 + REST_OFFSET.1));
        b.advance((200.0, 200.0), 1.1);
        assert_eq!(b.tip, (200.0 + REST_OFFSET.0, 200.0 + REST_OFFSET.1), "waits by the pointer");
        for s in [State::Listening, State::Done, State::Error] {
            b.set(s, None);
            assert!(!b.shown(), "{s:?} with nothing on screen stays hidden");
        }
        b.set(State::Thinking, None);
        assert!(b.shown(), "thinking spins from the moment the request goes");
        b.advance((210.0, 200.0), 1.2);
        assert_eq!(b.tip, (210.0 + REST_OFFSET.0, 200.0 + REST_OFFSET.1), "and stays by the pointer");
        b.set(State::Idle, None);
        b.fly((500.0, 500.0));
        assert!(b.shown());
        assert_eq!(b.flight.map(|f| f.start), Some((210.0 + REST_OFFSET.0, 200.0 + REST_OFFSET.1)));
        b.advance((0.0, 0.0), 5.0);
        assert!(b.shown());
        assert_eq!(b.tip, (500.0, 500.0), "stays where it acted, no trailing");
        b.set(State::Done, None);
        b.advance((0.0, 0.0), 6.0);
        assert!(b.shown(), "the done badge follows the action");
        b.advance((0.0, 0.0), 10.5);
        assert_eq!(b.state, State::Idle);
        assert!(!b.shown(), "back to idle hides it");
        b.set(State::Thinking, None);
        b.set_label("Working", None);
        assert!(b.shown(), "no gap between thinking and the first step");
        b.set(State::Working, Some("Pressing cmd+l".into()));
        b.set_label("Working", None);
        assert_eq!(b.label, "Pressing cmd+l", "the next step's bare label keeps the words");
        b.fly((300.0, 300.0));
        b.advance((0.0, 0.0), 12.0);
        b.set(State::Listening, None);
        b.advance((0.0, 0.0), 15.0);
        assert!(b.shown());
        b.advance((0.0, 0.0), 16.5);
        assert!(!b.shown(), "never left standing after the task");
        b.set(State::Working, Some("Pressing cmd+l".into()));
        b.touch();
        assert!(b.shown(), "an action with no point still shows where it is");
        b.fly((300.0, 300.0));
        b.visible = false;
        assert!(!b.shown(), "the setting is the master switch");
    }
}
