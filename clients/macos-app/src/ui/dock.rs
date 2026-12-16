//! The Dock icon as a home for the cursor: where the icon is on screen, the
//! Ember arrow drawn as a vector (sharp at any size, with depth), and the
//! icon without its arrow while the arrow is out at the composer.

use block2::RcBlock;
use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_app_kit::{NSApplication, NSBezierPath, NSColor, NSGradient, NSGradientDrawingOptions, NSImage, NSRunningApplication};
use objc2_foundation::{MainThreadMarker, NSPoint, NSRect, NSSize, NSString};
use rustfall_macos::ax::AxNode;

use super::overlay;
use crate::model::buddy::Launch;

/// The Ember arrow in its 32-unit drawing (assets/cursors/ember.svg).
const ARROW: [(f64, f64); 7] = [(3.0, 3.0), (20.8, 15.9), (14.0, 16.6), (18.5, 25.1), (14.6, 27.0), (10.1, 18.4), (5.0, 23.4)];
const SHINE: [(f64, f64); 3] = [(4.6, 5.6), (6.1, 19.7), (7.6, 16.6)];
/// Tip to tail height of the arrow in drawing units.
const HEIGHT: f64 = crate::model::buddy::ARROW_HEIGHT;

/// Where the arrow sits in the app icon, as fractions of the icon's side:
/// the tip, and the arrow's height.
pub const ICON_TIP: (f64, f64) = (0.305, 0.242);
pub const ICON_HEIGHT: f64 = 0.54;

/// Points of `shape` for an arrow whose tip is at `tip`, `height` points
/// tall, turned `tilt` degrees about the tip (y down), then stretched by
/// `stretch.0` along the heading `stretch.1` (degrees) and thinned across it.
fn place(shape: &[(f64, f64)], tip: (f64, f64), height: f64, tilt: f64, stretch: (f64, f64)) -> Vec<NSPoint> {
    let k = height / HEIGHT;
    let (sin, cos) = tilt.to_radians().sin_cos();
    let (f, (uy, ux)) = (stretch.0, stretch.1.to_radians().sin_cos());
    shape
        .iter()
        .map(|&(x, y)| {
            let (dx, dy) = ((x - 3.0) * k, (y - 3.0) * k);
            let (rx, ry) = (dx * cos - dy * sin, dx * sin + dy * cos);
            let along = rx * ux + ry * uy;
            let (px, py) = (rx - along * ux, ry - along * uy);
            let thin = 1.0 / f.sqrt();
            NSPoint::new(tip.0 + along * f * ux + px * thin, tip.1 + along * f * uy + py * thin)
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
///
/// `lift` scales that depth: 1 is the big launch arrow, 0 an arrow lying flat
/// on the glass (the slot, and the ends of a hop).
pub fn draw_arrow(tip: (f64, f64), height: f64, tilt: f64, alpha: f64, stretch: (f64, f64), lift: f64) {
    let place = |shape: &[(f64, f64)], tip, height, tilt| place(shape, tip, height, tilt, stretch);
    let k = height / HEIGHT;
    let depth = (height * 0.07).clamp(1.0, 6.0) * lift;
    if depth > 0.05 {
        let shadow = path(&place(&ARROW, (tip.0 + depth * 1.6, tip.1 + depth * 2.4), height, tilt));
        overlay::hex(0x000000, 0.22 * alpha * lift.min(1.0)).setFill();
        shadow.fill();
    }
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

/// The launch at `t` in view points (`local` maps from global): a warm
/// glow, a motion-blur smear of fading copies, the arrow squashed and
/// stretched along its path, and at the composer end the arrow melting into
/// the composer's capsule (`capsule` is its width and height).
pub fn draw_launch(l: &Launch, t: f64, local: impl Fn((f64, f64)) -> (f64, f64), capsule: (f64, f64)) {
    if !l.started(t) {
        return;
    }
    let m = l.morph(t);
    let tip = local(l.flight.point(t));
    let size = l.size(t);
    let (tilt, stretch) = (l.tilt(t), l.stretch(t));
    let body = (tip.0 + size * 0.32, tip.1 + size * 0.45);
    // A soft warm glow, strongest mid-flight.
    // A hop glows as it lifts off or comes in to land.
    let glow =
        ((1.0 - m) * (0.35 + (stretch.0 - 1.0) / 0.28 * 0.65) + if l.hop { 0.35 * l.lift(t) } else { 0.0 }).clamp(0.0, 1.0);
    if glow > 0.01 {
        let g = NSGradient::initWithStartingColor_endingColor(
            NSGradient::alloc(),
            &overlay::hex(0xFF7A45, 0.32 * glow),
            &overlay::hex(0xFF7A45, 0.0),
        );
        if let Some(g) = g {
            let c = NSPoint::new(body.0, body.1);
            g.drawFromCenter_radius_toCenter_radius_options(c, 0.0, c, size * 1.5, NSGradientDrawingOptions::empty());
        }
    }
    // Motion blur: a smear of faint, tapering copies along the path.
    for (q, sz, a) in l.ghosts(t) {
        let q = local(q);
        overlay::hex(0xFF662E, 0.075 * a * a * (1.0 - m)).setFill();
        path(&place(&ARROW, q, sz * (0.82 + 0.18 * a), tilt, stretch)).fill();
    }
    if m < 1.0 {
        // Shrinks into the capsule's middle as it melts.
        let s = size * (1.0 - 0.45 * m);
        let tip = (tip.0 - s * 0.2 * m, tip.1 - s * 0.35 * m);
        let lift = if l.hop { l.lift(t) } else { 1.0 };
        draw_arrow(tip, s, tilt * (1.0 - m), 1.0 - m, (1.0 + (stretch.0 - 1.0) * (1.0 - m), stretch.1), lift);
    }
    if m > 0.0 {
        // The capsule swells out of the arrow: round, then the composer's shape.
        let w = size * 0.8 + (capsule.0 - size * 0.8) * m;
        let h = size * 0.8 + (capsule.1 - size * 0.8) * m;
        let r = rect_around(tip, w / 2.0, h / 2.0);
        let c = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(r, h / 2.0, h / 2.0);
        NSColor::controlBackgroundColor().colorWithAlphaComponent(0.94 * m).setFill();
        c.fill();
        overlay::hex(0xFF662E, 0.6 * (m * (1.0 - m) * 4.0).powi(2)).setStroke();
        c.setLineWidth(2.0);
        c.stroke();
    }
}

fn rect_around(c: (f64, f64), rx: f64, ry: f64) -> NSRect {
    NSRect::new(NSPoint::new(c.0 - rx, c.1 - ry), NSSize::new(2.0 * rx, 2.0 * ry))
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
        let ghost = path(&place(&ARROW, (s * ICON_TIP.0, s * ICON_TIP.1), s * ICON_HEIGHT, 0.0, (1.0, 0.0)));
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
