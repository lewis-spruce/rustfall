//! A listen-only event tap: sees the user's keyboard and mouse so Esc twice
//! can stop a session and the user's own input can pause the agent. Ported
//! from `InputTap.swift`.
//!
//! The tap never changes or swallows events. It runs on its own thread with
//! its own run loop and hands each event over a channel as an
//! [`ObservedInput`]; [`crate::takeover::Takeover`] decides what it means.
//! Without Input Monitoring (`CGPreflightListenEventAccess`) it is never
//! created, so no permission prompt appears from a session start.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::Instant;

use objc2_core_foundation::{CFMachPort, CFRetained, CFRunLoop, kCFRunLoopCommonModes};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType,
    CGPreflightListenEventAccess,
};

use crate::takeover::{InputKind, ObservedInput, kind_of, mask};

/// Whether the tap may be created (Input Monitoring). Preflight only.
pub fn can_listen() -> bool {
    CGPreflightListenEventAccess()
}

struct Ctx {
    tx: Sender<ObservedInput>,
    start: Instant,
    port: Option<CFRetained<CFMachPort>>,
}

unsafe extern "C-unwind" fn callback(
    _proxy: CGEventTapProxy,
    ty: CGEventType,
    event: NonNull<CGEvent>,
    info: *mut c_void,
) -> *mut CGEvent {
    // A panic must not unwind into CoreGraphics: the event passes unchanged.
    // SAFETY: `info` is the Ctx the tap was created with; it outlives the tap thread's run loop.
    guarded(event, || objc2::rc::autoreleasepool(|_| observe(unsafe { &*(info as *const Ctx) }, ty, event)))
}

/// Run `f`; on a panic, hand `event` back unchanged (a listen-only tap never
/// swallows input).
fn guarded(event: NonNull<CGEvent>, f: impl FnOnce()) -> *mut CGEvent {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    event.as_ptr()
}

fn observe(ctx: &Ctx, ty: CGEventType, event: NonNull<CGEvent>) {
    if ty == CGEventType::TapDisabledByTimeout || ty == CGEventType::TapDisabledByUserInput {
        if let Some(p) = &ctx.port {
            CGEvent::tap_enable(p, true);
        }
        return;
    }
    let Some(kind) = kind_of(ty.0) else {
        return;
    };
    // SAFETY: the event is valid for this callback.
    let ev = unsafe { event.as_ref() };
    let mut o = ObservedInput::new(kind, ctx.start.elapsed().as_secs_f64());
    o.user_data = CGEvent::integer_value_field(Some(ev), CGEventField::EventSourceUserData);
    if matches!(kind, InputKind::KeyDown | InputKind::KeyUp | InputKind::FlagsChanged) {
        o.key_code = Some(CGEvent::integer_value_field(Some(ev), CGEventField::KeyboardEventKeycode) as u16);
    } else {
        let p = CGEvent::location(Some(ev));
        o.x = Some(p.x);
        o.y = Some(p.y);
    }
    let _ = ctx.tx.send(o);
}

/// A running tap. Dropping it stops the tap thread.
pub struct InputTap {
    run_loop: Option<CFRetained<CFRunLoop>>,
    thread: Option<JoinHandle<()>>,
}

/// Moves the run loop reference out of the tap thread.
struct SendLoop(CFRetained<CFRunLoop>);
// SAFETY: CFRunLoopStop may be called from any thread.
unsafe impl Send for SendLoop {}

impl InputTap {
    /// Start the tap. Refuses (Err) without Input Monitoring, without ever
    /// calling `CGEventTapCreate`.
    pub fn start() -> Result<(InputTap, Receiver<ObservedInput>), String> {
        if !can_listen() {
            return Err("Input Monitoring is not granted; Esc-to-stop and takeover detection are off".into());
        }
        let (tx, rx) = channel();
        let (ready_tx, ready_rx) = channel::<Result<SendLoop, String>>();
        let thread = std::thread::Builder::new()
            .name("rustfall-input-tap".into())
            .spawn(move || {
                let ctx = Box::into_raw(Box::new(Ctx { tx, start: Instant::now(), port: None }));
                // SAFETY: listen-only tap; `ctx` stays alive until the run loop returns.
                let port = unsafe {
                    CGEvent::tap_create(
                        CGEventTapLocation::SessionEventTap,
                        CGEventTapPlacement::TailAppendEventTap,
                        CGEventTapOptions::ListenOnly,
                        mask(),
                        Some(callback),
                        ctx.cast(),
                    )
                };
                let Some(port) = port else {
                    // SAFETY: never handed to a tap.
                    drop(unsafe { Box::from_raw(ctx) });
                    let _ = ready_tx.send(Err("could not create the event tap".into()));
                    return;
                };
                // SAFETY: only this thread touches ctx until the run loop starts.
                unsafe { (*ctx).port = Some(port.clone()) };
                let source = CFMachPort::new_run_loop_source(None, Some(&port), 0);
                let Some(rl) = CFRunLoop::current() else {
                    port.invalidate();
                    // SAFETY: the tap never ran (no run loop) and is invalidated.
                    drop(unsafe { Box::from_raw(ctx) });
                    let _ = ready_tx.send(Err("no run loop".into()));
                    return;
                };
                // SAFETY: framework constant.
                rl.add_source(source.as_deref(), unsafe { kCFRunLoopCommonModes });
                CGEvent::tap_enable(&port, true);
                let _ = ready_tx.send(Ok(SendLoop(rl.clone())));
                CFRunLoop::run();
                CGEvent::tap_enable(&port, false);
                port.invalidate();
                // SAFETY: the tap is invalidated; no callback can run any more.
                drop(unsafe { Box::from_raw(ctx) });
            })
            .map_err(|e| e.to_string())?;
        let rl = ready_rx.recv().map_err(|_| "event tap thread died".to_string())??;
        Ok((InputTap { run_loop: Some(rl.0), thread: Some(thread) }, rx))
    }

    pub fn stop(&mut self) {
        if let Some(rl) = self.run_loop.take() {
            rl.stop();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for InputTap {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With Input Monitoring missing (this machine), starting refuses and no
    /// tap is created. Skipped where it is granted: a test never installs a tap.
    #[test]
    fn refuses_without_input_monitoring() {
        if can_listen() {
            eprintln!("skipped: Input Monitoring granted; tests never install a tap");
            return;
        }
        let err = InputTap::start().err().unwrap();
        assert!(err.contains("Input Monitoring"));
    }

    /// A panic inside the callback body is caught and the event passes
    /// through unchanged (it must never unwind into CoreGraphics).
    #[test]
    fn a_panicking_callback_passes_the_event_through() {
        let event = NonNull::<CGEvent>::dangling();
        assert_eq!(guarded(event, || panic!("boom")), event.as_ptr());
        assert_eq!(guarded(event, || ()), event.as_ptr());
    }
}
