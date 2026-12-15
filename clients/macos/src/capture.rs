//! Screen capture with ScreenCaptureKit, the core's `Capture` seam. Ported
//! from `ScreenCapturer` (Capture.swift).
//!
//! The core pulls one frame at a time (`grab`), so each frame is one
//! `SCScreenshotManager` capture of what the plan allows:
//!
//! - Full screen: the display, minus rustfall's own windows.
//! - Private mode: a filter that includes only the bound app instance, cut
//!   to the plan's region, then every pixel outside the target's window
//!   rectangles is blacked out before encoding, whatever the filter
//!   returned. The process must still be the bound one (pid plus start
//!   time) before and after the capture, or the frame reports no owner and
//!   the core's guard stops capture for good.
//!
//! Frames are BGRA, downscaled to a 1280 px long edge, and JPEG encoded with
//! ImageIO. A change gate ([`crate::frame::FrameGate`]) reports what changed
//! since the last changed frame (`Frame::change`): the core sends it as
//! `changed_rect` and skips unchanged frames until a heartbeat is due.

use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2_core_foundation::{
    CFDictionary, CFMutableData, CFNumber, CFRetained, CFString, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGImageByteOrderInfo, CGInterpolationQuality,
};
use objc2_foundation::{NSArray, NSError};
use objc2_image_io::{
    CGImageDestination, CGImageSource, kCGImageDestinationLossyCompressionQuality,
};
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
};

use rustfall_client_core::backend::{Capture, Change, Frame};
use rustfall_client_core::privacy::{CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use rustfall_client_core::protocol::DisplayInfo;

use crate::frame::{FrameGate, Pixels};
use crate::geometry::{MAX_EDGE, ShotMapping, frame_size, mask_rects};
use crate::process::{MacProbe, binding_of};
use crate::sys;

/// Moves a value across the completion handler's thread.
struct Sendable<T>(T);
// SAFETY: the wrapped Objective-C objects are only handed from the completion
// handler to the waiting thread, never used on both at once.
unsafe impl<T> Send for Sendable<T> {}

const TIMEOUT: Duration = Duration::from_secs(5);
/// kCVPixelFormatType_32BGRA.
const BGRA: u32 = u32::from_be_bytes(*b"BGRA");

fn describe(err: *mut NSError) -> String {
    // SAFETY: a non-null NSError from the completion handler.
    match unsafe { err.as_ref() } {
        Some(e) => e.localizedDescription().to_string(),
        None => "no result".into(),
    }
}

/// The shareable content (displays, windows, apps). Blocks until
/// ScreenCaptureKit answers. Needs Screen Recording.
pub fn shareable_content() -> Result<Retained<SCShareableContent>, String> {
    let (tx, rx) = mpsc::channel();
    let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        // SAFETY: the handler's content is valid for this call; retain keeps it.
        let r = unsafe { Retained::retain(content) }.ok_or_else(|| describe(err));
        let _ = tx.send(Sendable(r));
    });
    // SAFETY: the block lives until ScreenCaptureKit has copied it.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(false, true, &block)
    };
    rx.recv_timeout(TIMEOUT)
        .map_err(|_| "ScreenCaptureKit did not answer (Screen Recording granted?)".to_string())?
        .0
}

/// One screenshot of `filter` with `config`.
fn screenshot(
    filter: &SCContentFilter,
    config: &SCStreamConfiguration,
) -> Result<CFRetained<CGImage>, String> {
    let (tx, rx) = mpsc::channel();
    let block = RcBlock::new(move |image: *mut CGImage, err: *mut NSError| {
        // SAFETY: a CGImage valid for this call; retained before it is handed on.
        let r = std::ptr::NonNull::new(image)
            .map(|p| unsafe { CFRetained::retain(p) })
            .ok_or_else(|| describe(err));
        let _ = tx.send(Sendable(r));
    });
    // SAFETY: filter and config are valid; the block is copied by the callee.
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            filter,
            config,
            Some(&block),
        )
    };
    rx.recv_timeout(TIMEOUT)
        .map_err(|_| "screenshot timed out".to_string())?
        .0
}

/// Draw `image` into a BGRA buffer of `w` x `h` (scaling as needed).
pub fn render(image: &CGImage, w: usize, h: usize) -> Result<Pixels, String> {
    let mut px = Pixels::new(w, h);
    let ctx = bitmap(&mut px)?;
    CGContext::set_interpolation_quality(Some(&ctx), CGInterpolationQuality::High);
    let rect = CGRect {
        origin: CGPoint { x: 0.0, y: 0.0 },
        size: CGSize {
            width: w as f64,
            height: h as f64,
        },
    };
    CGContext::draw_image(Some(&ctx), rect, Some(image));
    drop(ctx);
    Ok(px)
}

/// A bitmap context drawing straight into `px` (BGRA, premultiplied first, little endian).
fn bitmap(px: &mut Pixels) -> Result<CFRetained<CGContext>, String> {
    let space = CGColorSpace::new_device_rgb().ok_or("no RGB colour space")?;
    let info = CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::PremultipliedFirst.0;
    // SAFETY: `px.data` is width * height * 4 bytes, rows `bytes_per_row` apart, and outlives the context.
    unsafe {
        CGBitmapContextCreate(
            px.data.as_mut_ptr().cast(),
            px.width,
            px.height,
            8,
            px.bytes_per_row,
            Some(&space),
            info,
        )
    }
    .ok_or_else(|| "cannot create a bitmap".to_string())
}

/// JPEG of `px` at `quality` (0...1).
pub fn encode_jpeg(px: &mut Pixels, quality: f64) -> Result<Vec<u8>, String> {
    let ctx = bitmap(px)?;
    let image = CGBitmapContextCreateImage(Some(&ctx)).ok_or("cannot create an image")?;
    let data = CFMutableData::new(None, 0).ok_or("no buffer")?;
    let kind = CFString::from_static_str("public.jpeg");
    // SAFETY: plain creation calls with valid CF objects; options are CFString -> CFNumber.
    unsafe {
        let dest = CGImageDestination::with_data(&data, &kind, 1, None).ok_or("no JPEG encoder")?;
        let q = CFNumber::new_f64(quality);
        let props = CFDictionary::<CFString, CFNumber>::from_slices(
            &[kCGImageDestinationLossyCompressionQuality],
            &[&*q],
        );
        dest.add_image(&image, Some(props.as_opaque()));
        if !dest.finalize() {
            return Err("JPEG encoding failed".into());
        }
    }
    let len = data.length() as usize;
    // SAFETY: CFData holds `len` bytes at byte_ptr.
    Ok(unsafe { std::slice::from_raw_parts(data.byte_ptr(), len) }.to_vec())
}

/// Decode a JPEG back to BGRA pixels (tests, diagnostics).
pub fn decode_jpeg(jpeg: &[u8]) -> Result<Pixels, String> {
    let data = objc2_core_foundation::CFData::from_bytes(jpeg);
    // SAFETY: valid CFData; index 0 of a one-image source.
    let image = unsafe {
        let src = CGImageSource::with_data(&data, None).ok_or("not an image")?;
        src.image_at_index(0, None).ok_or("no image")?
    };
    render(
        &image,
        CGImage::width(Some(&image)),
        CGImage::height(Some(&image)),
    )
}

/// The ScreenCaptureKit capture backend.
pub struct MacCapture {
    /// Private mode: the app instance frames may show. None: full screen.
    pub target: Option<TargetBinding>,
    pub jpeg_quality: f64,
    pub max_edge: u32,
    /// Let the model see rustfall's own windows (off by default).
    pub include_own_windows: bool,
    gate: FrameGate,
    probe: MacProbe,
}

impl MacCapture {
    pub fn new(target: Option<TargetBinding>) -> Self {
        MacCapture {
            target,
            jpeg_quality: 0.7,
            max_edge: MAX_EDGE,
            include_own_windows: false,
            gate: FrameGate::default(),
            probe: MacProbe,
        }
    }

    fn alive(&self, t: TargetBinding) -> bool {
        self.probe.start_time(t.pid) == Some(t.start_time)
    }
}

impl Capture for MacCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        sys::displays().iter().map(sys::info).collect()
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        sys::display(display).map(|d| d.rect())
    }

    /// On-screen normal windows with the app instance that owns each.
    fn windows(&self) -> Vec<WindowInfo> {
        sys::window_rows(true)
            .into_iter()
            .filter(|w| w.layer == 0)
            .filter_map(|w| {
                Some(WindowInfo {
                    owner: binding_of(w.pid)?,
                    rect: w.bounds,
                    on_screen: w.on_screen,
                })
            })
            .collect()
    }

    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let d = sys::display(display).ok_or("display not active (unknown, or asleep)")?;
        let area = d.with_region(plan.region);
        let (w, h) = frame_size(area.width_pt, area.height_pt, area.scale, self.max_edge);
        let private = plan.keep.as_ref().map(|keep| (keep, self.target));
        if let Some((_, None)) = private {
            return Err("Private mode without a bound target".into());
        }
        if let Some((_, Some(t))) = private
            && !self.alive(t)
        {
            // Exited or pid reused: report no owner, the core stops capture for good.
            return Ok(Frame {
                jpeg: Vec::new(),
                width: w,
                height: h,
                owner: None,
                change: Change::Unknown,
            });
        }
        let content = shareable_content()?;
        // SAFETY: reads of the shareable content's arrays.
        let filter = unsafe {
            let sc_display = content
                .displays()
                .iter()
                .find(|s| s.displayID() == display)
                .ok_or("display not shareable")?;
            let none = NSArray::from_slice(&[]);
            match private {
                Some((_, Some(t))) => {
                    let app = content
                        .applications()
                        .iter()
                        .find(|a| a.processID() == t.pid as i32)
                        .ok_or("target app not capturable")?;
                    SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
                        SCContentFilter::alloc(),
                        &sc_display,
                        &NSArray::from_slice(&[&*app]),
                        &none,
                    )
                }
                _ => {
                    let own: Vec<_> = if self.include_own_windows {
                        Vec::new()
                    } else {
                        content
                            .applications()
                            .iter()
                            .filter(|a| a.processID() == std::process::id() as i32)
                            .collect()
                    };
                    let own: Vec<&_> = own.iter().map(|a| &**a).collect();
                    SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                        SCContentFilter::alloc(),
                        &sc_display,
                        &NSArray::from_slice(&own),
                        &none,
                    )
                }
            }
        };
        // SAFETY: configuring a fresh configuration object.
        let config = unsafe {
            let c = SCStreamConfiguration::new();
            c.setWidth(w as usize);
            c.setHeight(h as usize);
            if area.rect() != d.rect() {
                c.setSourceRect(CGRect {
                    origin: CGPoint {
                        x: area.x - d.x,
                        y: area.y - d.y,
                    },
                    size: CGSize {
                        width: area.width_pt,
                        height: area.height_pt,
                    },
                });
            }
            c.setPixelFormat(BGRA);
            c.setShowsCursor(true);
            c
        };
        let image = screenshot(&filter, &config)?;
        let mut px = render(&image, w as usize, h as usize)?;
        let mut owner = None;
        if let Some((keep, Some(t))) = private {
            // Only the target's window rectangles survive, whatever the filter returned.
            let kept = px.mask(&mask_rects(keep, &ShotMapping::new(w, h, area)));
            // The process may have exited while capturing: then the frame has no owner.
            owner = (kept > 0 && self.alive(t)).then_some(t);
        }
        // The gate sees the masked pixels: only the target's windows count.
        let change = match self.gate.feed(&FrameGate::grid(&px), w, h) {
            Some(r) => Change::Changed(r),
            None => Change::Unchanged,
        };
        let jpeg = encode_jpeg(&mut px, self.jpeg_quality)?;
        Ok(Frame {
            jpeg,
            width: w,
            height: h,
            owner,
            change,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mask survives JPEG: nothing outside the window lights up once the
    /// frame is encoded and decoded (1 px allowed for JPEG ringing).
    #[test]
    fn masked_frames_stay_black_outside_the_window_after_jpeg() {
        let (w, h) = (872usize, 576usize);
        let mut px = Pixels::new(w, h);
        for y in 0..h {
            for x in 0..w {
                let o = y * px.bytes_per_row + x * 4;
                let v = if (16..856).contains(&x) && (16..560).contains(&y) {
                    35
                } else {
                    220
                };
                px.data[o..o + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        assert_eq!(px.mask(&[[16, 16, 840, 544]]), 1);
        let back = decode_jpeg(&encode_jpeg(&mut px, 0.7).unwrap()).unwrap();
        assert_eq!((back.width, back.height), (w, h));
        let mut lit = 0;
        for y in 0..h {
            for x in 0..w {
                let near = x + 1 >= 16 && x < 857 && y + 1 >= 16 && y < 561;
                if !near && back.luma(x, y) > 40 {
                    lit += 1;
                }
            }
        }
        assert_eq!(lit, 0);
        assert!(
            back.luma(400, 300) > 20 && back.luma(400, 300) < 60,
            "the window survives"
        );
    }

    /// One real frame of the main display (needs Screen Recording; skipped
    /// without it). Nothing is written to disk.
    #[test]
    fn grabs_one_real_frame_when_screen_recording_is_granted() {
        if !objc2_core_graphics::CGPreflightScreenCaptureAccess() {
            eprintln!("skipped: Screen Recording not granted");
            return;
        }
        if objc2_core_graphics::CGDisplayIsAsleep(objc2_core_graphics::CGMainDisplayID()) {
            eprintln!("skipped: the main display is asleep");
            return;
        }
        let mut c = MacCapture::new(None);
        let main = sys::main_display();
        let plan = CapturePlan {
            region: main.rect(),
            keep: None,
            windows: None,
        };
        let f = c.grab(main.id, &plan).expect("a frame");
        assert_eq!(
            (f.width, f.height),
            frame_size(main.width_pt, main.height_pt, main.scale, MAX_EDGE)
        );
        assert!(f.jpeg.starts_with(&[0xFF, 0xD8]) && f.jpeg.len() > 1000);
        assert_eq!(f.owner, None);
        assert!(
            matches!(f.change, Change::Changed(_)),
            "the first frame counts as changed"
        );
        let back = decode_jpeg(&f.jpeg).unwrap();
        assert_eq!((back.width as u32, back.height as u32), (f.width, f.height));
    }
}
