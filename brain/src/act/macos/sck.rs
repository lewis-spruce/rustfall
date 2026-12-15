//! ScreenCaptureKit screenshots (macOS 14+): an SCContentFilter for one
//! display that can exclude apps by bundle id. The GPU scales to the target
//! size, so a 5K display costs about the same as a 1280 px one.

use std::ffi::{CStr, c_char, c_void};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use block2::RcBlock;
use image::RgbImage;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::msg_send;

use super::ffi::*;
use crate::error::{Error, Result};
use crate::types::DisplayGeometry;

// Load the framework so its classes register with the Objective-C runtime.
#[link(name = "ScreenCaptureKit", kind = "framework")]
unsafe extern "C" {}

fn capture_error(msg: impl Into<String>) -> Error {
    Error::new("CaptureError", msg)
}

fn class(name: &CStr) -> Result<&'static AnyClass> {
    AnyClass::get(name).ok_or_else(|| capture_error(format!("{} unavailable (macOS 14+ needed)", name.to_string_lossy())))
}

/// NSError's localizedDescription, or "None".
fn error_text(err: *mut AnyObject) -> String {
    if err.is_null() {
        return "None".into();
    }
    // SAFETY: err is an NSError; localizedDescription returns an NSString.
    unsafe {
        let desc: *mut AnyObject = msg_send![err, localizedDescription];
        nsstring(desc)
    }
}

fn nsstring(s: *mut AnyObject) -> String {
    if s.is_null() {
        return String::new();
    }
    // SAFETY: s is an NSString; UTF8String is valid while s lives.
    unsafe {
        let p: *const c_char = msg_send![s, UTF8String];
        if p.is_null() { String::new() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
    }
}

fn array_items(arr: *mut AnyObject) -> Vec<*mut AnyObject> {
    if arr.is_null() {
        return vec![];
    }
    // SAFETY: arr is an NSArray.
    unsafe {
        let n: usize = msg_send![arr, count];
        (0..n).map(|i| msg_send![arr, objectAtIndex: i]).collect()
    }
}

fn nsarray(items: &[*mut AnyObject]) -> Result<Retained<AnyObject>> {
    let cls = class(c"NSArray")?;
    // SAFETY: arrayWithObjects:count: copies `count` object pointers.
    let arr: Option<Retained<AnyObject>> = unsafe { msg_send![cls, arrayWithObjects: items.as_ptr(), count: items.len()] };
    arr.ok_or_else(|| capture_error("cannot build NSArray"))
}

pub struct SckBackend {
    pub exclude: Vec<String>,
    pub shows_cursor: bool,
    filter: Option<(Retained<AnyObject>, u32, Instant)>,
}

// SAFETY: the filter is an immutable SCContentFilter used from one capture
// thread at a time (the capturer owns the backend).
unsafe impl Send for SckBackend {}

impl SckBackend {
    pub fn new(exclude: Vec<String>, shows_cursor: bool) -> Result<Self> {
        class(c"SCShareableContent")?;
        class(c"SCScreenshotManager")?;
        Ok(SckBackend { exclude, shows_cursor, filter: None })
    }

    fn content(&self) -> Result<Retained<AnyObject>> {
        let cls = class(c"SCShareableContent")?;
        // The retained pointer crosses threads as an address.
        let (tx, rx) = mpsc::channel::<(usize, String)>();
        let block = RcBlock::new(move |content: *mut AnyObject, err: *mut AnyObject| {
            // SAFETY: content is valid for the block's duration; retain to keep it.
            let c = unsafe { Retained::retain(content) }.map(|r| Retained::into_raw(r) as usize).unwrap_or(0);
            let _ = tx.send((c, error_text(err)));
        });
        // SAFETY: the documented class method; the block is copied by the callee.
        unsafe {
            let _: () = msg_send![cls, getShareableContentExcludingDesktopWindows: Bool::NO,
                onScreenWindowsOnly: Bool::YES, completionHandler: &*block];
        }
        match rx.recv_timeout(Duration::from_secs(5)) {
            // SAFETY: balanced with into_raw in the block.
            Ok((c, _)) if c != 0 => Ok(unsafe { Retained::from_raw(c as *mut AnyObject) }.expect("non-null")),
            Ok((_, e)) => Err(capture_error(format!("no shareable content (Screen Recording permission?): {e}"))),
            Err(_) => Err(capture_error("ScreenCaptureKit timed out")),
        }
    }

    fn get_filter(&mut self, display: &DisplayGeometry) -> Result<Retained<AnyObject>> {
        if let Some((f, id, at)) = &self.filter {
            if *id == display.display_id && at.elapsed() < Duration::from_secs(5) {
                return Ok(f.clone());
            }
        }
        let content = self.content()?;
        // SAFETY: SCShareableContent properties returning NSArrays.
        let (displays, apps): (*mut AnyObject, *mut AnyObject) =
            unsafe { (msg_send![&*content, displays], msg_send![&*content, applications]) };
        let sc_display = array_items(displays).into_iter().find(|d| {
            // SAFETY: SCDisplay.displayID is a CGDirectDisplayID.
            let id: u32 = unsafe { msg_send![*d, displayID] };
            id == display.display_id
        });
        let Some(sc_display) = sc_display else {
            return Err(capture_error(format!("display {} not shareable", display.display_id)));
        };
        let excluded: Vec<*mut AnyObject> = array_items(apps)
            .into_iter()
            .filter(|a| {
                // SAFETY: SCRunningApplication.bundleIdentifier is an NSString.
                let bid: *mut AnyObject = unsafe { msg_send![*a, bundleIdentifier] };
                self.exclude.contains(&nsstring(bid))
            })
            .collect();
        let apps_arr = nsarray(&excluded)?;
        let none = nsarray(&[])?;
        let fcls = class(c"SCContentFilter")?;
        // SAFETY: alloc + the documented designated initializer.
        let filter: Option<Retained<AnyObject>> = unsafe {
            let a: Allocated<AnyObject> = msg_send![fcls, alloc];
            msg_send![a, initWithDisplay: sc_display, excludingApplications: &*apps_arr, exceptingWindows: &*none]
        };
        let filter = filter.ok_or_else(|| capture_error("cannot create SCContentFilter"))?;
        self.filter = Some((filter.clone(), display.display_id, Instant::now()));
        Ok(filter)
    }

    /// One screenshot at (w, h) pixels, as RGB.
    pub fn grab(&mut self, display: &DisplayGeometry, w: u32, h: u32) -> Result<RgbImage> {
        let filter = self.get_filter(display)?;
        let ccls = class(c"SCStreamConfiguration")?;
        // SAFETY: SCStreamConfiguration setters with their documented types.
        let cfg: Retained<AnyObject> = unsafe {
            let c: Option<Retained<AnyObject>> = msg_send![ccls, new];
            let c = c.ok_or_else(|| capture_error("cannot create SCStreamConfiguration"))?;
            let _: () = msg_send![&*c, setWidth: w as usize];
            let _: () = msg_send![&*c, setHeight: h as usize];
            let _: () = msg_send![&*c, setShowsCursor: Bool::new(self.shows_cursor)];
            let _: () = msg_send![&*c, setScalesToFit: Bool::YES];
            c
        };
        let mcls = class(c"SCScreenshotManager")?;
        let (tx, rx) = mpsc::channel::<(usize, String)>();
        let block = RcBlock::new(move |image: *const c_void, err: *mut AnyObject| {
            // SAFETY: retain the CGImage past the block; released after copying.
            let img = if image.is_null() { 0 } else { unsafe { CGImageRetain(image) as usize } };
            let _ = tx.send((img, error_text(err)));
        });
        // SAFETY: the documented class method; the block is copied by the callee.
        unsafe {
            let _: () = msg_send![mcls, captureImageWithFilter: &*filter, configuration: &*cfg, completionHandler: &*block];
        }
        let (img, err) = rx.recv_timeout(Duration::from_secs(5)).map_err(|_| capture_error("ScreenCaptureKit timed out"))?;
        if img == 0 {
            return Err(capture_error(format!("capture failed: {err}")));
        }
        let image = img as CGImageRef;
        let out = cgimage_to_rgb(image);
        // SAFETY: balanced with CGImageRetain above.
        unsafe { CGImageRelease(image) };
        out
    }
}

/// BGRA (or BGRX) CGImage pixels -> RGB.
fn cgimage_to_rgb(image: CGImageRef) -> Result<RgbImage> {
    // SAFETY: image is a live CGImage; the copied CFData is released below.
    unsafe {
        let (w, h, bpr) = (CGImageGetWidth(image), CGImageGetHeight(image), CGImageGetBytesPerRow(image));
        if CGImageGetBitsPerPixel(image) != 32 {
            return Err(capture_error("unexpected pixel format from ScreenCaptureKit"));
        }
        let data = CGDataProviderCopyData(CGImageGetDataProvider(image));
        if data.is_null() {
            return Err(capture_error("no pixel data"));
        }
        let len = CFDataGetLength(data) as usize;
        let bytes = std::slice::from_raw_parts(CFDataGetBytePtr(data), len);
        let mut rgb = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            let row = &bytes[(y * bpr).min(len)..((y * bpr) + w * 4).min(len)];
            for px in row.chunks_exact(4) {
                rgb.extend_from_slice(&[px[2], px[1], px[0]]);
            }
        }
        CFRelease(data);
        RgbImage::from_raw(w as u32, h as u32, rgb).ok_or_else(|| capture_error("short pixel buffer"))
    }
}
