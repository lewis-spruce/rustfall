//! The bundled web UI (composer, onboarding, settings, history, disclosure)
//! in a WKWebView. Rust pushes state with `ff.render(json)`; the page posts
//! actions as JSON strings to the `ff` message handler.

use objc2::rc::Retained;
use objc2::runtime::{NSObject, ProtocolObject};
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{
    MainThreadMarker, NSNumber, NSObjectNSKeyValueCoding, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, ns_string,
};
use objc2_web_kit::{WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKWebView, WKWebViewConfiguration};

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

/// A web view showing `view` (composer, onboarding, settings, history,
/// disclosure). `on(view, json)` gets every action.
pub fn make(mtm: MainThreadMarker, view: &str, size: (f64, f64), on: impl Fn(&str, &str) + 'static) -> Retained<WKWebView> {
    // SAFETY: plain WebKit setup on the main thread.
    unsafe {
        let config = WKWebViewConfiguration::new(mtm);
        let handler = Handler::new(mtm, view, Box::new(on));
        config.userContentController().addScriptMessageHandler_name(ProtocolObject::from_ref(&*handler), ns_string!("ff"));
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(size.0, size.1));
        let web = WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &config);
        // Transparent: the composer draws its own rounded surface.
        web.setValue_forKey(Some(&NSNumber::new_bool(false)), ns_string!("drawsBackground"));
        let html = PAGE.replace("__WIN__", if view == "composer" { "" } else { "win" }).replace("__VIEW__", view);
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
