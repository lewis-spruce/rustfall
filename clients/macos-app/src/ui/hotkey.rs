//! Push to talk: a global hotkey with press and release through Carbon's
//! `RegisterEventHotKey` (needs no permission, unlike an event tap). The
//! callback runs on the main thread.

use std::ffi::c_void;

#[repr(C)]
struct EventTypeSpec {
    class: u32,
    kind: u32,
}

#[repr(C)]
struct EventHotKeyId {
    signature: u32,
    id: u32,
}

type Handler = extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> i32;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> *mut c_void;
    fn InstallEventHandler(
        target: *mut c_void,
        handler: Handler,
        count: u32,
        list: *const EventTypeSpec,
        user: *mut c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn RegisterEventHotKey(
        code: u32,
        modifiers: u32,
        id: EventHotKeyId,
        target: *mut c_void,
        options: u32,
        out: *mut *mut c_void,
    ) -> i32;
    fn UnregisterEventHotKey(hotkey: *mut c_void) -> i32;
    fn RemoveEventHandler(handler: *mut c_void) -> i32;
    fn GetEventKind(event: *mut c_void) -> u32;
}

const CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const HOTKEY_PRESSED: u32 = 5;
const HOTKEY_RELEASED: u32 = 6;
/// Carbon `controlKey`.
pub const CONTROL: u32 = 1 << 12;
/// `kVK_Space`.
pub const SPACE: u32 = 49;

/// Installed while alive.
pub struct Hotkey {
    hotkey: *mut c_void,
    handler: *mut c_void,
    _callback: Box<Box<dyn Fn(bool)>>,
}

extern "C" fn on_event(_call: *mut c_void, event: *mut c_void, user: *mut c_void) -> i32 {
    // SAFETY: `user` is the boxed callback owned by the live `Hotkey`.
    let cb = unsafe { &*(user as *const Box<dyn Fn(bool)>) };
    // SAFETY: Carbon hands a valid event to its handler.
    let kind = unsafe { GetEventKind(event) };
    cb(kind == HOTKEY_PRESSED);
    0
}

impl Hotkey {
    /// `on(true)` on press, `on(false)` on release.
    pub fn install(code: u32, modifiers: u32, on: impl Fn(bool) + 'static) -> Option<Hotkey> {
        let callback: Box<Box<dyn Fn(bool)>> = Box::new(Box::new(on));
        let types = [
            EventTypeSpec { class: CLASS_KEYBOARD, kind: HOTKEY_PRESSED },
            EventTypeSpec { class: CLASS_KEYBOARD, kind: HOTKEY_RELEASED },
        ];
        let mut handler = std::ptr::null_mut();
        let mut hotkey = std::ptr::null_mut();
        // SAFETY: the callback box outlives the handler (removed in Drop).
        unsafe {
            let target = GetApplicationEventTarget();
            let user = &*callback as *const Box<dyn Fn(bool)> as *mut c_void;
            if InstallEventHandler(target, on_event, 2, types.as_ptr(), user, &mut handler) != 0 {
                return None;
            }
            let id = EventHotKeyId { signature: u32::from_be_bytes(*b"FFLL"), id: 1 };
            if RegisterEventHotKey(code, modifiers, id, target, 0, &mut hotkey) != 0 {
                RemoveEventHandler(handler);
                return None;
            }
        }
        Some(Hotkey { hotkey, handler, _callback: callback })
    }
}

impl Drop for Hotkey {
    fn drop(&mut self) {
        // SAFETY: both were returned by Carbon and are released once.
        unsafe {
            UnregisterEventHotKey(self.hotkey);
            RemoveEventHandler(self.handler);
        }
    }
}
