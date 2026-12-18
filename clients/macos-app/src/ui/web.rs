//! The bundled web UI (composer, onboarding, settings, history, disclosure)
//! in a WKWebView. Rust pushes state with `ff.render(json)`; the page posts
//! actions as JSON strings to the `ff` message handler.

use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::runtime::{NSObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSResponder, NSView};
use objc2_foundation::{
    MainThreadMarker, NSNumber, NSObjectNSKeyValueCoding, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, ns_string,
};
use objc2_web_kit::{WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKWebView, WKWebViewConfiguration};

use crate::model::composer;

const PAGE: &str = include_str!("../web/index.html");

/// Gets (view, action JSON).
type OnAction = Box<dyn Fn(&str, &str)>;

pub struct HandlerIvars {
    view: String,
    on: OnAction,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; no Drop.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = HandlerIvars]
    pub struct Handler;

    unsafe impl NSObjectProtocol for Handler {}

    unsafe impl WKScriptMessageHandler for Handler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn did_receive(&self, _c: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: reading the message body on the main thread.
            let body = unsafe { message.body() };
            if let Ok(s) = body.downcast::<NSString>() {
                (self.ivars().on)(&self.ivars().view, &s.to_string());
            }
        }
    }
);

impl Handler {
    fn new(mtm: MainThreadMarker, view: &str, on: OnAction) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(HandlerIvars { view: view.into(), on });
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    }
}

/// Editing action for a key equivalent: plain Cmd, or Cmd-Shift for redo.
/// `extra` is Ctrl or Opt held.
fn edit_action(key: &str, cmd: bool, shift: bool, extra: bool) -> Option<Sel> {
    if !cmd || extra {
        return None;
    }
    Some(match (key, shift) {
        ("v", false) => sel!(paste:),
        ("c", false) => sel!(copy:),
        ("x", false) => sel!(cut:),
        ("a", false) => sel!(selectAll:),
        ("z", false) => sel!(undo:),
        ("z", true) => sel!(redo:),
        _ => return None,
    })
}

define_class!(
    // SAFETY: WKWebView may be subclassed; no ivars, no Drop.
    #[unsafe(super(WKWebView, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    pub struct EditWebView;

    impl EditWebView {
        // Cmd-V/C/X/A/Z without relying on the main menu: an accessory app
        // may never be active, so menu key equivalents never fire.
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            let flags = event.modifierFlags() & NSEventModifierFlags::DeviceIndependentFlagsMask;
            let key = event.charactersIgnoringModifiers().map(|s| s.to_string().to_lowercase()).unwrap_or_default();
            let extra = flags.intersects(NSEventModifierFlags::Control | NSEventModifierFlags::Option);
            let action = edit_action(
                &key,
                flags.contains(NSEventModifierFlags::Command),
                flags.contains(NSEventModifierFlags::Shift),
                extra,
            );
            match action {
                // SAFETY: standard responder actions, sent from this view.
                Some(sel) => unsafe { NSApplication::sharedApplication(self.mtm()).sendAction_to_from(sel, None, Some(self)) },
                // SAFETY: plain super call.
                None => unsafe { msg_send![super(self), performKeyEquivalent: event] },
            }
        }
    }
);

/// A web view showing `view` (composer, onboarding, settings, history,
/// disclosure). `on(view, json)` gets every action.
pub fn make(mtm: MainThreadMarker, view: &str, size: (f64, f64), on: impl Fn(&str, &str) + 'static) -> Retained<WKWebView> {
    // SAFETY: plain WebKit setup on the main thread.
    unsafe {
        let config = WKWebViewConfiguration::new(mtm);
        let handler = Handler::new(mtm, view, Box::new(on));
        config.userContentController().addScriptMessageHandler_name(ProtocolObject::from_ref(&*handler), ns_string!("ff"));
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(size.0, size.1));
        let web: Retained<EditWebView> = msg_send![EditWebView::alloc(mtm), initWithFrame: frame, configuration: &*config];
        let web = Retained::into_super(web);
        // Transparent: the composer draws its own rounded surface.
        web.setValue_forKey(Some(&NSNumber::new_bool(false)), ns_string!("drawsBackground"));
        let html = PAGE
            .replace("__EMBER__", include_str!("../../../../assets/cursors/ember.svg"))
            .replace("__SLOT__", &composer::SLOT_SIZE.to_string())
            .replace("__INSET__", &composer::SLOT_INSET.to_string())
            .replace("__MARGIN__", &composer::MARGIN.to_string())
            .replace("__WIN__", if view == "composer" { "" } else { "win" })
            .replace("__VIEW__", view);
        web.loadHTMLString_baseURL(&NSString::from_str(&html), None);
        web
    }
}

/// A plain page with no actions (the shots' busy backdrop).
pub fn html(mtm: MainThreadMarker, size: (f64, f64), html: &str) -> Retained<WKWebView> {
    // SAFETY: plain WebKit setup on the main thread.
    unsafe {
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(size.0, size.1));
        let web = WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &WKWebViewConfiguration::new(mtm));
        web.loadHTMLString_baseURL(&NSString::from_str(html), None);
        web
    }
}

/// Push state to the page.
pub fn render(web: &WKWebView, json: &str) {
    eval(web, &format!("window.ff && ff.render({json})"));
}

/// Run one of our own scripts in the page.
pub fn eval(web: &WKWebView, js: &str) {
    // SAFETY: evaluating our own script; no completion handler.
    unsafe { web.evaluateJavaScript_completionHandler(&NSString::from_str(js), None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_action_maps_only_plain_cmd() {
        assert_eq!(edit_action("v", true, false, false), Some(sel!(paste:)));
        assert_eq!(edit_action("z", true, true, false), Some(sel!(redo:)));
        assert_eq!(edit_action("z", true, false, false), Some(sel!(undo:)));
        assert_eq!(edit_action("v", false, false, true), None); // Ctrl-V
        assert_eq!(edit_action("v", true, false, true), None); // Cmd-Opt-V
        assert_eq!(edit_action("v", true, true, false), None);
        assert_eq!(edit_action("q", true, false, false), None);
    }
}
