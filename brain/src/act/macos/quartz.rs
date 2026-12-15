//! CGEvent posting for live mode. Never used in dry-run.

use std::ffi::{CStr, c_char};

use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject};

use super::ffi::*;
use crate::act::events::OsEvent;
use crate::act::executor::InputBackend;
use crate::act::quartz::{KeyProbe, KeyTracker, OUR_TAG};
use crate::error::{Error, Result};

pub struct QuartzBackend {
    source: CGEventSourceRef,
    buttons_down: Vec<String>,
    keys: KeyTracker,
}

// SAFETY: the event source is only used from the executor, one call at a time.
unsafe impl Send for QuartzBackend {}

impl QuartzBackend {
    pub fn new() -> Result<Self> {
        // SAFETY: creates an owned event source.
        let source = unsafe { CGEventSourceCreate(kCGEventSourceStateHIDSystemState) };
        if source.is_null() {
            return Err(Error::runtime("cannot create a CGEventSource"));
        }
        // Let our events through even right after real user input.
        // SAFETY: valid source.
        unsafe { CGEventSourceSetLocalEventsSuppressionInterval(source, 0.0) };
        Ok(QuartzBackend { source, buttons_down: Vec::new(), keys: KeyTracker::default() })
    }

    fn post_event(&self, ev: CGEventRef, flags: u64) -> Result<()> {
        if ev.is_null() {
            return Err(Error::runtime("CGEvent creation failed"));
        }
        // SAFETY: ev is an owned event, tagged, posted and released.
        unsafe {
            CGEventSetFlags(ev, flags);
            CGEventSetIntegerValueField(ev, kCGEventSourceUserData, OUR_TAG);
            CGEventPost(kCGHIDEventTap, ev);
            CFRelease(ev as CFTypeRef);
        }
        Ok(())
    }

    fn cursor(&self) -> (f64, f64) {
        super::cursor_position().unwrap_or((0.0, 0.0))
    }
}

impl Drop for QuartzBackend {
    fn drop(&mut self) {
        // SAFETY: created in new().
        unsafe { CFRelease(self.source as CFTypeRef) };
    }
}

struct Probe(CGEventSourceRef);

impl KeyProbe for Probe {
    /// The character `code` types with `flags` on the active layout (never posted).
    fn probe_char(&self, code: u16, flags: u64) -> String {
        let Some(cls) = AnyClass::get(c"NSEvent") else { return String::new() };
        // SAFETY: an unposted keyboard event wrapped in an NSEvent, then released.
        unsafe {
            let ev = CGEventCreateKeyboardEvent(self.0, code, true);
            if ev.is_null() {
                return String::new();
            }
            CGEventSetFlags(ev, flags);
            let ns: *mut AnyObject = msg_send![cls, eventWithCGEvent: ev];
            let mut out = String::new();
            if !ns.is_null() {
                let t: usize = msg_send![ns, type];
                if t == 10 {
                    let chars: *mut AnyObject = msg_send![ns, characters];
                    if !chars.is_null() {
                        let p: *const c_char = msg_send![chars, UTF8String];
                        if !p.is_null() {
                            out = CStr::from_ptr(p).to_string_lossy().to_lowercase();
                        }
                    }
                }
            }
            CFRelease(ev as CFTypeRef);
            out
        }
    }
}

fn mouse_types(button: &str) -> (u32, u32, u32, u32) {
    match button {
        "right" => (kCGEventRightMouseDown, kCGEventRightMouseUp, kCGEventRightMouseDragged, kCGMouseButtonRight),
        "middle" => (kCGEventOtherMouseDown, kCGEventOtherMouseUp, kCGEventOtherMouseDragged, kCGMouseButtonCenter),
        _ => (kCGEventLeftMouseDown, kCGEventLeftMouseUp, kCGEventLeftMouseDragged, kCGMouseButtonLeft),
    }
}

impl InputBackend for QuartzBackend {
    fn name(&self) -> &str {
        "quartz"
    }

    fn post(&mut self, e: &OsEvent) -> Result<()> {
        match e.kind {
            "sleep" => {
                std::thread::sleep(std::time::Duration::from_millis(e.ms.max(0) as u64));
                Ok(())
            }
            "mouse_move" | "mouse_down" | "mouse_up" | "mouse_drag" => {
                let (x, y) = match (e.x, e.y) {
                    (Some(x), Some(y)) => (x, y),
                    _ => self.cursor(),
                };
                let (down_t, up_t, drag_t, btn) = mouse_types(&e.button);
                let etype = match e.kind {
                    "mouse_move" => {
                        if self.buttons_down.is_empty() {
                            kCGEventMouseMoved
                        } else {
                            drag_t
                        }
                    }
                    "mouse_down" => {
                        if !self.buttons_down.contains(&e.button) {
                            self.buttons_down.push(e.button.clone());
                        }
                        down_t
                    }
                    "mouse_up" => {
                        self.buttons_down.retain(|b| *b != e.button);
                        up_t
                    }
                    _ => drag_t,
                };
                // SAFETY: owned event, posted and released in post_event.
                let ev = unsafe { CGEventCreateMouseEvent(self.source, etype, CGPoint { x, y }, btn) };
                if matches!(e.kind, "mouse_down" | "mouse_up") && !ev.is_null() {
                    // SAFETY: valid event.
                    unsafe { CGEventSetIntegerValueField(ev, kCGMouseEventClickState, e.click_state) };
                }
                self.post_event(ev, e.flags)
            }
            "key_down" | "key_up" => {
                let probe = Probe(self.source);
                let (code, flags, down) = self.keys.resolve(e, &probe)?;
                // SAFETY: owned event, posted and released in post_event.
                let ev = unsafe { CGEventCreateKeyboardEvent(self.source, code, down) };
                self.post_event(ev, flags)
            }
            "unicode" => {
                let text: Vec<u16> = e.text.as_deref().unwrap_or("").encode_utf16().collect();
                for down in [true, false] {
                    // SAFETY: owned event with a UTF-16 buffer that outlives the call.
                    let ev = unsafe { CGEventCreateKeyboardEvent(self.source, 0, down) };
                    if !ev.is_null() {
                        unsafe { CGEventKeyboardSetUnicodeString(ev, text.len(), text.as_ptr()) };
                    }
                    self.post_event(ev, e.flags)?;
                }
                std::thread::sleep(std::time::Duration::from_millis(4));
                Ok(())
            }
            "scroll" => {
                // SAFETY: owned event, posted and released in post_event.
                let ev = unsafe {
                    CGEventCreateScrollWheelEvent2(self.source, kCGScrollEventUnitLine, 2, e.dy as i32, e.dx as i32, 0)
                };
                self.post_event(ev, e.flags)
            }
            other => Err(Error::value(format!("unknown event kind {other}"))),
        }
    }
}
