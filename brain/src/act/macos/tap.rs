//! The listen-only CGEvent tap behind `UserInputMonitor`.
#![allow(non_upper_case_globals)]

use std::ffi::c_void;
use std::sync::Arc;
use std::time::Duration;

use super::ffi::*;
use crate::act::interrupt::UserInputMonitor;
use crate::act::quartz::OUR_TAG;

struct Ctx {
    monitor: Arc<UserInputMonitor>,
    tap: std::sync::atomic::AtomicUsize,
}

fn kind_of(etype: u32) -> Option<&'static str> {
    Some(match etype {
        kCGEventKeyDown => "key_down",
        kCGEventLeftMouseDown | kCGEventRightMouseDown | kCGEventOtherMouseDown => "mouse_down",
        kCGEventScrollWheel => "scroll",
        kCGEventMouseMoved => "mouse_move",
        kCGEventLeftMouseDragged => "mouse_drag",
        _ => return None,
    })
}

extern "C" fn callback(_proxy: *mut c_void, etype: u32, event: CGEventRef, refcon: *mut c_void) -> CGEventRef {
    // SAFETY: refcon is the leaked Ctx for the life of the tap thread.
    let ctx = unsafe { &*(refcon as *const Ctx) };
    if etype == kCGEventTapDisabledByTimeout || etype == kCGEventTapDisabledByUserInput {
        let tap = ctx.tap.load(std::sync::atomic::Ordering::SeqCst);
        if tap != 0 {
            // SAFETY: the tap port created by start().
            unsafe { CGEventTapEnable(tap as CFMachPortRef, true) };
        }
        return event;
    }
    if let Some(kind) = kind_of(etype) {
        // SAFETY: event is valid during the callback.
        let tagged = unsafe { CGEventGetIntegerValueField(event, kCGEventSourceUserData) } == OUR_TAG;
        let keycode =
            if kind == "key_down" { Some(unsafe { CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode) }) } else { None };
        let m = ctx.monitor.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| m.handle(kind, keycode, tagged, None)));
    }
    event
}

pub fn start(monitor: Arc<UserInputMonitor>) {
    let (tx, rx) = std::sync::mpsc::channel::<Result<usize, String>>();
    let m = monitor.clone();
    let spawned = std::thread::Builder::new().name("rustfall-input-tap".into()).spawn(move || {
        let mask: u64 = [
            kCGEventKeyDown,
            kCGEventLeftMouseDown,
            kCGEventRightMouseDown,
            kCGEventOtherMouseDown,
            kCGEventScrollWheel,
            kCGEventMouseMoved,
            kCGEventLeftMouseDragged,
        ]
        .iter()
        .fold(0, |acc, t| acc | (1u64 << t));
        let ctx = Box::into_raw(Box::new(Ctx { monitor: m, tap: std::sync::atomic::AtomicUsize::new(0) }));
        // SAFETY: a listen-only tap; ctx lives until the run loop exits.
        unsafe {
            let tap = CGEventTapCreate(
                kCGSessionEventTap,
                kCGHeadInsertEventTap,
                kCGEventTapOptionListenOnly,
                mask,
                callback,
                ctx as *mut c_void,
            );
            if tap.is_null() {
                let _ = tx.send(Err("could not create event tap (grant Input Monitoring to your terminal app)".into()));
                drop(Box::from_raw(ctx));
                return;
            }
            (*ctx).tap.store(tap as usize, std::sync::atomic::Ordering::SeqCst);
            let src = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
            let rl = CFRunLoopGetCurrent();
            CFRunLoopAddSource(rl, src, kCFRunLoopCommonModes);
            CGEventTapEnable(tap, true);
            let _ = tx.send(Ok(rl as usize));
            CFRunLoopRun();
            CGEventTapEnable(tap, false);
            CFRelease(src as CFTypeRef);
            CFRelease(tap as CFTypeRef);
            drop(Box::from_raw(ctx));
        }
    });
    if spawned.is_err() {
        *monitor.error.lock().unwrap() = Some("cannot start the input monitor thread".into());
        return;
    }
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(rl)) => monitor.set_run_loop(rl),
        Ok(Err(e)) => *monitor.error.lock().unwrap() = Some(e),
        Err(_) => *monitor.error.lock().unwrap() = Some("input monitor startup timed out".into()),
    }
}

pub fn stop(run_loop: usize) {
    // SAFETY: the run loop of the tap thread, still alive until it returns.
    unsafe { CFRunLoopStop(run_loop as CFRunLoopRef) };
}
