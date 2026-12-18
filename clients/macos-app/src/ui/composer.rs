//! The composer panel: one retained, borderless, non-activating panel at the
//! top of the screen holding the composer web view over a glass surface
//! (Liquid Glass on macOS 26 and later, a blurred material before, none with
//! Reduce Transparency: then the page draws an opaque fill). It takes the keyboard
//! for typing while the app the user works in stays frontmost, and is kept
//! out of screen capture. It takes clicks, so Drive mode treats it as a
//! window in the way, never as the target.

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplicationActivationOptions, NSAutoresizingMaskOptions, NSBackingStoreType, NSColor, NSEvent, NSGlassEffectView, NSPanel,
    NSResponder, NSRunningApplication, NSScreen, NSStatusWindowLevel, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial,
    NSVisualEffectState, NSVisualEffectView, NSWindow, NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
    NSWorkspace,
};
use objc2_foundation::{MainThreadMarker, NSObject, NSPoint, NSRect, NSSize};
use objc2_web_kit::WKWebView;

use super::web;
use crate::model::buddy::Home;
use crate::model::composer;

define_class!(
    // SAFETY: NSPanel has no subclassing requirements; no ivars, no Drop.
    #[unsafe(super(NSPanel, NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    pub struct ComposerPanel;

    impl ComposerPanel {
        // A borderless panel refuses key status by default: allow it for typing.
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main(&self) -> bool {
            false
        }
    }
);

pub struct Composer {
    panel: Retained<ComposerPanel>,
    pub web: Retained<WKWebView>,
    /// The last state rendered (patches only on change).
    pub rendered: String,
    pill: bool,
    /// The pill's width as the page measured it.
    pill_w: f64,
    /// Glass behind the editor and the pill (none: the page draws a fill).
    glass: Option<(Retained<NSView>, Retained<NSView>)>,
    /// The app that was frontmost when the composer was summoned.
    prior: Option<Retained<NSRunningApplication>>,
    /// The last other app seen frontmost (a Dock click makes rustfall front).
    pub last_other: Option<Retained<NSRunningApplication>>,
    /// Opening or closing: (start, opening), on the app's tick clock.
    anim: Option<(f64, bool)>,
    /// The app's tick clock (seconds), the same one the cursor runs on, so
    /// the fold and the arrow's flight hand over on the same frame.
    clock: f64,
}

/// Seconds the composer takes to open out of the arrow or fold back into it.
const ANIM_SECONDS: f64 = 0.3;

impl Composer {
    /// Hidden until [`Composer::show`]; the page loads now so the first
    /// summon is instant.
    pub fn new(mtm: MainThreadMarker, on: impl Fn(&str, &str) + 'static) -> Composer {
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(composer::PANEL_WIDTH, composer::height(false)));
        // SAFETY: NSPanel's designated initializer; the panel lives in `Composer`.
        let panel: Retained<ComposerPanel> = unsafe {
            msg_send![
                ComposerPanel::alloc(mtm),
                initWithContentRect: frame,
                styleMask: NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
                backing: NSBackingStoreType::Buffered,
                defer: false,
            ]
        };
        // SAFETY: kept alive by `Composer`, so not released on close.
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setLevel(NSStatusWindowLevel);
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        // No window shadow: it would lag the pill's width; the page draws a hairline.
        panel.setHasShadow(false);
        panel.setHidesOnDeactivate(false);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        // Never the user's work: the model does not see it. For a design
        // check, RUSTFALL_COMPOSER_IN_SCREENSHOTS=1 lets screenshots see it.
        let shots = std::env::var_os("RUSTFALL_COMPOSER_IN_SCREENSHOTS").is_some();
        panel.setSharingType(if shots { NSWindowSharingType::ReadOnly } else { NSWindowSharingType::None });
        // Take the pointer over the clear margin too, so the close button
        // over the corner keeps its hover.
        panel.setIgnoresMouseEvents(false);
        let web = web::make(mtm, "composer", (composer::PANEL_WIDTH, composer::height(false)), on);
        let root = NSView::initWithFrame(NSView::alloc(mtm), frame);
        let glass = backdrop(mtm, composer::HEIGHT / 2.0).zip(backdrop(mtm, composer::PILL_HEIGHT / 2.0));
        if let Some((shell, pill)) = &glass {
            root.addSubview(shell);
            root.addSubview(pill);
        }
        web.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        root.addSubview(&web); // on top: only text and controls are drawn by the page
        panel.setContentView(Some(&root));
        Composer {
            panel,
            web,
            rendered: String::new(),
            pill: false,
            pill_w: 160.0,
            glass,
            prior: None,
            last_other: None,
            anim: None,
            clock: 0.0,
        }
    }

    /// Whether glass is drawn behind the page.
    pub fn glass(&self) -> bool {
        self.glass.is_some()
    }

    /// The page measured its pill.
    pub fn set_pill_width(&mut self, w: f64) {
        if (self.pill_w - w).abs() >= 0.5 {
            self.pill_w = w;
            self.layout();
        }
    }

    fn layout(&self) {
        let Some((shell, pill)) = &self.glass else {
            return;
        };
        let w = self.panel.frame().size.width;
        let (s, p) = composer::surfaces(w, self.pill.then_some(self.pill_w));
        shell.setFrame(rect(s));
        pill.setHidden(p.is_none());
        if let Some(p) = p {
            pill.setFrame(rect(p));
        }
    }

    /// The pointer is over the capsule (or the close button on its corner),
    /// from the real pointer: the page's own :hover sticks when the pointer
    /// leaves a panel that is not key.
    pub fn hovered(&self) -> bool {
        if !self.is_shown() || self.anim.is_some() {
            return false;
        }
        let f = self.panel.frame();
        let ([sx, sy, sw, sh], _) = composer::surfaces(f.size.width, self.pill.then_some(self.pill_w));
        let m = NSEvent::mouseLocation();
        let (x, y) = (m.x - f.origin.x, m.y - f.origin.y);
        let pad = composer::MARGIN;
        x >= sx - pad && x <= sx + sw + pad && y >= sy && y <= sy + sh + pad
    }

    pub fn is_shown(&self) -> bool {
        self.panel.isVisible()
    }

    pub fn number(&self) -> isize {
        self.panel.windowNumber()
    }

    pub fn frame(&self) -> NSRect {
        self.panel.frame()
    }

    /// Where the arrow lands to open the composer: its middle, where it
    /// opens out from (Quartz global points, y down).
    pub fn landing(&self, mtm: MainThreadMarker) -> (f64, f64) {
        let Some(screen) = pointer_screen(mtm) else { return (0.0, 0.0) };
        let v = screen.visibleFrame();
        let h = composer::height(self.pill);
        let [x, y, w, _] = composer::place([v.origin.x, v.origin.y, v.size.width, v.size.height], h);
        let top = super::overlay::main_height(mtm) - (y + h);
        (x + w / 2.0, top + composer::MARGIN + composer::HEIGHT / 2.0)
    }

    /// The cursor's slot, while there is one to show: the composer is up and
    /// not opening, and not past the first moments of a fold (the cursor
    /// shrinks away in its slot then). The page's own layout, from the frame.
    pub fn home(&self, mtm: MainThreadMarker) -> Option<Home> {
        if !self.is_shown() {
            return None;
        }
        match self.anim {
            None => {}
            Some((start, false)) if self.clock - start < crate::model::buddy::VANISH => {}
            Some(_) => return None,
        }
        let f = self.panel.frame();
        // The page keeps its full width, centred, while the panel folds.
        let page = if self.anim.is_some() { composer::PANEL_WIDTH } else { f.size.width };
        let (center, mid_x, bottom) =
            composer::slot_home([f.origin.x, f.origin.y, f.size.width, f.size.height], page, super::overlay::main_height(mtm));
        Some(Home { center, mid_x, bottom })
    }

    /// Show by opening out from the middle, as the arrow lands.
    pub fn open_animated(&mut self, mtm: MainThreadMarker) {
        self.show(mtm);
        self.anim = Some((self.clock, true));
        self.step(self.clock);
    }

    /// Fold back to the middle, then hide.
    pub fn close_animated(&mut self) {
        // The keyboard goes back once it has folded: handing it back now
        // would hide and re-show the panel, a flash on the first frame.
        if self.is_shown() && self.anim.is_none_or(|(_, opening)| opening) {
            self.anim = Some((self.clock, false));
        }
    }

    /// One frame of an open or close at `now` (the app's tick clock); true
    /// while one runs.
    pub fn step(&mut self, now: f64) -> bool {
        self.clock = now;
        let Some((start, opening)) = self.anim else { return false };
        let u = ((now - start) / ANIM_SECONDS).min(1.0);
        let k = composer::fold(u, opening);
        let full = self.panel.frame();
        let target_w = composer::PANEL_WIDTH;
        let cx = full.origin.x + full.size.width / 2.0;
        let folded = composer::START_WIDTH + 2.0 * composer::MARGIN;
        let w = (folded + (target_w - folded) * k).round();
        self.panel.setFrame_display(rect([cx - w / 2.0, full.origin.y, w, full.size.height]), true);
        self.panel.setAlphaValue(0.7 + 0.3 * k);
        // Only glass while it is narrow: the words and buttons fade before
        // the edges cut into them, and come back as it reaches full width.
        let c = ((k - 0.55) / 0.4).clamp(0.0, 1.0);
        self.web.setAlphaValue(c * c * (3.0 - 2.0 * c));
        // The page keeps its full width, centred: the shell reveals it.
        self.web.setAutoresizingMask(NSAutoresizingMaskOptions::empty());
        self.web.setFrame(rect([(w - target_w) / 2.0, 0.0, target_w, full.size.height]));
        self.layout();
        if u < 1.0 {
            return true;
        }
        self.anim = None;
        self.panel.setAlphaValue(1.0);
        self.web.setAlphaValue(1.0);
        if opening {
            self.panel.setFrame_display(rect([cx - target_w / 2.0, full.origin.y, target_w, full.size.height]), true);
            self.web.setFrame(rect([0.0, 0.0, target_w, full.size.height]));
            self.web
                .setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
            self.layout();
        } else {
            let key = self.panel.isKeyWindow();
            self.panel.orderOut(None);
            if key && let Some(app) = &self.prior {
                app.activateWithOptions(NSApplicationActivationOptions::empty());
            }
            self.panel.setFrame_display(rect([cx - target_w / 2.0, full.origin.y, target_w, full.size.height]), false);
            self.web.setFrame(rect([0.0, 0.0, target_w, full.size.height]));
            self.web
                .setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        }
        false
    }

    /// Show on the screen under the pointer and take the keyboard.
    pub fn show(&mut self, mtm: MainThreadMarker) {
        let me = std::process::id() as i32;
        self.prior = NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .filter(|a| a.processIdentifier() != me)
            .or_else(|| self.last_other.clone());
        self.place(pointer_screen(mtm));
        self.panel.makeKeyAndOrderFront(None);
        self.panel.makeFirstResponder(Some(&self.web));
        web::eval(&self.web, "window.ff && ff.focus()");
    }

    /// Hide, keeping the draft, and hand the keyboard back.
    pub fn hide(&mut self) {
        self.yield_focus();
        self.panel.orderOut(None);
    }

    /// Give the keyboard back to the app that was frontmost, if the
    /// composer has it (before the agent acts, and on hide). The panel
    /// never activated rustfall, so dropping key status is what returns
    /// the keys; activating that app covers it having lost the front.
    pub fn yield_focus(&self) {
        if !self.panel.isKeyWindow() {
            return;
        }
        let shown = self.is_shown();
        self.panel.orderOut(None);
        if let Some(app) = &self.prior {
            app.activateWithOptions(NSApplicationActivationOptions::empty());
        }
        if shown {
            self.panel.orderFrontRegardless(); // visible again, not key
        }
    }

    /// Grow or shrink for the pill row, keeping the top edge.
    pub fn set_pill(&mut self, mtm: MainThreadMarker, pill: bool) {
        if self.pill != pill {
            self.pill = pill;
            if self.is_shown() {
                self.place(self.panel.screen().or_else(|| pointer_screen(mtm)));
            }
        }
    }

    fn place(&self, screen: Option<Retained<NSScreen>>) {
        let Some(screen) = screen else {
            return;
        };
        let v = screen.visibleFrame();
        let [x, y, w, h] = composer::place([v.origin.x, v.origin.y, v.size.width, v.size.height], composer::height(self.pill));
        self.panel.setFrame_display(rect([x, y, w, h]), true);
        self.layout();
    }

    /// Shots only: let `screencapture` see the panel.
    pub fn set_visible_to_capture(&self, on: bool) {
        self.panel.setSharingType(if on { NSWindowSharingType::ReadOnly } else { NSWindowSharingType::None });
    }

    /// Shots only: show without taking the keyboard.
    pub fn show_for_shot(&mut self, mtm: MainThreadMarker) {
        self.place(pointer_screen(mtm));
        self.panel.orderFrontRegardless();
    }

    pub fn eval(&self, js: &str) {
        web::eval(&self.web, js);
    }
}

/// The screen under the pointer (the one the user invoked from).
fn pointer_screen(mtm: MainThreadMarker) -> Option<Retained<NSScreen>> {
    let m = NSEvent::mouseLocation();
    let inside = |f: NSRect| {
        m.x >= f.origin.x && m.x < f.origin.x + f.size.width && m.y >= f.origin.y && m.y <= f.origin.y + f.size.height
    };
    NSScreen::screens(mtm).iter().find(|s| inside(s.frame())).or_else(|| NSScreen::mainScreen(mtm))
}

fn rect(r: [f64; 4]) -> NSRect {
    NSRect::new(NSPoint::new(r[0], r[1]), NSSize::new(r[2], r[3]))
}

/// A rounded glass surface: Liquid Glass where the system has it (looked up
/// at run time: the app also runs on macOS 14), else a blurred material.
/// None with Reduce Transparency.
fn backdrop(mtm: MainThreadMarker, radius: f64) -> Option<Retained<NSView>> {
    if NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceTransparency() {
        return None;
    }
    if AnyClass::get(c"NSGlassEffectView").is_some() {
        let g = NSGlassEffectView::new(mtm);
        g.setCornerRadius(radius);
        return Some(g.into_super());
    }
    let v = NSVisualEffectView::new(mtm);
    v.setMaterial(NSVisualEffectMaterial::Popover);
    v.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    v.setState(NSVisualEffectState::Active);
    v.setWantsLayer(true);
    // SAFETY: a layer-backed view's CALayer; plain property setters.
    unsafe {
        let layer: Option<Retained<AnyObject>> = msg_send![&*v, layer];
        if let Some(l) = layer {
            let _: () = msg_send![&*l, setCornerRadius: radius];
            let _: () = msg_send![&*l, setMasksToBounds: true];
        }
    }
    Some(v.into_super())
}
