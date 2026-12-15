//! What the user's own mouse and keyboard mean for a running agent. Pure:
//! ported from `InputArbiter`, `ObservedInput` and `PointerTolerance`
//! (FreefallCore/Safety.swift), plus the reduction of a CGEvent type to what
//! the arbiter needs (`UserInputTap.observe`).
//!
//! The core's `InputArbiter` decides Esc twice and NACKs. It has no pointer
//! tolerance and no drag or modifier-change events, so the session feeds it
//! as follows ([`Takeover::feed`]): every Esc key-down goes to the core as is;
//! any other event is decided here first, with the chosen tolerance, and an
//! interrupt reaches the core as a plain user mouse-down.

use rustfall_client_core::protocol::Mode;
use rustfall_client_core::safety::{EVENT_TAG, UserEvent, UserEventKind};

use crate::keys::ESCAPE_KEY_CODE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    KeyDown,
    KeyUp,
    FlagsChanged,
    MouseDown,
    MouseUp,
    MouseMove,
    MouseDrag,
    Scroll,
}

/// What the listen-only tap saw.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObservedInput {
    pub kind: InputKind,
    pub key_code: Option<u16>,
    /// kCGEventSourceUserData; rustfall tags its own events with `EVENT_TAG`.
    pub user_data: i64,
    pub time: f64,
    /// Pointer location (global points) for mouse events.
    pub x: Option<f64>,
    pub y: Option<f64>,
}

impl ObservedInput {
    pub fn new(kind: InputKind, time: f64) -> Self {
        ObservedInput {
            kind,
            key_code: None,
            user_data: 0,
            time,
            x: None,
            y: None,
        }
    }
    pub fn is_ours(&self) -> bool {
        self.user_data == EVENT_TAG
    }
    pub fn is_escape(&self) -> bool {
        self.kind == InputKind::KeyDown && self.key_code == Some(ESCAPE_KEY_CODE)
    }
}

/// CGEventType raw values the tap listens to.
pub mod cg_type {
    pub const LEFT_MOUSE_DOWN: u32 = 1;
    pub const LEFT_MOUSE_UP: u32 = 2;
    pub const RIGHT_MOUSE_DOWN: u32 = 3;
    pub const RIGHT_MOUSE_UP: u32 = 4;
    pub const MOUSE_MOVED: u32 = 5;
    pub const LEFT_MOUSE_DRAGGED: u32 = 6;
    pub const RIGHT_MOUSE_DRAGGED: u32 = 7;
    pub const KEY_DOWN: u32 = 10;
    pub const KEY_UP: u32 = 11;
    pub const FLAGS_CHANGED: u32 = 12;
    pub const SCROLL_WHEEL: u32 = 22;
    pub const OTHER_MOUSE_DOWN: u32 = 25;
    pub const OTHER_MOUSE_UP: u32 = 26;
    pub const OTHER_MOUSE_DRAGGED: u32 = 27;
    /// The event mask of the tap (`UserInputTap.mask`).
    pub const TAP_MASK: [u32; 11] = [
        KEY_DOWN,
        KEY_UP,
        FLAGS_CHANGED,
        LEFT_MOUSE_DOWN,
        RIGHT_MOUSE_DOWN,
        OTHER_MOUSE_DOWN,
        LEFT_MOUSE_UP,
        MOUSE_MOVED,
        LEFT_MOUSE_DRAGGED,
        RIGHT_MOUSE_DRAGGED,
        SCROLL_WHEEL,
    ];
}

/// A CGEvent's type to the arbiter's kind; None for types it ignores.
pub fn kind_of(cg_type: u32) -> Option<InputKind> {
    use cg_type::*;
    Some(match cg_type {
        KEY_DOWN => InputKind::KeyDown,
        KEY_UP => InputKind::KeyUp,
        FLAGS_CHANGED => InputKind::FlagsChanged,
        LEFT_MOUSE_DOWN | RIGHT_MOUSE_DOWN | OTHER_MOUSE_DOWN => InputKind::MouseDown,
        LEFT_MOUSE_UP | RIGHT_MOUSE_UP | OTHER_MOUSE_UP => InputKind::MouseUp,
        MOUSE_MOVED => InputKind::MouseMove,
        LEFT_MOUSE_DRAGGED | RIGHT_MOUSE_DRAGGED | OTHER_MOUSE_DRAGGED => InputKind::MouseDrag,
        SCROLL_WHEEL => InputKind::Scroll,
        _ => return None,
    })
}

pub fn mask() -> u64 {
    cg_type::TAP_MASK.iter().fold(0u64, |m, t| m | (1u64 << t))
}

/// How much pointer motion counts as the user taking over (Settings > Safety).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PointerTolerance {
    /// 2 motion events within 0.25 s.
    Sensitive,
    /// 3 motion events within 0.25 s, any distance (the default).
    #[default]
    Standard,
    /// 3 motion events within 0.5 s that also travel 48 points in a straight
    /// line: drift and jitter of assistive pointers never stop a task.
    Assistive,
}

impl PointerTolerance {
    pub const ALL: [PointerTolerance; 3] = [
        PointerTolerance::Sensitive,
        PointerTolerance::Standard,
        PointerTolerance::Assistive,
    ];
    pub fn move_threshold(self) -> usize {
        if self == PointerTolerance::Sensitive {
            2
        } else {
            3
        }
    }
    pub fn move_window(self) -> f64 {
        if self == PointerTolerance::Assistive {
            0.5
        } else {
            0.25
        }
    }
    pub fn min_travel(self) -> f64 {
        if self == PointerTolerance::Assistive {
            48.0
        } else {
            0.0
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            PointerTolerance::Sensitive => "sensitive",
            PointerTolerance::Standard => "standard",
            PointerTolerance::Assistive => "assistive",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == s)
    }
    pub fn title(self) -> &'static str {
        match self {
            PointerTolerance::Sensitive => "Sensitive",
            PointerTolerance::Standard => "Standard",
            PointerTolerance::Assistive => "Assistive",
        }
    }
    pub fn note(self) -> &'static str {
        match self {
            PointerTolerance::Sensitive => "The smallest pointer move stops a task.",
            PointerTolerance::Standard => "A short pointer move stops a task.",
            PointerTolerance::Assistive => {
                "For gamepad, head and other assistive pointers: drift is ignored, a deliberate move still stops a task."
            }
        }
    }
    /// Background keeps Standard; Drive and Dry-run use the chosen tolerance.
    pub fn effective(self, mode: Mode) -> PointerTolerance {
        if mode == Mode::Background {
            PointerTolerance::Standard
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Ignore,
    Interrupt,
    KillAll,
}

/// The Swift arbiter, with a pointer tolerance.
#[derive(Debug, Clone, Default)]
pub struct Arbiter {
    pub tolerance: PointerTolerance,
    last_escape: Option<f64>,
    moves: Vec<(f64, Option<f64>, Option<f64>)>,
    pub last_user_input: Option<f64>,
}

impl Arbiter {
    pub fn new(tolerance: PointerTolerance) -> Self {
        Arbiter {
            tolerance,
            ..Default::default()
        }
    }

    pub fn observe(&mut self, e: &ObservedInput, agent_busy: bool) -> Decision {
        if e.is_ours() {
            return Decision::Ignore;
        }
        self.last_user_input = Some(e.time);
        if e.is_escape() {
            if let Some(last) = self.last_escape
                && e.time - last >= 0.0
                && e.time - last <= 1.0
            {
                self.last_escape = None;
                return Decision::KillAll;
            }
            self.last_escape = Some(e.time);
            return if agent_busy {
                Decision::Interrupt
            } else {
                Decision::Ignore
            };
        }
        if !agent_busy {
            return Decision::Ignore;
        }
        match e.kind {
            InputKind::KeyDown
            | InputKind::MouseDown
            | InputKind::Scroll
            | InputKind::MouseDrag
            | InputKind::FlagsChanged => Decision::Interrupt,
            InputKind::MouseMove => {
                let t = self.tolerance;
                self.moves.retain(|m| e.time - m.0 <= t.move_window());
                self.moves.push((e.time, e.x, e.y));
                if self.moves.len() < t.move_threshold() {
                    return Decision::Ignore;
                }
                let first = self.moves[0];
                match (t.min_travel() > 0.0, first.1, first.2, e.x, e.y) {
                    (true, Some(ax), Some(ay), Some(bx), Some(by)) => {
                        if (bx - ax).hypot(by - ay) >= t.min_travel() {
                            Decision::Interrupt
                        } else {
                            Decision::Ignore
                        }
                    }
                    _ => Decision::Interrupt,
                }
            }
            InputKind::KeyUp | InputKind::MouseUp => Decision::Ignore,
        }
    }

    pub fn idle_for(&self, now: f64) -> f64 {
        self.last_user_input.map_or(f64::INFINITY, |t| now - t)
    }
}

/// Feeds the core session: tolerance-aware takeover here, Esc twice and the
/// NACK in the core.
#[derive(Debug, Clone)]
pub struct Takeover {
    pub arbiter: Arbiter,
    /// Stop a running command when the user touches the mouse or keyboard.
    /// Off in background mode by default (the user keeps working while the
    /// agent acts inside another app) and in guide (which never acts); Esc
    /// twice always stops everything.
    pub interrupts: bool,
}

impl Takeover {
    pub fn new(mode: Mode, tolerance: PointerTolerance, interrupt_on_input: Option<bool>) -> Self {
        Takeover {
            arbiter: Arbiter::new(tolerance.effective(mode)),
            interrupts: interrupt_on_input
                .unwrap_or(!matches!(mode, Mode::Background | Mode::Guide)),
        }
    }

    /// The event to hand the core for `e`, if any. `busy`: commands in flight.
    pub fn feed(&mut self, e: &ObservedInput, busy: bool) -> Option<UserEvent> {
        if e.is_ours() {
            return None;
        }
        if e.is_escape() {
            self.arbiter.observe(e, busy && self.interrupts);
            return Some(UserEvent {
                kind: UserEventKind::KeyDown { escape: true },
                tag: 0,
                t: e.time,
            });
        }
        match self.arbiter.observe(e, busy && self.interrupts) {
            Decision::Interrupt => Some(UserEvent {
                kind: UserEventKind::MouseDown,
                tag: 0,
                t: e.time,
            }),
            Decision::Ignore | Decision::KillAll => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustfall_client_core::safety::{Decision as CoreDecision, InputArbiter};

    fn mv(t: f64, x: f64, y: f64) -> ObservedInput {
        ObservedInput {
            x: Some(x),
            y: Some(y),
            ..ObservedInput::new(InputKind::MouseMove, t)
        }
    }

    /// `n` motion events over `span` seconds travelling `travel` points.
    fn drift(a: &mut Arbiter, n: usize, span: f64, travel: f64) -> Decision {
        let mut last = Decision::Ignore;
        for i in 0..n {
            let k = if n > 1 {
                i as f64 / (n - 1) as f64
            } else {
                0.0
            };
            last = a.observe(&mv(10.0 + span * k, 500.0 + travel * k, 300.0), true);
        }
        last
    }

    #[test]
    fn standard_counts_events_at_any_distance() {
        assert_eq!(
            drift(&mut Arbiter::new(PointerTolerance::Standard), 2, 0.2, 500.0),
            Decision::Ignore
        );
        assert_eq!(
            drift(&mut Arbiter::new(PointerTolerance::Standard), 3, 0.2, 0.0),
            Decision::Interrupt
        );
        assert_eq!(
            drift(
                &mut Arbiter::new(PointerTolerance::Standard),
                3,
                0.26,
                100.0
            ),
            Decision::Ignore
        );
        assert_eq!(
            drift(
                &mut Arbiter::new(PointerTolerance::Standard),
                3,
                0.24,
                100.0
            ),
            Decision::Interrupt
        );
        assert_eq!(PointerTolerance::default(), PointerTolerance::Standard);
        assert_eq!(
            PointerTolerance::parse("standard"),
            Some(PointerTolerance::Standard)
        );
    }

    #[test]
    fn sensitive_stops_on_two_events() {
        assert_eq!(
            drift(&mut Arbiter::new(PointerTolerance::Sensitive), 1, 0.0, 0.0),
            Decision::Ignore
        );
        assert_eq!(
            drift(&mut Arbiter::new(PointerTolerance::Sensitive), 2, 0.2, 0.0),
            Decision::Interrupt
        );
        assert_eq!(
            drift(
                &mut Arbiter::new(PointerTolerance::Sensitive),
                2,
                0.26,
                50.0
            ),
            Decision::Ignore
        );
    }

    #[test]
    fn assistive_ignores_drift_below_48_points() {
        let a = || Arbiter::new(PointerTolerance::Assistive);
        assert_eq!(drift(&mut a(), 20, 0.45, 47.9), Decision::Ignore);
        assert_eq!(drift(&mut a(), 20, 0.45, 48.1), Decision::Interrupt);
        let mut d = a();
        let mut last = Decision::Ignore;
        for i in 0..3 {
            last = d.observe(
                &mv(1.0 + 0.1 * i as f64, 15.0 * i as f64, 20.0 * i as f64),
                true,
            );
        }
        assert_eq!(last, Decision::Interrupt, "diagonal 30 x 40 = 50 points");
        let mut j = a();
        let wobble: Vec<_> = (0..200)
            .map(|i| {
                let w = if i % 2 == 0 { 10.0 } else { -10.0 };
                j.observe(&mv(i as f64 * 0.02, 400.0 + w, 300.0 - w), true)
            })
            .collect();
        assert!(!wobble.contains(&Decision::Interrupt));
        let mut slow = a();
        assert!(
            !(0..300)
                .map(|i| slow.observe(&mv(i as f64 * 0.01, i as f64 * 0.9, 0.0), true))
                .any(|d| d == Decision::Interrupt)
        );
        assert_eq!(drift(&mut a(), 2, 0.1, 400.0), Decision::Ignore);
    }

    #[test]
    fn only_motion_changes_clicks_keys_and_esc_still_stop() {
        for t in PointerTolerance::ALL {
            let mut a = Arbiter::new(t);
            for kind in [
                InputKind::MouseDown,
                InputKind::KeyDown,
                InputKind::Scroll,
                InputKind::MouseDrag,
                InputKind::FlagsChanged,
            ] {
                assert_eq!(
                    a.observe(
                        &ObservedInput {
                            key_code: Some(0),
                            ..ObservedInput::new(kind, 1.0)
                        },
                        true
                    ),
                    Decision::Interrupt
                );
            }
            let esc = |t| ObservedInput {
                key_code: Some(ESCAPE_KEY_CODE),
                ..ObservedInput::new(InputKind::KeyDown, t)
            };
            assert_eq!(a.observe(&esc(5.0), false), Decision::Ignore);
            assert_eq!(a.observe(&esc(5.5), false), Decision::KillAll);
            let mut idle = Arbiter::new(t);
            assert!((0..10).all(
                |i| idle.observe(&mv(i as f64 * 0.01, i as f64 * 40.0, 0.0), false)
                    == Decision::Ignore
            ));
            assert_eq!(t.effective(Mode::Background), PointerTolerance::Standard);
            assert_eq!(t.effective(Mode::Drive), t);
        }
        let ours = ObservedInput {
            user_data: EVENT_TAG,
            ..ObservedInput::new(InputKind::MouseDown, 0.0)
        };
        assert_eq!(Arbiter::default().observe(&ours, true), Decision::Ignore);
    }

    #[test]
    fn cg_types_reduce_to_kinds() {
        assert_eq!(
            kind_of(cg_type::OTHER_MOUSE_DRAGGED),
            Some(InputKind::MouseDrag)
        );
        assert_eq!(
            kind_of(cg_type::FLAGS_CHANGED),
            Some(InputKind::FlagsChanged)
        );
        assert_eq!(kind_of(29), None);
        assert_eq!(mask() & (1 << cg_type::KEY_DOWN), 1 << cg_type::KEY_DOWN);
        assert_eq!(
            mask() & (1 << cg_type::RIGHT_MOUSE_UP),
            0,
            "same mask as the Swift tap"
        );
    }

    /// The core sees Esc twice as a kill and a takeover as an interrupt.
    #[test]
    fn takeover_feeds_the_core_arbiter() {
        let mut t = Takeover::new(Mode::DryRun, PointerTolerance::Assistive, None);
        let mut core = InputArbiter::new();
        // Jitter: nothing reaches the core.
        for i in 0..20 {
            assert!(
                t.feed(
                    &mv(i as f64 * 0.02, 400.0 + (i % 2) as f64 * 5.0, 300.0),
                    true
                )
                .is_none()
            );
        }
        // A deliberate move: one interrupt.
        let mut hits = Vec::new();
        for i in 0..5 {
            if let Some(e) = t.feed(
                &mv(1.0 + i as f64 * 0.05, 400.0 + i as f64 * 30.0, 300.0),
                true,
            ) {
                hits.push(core.observe(e, true));
            }
        }
        assert_eq!(hits.first(), Some(&CoreDecision::Interrupt));
        let esc = |t| ObservedInput {
            key_code: Some(ESCAPE_KEY_CODE),
            ..ObservedInput::new(InputKind::KeyDown, t)
        };
        assert_eq!(
            core.observe(t.feed(&esc(3.0), false).unwrap(), false),
            CoreDecision::Ignore
        );
        assert_eq!(
            core.observe(t.feed(&esc(3.4), false).unwrap(), false),
            CoreDecision::KillAll
        );
        // Background: user input does not interrupt, Esc twice still stops.
        let mut bg = Takeover::new(Mode::Background, PointerTolerance::Sensitive, None);
        assert!(
            bg.feed(&ObservedInput::new(InputKind::MouseDown, 1.0), true)
                .is_none()
        );
        assert!(bg.feed(&esc(2.0), true).is_some());
    }
}
