//! FixtureApp: a tiny, deterministic target for rustfall's input tests.
//! A search field, a Search button, a result label, three result links and
//! a Send button that asks for confirmation. Every control has an
//! accessibility identifier so tests can read state back through AX. It
//! never activates itself (unless `FIXTURE_ACTIVATE=1`), so tests can prove
//! input reaches it while another app stays frontmost. `FIXTURE_LOG=1` logs
//! every input event it receives to stderr.

#[cfg(target_os = "macos")]
mod fixture {
    use std::cell::{Cell, OnceCell};
    use std::ptr::NonNull;

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject, ProtocolObject};
    use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSAccessibility, NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSBackingStoreType, NSButton,
        NSEvent, NSEventMask, NSFont, NSMenu, NSMenuItem, NSScreen, NSTextField, NSView, NSWindow, NSWindowCollectionBehavior,
        NSWindowStyleMask,
    };
    use objc2_foundation::{MainThreadMarker, NSNotification, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, ns_string};

    fn log(s: &str) {
        eprintln!("FixtureApp: {s}");
    }

    #[derive(Default)]
    pub struct Ivars {
        window: OnceCell<Retained<NSWindow>>,
        field: OnceCell<Retained<NSTextField>>,
        result: OnceCell<Retained<NSTextField>>,
        opened: OnceCell<Retained<NSTextField>>,
        send_state: OnceCell<Retained<NSTextField>>,
        results: OnceCell<Vec<Retained<NSButton>>>,
        confirm: OnceCell<Vec<Retained<NSView>>>,
        searches: Cell<u32>,
        monitor: OnceCell<Retained<AnyObject>>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; no Drop.
        #[unsafe(super = NSObject)]
        #[thread_kind = MainThreadOnly]
        #[ivars = Ivars]
        pub struct Delegate;

        unsafe impl NSObjectProtocol for Delegate {}

        unsafe impl NSApplicationDelegate for Delegate {
            #[unsafe(method(applicationDidFinishLaunching:))]
            fn did_finish(&self, _n: &NSNotification) {
                self.build();
            }

            #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
            fn last_window(&self, _app: &NSApplication) -> bool {
                true
            }

            #[unsafe(method(applicationWillTerminate:))]
            fn will_terminate(&self, _n: &NSNotification) {
                log("terminating");
            }
        }

        impl Delegate {
            #[unsafe(method(search:))]
            fn search(&self, _s: Option<&AnyObject>) {
                let iv = self.ivars();
                iv.searches.set(iv.searches.get() + 1);
                let q = iv.field.get().unwrap().stringValue().to_string();
                let text = if q.is_empty() {
                    "Type something first".to_string()
                } else {
                    format!("Results for {q}")
                };
                iv.result.get().unwrap().setStringValue(&NSString::from_str(&text));
                for (i, b) in iv.results.get().unwrap().iter().enumerate() {
                    b.setTitle(&NSString::from_str(&format!("{q} result {}", i + 1)));
                    b.setHidden(q.is_empty());
                }
                iv.opened.get().unwrap().setStringValue(ns_string!("Nothing opened"));
            }

            #[unsafe(method(openResult:))]
            fn open_result(&self, sender: Option<&AnyObject>) {
                if let Some(b) = sender.and_then(|s| s.downcast_ref::<NSButton>()) {
                    let t = format!("Opened {}", b.title());
                    self.ivars().opened.get().unwrap().setStringValue(&NSString::from_str(&t));
                }
            }

            #[unsafe(method(send:))]
            fn send(&self, _s: Option<&AnyObject>) {
                self.show_confirm(true);
            }

            #[unsafe(method(confirmSend:))]
            fn confirm_send(&self, _s: Option<&AnyObject>) {
                self.ivars().send_state.get().unwrap().setStringValue(ns_string!("Sent"));
                self.show_confirm(false);
            }

            #[unsafe(method(cancelSend:))]
            fn cancel_send(&self, _s: Option<&AnyObject>) {
                self.ivars().send_state.get().unwrap().setStringValue(ns_string!("Cancelled"));
                self.show_confirm(false);
            }
        }
    );

    fn frame(x: f64, y: f64, w: f64, h: f64) -> NSRect {
        // Laid out from the top of a 340 pt content view.
        NSRect::new(NSPoint::new(x, 340.0 - y - h), NSSize::new(w, h))
    }

    impl Delegate {
        fn new(mtm: MainThreadMarker) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(Ivars::default());
            // SAFETY: NSObject's init.
            unsafe { msg_send![super(this), init] }
        }

        fn show_confirm(&self, on: bool) {
            for v in self.ivars().confirm.get().unwrap() {
                v.setHidden(!on);
            }
        }

        fn button(&self, title: &str, id: &str, action: objc2::runtime::Sel, r: NSRect) -> Retained<NSButton> {
            let mtm = self.mtm();
            // SAFETY: the target (this delegate) lives for the whole run.
            let b = unsafe { NSButton::buttonWithTitle_target_action(&NSString::from_str(title), Some(self), Some(action), mtm) };
            b.setFrame(r);
            b.setAccessibilityIdentifier(Some(&NSString::from_str(id)));
            b
        }

        fn label(&self, text: &str, id: &str, r: NSRect, size: f64) -> Retained<NSTextField> {
            let l = NSTextField::labelWithString(&NSString::from_str(text), self.mtm());
            l.setFrame(r);
            l.setFont(Some(&NSFont::systemFontOfSize(size)));
            if !id.is_empty() {
                l.setAccessibilityIdentifier(Some(&NSString::from_str(id)));
            }
            l
        }

        fn build(&self) {
            let mtm = self.mtm();
            install_menu(mtm);
            self.start_event_log();
            // SAFETY: a window we keep alive; not released on close.
            let w = unsafe {
                let w = NSWindow::initWithContentRect_styleMask_backing_defer(
                    NSWindow::alloc(mtm),
                    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(420.0, 340.0)),
                    NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable,
                    NSBackingStoreType::Buffered,
                    false,
                );
                w.setReleasedWhenClosed(false);
                w
            };
            w.setTitle(ns_string!("FixtureApp"));
            let v = w.contentView().unwrap();
            let add = |x: &NSView| v.addSubview(x);
            add(&self.label("Fixture", "", frame(20.0, 18.0, 300.0, 26.0), 20.0));
            let field = NSTextField::textFieldWithString(ns_string!(""), mtm);
            field.setFrame(frame(20.0, 54.0, 290.0, 24.0));
            field.setPlaceholderString(Some(ns_string!("Search")));
            field.setAccessibilityIdentifier(Some(ns_string!("search-field")));
            // SAFETY: Return in the field searches, like the Swift onSubmit.
            unsafe {
                field.setTarget(Some(self));
                field.setAction(Some(sel!(search:)));
            }
            add(&field);
            let search = self.button("Search", "search-button", sel!(search:), frame(316.0, 52.0, 86.0, 28.0));
            search.setKeyEquivalent(ns_string!("\r"));
            add(&search);
            let result = self.label("No search yet", "result-label", frame(20.0, 90.0, 380.0, 20.0), 14.0);
            result.setFont(Some(&NSFont::monospacedSystemFontOfSize_weight(14.0, 0.0)));
            add(&result);
            let mut results = Vec::new();
            for i in 0..3 {
                let b = self.button(
                    "",
                    &format!("result-{}", i + 1),
                    sel!(openResult:),
                    frame(20.0, 114.0 + 24.0 * i as f64, 300.0, 22.0),
                );
                b.setHidden(true);
                add(&b);
                results.push(b);
            }
            let opened = self.label("Nothing opened", "opened-label", frame(20.0, 190.0, 380.0, 18.0), 12.0);
            add(&opened);
            add(&self.button("Send", "send-button", sel!(send:), frame(20.0, 226.0, 80.0, 28.0)));
            let send_state = self.label("Not sent", "send-state", frame(110.0, 231.0, 200.0, 18.0), 13.0);
            add(&send_state);
            let ask = self.label("Send this message?", "", frame(20.0, 268.0, 140.0, 18.0), 13.0);
            let yes = self.button("Confirm", "confirm-send", sel!(confirmSend:), frame(160.0, 262.0, 90.0, 28.0));
            let no = self.button("Cancel", "cancel-send", sel!(cancelSend:), frame(254.0, 262.0, 90.0, 28.0));
            let confirm: Vec<Retained<NSView>> = vec![
                Retained::into_super(Retained::into_super(ask)),
                Retained::into_super(Retained::into_super(yes)),
                Retained::into_super(Retained::into_super(no)),
            ];
            for c in &confirm {
                c.setHidden(true);
                add(c);
            }
            // Bottom-right corner of the main screen, away from where people work.
            if let Some(s) = NSScreen::mainScreen(mtm) {
                let f = s.visibleFrame();
                w.setFrameOrigin(NSPoint::new(f.origin.x + f.size.width - 460.0, f.origin.y + 40.0));
            }
            // On every Space; shown without activating.
            w.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary,
            );
            w.orderFront(None);
            log(&format!("window at {:?} visible={}", w.frame(), w.isVisible()));
            if std::env::var("FIXTURE_ACTIVATE").as_deref() == Ok("1") {
                #[allow(deprecated)]
                NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
                w.makeKeyAndOrderFront(None);
            }
            let iv = self.ivars();
            let _ = iv.field.set(field);
            let _ = iv.result.set(result);
            let _ = iv.opened.set(opened);
            let _ = iv.send_state.set(send_state);
            let _ = iv.results.set(results);
            let _ = iv.confirm.set(confirm);
            let _ = iv.window.set(w);
        }

        /// FIXTURE_LOG=1: log every input event the app receives.
        fn start_event_log(&self) {
            if std::env::var("FIXTURE_LOG").as_deref() != Ok("1") {
                return;
            }
            let mask = NSEventMask::KeyDown
                | NSEventMask::KeyUp
                | NSEventMask::FlagsChanged
                | NSEventMask::LeftMouseDown
                | NSEventMask::LeftMouseUp
                | NSEventMask::RightMouseDown
                | NSEventMask::ScrollWheel
                | NSEventMask::MouseMoved;
            let block = RcBlock::new(|e: NonNull<NSEvent>| -> *mut NSEvent {
                // SAFETY: AppKit hands a valid event to the monitor.
                let ev = unsafe { e.as_ref() };
                let t = ev.r#type().0;
                let loc = ev.locationInWindow();
                let mut s =
                    format!("event {t} win={} loc=({}, {}) mods=0x{:x}", ev.windowNumber(), loc.x, loc.y, ev.modifierFlags().0);
                if t == 10 || t == 11 {
                    let chars = ev.characters().map(|c| c.to_string()).unwrap_or_default();
                    s += &format!(" key={} chars={chars}", ev.keyCode());
                }
                log(&s);
                e.as_ptr()
            });
            // SAFETY: a local monitor that returns the event unchanged.
            if let Some(m) = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &block) } {
                let _ = self.ivars().monitor.set(m);
            }
        }
    }

    fn install_menu(mtm: MainThreadMarker) {
        let item = |title: &str, action: objc2::runtime::Sel, key: &str| {
            // SAFETY: standard responder-chain selectors.
            unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::from_str(key),
                )
            }
        };
        let main = NSMenu::new(mtm);
        let app_item = NSMenuItem::new(mtm);
        let app_menu = NSMenu::new(mtm);
        app_menu.addItem(&item("Quit FixtureApp", sel!(terminate:), "q"));
        app_item.setSubmenu(Some(&app_menu));
        main.addItem(&app_item);
        let edit_item = NSMenuItem::new(mtm);
        let edit = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("Edit"));
        edit.addItem(&item("Cut", sel!(cut:), "x"));
        edit.addItem(&item("Copy", sel!(copy:), "c"));
        edit.addItem(&item("Paste", sel!(paste:), "v"));
        edit.addItem(&item("Select All", sel!(selectAll:), "a"));
        edit_item.setSubmenu(Some(&edit));
        main.addItem(&edit_item);
        NSApplication::sharedApplication(mtm).setMainMenu(Some(&main));
    }

    pub fn run() {
        let mtm = MainThreadMarker::new().expect("main thread");
        let app = NSApplication::sharedApplication(mtm);
        let delegate = Delegate::new(mtm);
        app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        app.run();
    }
}

#[cfg(target_os = "macos")]
fn main() {
    fixture::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("FixtureApp runs on macOS only");
}
