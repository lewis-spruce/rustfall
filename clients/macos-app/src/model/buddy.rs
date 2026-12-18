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
    /// Moves like a hand: one sweep to `reach` of the way, then a correction.
    pub human: bool,
    pub reach: f64,
    /// An idle drift while the model thinks: no click when it lands.
    pub drift: bool,
}

impl Flight {
    /// A work flight that moves like a person's pointer: its time from
    /// distance (as the session's travel wait reckons it), landing a little
    /// short or past, then settling.
    pub fn human(s: (f64, f64), t: (f64, f64), at: f64) -> Flight {
        use rustfall_client_core::human::{Rng, Style, move_seconds};
        let mut f = Flight::plan(s, t, at);
        let d = (t.0 - s.0).hypot(t.1 - s.1);
        let mut rng = Rng::seeded(&format!("{:.0},{:.0},{:.0},{:.0}", s.0, s.1, t.0, t.1));
        f.duration = move_seconds(d, 30.0, Style::Natural).max(0.12);
        f.human = true;
        f.reach = rng.range(0.94, 1.05);
        // A gentler arc than the launch flights.
        f.control = (f.control.0 * 0.5 + (s.0 + t.0) / 4.0, f.control.1 * 0.5 + (s.1 + t.1) / 4.0);
        f
    }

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
            human: false,
            reach: 1.0,
            drift: false,
        }
    }

    /// A hand's move: a smooth sweep to `reach`, then a small correction.
    fn sweep(&self, u: f64) -> f64 {
        let mj = |v: f64| 10.0 * v.powi(3) - 15.0 * v.powi(4) + 6.0 * v.powi(5);
        if u >= 1.0 {
            1.0
        } else if u < 0.78 {
            self.reach * mj(u / 0.78)
        } else {
            self.reach + (1.0 - self.reach) * mj((u - 0.78) / 0.22)
        }
    }

    /// Speed up, then settle onto the target, like a hand.
    fn ease(u: f64) -> f64 {
        if u < 0.5 { 4.0 * u * u * u } else { 1.0 - (-2.0 * u + 2.0).powi(3) / 2.0 }
    }

    /// Fading particles behind the cursor at `t`: (point, strength 0..1),
    /// newest first. Empty once the flight has landed and the tail caught up.
    pub fn trail(&self, t: f64) -> Vec<((f64, f64), f64)> {
        if self.drift {
            return Vec::new();
        }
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
        let e = if self.human { self.sweep(u) } else { Self::ease(u) };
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
    /// A hop between the composer's slot and a point on screen: the same
    /// glow and smear, but no capsule to melt into.
    pub hop: bool,
    /// The landing was reported (once), whether or not the arrow still fades.
    pub landed: bool,
}

/// The composer's fold into its capsule (ui/composer.rs ANIM_SECONDS).
pub const FOLD_SECONDS: f64 = 0.3;
/// Seconds the cursor takes to shrink away in its slot as the composer
/// starts to fold: the open's grow-in, backwards and quicker.
pub const VANISH: f64 = 0.14;

impl Launch {
    /// Up out of the Dock icon to the composer, or back down into it.
    pub const SECONDS: f64 = 0.34;

    pub fn new(from: (f64, f64), to: (f64, f64), sizes: (f64, f64), opening: bool, at: f64) -> Launch {
        // Closing waits for the composer to fold into its capsule first.
        let at = if opening { at } else { at + FOLD_SECONDS };
        let mut flight = Flight::plan(from, to, at);
        flight.duration = Self::SECONDS;
        Launch { flight, sizes, opening, hop: false, landed: false }
    }

    /// The cursor popping out of its slot (`out`) or flying back into it.
    pub fn hop(flight: Flight, sizes: (f64, f64), out: bool) -> Launch {
        Launch { flight, sizes, opening: out, hop: true, landed: false }
    }

    /// 0 at either end of a hop, 1 mid-flight: how far the arrow is lifted
    /// off the glass (it casts depth only while it is).
    pub fn lift(&self, t: f64) -> f64 {
        if self.hop {
            return (std::f64::consts::PI * self.raw(t)).sin().powf(0.7);
        }
        // Dock to composer: flat on the icon at the Dock end (the icon's own
        // artwork has no depth), lifted for the rest of the flight.
        let u = self.raw(t);
        let smooth = |x: f64| x * x * (3.0 - 2.0 * x);
        if self.opening { smooth((u / 0.2).clamp(0.0, 1.0)) } else { 1.0 - smooth(((u - 0.8) / 0.2).clamp(0.0, 1.0)) }
    }

    /// Seconds the arrow keeps fading over the Dock icon after it lands
    /// there, while the icon gets its own arrow back.
    pub const FADE: f64 = 0.16;

    /// Opacity of the arrow: full, then (back in the Dock) melting into the icon.
    pub fn alpha(&self, t: f64) -> f64 {
        if self.hop || self.opening {
            return 1.0;
        }
        1.0 - ((t - (self.flight.start_time + self.flight.duration)) / Self::FADE).clamp(0.0, 1.0)
    }

    /// Nothing left to draw.
    pub fn over(&self, t: f64) -> bool {
        let tail = if self.hop || self.opening { 0.0 } else { Self::FADE };
        t >= self.flight.start_time + self.flight.duration + tail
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
        let lean = match (self.hop, self.opening) {
            (true, true) => -9.0,
            (true, false) => 7.0,
            (false, true) => -24.0,
            // Down is the way up played backwards: the same lean.
            (false, false) => -24.0,
        };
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
        if self.hop {
            return 0.0;
        }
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

/// Whether the Dock tile shows the icon without its arrow: the arrow is out
/// while it flies in either direction (until it lands back in the Dock) and
/// while the composer is up with the cursor on. Never otherwise, so a launch
/// that did not happen or a composer closed some other way restores it.
pub fn dock_arrow_out(cursor_on: bool, launch: Option<&Launch>, composer_shown: bool) -> bool {
    cursor_on && (composer_shown || launch.is_some_and(|l| l.opening || !l.landed))
}

// ------------------------------------------------------------------- slot

/// How big the cursor is in the composer's slot, against the full size.
pub const SLOT_SCALE: f64 = 0.62;
/// From the arrow's tip to the middle of its body (the shape's centroid,
/// where the eye puts its middle), in drawing units.
pub const BODY: (f64, f64) = (7.3, 12.2);
/// Tip to tail height of the arrow in drawing units at full size.
pub const ARROW_HEIGHT: f64 = 24.0;
/// A task is over and nothing is left to show: the cursor out on screen
/// flies back to its slot after this long.
const END_GAP: f64 = 0.9;
/// While a task is still going (thinking about the next step, paused) the
/// cursor waits where it last acted. Only a task that has gone quiet for
/// this long without ending sends it home, so it is never stranded.
const STRANDED_GAP: f64 = 90.0;
/// A tap of the arrow while characters go in: how long, and how far down.
const TAP_SECONDS: f64 = 0.14;
const TAP_DEPTH: f64 = 2.5;

/// The tip's spot for an arrow `scale` times full size resting with the
/// middle of its body on `center`.
pub fn tip_for(center: (f64, f64), scale: f64) -> (f64, f64) {
    (center.0 - BODY.0 * scale, center.1 - BODY.1 * scale)
}

/// Where the cursor lives when it is not working: the composer's slot, in
/// Quartz global points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Home {
    /// The middle of the slot's well.
    pub center: (f64, f64),
    /// The composer's middle (x) and the bottom of its capsule (y): where
    /// a confirmation pill goes while the cursor is still at home.
    pub mid_x: f64,
    pub bottom: f64,
}

/// Where the cursor is, with a home: resting in the slot, out on screen,
/// or on its way back. Without a home (the composer is hidden) it is
/// `Away` and acts as before: by the pointer, gone when idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Perch {
    #[default]
    Away,
    Docked,
    Out,
    Returning,
}

/// The cursor's size multiplier for the landing bounce `since` seconds
/// after it settles into the slot: a dip, a small overshoot, rest.
pub fn landing(since: f64) -> f64 {
    let u = since / 0.5;
    if u >= 1.0 { 1.0 } else { 1.0 - 0.17 * (-5.5 * u).exp() * (std::f64::consts::TAU * 1.5 * u).sin() }
}

/// The multiplier while it first appears in the slot (the composer just
/// opened): grows from nothing with a soft overshoot.
pub fn appear(since: f64) -> f64 {
    let u = since / 0.55;
    if u >= 1.0 { 1.0 } else { 1.0 - (-6.0 * u).exp() * (std::f64::consts::TAU * 1.15 * u).cos() }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Buddy {
    pub state: State,
    pub label: String,
    pub tip: (f64, f64),
    /// The user's master switch.
    pub visible: bool,
    /// Fast mode: work flights are quick, to land inside the short travel wait.
    pub fast: bool,
    /// Acting on screen since the last Idle.
    pub acting: bool,
    acted_at: f64,
    pub flight: Option<Flight>,
    pub bubble: Option<Bubble>,
    pub confirm: Option<Confirm>,
    pub marks: Vec<Mark>,
    pub ripple: Option<((f64, f64), f64)>,
    pub launch: Option<Launch>,
    /// The slot, while the composer shows one.
    pub home: Option<Home>,
    pub perch: Perch,
    /// When it last settled into the slot, and how: a bounce coming back,
    /// growing in when the composer opened.
    perched_at: f64,
    arrived: bool,
    /// The composer began to fold at this time: the cursor shrinks away.
    leaving_at: Option<f64>,
    /// The decoration of a pop-out or return flight (glow, smear).
    pub hop: Option<Launch>,
    pub mic_level: f64,
    pub time: f64,
    reset_at: Option<f64>,
    typed_at: Option<f64>,
    hold_until: Option<f64>,
    /// When it may next drift a little while the model thinks, and the
    /// point it stays near (where it last acted).
    drift_at: f64,
    anchor: (f64, f64),
    out: Vec<Out>,
}

/// Seconds after its last action before the cursor starts drifting.
const DRIFT_AFTER: f64 = 2.0;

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
        // A task that just ended: the cursor out on screen heads home soon.
        if matches!(s, State::Idle | State::Done | State::Error) && self.perch == Perch::Out {
            self.acted_at = self.time;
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
        self.anchor = target;
        self.hold_until = None;
        self.touch();
        let mut flight = if matches!(self.perch, Perch::Docked | Perch::Returning) {
            Flight::plan(self.tip, target, self.time)
        } else {
            let mut f = Flight::human(self.tip, target, self.time);
            if self.fast {
                f.duration = f.duration.min(0.12);
            }
            f
        };
        if matches!(self.perch, Perch::Docked | Perch::Returning) {
            // Pops out: lifts, grows and glows in the first stretch of one
            // flight, so it still lands inside the session's travel wait.
            let from_h =
                self.hop.filter(|_| self.perch == Perch::Returning).map_or(SLOT_SCALE * ARROW_HEIGHT, |h| h.size(self.time));
            flight.duration = flight.duration.clamp(0.34, 0.42);
            self.hop = Some(Launch::hop(flight, (from_h, ARROW_HEIGHT), true));
            self.perch = Perch::Out;
        } else if self.perch == Perch::Out {
            self.hop = None;
        }
        self.flight = Some(flight);
    }

    /// Fly back into the slot: slower than the work, no click on arrival.
    fn go_home(&mut self, home: Home) {
        let to = tip_for(home.center, SLOT_SCALE);
        let mut flight = Flight::plan(self.tip, to, self.time);
        flight.duration = flight.duration.clamp(0.42, 0.55);
        self.hop = Some(Launch::hop(flight, (ARROW_HEIGHT, SLOT_SCALE * ARROW_HEIGHT), false));
        self.flight = Some(flight);
        self.perch = Perch::Returning;
    }

    /// The composer's slot: where it is now (None: hidden, or opening or
    /// closing). A cursor with no home acts as it always did.
    pub fn set_home(&mut self, home: Option<Home>) {
        let before = self.home;
        self.home = home;
        match home {
            Some(h) => {
                let tip = tip_for(h.center, SLOT_SCALE);
                match self.perch {
                    Perch::Away => {
                        self.perch = Perch::Docked;
                        self.perched_at = self.time;
                        self.leaving_at = None;
                        self.arrived = false;
                        self.acting = false;
                        self.flight = None;
                        self.tip = tip;
                    }
                    Perch::Docked => self.tip = tip,
                    Perch::Returning => {
                        if before != home
                            && let Some(f) = &mut self.flight
                        {
                            f.end = tip;
                        }
                    }
                    Perch::Out => {}
                }
            }
            None => {
                if matches!(self.perch, Perch::Docked | Perch::Returning) {
                    self.acting = false;
                    self.flight = None;
                }
                self.hop = None;
                self.perch = Perch::Away;
            }
        }
    }

    /// Resting in the slot.
    pub fn docked(&self) -> bool {
        self.perch == Perch::Docked
    }

    /// How big the arrow is drawn at `t`, against full size: the slot's size
    /// with its landing bounce while docked; the hop's own size while one
    /// runs; full size out on screen.
    pub fn scale(&self, t: f64) -> f64 {
        if let Some(h) = self.hop.filter(|h| h.started(t)) {
            return h.size(t) / ARROW_HEIGHT;
        }
        match self.perch {
            Perch::Docked => {
                let since = t - self.perched_at;
                let leave = self.leaving_at.map_or(1.0, |at| {
                    let u = ((t - at) / VANISH).clamp(0.0, 1.0);
                    1.0 - u * u * (3.0 - 2.0 * u)
                });
                SLOT_SCALE * leave * if self.arrived { landing(since) } else { appear(since) }
            }
            _ => 1.0,
        }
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

    /// Characters just went in: the arrow taps once, where it is.
    pub fn typed(&mut self) {
        self.touch();
        self.typed_at = Some(self.time);
    }

    /// How far the arrow dips (in points, downwards) at time `t` for the tap.
    pub fn tap(&self, t: f64) -> f64 {
        match self.typed_at {
            Some(at) if (0.0..TAP_SECONDS).contains(&(t - at)) => {
                TAP_DEPTH * (std::f64::consts::PI * (t - at) / TAP_SECONDS).sin()
            }
            _ => 0.0,
        }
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
        if self.perch != Perch::Away {
            return self.visible;
        }
        let busy = matches!(self.state, State::Thinking | State::Working);
        self.visible && (self.acting || busy || self.flight.is_some() || !self.marks.is_empty())
    }

    /// A task is running: the cursor carries a spinner wherever it goes.
    pub fn thinking(&self) -> bool {
        matches!(self.state, State::Thinking | State::Working)
    }

    /// Fly the big cursor between the Dock and the composer.
    pub fn launch(&mut self, from: (f64, f64), to: (f64, f64), sizes: (f64, f64), opening: bool) {
        self.launch = Some(Launch::new(from, to, sizes, opening, self.time));
        self.leaving_at = (!opening).then_some(self.time);
    }

    /// One frame at time `t` with the real pointer at `pointer`.
    pub fn advance(&mut self, pointer: (f64, f64), t: f64) -> Vec<Out> {
        self.time = t;
        if let Some(l) = &mut self.launch {
            if !l.landed && l.flight.finished(t) {
                l.landed = true;
                self.out.push(Out::Landed { opening: l.opening });
            }
            if l.over(t) {
                self.launch = None;
            }
        }
        if let Some(f) = self.flight {
            self.tip = f.point(t);
            let landed = f.finished(t);
            if landed && self.perch == Perch::Returning {
                // Back in its slot: a bounce, and no click.
                self.perch = Perch::Docked;
                self.perched_at = t;
                self.arrived = true;
                self.acting = false;
                self.flight = None;
                self.hop = None;
            } else {
                if landed && !f.drift && self.ripple.is_none_or(|(p, _)| p != f.end) {
                    self.acted_at = t;
                    self.ripple = Some((f.end, t));
                }
                if landed && f.trail(t).is_empty() {
                    self.flight = None;
                }
            }
        } else if self.perch == Perch::Docked {
            if let Some(h) = self.home {
                self.tip = tip_for(h.center, SLOT_SCALE);
            }
        } else if !self.acting && self.perch == Perch::Away {
            // Hidden or thinking: wait by the pointer so the next flight starts there.
            self.tip = (pointer.0 + REST_OFFSET.0, pointer.1 + REST_OFFSET.1);
        }
        // Dead time while the model thinks: out on screen, it drifts a little,
        // the way a hand rests on a mouse and nudges it.
        if (self.perch == Perch::Out || self.perch == Perch::Away && self.acting)
            && self.flight.is_none()
            && self.confirm.is_none()
            && self.marks.is_empty()
            && matches!(self.state, State::Working | State::Thinking)
            && t - self.acted_at > DRIFT_AFTER
            && t >= self.drift_at
        {
            let mut rng = rustfall_client_core::human::Rng::seeded(&format!("{t:.3}"));
            // A hand's idle nudge: mostly sideways, now a short one, now a
            // longer sweep, never far from where it last acted.
            let (r, a) = (rng.range(80.0, 220.0), rng.range(0.0, std::f64::consts::TAU));
            let mut to = (self.anchor.0 + r * a.cos(), self.anchor.1 + r * a.sin() * 0.55);
            // From where it is now, a step of at most 170 points.
            let (dx, dy) = (to.0 - self.tip.0, to.1 - self.tip.1);
            let d = dx.hypot(dy);
            if d > 240.0 {
                to = (self.tip.0 + dx / d * 240.0, self.tip.1 + dy / d * 240.0);
            }
            let mut f = Flight::human(self.tip, to, t);
            // Nearly straight, bowing a little to one side.
            let (mx, my) = ((self.tip.0 + to.0) / 2.0, (self.tip.1 + to.1) / 2.0);
            let bow = rng.range(-0.12, 0.12);
            f.control = (mx - (to.1 - self.tip.1) * bow, my + (to.0 - self.tip.0) * bow);
            // Very slow: a resting hand creeping the mouse, 2.5 to 4.5 s.
            f.duration = rng.range(2.5, 4.5);
            f.drift = true;
            self.drift_at = t + f.duration + rng.range(3.0, 7.0);
            self.flight = Some(f);
        }
        if self.hop.is_some_and(|h| h.flight.finished(t)) && self.perch != Perch::Returning {
            self.hop = None;
        }
        // The task moved on: an idle drift stops where it is.
        if self.flight.is_some_and(|f| f.drift) && !matches!(self.state, State::Working | State::Thinking) {
            self.flight = None;
        }
        // Out on screen, done with its work: back to the slot.
        if self.perch == Perch::Out
            && let Some(home) = self.home
            && self.flight.is_none()
            && self.confirm.is_none()
            && self.marks.is_empty()
            && self.state != State::Waiting
            && self.hold_until.is_none_or(|h| t > h)
        {
            let gap = if matches!(self.state, State::Working | State::Thinking | State::Paused) { STRANDED_GAP } else { END_GAP };
            if t - self.acted_at > gap {
                self.go_home(home);
            }
        }
        // Never left standing: hide some time after the last action.
        if self.acting
            && self.perch == Perch::Away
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
    fn it_drifts_a_little_while_the_model_thinks_and_never_clicks_doing_so() {
        let mut b = Buddy::new((0.0, 0.0));
        b.set(State::Working, None);
        b.fly((300.0, 300.0));
        b.advance((0.0, 0.0), 0.01);
        b.advance((0.0, 0.0), 2.0);
        assert_eq!(b.tip, (300.0, 300.0));
        b.set(State::Thinking, None);
        let mut moved = 0.0f64;
        for i in 0..500 {
            b.advance((0.0, 0.0), 2.0 + i as f64 * 0.02);
            moved = moved.max((b.tip.0 - 300.0).hypot(b.tip.1 - 300.0));
            assert!(b.ripple.is_none_or(|(p, _)| p == (300.0, 300.0)), "a drift is not a click");
        }
        assert!(moved > 20.0 && moved < 300.0, "{moved}");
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
        assert!(b.advance((0.0, 0.0), 0.15).is_empty());
        assert_eq!(b.advance((0.0, 0.0), 0.36), [Out::Landed { opening: true }]);
        assert!(b.advance((0.0, 0.0), 0.8).is_empty() && b.launch.is_none());
        b.launch((900.0, 40.0), (500.0, 1400.0), (26.0, 64.0), false);
        let l = b.launch.unwrap();
        assert!(!l.started(0.8 + FOLD_SECONDS / 2.0), "waits for the fold");
        assert_eq!(l.morph(l.flight.start_time), 1.0, "leaves as the capsule");
    }

    #[test]
    fn the_dock_tile_is_empty_only_while_the_arrow_is_out() {
        let mut b = Buddy::new((0.0, 0.0));
        assert!(!dock_arrow_out(true, None, false), "at rest the icon has its arrow");
        b.launch((500.0, 1400.0), (900.0, 40.0), (64.0, 22.0), true);
        assert!(dock_arrow_out(true, b.launch.as_ref(), false), "flying out");
        assert!(dock_arrow_out(true, None, true), "composer up");
        assert!(!dock_arrow_out(false, None, true), "no cursor, no empty tile");
        b.launch((900.0, 40.0), (500.0, 1400.0), (22.0, 64.0), false);
        assert!(dock_arrow_out(true, b.launch.as_ref(), false), "closing: out until it lands");
        let end = b.launch.unwrap().flight.start_time + Launch::SECONDS + 0.01;
        b.advance((0.0, 0.0), end);
        assert!(!dock_arrow_out(true, b.launch.as_ref(), false), "landed back: the icon has its arrow again");
    }

    #[test]
    fn the_return_lands_flat_on_the_icon_then_melts_into_it() {
        let mut b = Buddy::new((0.0, 0.0));
        b.launch((900.0, 40.0), (500.0, 1400.0), (22.0, 64.0), false);
        let l = b.launch.unwrap();
        let end = l.flight.start_time + Launch::SECONDS;
        assert!(l.lift(l.flight.start_time) > 0.99, "lifted off the composer");
        assert!(l.lift(end) < 1e-9, "flat on the glass at the icon, like its artwork");
        assert_eq!(l.size(end), 64.0, "the icon's own size");
        assert_eq!(l.alpha(end - 0.01), 1.0);
        assert!((l.alpha(end + Launch::FADE / 2.0) - 0.5).abs() < 1e-9);
        assert_eq!(l.flight.point(end), (500.0, 1400.0), "the tip lands on the icon's tip");
        assert_eq!(b.advance((0.0, 0.0), end + 0.01), [Out::Landed { opening: false }], "the icon gets its arrow back now");
        assert!(b.launch.is_some(), "still fading over the icon");
        assert!(b.advance((0.0, 0.0), end + 0.05).is_empty(), "landed once");
        b.advance((0.0, 0.0), end + Launch::FADE + 0.01);
        assert!(b.launch.is_none());
        // The way out starts flat on the icon too.
        b.launch((500.0, 1400.0), (900.0, 40.0), (64.0, 22.0), true);
        let l = b.launch.unwrap();
        assert!(l.lift(l.flight.start_time) < 1e-9 && l.lift(l.flight.start_time + Launch::SECONDS) > 0.99);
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

    const HOME: Home = Home { center: (600.0, 41.0), mid_x: 760.0, bottom: 70.0 };

    fn docked(at: f64) -> Buddy {
        let mut b = Buddy::new((900.0, 500.0));
        b.advance((900.0, 500.0), at);
        b.set_home(Some(HOME));
        b
    }

    #[test]
    fn closing_shrinks_the_cursor_away_in_its_slot_then_regrows_it_next_time() {
        let mut b = docked(1.0);
        b.advance((0.0, 0.0), 3.0);
        assert!((b.scale(3.0) - SLOT_SCALE).abs() < 1e-9);
        b.launch((700.0, 40.0), (700.0, 900.0), (22.0, 40.0), false);
        assert!(b.scale(3.0 + VANISH / 2.0) < SLOT_SCALE && b.scale(3.0 + VANISH) < 1e-9, "gone before the fold ends");
        b.set_home(None);
        b.advance((0.0, 0.0), 5.0);
        b.set_home(Some(HOME));
        assert!(b.scale(6.0) > 0.0, "the next open grows it back");
    }

    #[test]
    fn with_a_slot_the_cursor_rests_there_and_thinks_there() {
        let mut b = Buddy::new((900.0, 500.0));
        b.set_home(None);
        assert!(!b.shown() && b.perch == Perch::Away, "no slot: as before");
        b.set_home(Some(HOME));
        assert!(b.docked() && b.shown(), "the composer opened: it grows into the slot");
        assert!(b.scale(b.time) < 0.05, "from nothing");
        assert!((b.scale(b.time + 1.0) - SLOT_SCALE).abs() < 1e-9, "then rests at slot size");
        b.advance((900.0, 500.0), 1.0);
        assert_eq!(b.tip, tip_for(HOME.center, SLOT_SCALE), "never by the pointer");
        b.set(State::Thinking, None);
        b.advance((10.0, 10.0), 1.1);
        assert!(b.docked() && b.thinking(), "thinking waits in the slot");
        assert_eq!(b.tip, tip_for(HOME.center, SLOT_SCALE));
        b.touch(); // a key press or typing has no point to go to
        b.advance((10.0, 10.0), 1.2);
        assert!(b.docked(), "no point, no pop");
        b.visible = false;
        assert!(!b.shown(), "the setting is still the master switch");
    }

    #[test]
    fn the_first_action_pops_out_and_the_task_end_flies_it_home() {
        let mut b = docked(1.0);
        b.set(State::Thinking, None);
        b.advance((0.0, 0.0), 2.0);
        b.set_label("Working", Some("Pressing Search"));
        b.fly((300.0, 400.0));
        let hop = b.hop.expect("a pop-out");
        assert_eq!((b.perch, hop.hop, hop.opening), (Perch::Out, true, true));
        assert_eq!(hop.flight.start, tip_for(HOME.center, SLOT_SCALE), "leaves from the slot");
        assert!(hop.flight.duration <= 0.42, "inside the session's travel wait");
        assert_eq!((hop.sizes.0 / ARROW_HEIGHT * 100.0).round(), (SLOT_SCALE * 100.0).round());
        assert_eq!(hop.morph(2.2), 0.0, "never melts into a capsule");
        assert!(hop.lift(2.0).abs() < 1e-9 && hop.lift(2.0 + hop.flight.duration / 2.0) > 0.9, "lifted mid-flight only");
        b.advance((0.0, 0.0), 2.2);
        assert!(b.scale(2.2) > SLOT_SCALE && b.scale(2.2) < 1.0, "grows on the way");
        b.advance((0.0, 0.0), 2.6);
        assert_eq!((b.tip, b.hop), ((300.0, 400.0), None));
        assert!(b.ripple.is_some() && b.scale(2.6) == 1.0, "clicks at the target, full size");
        // Thinking about the next step: it waits right where it last acted.
        b.set(State::Thinking, None);
        b.advance((0.0, 0.0), 4.0);
        b.advance((0.0, 0.0), 30.0);
        assert_eq!(b.perch, Perch::Out, "no trip home between steps");
        assert!((b.tip.0 - 300.0).hypot(b.tip.1 - 400.0) < 300.0, "only drifts near where it acted: {:?}", b.tip);
        b.set(State::Done, None);
        b.advance((0.0, 0.0), 30.5);
        assert_eq!(b.perch, Perch::Out, "a moment to see the result");
        b.advance((0.0, 0.0), 31.6);
        assert_eq!(b.perch, Perch::Returning, "home when the task is over");
        let back = b.hop.expect("the return flight");
        assert!(!back.opening && back.flight.end == tip_for(HOME.center, SLOT_SCALE));
        b.ripple = None;
        let end = b.time + back.flight.duration + 0.05;
        b.advance((0.0, 0.0), end);
        assert!(b.docked() && b.hop.is_none() && b.ripple.is_none(), "settles in the slot with no click");
        assert!(b.scale(end + 0.08) < SLOT_SCALE, "squashes as it lands");
        assert!((b.scale(end + 1.0) - SLOT_SCALE).abs() < 1e-9);
        assert!(!b.acting);
    }

    #[test]
    fn no_point_no_pop_and_the_cursor_stays_put() {
        // In the slot: a key or a type with nowhere to go (touch) never pops it out.
        let mut b = docked(1.0);
        b.set_label("Working", Some("Typing lichess.org"));
        b.touch();
        b.typed();
        b.advance((0.0, 0.0), 2.0);
        b.advance((0.0, 0.0), 6.0);
        assert!(b.docked() && b.hop.is_none() && b.flight.is_none(), "still in the slot");
        assert_eq!(b.tip, tip_for(HOME.center, SLOT_SCALE));
        // Out on screen: it stays at the last action point, nowhere else.
        let mut c = docked(1.0);
        c.fly((300.0, 400.0));
        c.advance((0.0, 0.0), 2.0);
        c.set_label("Working", Some("Pressing Return"));
        c.touch();
        c.advance((0.0, 0.0), 3.0);
        c.advance((0.0, 0.0), 8.0);
        assert_eq!(c.perch, Perch::Out);
        assert!((c.tip.0 - 300.0).hypot(c.tip.1 - 400.0) < 300.0, "near the last action point, nowhere else: {:?}", c.tip);
        // Never the middle of any screen: the buddy has no such target.
        assert!(c.tip != (0.0, 0.0));
    }

    #[test]
    fn typing_taps_the_arrow_down_and_back() {
        let mut b = docked(1.0);
        b.advance((0.0, 0.0), 2.0);
        assert_eq!(b.tap(2.0), 0.0);
        b.typed();
        assert!(b.tap(2.0 + TAP_SECONDS / 2.0) > 2.0 && b.tap(2.0 + TAP_SECONDS / 2.0) <= TAP_DEPTH);
        assert_eq!(b.tap(2.0 + TAP_SECONDS + 0.01), 0.0, "back up");
    }

    #[test]
    fn a_finished_task_sends_it_home_quickly_and_a_confirmation_keeps_it_out() {
        let mut b = docked(1.0);
        b.set_label("Working", Some("Pressing Search"));
        b.fly((300.0, 400.0));
        b.advance((0.0, 0.0), 2.0);
        b.set(State::Done, None);
        b.advance((0.0, 0.0), 2.5);
        assert_eq!(b.perch, Perch::Out, "lingers a moment after the last action");
        b.advance((0.0, 0.0), 3.2);
        assert_eq!(b.perch, Perch::Returning);
        let mut c = docked(1.0);
        c.fly((300.0, 400.0));
        c.advance((0.0, 0.0), 2.0);
        c.request_confirm("c1", "Send", 30.0);
        c.advance((0.0, 0.0), 9.0);
        assert_eq!(c.perch, Perch::Out, "waits where it is for the answer");
        assert!(c.confirm.is_some());
    }

    #[test]
    fn a_new_action_cancels_the_flight_home_and_a_hidden_composer_drops_the_slot() {
        let mut b = docked(1.0);
        b.fly((300.0, 400.0));
        b.advance((0.0, 0.0), 2.0);
        b.set(State::Idle, Some(String::new()));
        b.advance((0.0, 0.0), 3.5);
        assert_eq!(b.perch, Perch::Returning);
        b.fly((500.0, 200.0));
        assert_eq!(b.perch, Perch::Out, "another action: out again, from where it is");
        assert_eq!(b.hop.map(|h| h.opening), Some(true));
        b.advance((0.0, 0.0), 4.5);
        b.set_home(None);
        assert_eq!((b.perch, b.hop), (Perch::Away, None), "composer hidden: as before");
        let mut d = docked(1.0);
        d.set_home(None);
        assert!(!d.shown(), "nothing left standing");
        d.set(State::Thinking, None);
        assert!(d.shown(), "and thinking spins by the pointer again");
    }

    #[test]
    fn the_bounce_and_the_growth_end_at_rest() {
        assert_eq!((landing(0.0), landing(0.5), landing(3.0)), (1.0, 1.0, 1.0));
        assert!(landing(0.1) < 0.95, "dips");
        assert!((0..50).any(|i| landing(i as f64 * 0.01) > 1.0), "and overshoots");
        assert_eq!((appear(0.0), appear(0.55)), (0.0, 1.0));
        assert!((0..55).any(|i| appear(i as f64 * 0.01) > 1.02), "grows with a little overshoot");
        let c = (100.0, 50.0);
        let t = tip_for(c, 1.0);
        assert_eq!((t.0 + BODY.0, t.1 + BODY.1), c);
    }
}
