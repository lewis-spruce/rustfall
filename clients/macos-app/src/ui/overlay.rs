//! The companion overlay: one transparent, click-through panel per screen at
//! screen-saver level, kept out of screen capture (`sharingType = none`, and
//! its window number in `own_windows`). It draws the Ember cursor with its
//! hotspot on the point where rustfall acts, the label or confirmation pill,
//! the speech bubble and Guide marks. Clicks pass through except over a pill.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSBezierPath, NSColor, NSEvent, NSFont, NSFontAttributeName, NSFontWeightMedium, NSFontWeightSemibold,
    NSForegroundColorAttributeName, NSImage, NSLineCapStyle, NSPanel, NSScreen, NSScreenSaverWindowLevel, NSStringDrawing,
    NSView, NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{MainThreadMarker, NSData, NSDictionary, NSPoint, NSRect, NSSize, NSString};

use crate::model::buddy::{self, Buddy, State};

pub type Shared = Rc<RefCell<Buddy>>;

/// A pill button, in screen-local flipped points.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Hit {
    Stop,
    Cancel,
    Now,
}

pub struct ViewIvars {
    buddy: Shared,
    /// Quartz origin of this screen (global points, top-left).
    origin: (f64, f64),
    ember: Retained<NSImage>,
    /// Pill and its buttons from the last draw, screen-local.
    pill: Cell<Option<[f64; 4]>>,
    buttons: RefCell<Vec<(Hit, [f64; 4])>>,
}

define_class!(
    // SAFETY: NSView has no subclassing requirements; no Drop.
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ViewIvars]
    pub struct OverlayView;

    impl OverlayView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _e: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            self.draw();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) {
            let p = self.convertPoint_fromView(e.locationInWindow(), None);
            let hit = self
                .ivars()
                .buttons
                .borrow()
                .iter()
                .find(|(_, r)| inside(*r, (p.x, p.y)))
                .map(|(h, _)| *h);
            let mut b = self.ivars().buddy.borrow_mut();
            match hit {
                Some(Hit::Stop) => b.press_stop(),
                Some(Hit::Cancel) => b.answer_confirm(false),
                Some(Hit::Now) => b.answer_confirm(true),
                None => {}
            }
        }
    }
);

fn inside(r: [f64; 4], p: (f64, f64)) -> bool {
    p.0 >= r[0] && p.0 <= r[0] + r[2] && p.1 >= r[1] && p.1 <= r[1] + r[3]
}

fn rect(r: [f64; 4]) -> NSRect {
    NSRect::new(NSPoint::new(r[0], r[1]), NSSize::new(r[2], r[3]))
}

pub fn hex(v: u32, a: f64) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(
        ((v >> 16) & 0xFF) as f64 / 255.0,
        ((v >> 8) & 0xFF) as f64 / 255.0,
        (v & 0xFF) as f64 / 255.0,
        a,
    )
}

pub const CANOPY: u32 = 0xFF6233;
pub const HOLD: u32 = 0xF2A600;
pub const CUTAWAY: u32 = 0xE3365A;
pub const LANDED: u32 = 0x1FA971;
pub const INK: u32 = 0x15171C;
pub const INK2: u32 = 0x5A606C;

fn dot_color(s: State) -> u32 {
    match s {
        State::Waiting | State::Paused => HOLD,
        State::Error => CUTAWAY,
        State::Done => LANDED,
        _ => CANOPY,
    }
}

struct Text {
    s: Retained<NSString>,
    attrs: Retained<NSDictionary<objc2_foundation::NSString, AnyObject>>,
}

impl Text {
    fn new(s: &str, size: f64, weight: f64, color: u32) -> Text {
        // SAFETY: framework constants and plain object construction.
        let attrs = unsafe {
            let font = NSFont::systemFontOfSize_weight(size, weight);
            let color = hex(color, 1.0);
            NSDictionary::from_slices(
                &[NSFontAttributeName, NSForegroundColorAttributeName],
                &[font.as_ref() as &AnyObject, color.as_ref() as &AnyObject],
            )
        };
        Text { s: NSString::from_str(s), attrs }
    }
    fn width(&self) -> f64 {
        // SAFETY: measuring a string with valid attributes.
        unsafe { self.s.sizeWithAttributes(Some(&self.attrs)).width }
    }
    /// Draw vertically centred on `cy`.
    fn draw(&self, x: f64, cy: f64) {
        // SAFETY: drawing inside drawRect.
        unsafe {
            let h = self.s.sizeWithAttributes(Some(&self.attrs)).height;
            self.s.drawAtPoint_withAttributes(NSPoint::new(x, cy - h / 2.0), Some(&self.attrs));
        }
    }
}

fn capsule(r: [f64; 4], fill: &NSColor, stroke: Option<&NSColor>) {
    let p = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect(r), r[3] / 2.0, r[3] / 2.0);
    fill.setFill();
    p.fill();
    if let Some(s) = stroke {
        s.setStroke();
        p.setLineWidth(0.5);
        p.stroke();
    }
}

fn circle(c: (f64, f64), r: f64) -> Retained<NSBezierPath> {
    NSBezierPath::bezierPathWithOvalInRect(rect([c.0 - r, c.1 - r, 2.0 * r, 2.0 * r]))
}

impl OverlayView {
    fn new(mtm: MainThreadMarker, frame: NSRect, origin: (f64, f64), scale: f64, buddy: Shared) -> Retained<Self> {
        let data = NSData::with_bytes(buddy::ember_png(scale));
        let ember = NSImage::initWithData(NSImage::alloc(), &data).unwrap_or_default();
        // The 2x and 3x PNGs are 64 and 96 px: show them at 32 x 32 points.
        ember.setSize(NSSize::new(buddy::CURSOR_SIZE, buddy::CURSOR_SIZE));
        let this = Self::alloc(mtm).set_ivars(ViewIvars {
            buddy,
            origin,
            ember,
            pill: Cell::new(None),
            buttons: RefCell::new(Vec::new()),
        });
        // SAFETY: NSView's designated initializer.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn local(&self, p: (f64, f64)) -> (f64, f64) {
        (p.0 - self.ivars().origin.0, p.1 - self.ivars().origin.1)
    }

    fn draw(&self) {
        let b = self.ivars().buddy.borrow();
        let mut buttons = Vec::new();
        let mut pill = None;
        // Guide marks.
        for m in &b.marks {
            let (x, y) = self.local((m.rect[0], m.rect[1]));
            let r = [x, y, m.rect[2], m.rect[3]];
            let c = hex(CANOPY, 1.0);
            match m.kind {
                "circle" => {
                    let p = NSBezierPath::bezierPathWithOvalInRect(rect(r));
                    p.setLineWidth(3.0);
                    c.setStroke();
                    p.stroke();
                }
                "highlight" => {
                    let rr = [r[0] - 3.0, r[1] - 3.0, r[2] + 6.0, r[3] + 6.0];
                    let p = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect(rr), 6.0, 6.0);
                    hex(CANOPY, 0.14).setFill();
                    p.fill();
                    p.setLineWidth(2.5);
                    c.setStroke();
                    p.stroke();
                }
                "arrow" => {
                    let p = NSBezierPath::bezierPath();
                    p.moveToPoint(NSPoint::new(r[0], r[1]));
                    p.lineToPoint(NSPoint::new(r[0] + r[2], r[1] + r[3]));
                    p.setLineWidth(3.0);
                    c.setStroke();
                    p.stroke();
                }
                _ => {}
            }
            if let Some(label) = &m.label {
                let t = Text::new(label, 13.0, unsafe { NSFontWeightSemibold }, 0xFFFFFF);
                let w = t.width() + 20.0;
                let box_ = [r[0] + r[2] / 2.0 - w / 2.0, r[1] + r[3] + 10.0, w, 26.0];
                capsule(box_, &c, None);
                t.draw(box_[0] + 10.0, box_[1] + 13.0);
            }
        }
        // Click ripple.
        if let Some((p, at)) = b.ripple {
            let k = ((b.time - at) / 0.6).clamp(0.0, 1.0);
            let c = circle(self.local(p), 13.0 * (0.4 + 1.2 * k));
            c.setLineWidth(2.0);
            hex(CANOPY, 0.7 * (1.0 - k)).setStroke();
            c.stroke();
        }
        // The big arrow between the Dock and the composer.
        if let Some(l) = b.launch {
            let capsule = (crate::model::composer::START_WIDTH, crate::model::composer::HEIGHT);
            super::dock::draw_launch(&l, b.time, |p| self.local(p), capsule);
        }
        if b.shown() {
            let tip = self.local(b.tip);
            let still = NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion();
            let docked = b.docked();
            let hop = b.hop.filter(|h| h.started(b.time));
            // Docked, pills and the bubble hang under the composer, not the slot.
            let center = match b.home.filter(|_| docked) {
                Some(h) => self.local((h.mid_x, h.bottom + 20.0)),
                None => (tip.0 + 13.0, tip.1 + 13.0),
            };
            if b.state == State::Listening && !docked {
                for (i, a) in [(0, 0.55), (1, 0.22)] {
                    let r = 11.0 * (1.0 + b.mic_level * 0.9 + i as f64 * 0.4);
                    let c = circle(center, r);
                    c.setLineWidth(1.5);
                    hex(CANOPY, a).setStroke();
                    c.stroke();
                }
            }
            // Waiting on the model by the pointer: a turning arc round the cursor.
            if b.thinking() && !docked && hop.is_none() {
                let ring_at = (tip.0 + 9.0, tip.1 + 11.0); // round the arrow's body
                let spin = if still { 0.0 } else { (b.time * 400.0) % 360.0 };
                let track = circle(ring_at, 18.0);
                track.setLineWidth(2.0);
                hex(CANOPY, 0.18).setStroke();
                track.stroke();
                let arc = NSBezierPath::bezierPath();
                arc.appendBezierPathWithArcWithCenter_radius_startAngle_endAngle_clockwise(
                    NSPoint::new(ring_at.0, ring_at.1),
                    18.0,
                    -spin,
                    -spin + 100.0,
                    false,
                );
                arc.setLineWidth(2.0);
                arc.setLineCapStyle(NSLineCapStyle::Round);
                hex(CANOPY, 0.95).setStroke();
                arc.stroke();
            }
            if let Some(h) = hop {
                // Popping out of the slot or flying back in: the launch's glow
                // and smear, with no capsule to melt into.
                super::dock::draw_launch(&h, b.time, |p| self.local(p), (0.0, 0.0));
            } else if docked {
                super::slot::draw_docked(&b, |p| self.local(p), still);
            } else {
                // A subtle particle trail while it flies (skipped with Reduce Motion).
                if let Some(f) = b.flight.filter(|_| !still) {
                    for (p, k) in f.trail(b.time) {
                        let p = self.local(p);
                        let dot = circle((p.0 + 6.0, p.1 + 6.0), 0.8 + 2.6 * k);
                        hex(CANOPY, 0.42 * k * k).setFill();
                        dot.fill();
                    }
                }
                // A press: the arrow dips for a moment as it lands, like a click.
                let press = b
                    .ripple
                    .filter(|(_, at)| b.time - at < 0.14)
                    .map_or(1.0, |(_, at)| 1.0 - 0.14 * (std::f64::consts::PI * (b.time - at) / 0.14).sin());
                let (ox, oy) = buddy::ember_origin(tip);
                let n = buddy::CURSOR_SIZE * press;
                let (hx, hy) = (tip.0 - ox, tip.1 - oy);
                self.ivars().ember.drawInRect(rect([tip.0 - hx * press, tip.1 - hy * press, n, n]));
                // A small state badge (the cursor itself stays Ember orange).
                if matches!(b.state, State::Waiting | State::Paused | State::Error | State::Done) {
                    let c = circle((tip.0 + 24.0, tip.1 + 24.0), 6.5);
                    hex(dot_color(b.state), 1.0).setFill();
                    c.fill();
                    hex(0xFFFFFF, 1.0).setStroke();
                    c.setLineWidth(1.5);
                    c.stroke();
                }
            }
            if let Some(bubble) = &b.bubble {
                if docked {
                    draw_bubble(&bubble.text, bubble.transcript, (center.0 - 150.0, center.1 + 24.0), true);
                } else {
                    draw_bubble(&bubble.text, bubble.transcript, (center.0 + 24.0, center.1), false);
                }
            }
            let surface = hex(0xFFFFFF, 0.94);
            let hair = hex(INK, 0.12);
            let py = center.1 + 22.0 + 15.0;
            if let Some(c) = &b.confirm {
                let secs = c.remaining(b.time).ceil() as i64;
                let summary = Text::new(&c.summary, 12.0, unsafe { NSFontWeightSemibold }, INK);
                let when = Text::new(&format!("in {secs} s"), 12.0, 0.0, INK2);
                let cancel = Text::new("Cancel", 12.0, unsafe { NSFontWeightSemibold }, INK);
                let now = Text::new("Now", 12.0, unsafe { NSFontWeightSemibold }, CANOPY);
                let w = 6.0
                    + 22.0
                    + 8.0
                    + summary.width()
                    + 8.0
                    + when.width()
                    + 8.0
                    + 1.0
                    + 8.0
                    + cancel.width()
                    + 18.0
                    + 4.0
                    + now.width()
                    + 18.0
                    + 6.0;
                let r = [center.0 - w / 2.0, py - 17.0, w, 34.0];
                capsule(r, &surface, Some(&hair));
                let mut x = r[0] + 6.0;
                // Countdown ring.
                let ring = circle((x + 11.0, py), 10.0);
                ring.setLineWidth(2.2);
                hex(INK, 0.12).setStroke();
                ring.stroke();
                let frac = if c.total > 0.0 { c.remaining(b.time) / c.total } else { 0.0 };
                let arc = NSBezierPath::bezierPath();
                arc.appendBezierPathWithArcWithCenter_radius_startAngle_endAngle_clockwise(
                    NSPoint::new(x + 11.0, py),
                    10.0,
                    -90.0,
                    -90.0 + 360.0 * frac,
                    false,
                );
                arc.setLineWidth(2.2);
                hex(HOLD, 1.0).setStroke();
                arc.stroke();
                let n = Text::new(&secs.to_string(), 10.0, unsafe { NSFontWeightSemibold }, INK);
                n.draw(x + 11.0 - n.width() / 2.0, py);
                x += 30.0;
                summary.draw(x, py);
                x += summary.width() + 8.0;
                when.draw(x, py);
                x += when.width() + 8.0;
                hair.setFill();
                NSBezierPath::bezierPathWithRect(rect([x, py - 9.0, 0.5, 18.0])).fill();
                x += 9.0;
                let cr = [x, py - 11.0, cancel.width() + 18.0, 22.0];
                capsule(cr, &hex(INK, 0.07), None);
                cancel.draw(x + 9.0, py);
                buttons.push((Hit::Cancel, cr));
                x += cr[2] + 4.0;
                let nr = [x, py - 11.0, now.width() + 18.0, 22.0];
                now.draw(x + 9.0, py);
                buttons.push((Hit::Now, nr));
                pill = Some(r);
            } else if b.state != State::Idle && !b.label.is_empty() && !docked && b.home.is_none() {
                // With the composer up, its own status line says this: one label, not two.
                let t = Text::new(&b.label, 12.0, unsafe { NSFontWeightSemibold }, INK);
                let w = 10.0 + 6.0 + 7.0 + t.width() + 7.0 + 18.0 + 4.0;
                let r = [center.0 - w / 2.0, py - 13.0, w, 26.0];
                capsule(r, &surface, Some(&hair));
                hex(dot_color(b.state), 1.0).setFill();
                circle((r[0] + 13.0, py), 3.0).fill();
                t.draw(r[0] + 23.0, py);
                let sc = (r[0] + w - 4.0 - 9.0, py);
                hex(INK, 0.10).setFill();
                circle(sc, 9.0).fill();
                hex(INK, 1.0).setFill();
                NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect([sc.0 - 3.5, sc.1 - 3.5, 7.0, 7.0]), 1.5, 1.5)
                    .fill();
                buttons.push((Hit::Stop, [sc.0 - 9.0, sc.1 - 9.0, 18.0, 18.0]));
                pill = Some(r);
            }
        }
        let o = self.ivars().origin;
        self.ivars().pill.set(pill.map(|r| [r[0] + o.0, r[1] + o.1, r[2], r[3]]));
        *self.ivars().buttons.borrow_mut() = buttons;
    }
}

/// A speech bubble left-aligned at `at` (vertically centred, or with its top
/// edge there), wrapped at ~34 characters, at most 4 lines.
fn draw_bubble(text: &str, transcript: bool, at: (f64, f64), top: bool) {
    let mut lines: Vec<String> = Vec::new();
    for w in text.split_whitespace() {
        match lines.last_mut() {
            Some(l) if l.chars().count() + w.chars().count() < 34 => {
                l.push(' ');
                l.push_str(w);
            }
            _ => lines.push(w.to_string()),
        }
    }
    lines.truncate(4);
    let color = if transcript { INK2 } else { INK };
    let texts: Vec<Text> = lines.iter().map(|l| Text::new(l, 13.5, unsafe { NSFontWeightMedium }, color)).collect();
    let w = texts.iter().map(Text::width).fold(0.0, f64::max) + 24.0;
    let h = 18.0 * texts.len() as f64 + 18.0;
    let r = [at.0, if top { at.1 } else { at.1 - h / 2.0 }, w, h];
    let p = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect(r), 14.0, 14.0);
    hex(0xFFFFFF, 0.96).setFill();
    p.fill();
    hex(INK, 0.10).setStroke();
    p.setLineWidth(0.5);
    p.stroke();
    for (i, t) in texts.iter().enumerate() {
        t.draw(r[0] + 12.0, r[1] + 9.0 + 9.0 + 18.0 * i as f64);
    }
}

/// The panels, one per screen.
pub struct Overlay {
    pub buddy: Shared,
    panels: Vec<(Retained<NSPanel>, Retained<OverlayView>)>,
    visible_to_capture: bool,
}

/// Height of the main screen: Cocoa (bottom-left) to Quartz (top-left).
pub fn main_height(mtm: MainThreadMarker) -> f64 {
    NSScreen::screens(mtm).firstObject().map_or(0.0, |s| s.frame().size.height)
}

/// The middle of the screen under the pointer in Quartz global points
/// (where an app that is opening shows up).
pub fn screen_center(mtm: MainThreadMarker) -> (f64, f64) {
    let p = NSEvent::mouseLocation();
    let screens = NSScreen::screens(mtm);
    let under = screens.iter().find(|s| {
        let f = s.frame();
        p.x >= f.origin.x && p.x < f.origin.x + f.size.width && p.y >= f.origin.y && p.y < f.origin.y + f.size.height
    });
    under.or_else(|| screens.firstObject()).map_or((0.0, 0.0), |s| {
        let f = s.frame();
        (f.origin.x + f.size.width / 2.0, main_height(mtm) - (f.origin.y + f.size.height / 2.0))
    })
}

/// The pointer in Quartz global points.
pub fn pointer(mtm: MainThreadMarker) -> (f64, f64) {
    let p = NSEvent::mouseLocation();
    (p.x, main_height(mtm) - p.y)
}

impl Overlay {
    pub fn new(buddy: Shared) -> Overlay {
        Overlay { buddy, panels: Vec::new(), visible_to_capture: false }
    }

    /// One panel per screen (call again when screens change).
    pub fn show(&mut self, mtm: MainThreadMarker) {
        for (p, _) in self.panels.drain(..) {
            p.orderOut(None);
        }
        let main_h = main_height(mtm);
        for screen in NSScreen::screens(mtm).iter() {
            let f = screen.frame();
            let origin = (f.origin.x, main_h - (f.origin.y + f.size.height));
            // SAFETY: a borderless panel we keep alive in `panels`.
            let panel = unsafe {
                let p = NSPanel::initWithContentRect_styleMask_backing_defer(
                    NSPanel::alloc(mtm),
                    f,
                    NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
                    NSBackingStoreType::Buffered,
                    false,
                );
                p.setReleasedWhenClosed(false);
                p
            };
            panel.setLevel(NSScreenSaverWindowLevel);
            panel.setOpaque(false);
            panel.setBackgroundColor(Some(&NSColor::clearColor()));
            panel.setHasShadow(false);
            panel.setIgnoresMouseEvents(true);
            panel.setHidesOnDeactivate(false);
            panel.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::Stationary
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::IgnoresCycle,
            );
            panel.setSharingType(if self.visible_to_capture { NSWindowSharingType::ReadOnly } else { NSWindowSharingType::None });
            let size = NSRect::new(NSPoint::new(0.0, 0.0), f.size);
            let view = OverlayView::new(mtm, size, origin, screen.backingScaleFactor(), self.buddy.clone());
            panel.setContentView(Some(&view));
            panel.orderFrontRegardless();
            rustfall_macos::own_windows::set(panel.windowNumber() as i64, true);
            self.panels.push((panel, view));
        }
    }

    /// Let the model see rustfall (or not): include the overlay in capture.
    pub fn set_visible_to_capture(&mut self, on: bool) {
        self.visible_to_capture = on;
        for (p, _) in &self.panels {
            p.setSharingType(if on { NSWindowSharingType::ReadOnly } else { NSWindowSharingType::None });
        }
    }

    /// Redraw, and let clicks through except over a pill.
    pub fn refresh(&self, pointer: (f64, f64)) {
        let mut taking = Vec::new();
        for (p, v) in &self.panels {
            v.setNeedsDisplay(true);
            let over = v.ivars().pill.get().is_some_and(|r| {
                taking.push(r);
                inside([r[0] - 2.0, r[1] - 2.0, r[2] + 4.0, r[3] + 4.0], pointer)
            });
            if p.ignoresMouseEvents() == over {
                p.setIgnoresMouseEvents(!over);
                rustfall_macos::own_windows::set(p.windowNumber() as i64, !over);
            }
        }
        rustfall_macos::own_windows::set_taking_clicks(taking);
    }

    /// Window numbers to exclude from capture.
    pub fn window_numbers(&self) -> Vec<i64> {
        self.panels.iter().map(|(p, _)| p.windowNumber() as i64).collect()
    }
}
