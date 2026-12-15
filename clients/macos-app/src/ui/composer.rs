//! The composer panel: one retained, borderless, non-activating panel at the
//! top of the screen holding the composer web view. It takes the keyboard
//! for typing while the app the user works in stays frontmost, and is kept
//! out of screen capture. It takes clicks, so Drive mode treats it as a
//! window in the way, never as the target.

use objc2::rc::Retained;
use objc2::{MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplicationActivationOptions, NSBackingStoreType, NSColor, NSEvent, NSPanel, NSResponder, NSRunningApplication, NSScreen,
    NSStatusWindowLevel, NSWindow, NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{MainThreadMarker, NSObject, NSPoint, NSRect, NSSize};
use objc2_web_kit::WKWebView;

use super::web;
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
    lines: u8,
    /// The app that was frontmost when the composer was summoned.
    prior: Option<Retained<NSRunningApplication>>,
}

impl Composer {
    /// Hidden until [`Composer::show`]; the page loads now so the first
    /// summon is instant.
    pub fn new(mtm: MainThreadMarker, on: impl Fn(&str, &str) + 'static) -> Composer {
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(composer::WIDTH, composer::HEIGHT));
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
        panel.setFloatingPanel(true);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        // Never the user's work: the model does not see it.
        panel.setSharingType(NSWindowSharingType::None);
        let web = web::make(mtm, "composer", (composer::WIDTH, composer::HEIGHT), on);
        panel.setContentView(Some(&web));
        Composer { panel, web, rendered: String::new(), pill: false, lines: 1, prior: None }
    }

    pub fn is_shown(&self) -> bool {
        self.panel.isVisible()
    }

    pub fn number(&self) -> isize {
        self.panel.windowNumber()
    }

    /// Show on the screen under the pointer and take the keyboard.
    pub fn show(&mut self, mtm: MainThreadMarker) {
        let me = std::process::id() as i32;
        self.prior = NSWorkspace::sharedWorkspace().frontmostApplication().filter(|a| a.processIdentifier() != me);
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

    /// Grow or shrink for the pill row and the draft's lines, keeping the
    /// top edge.
    pub fn set_size(&mut self, mtm: MainThreadMarker, pill: bool, lines: Option<u8>) {
        let lines = lines.unwrap_or(self.lines);
        if (self.pill, self.lines) != (pill, lines) {
            (self.pill, self.lines) = (pill, lines);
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
        let [x, y, w, h] =
            composer::place([v.origin.x, v.origin.y, v.size.width, v.size.height], composer::height(self.lines, self.pill));
        self.panel.setFrame_display(NSRect::new(NSPoint::new(x, y), NSSize::new(w, h)), true);
    }

    /// Where the "…" menu opens: under the editor's trailing buttons
    /// (screen points).
    pub fn menu_at(&self) -> NSPoint {
        let f = self.panel.frame();
        let editor = composer::height(self.lines, false);
        NSPoint::new(f.origin.x + f.size.width - 120.0, f.origin.y + f.size.height - editor - 4.0)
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
