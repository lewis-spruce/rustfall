//! macOS system calls: displays, cursor, permissions, AX, CGEvent.
pub mod ax;
pub mod ffi;
pub mod quartz;
pub mod sck;
pub mod tap;

use ffi::*;

use crate::types::DisplayGeometry;

pub fn list_displays() -> Vec<DisplayGeometry> {
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    // SAFETY: the buffer holds 16 ids, as passed.
    let err = unsafe { CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut count) };
    if err != 0 {
        return Vec::new();
    }
    // SAFETY: plain CoreGraphics queries on active display ids.
    let main = unsafe { CGMainDisplayID() };
    let mut out: Vec<DisplayGeometry> = ids[..count as usize]
        .iter()
        .map(|&did| unsafe {
            let b = CGDisplayBounds(did);
            let mode = CGDisplayCopyDisplayMode(did);
            let mut scale = 1.0;
            if !mode.is_null() {
                let w = CGDisplayModeGetWidth(mode);
                if w != 0 {
                    scale = CGDisplayModeGetPixelWidth(mode) as f64 / w as f64;
                }
                CGDisplayModeRelease(mode);
            }
            DisplayGeometry {
                display_id: did,
                x: b.origin.x,
                y: b.origin.y,
                width_pt: b.size.width,
                height_pt: b.size.height,
                scale,
                is_main: did == main,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        (!a.is_main, a.x, a.y).partial_cmp(&(!b.is_main, b.x, b.y)).unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

pub fn cursor_position() -> Option<(f64, f64)> {
    // SAFETY: a fresh event, read and released.
    unsafe {
        let ev = CGEventCreate(std::ptr::null_mut());
        if ev.is_null() {
            return None;
        }
        let p = CGEventGetLocation(ev);
        CFRelease(ev as CFTypeRef);
        Some((p.x, p.y))
    }
}

pub fn screen_capture_allowed() -> bool {
    // SAFETY: no arguments; preflight only, never prompts.
    unsafe { CGPreflightScreenCaptureAccess() }
}

pub fn listen_allowed() -> bool {
    // SAFETY: as above.
    unsafe { CGPreflightListenEventAccess() }
}

pub fn post_allowed() -> bool {
    // SAFETY: as above.
    unsafe { CGPreflightPostEventAccess() }
}

/// AVCaptureDevice authorization for audio: 0 not asked, 1 restricted, 2 denied, 3 ok.
pub fn microphone_status() -> Option<i64> {
    use objc2::runtime::{AnyClass, AnyObject};
    #[link(name = "AVFoundation", kind = "framework")]
    unsafe extern "C" {
        static AVMediaTypeAudio: *mut AnyObject;
    }
    let cls = AnyClass::get(c"AVCaptureDevice")?;
    // SAFETY: a class method taking an NSString media type, returning NSInteger.
    let status: isize = unsafe { objc2::msg_send![cls, authorizationStatusForMediaType: AVMediaTypeAudio] };
    Some(status as i64)
}
