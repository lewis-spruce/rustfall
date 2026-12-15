//! Builds CGEvents tagged with the Freefall event tag and posts them. Ported
//! from `CGEventPoster` (EventPoster.swift).
//!
//! `PostTarget::System` posts to the HID stream (drive mode: moves the real
//! pointer). `PostTarget::Process` posts to one pid (background mode: the real
//! pointer stays put); mouse events then carry the target's window number,
//! because events posted to a process skip the window server's hit test.

use std::collections::HashMap;

use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventType, CGMouseButton, CGPreflightPostEventAccess, CGScrollEventUnit,
};

use freefall_client_core::lines::Button;
use freefall_client_core::safety::EVENT_TAG;

use crate::events::{Kind, OsEvent};
use crate::keyboard_layout::{self, KeyStroke};
use crate::sys;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PostTarget {
    /// The HID event stream (drive mode).
    System,
    /// One process (background mode).
    Process(i32),
}

/// Where OS events go. [`CgPoster`] reaches the real OS; [`RecordingPoster`]
/// only records (tests, and anything that must never post).
pub trait Poster {
    fn post(&mut self, e: &OsEvent, target: PostTarget) -> Result<(), String>;
}

/// Records events instead of posting them.
#[derive(Debug, Default, Clone)]
pub struct RecordingPoster {
    pub log: std::rc::Rc<std::cell::RefCell<Vec<(OsEvent, PostTarget)>>>,
}

impl Poster for RecordingPoster {
    fn post(&mut self, e: &OsEvent, target: PostTarget) -> Result<(), String> {
        self.log.borrow_mut().push((e.clone(), target));
        Ok(())
    }
}

impl Poster for CgPoster {
    fn post(&mut self, e: &OsEvent, target: PostTarget) -> Result<(), String> {
        CgPoster::post(self, e, target)
    }
}

/// Whether this process may post events (Accessibility). Preflight only.
pub fn can_post() -> bool {
    CGPreflightPostEventAccess()
}

pub struct CgPoster {
    source: Option<CFRetained<CGEventSource>>,
    last_point: HashMap<PostTarget, (f64, f64)>,
    down_strokes: HashMap<String, KeyStroke>,
}

impl Default for CgPoster {
    fn default() -> Self {
        Self::new()
    }
}

fn mouse_types(b: Button) -> (CGEventType, CGEventType, CGEventType, CGMouseButton) {
    match b {
        Button::Left => (
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
            CGEventType::LeftMouseDragged,
            CGMouseButton::Left,
        ),
        Button::Right => (
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
            CGEventType::RightMouseDragged,
            CGMouseButton::Right,
        ),
        Button::Middle => (
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseUp,
            CGEventType::OtherMouseDragged,
            CGMouseButton::Center,
        ),
    }
}

impl CgPoster {
    pub fn new() -> Self {
        let source = CGEventSource::new(CGEventSourceStateID::Private);
        if let Some(s) = source.as_deref() {
            CGEventSource::set_user_data(Some(s), EVENT_TAG);
            // Let our events through right after real user input.
            CGEventSource::set_local_events_suppression_interval(Some(s), 0.0);
        }
        CgPoster {
            source,
            last_point: HashMap::new(),
            down_strokes: HashMap::new(),
        }
    }

    fn tag(&self, ev: &CGEvent, flags: u64) {
        CGEvent::set_integer_value_field(Some(ev), CGEventField::EventSourceUserData, EVENT_TAG);
        CGEvent::set_flags(Some(ev), CGEventFlags(flags));
    }

    fn deliver(&self, ev: &CGEvent, target: PostTarget) {
        match target {
            PostTarget::System => CGEvent::post(CGEventTapLocation::HIDEventTap, Some(ev)),
            PostTarget::Process(pid) => CGEvent::post_to_pid(pid, Some(ev)),
        }
    }

    fn current_point(&self, target: PostTarget) -> (f64, f64) {
        self.last_point
            .get(&target)
            .copied()
            .unwrap_or_else(sys::pointer)
    }

    /// Post one event. Never called by tests: it reaches the real OS.
    pub fn post(&mut self, e: &OsEvent, target: PostTarget) -> Result<(), String> {
        let point = e.point().unwrap_or_else(|| self.current_point(target));
        let cg = CGPoint {
            x: point.0,
            y: point.1,
        };
        let src = self.source.as_deref();
        let failed = |what: &str| format!("could not create {what} event");
        match e.kind {
            Kind::Sleep => {
                if e.ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(e.ms));
                }
            }
            Kind::MouseMove | Kind::MouseDown | Kind::MouseUp | Kind::MouseDrag => {
                let (down, up, drag, button) = mouse_types(e.button);
                let ty = match e.kind {
                    Kind::MouseMove => CGEventType::MouseMoved,
                    Kind::MouseDown => down,
                    Kind::MouseUp => up,
                    _ => drag,
                };
                let ev = CGEvent::new_mouse_event(src, ty, cg, button)
                    .ok_or_else(|| failed(e.kind.as_str()))?;
                if matches!(e.kind, Kind::MouseDown | Kind::MouseUp) {
                    CGEvent::set_integer_value_field(
                        Some(&ev),
                        CGEventField::MouseEventClickState,
                        e.click_state,
                    );
                }
                if let PostTarget::Process(pid) = target
                    && let Some(wid) = sys::window_number(pid, point)
                {
                    CGEvent::set_integer_value_field(
                        Some(&ev),
                        CGEventField::MouseEventWindowUnderMousePointer,
                        wid,
                    );
                    CGEvent::set_integer_value_field(
                        Some(&ev),
                        CGEventField::MouseEventWindowUnderMousePointerThatCanHandleThisEvent,
                        wid,
                    );
                }
                self.tag(&ev, e.flags);
                self.deliver(&ev, target);
                self.last_point.insert(target, point);
            }
            Kind::KeyDown | Kind::KeyUp => {
                let key = e.key.as_deref().ok_or_else(|| failed("key"))?;
                // Character keys follow the user's layout (AZERTY code 0 is "q").
                let stroke = self
                    .down_strokes
                    .get(key)
                    .copied()
                    .or_else(|| keyboard_layout::resolve(key))
                    .ok_or_else(|| format!("no key types {key:?} on this keyboard layout"))?;
                let ev = CGEvent::new_keyboard_event(src, stroke.code, e.kind == Kind::KeyDown)
                    .ok_or_else(|| failed(e.kind.as_str()))?;
                self.tag(&ev, e.flags | stroke.flags);
                self.deliver(&ev, target);
                if e.kind == Kind::KeyDown {
                    self.down_strokes.insert(key.into(), stroke);
                } else {
                    self.down_strokes.remove(key);
                }
            }
            Kind::Unicode => {
                let units: Vec<u16> = e.text.as_deref().unwrap_or("").encode_utf16().collect();
                for down in [true, false] {
                    let ev = CGEvent::new_keyboard_event(src, 0, down)
                        .ok_or_else(|| failed("unicode"))?;
                    // SAFETY: `units` holds `units.len()` UTF-16 code units.
                    unsafe {
                        CGEvent::keyboard_set_unicode_string(
                            Some(&ev),
                            units.len() as _,
                            units.as_ptr(),
                        )
                    };
                    self.tag(&ev, e.flags);
                    self.deliver(&ev, target);
                }
            }
            Kind::Scroll => {
                let ev = CGEvent::new_scroll_wheel_event2(
                    src,
                    CGScrollEventUnit::Line,
                    2,
                    e.dy,
                    e.dx,
                    0,
                )
                .ok_or_else(|| failed("scroll"))?;
                CGEvent::set_location(Some(&ev), cg);
                self.tag(&ev, e.flags);
                self.deliver(&ev, target);
            }
        }
        Ok(())
    }
}
