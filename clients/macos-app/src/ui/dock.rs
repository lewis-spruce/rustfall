//! The Dock icon as a home for the cursor: where the icon is on screen, the
//! Ember arrow drawn as a vector (sharp at any size, with depth), and the
//! icon without its arrow while the arrow is out at the composer.

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_app_kit::{NSApplication, NSBezierPath, NSColor, NSImage, NSRunningApplication};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};
use rustfall_macos::ax::AxNode;

use super::overlay;

/// The Ember arrow in its 32-unit drawing (assets/cursors/ember.svg).
const ARROW: [(f64, f64); 7] = [(3.0, 3.0), (20.8, 15.9), (14.0, 16.6), (18.5, 25.1), (14.6, 27.0), (10.1, 18.4), (5.0, 23.4)];
const SHINE: [(f64, f64); 3] = [(4.6, 5.6), (6.1, 19.7), (7.6, 16.6)];
/// Tip to tail height of the arrow in drawing units.
const HEIGHT: f64 = 24.0;

/// Where the arrow sits in the app icon, as fractions of the icon's side:
/// the tip, and the arrow's height.
pub const ICON_TIP: (f64, f64) = (0.305, 0.242);
pub const ICON_HEIGHT: f64 = 0.54;

/// Points of `shape` for an arrow whose tip is at `tip`, `height` points
/// tall, turned `tilt` degrees about the tip (y down).
fn place(shape: &[(f64, f64)], tip: (f64, f64), height: f64, tilt: f64) -> Vec<NSPoint> {
    let k = height / HEIGHT;
    let (sin, cos) = tilt.to_radians().sin_cos();
    shape
        .iter()
        .map(|&(x, y)| {
            let (dx, dy) = ((x - 3.0) * k, (y - 3.0) * k);
            NSPoint::new(tip.0 + dx * cos - dy * sin, tip.1 + dx * sin + dy * cos)
        })
        .collect()
}

fn path(points: &[NSPoint]) -> Retained<NSBezierPath> {
    let p = NSBezierPath::bezierPath();
    p.moveToPoint(points[0]);
    for q in &points[1..] {
        p.lineToPoint(*q);
    }
    p.closePath();
    p
}

/// Draw the arrow in a flipped (y down) view: a soft shadow, an extruded
/// darker side for depth, the face, the outline and the shine.
pub fn draw_arrow(tip: (f64, f64), height: f64, tilt: f64, alpha: f64) {
    let k = height / HEIGHT;
    let depth = (height * 0.07).clamp(1.0, 6.0);
    let shadow = path(&place(&ARROW, (tip.0 + depth * 1.6, tip.1 + depth * 2.4), height, tilt));
    overlay::hex(0x000000, 0.22 * alpha).setFill();
    shadow.fill();
    let steps = depth.ceil() as usize;
    for i in (1..=steps).rev() {
        let d = depth * i as f64 / steps as f64;
        overlay::hex(0xB8401C, alpha).setFill();
        path(&place(&ARROW, (tip.0 + d * 0.6, tip.1 + d), height, tilt)).fill();
    }
    let face = path(&place(&ARROW, tip, height, tilt));
    overlay::hex(0xFF662E, alpha).setFill();
    face.fill();
    face.setLineWidth((1.3 * k).max(1.0));
    face.setLineJoinStyle(objc2_app_kit::NSLineJoinStyle::Round);
    overlay::hex(0x35252A, alpha).setStroke();
    face.stroke();
    overlay::hex(0xFFB875, alpha).setFill();
    path(&place(&SHINE, tip, height, tilt)).fill();
}

/// The Dock icon's frame in Quartz global points (y down), read through
/// accessibility from the Dock; None when the Dock hides it or says nothing.
pub fn icon_frame() -> Option<[f64; 4]> {
    let dock = NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str("com.apple.dock"));
    let pid = dock.firstObject()?.processIdentifier();
    let app = AxNode::application(pid);
    let ours = NSRunningApplication::currentApplication().localizedName()?.to_string();
    app.children()
        .into_iter()
        .filter(|l| l.role() == "AXList")
        .flat_map(|l| l.children())
        .find(|item| item.string("AXTitle").as_deref() == Some(ours.as_str()))?
        .frame()
}

/// Where the arrow's tip is in the Dock icon, and its height there; the
/// bottom middle of the main screen when the Dock does not say.
pub fn home(mtm: MainThreadMarker) -> ((f64, f64), f64) {
    let [x, y, w, h] = icon_frame().unwrap_or_else(|| {
        let height = overlay::main_height(mtm);
        let width = objc2_app_kit::NSScreen::screens(mtm).firstObject().map_or(1440.0, |s| s.frame().size.width);
        [width / 2.0 - 32.0, height - 72.0, 64.0, 64.0]
    });
    let side = w.min(h);
    ((x + side * ICON_TIP.0, y + side * ICON_TIP.1), side * ICON_HEIGHT)
}

/// The app icon without its arrow (a faint outline where it sits): shown in
/// the Dock while the arrow is out.
fn empty_icon() -> Retained<NSImage> {
    let block = RcBlock::new(move |_r: NSRect| -> Bool {
        let s = 512.0;
        let inset = s * 0.085;
        let tile = NSRect::new(NSPoint::new(inset, inset), NSSize::new(s - 2.0 * inset, s - 2.0 * inset));
        let r = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(tile, s * 0.18, s * 0.18);
        overlay::hex(0x1E1F2A, 1.0).setFill();
        r.fill();
        r.setLineWidth(3.0);
        NSColor::colorWithWhite_alpha(1.0, 0.10).setStroke();
        r.stroke();
        let ghost = path(&place(&ARROW, (s * ICON_TIP.0, s * ICON_TIP.1), s * ICON_HEIGHT, 0.0));
        ghost.setLineWidth(5.0);
        ghost.setLineJoinStyle(objc2_app_kit::NSLineJoinStyle::Round);
        let dash = [14.0, 12.0];
        // SAFETY: two valid lengths for the dash pattern.
        unsafe { ghost.setLineDash_count_phase(dash.as_ptr(), 2, 0.0) };
        overlay::hex(0xFF662E, 0.35).setStroke();
        ghost.stroke();
        Bool::YES
    });
    NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(512.0, 512.0), true, &block)
}

/// The arrow left the icon (true) or is back in it (false).
pub fn set_arrow_out(mtm: MainThreadMarker, out: bool) {
    let app = NSApplication::sharedApplication(mtm);
    let icon = out.then(empty_icon);
    // SAFETY: an image for the Dock tile; None restores the bundle icon.
    unsafe { app.setApplicationIconImage(icon.as_deref()) };
}
