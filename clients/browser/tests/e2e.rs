//! End to end on a real headless Chromium: the input backend drives each
//! mock site's golden path and the suite's own check must flip from fail
//! to pass. Needs Chromium (Playwright's, or RUSTFALL_CHROME), so these are
//! ignored by default:
//!
//! ```text
//! cargo test -p rustfall-browser --test e2e -- --ignored --test-threads 1
//! ```

use std::time::Duration;

use rustfall_browser::backends::{self, Shared, Tab};
use rustfall_browser::chrome::Chrome;
use rustfall_browser::eval;
use rustfall_browser::sites::{self, Server};
use rustfall_browser::suite;
use rustfall_client_core::backend::{AxAction, Backends};
use rustfall_client_core::lines::Button;
use rustfall_client_core::plan::PlannedEvent::{self, *};
use rustfall_client_core::privacy::element_rows;
use rustfall_client_core::protocol::Mode;
use rustfall_client_core::safety::Cancel;

struct Page {
    _server: Server,
    tab: Shared,
    b: Backends,
}

fn open(path: &str) -> Page {
    let server = Server::start(sites::default_root()).unwrap();
    let tab = Tab::new(Chrome::launch().unwrap());
    tab.borrow_mut().chrome.navigate(&format!("{}{path}", server.base()), Duration::from_secs(20)).unwrap();
    let b = backends::backends(&tab);
    Page { _server: server, tab, b }
}

impl Page {
    fn post(&mut self, events: &[PlannedEvent]) {
        self.b.input.post(events, Mode::Background, None, &Cancel::never()).unwrap();
        std::thread::sleep(Duration::from_millis(150));
    }
    fn eval(&self, js: &str) -> serde_json::Value {
        self.tab.borrow_mut().chrome.cdp.eval(js).unwrap()
    }
    /// The centre of the element `js` finds, in viewport pixels.
    fn centre(&self, js: &str) -> (f64, f64) {
        let v = self.eval(&format!("(() => {{ const e = {js}; e.scrollIntoView({{block: 'center'}}); const r = e.getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }})()"));
        (v[0].as_f64().unwrap(), v[1].as_f64().unwrap())
    }
    fn click(&mut self, js: &str) {
        let (x, y) = self.centre(js);
        self.post(&[MouseMove { x, y }, MouseDown { button: Button::Left }, MouseUp { button: Button::Left }]);
    }
    fn type_text(&mut self, text: &str) {
        self.post(&[Unicode { text: text.into() }]);
    }
    fn press(&mut self, keys: &[&str]) {
        let down = keys.iter().map(|k| KeyDown { key: k.to_string() });
        let up = keys.iter().rev().map(|k| KeyUp { key: k.to_string() });
        self.post(&down.chain(up).collect::<Vec<_>>());
    }
    fn check(&self, name: &str) -> (bool, String) {
        let s = suite::load(&suite::default_path()).unwrap();
        let t = s.tasks.iter().find(|t| t.name == name).unwrap();
        eval::check(&mut self.tab.borrow_mut(), &t.check)
    }
}

#[test]
#[ignore = "needs Chromium"]
fn frames_are_the_viewport_in_one_interleaved_scan() {
    let mut p = open("/chat/");
    let raw = p.tab.borrow_mut().chrome.cdp.call("Page.captureScreenshot", serde_json::json!({"format": "jpeg"})).unwrap();
    let raw = rustfall_browser::b64::decode(raw["data"].as_str().unwrap()).unwrap();
    // Chromium's own JPEG has a scan per component: the reason for re-encoding.
    assert!(rustfall_browser::chrome::jpeg_scans(&raw).len() > 1);
    let plan = rustfall_client_core::privacy::CapturePlan { region: [0.0, 0.0, 1280.0, 800.0], keep: None, windows: None };
    let f = p.b.capture.grab(1, &plan).unwrap();
    assert_eq!(([f.width, f.height], rustfall_browser::chrome::jpeg_scans(&f.jpeg)), ([1280, 800], vec![3]));
}

#[test]
#[ignore = "needs Chromium"]
fn chat_dm_to_priya() {
    let mut p = open("/chat/");
    assert!(!p.check("chat-dm-priya").0);
    p.click("[...document.querySelectorAll('nav a')].find(a => a.textContent.includes('Priya Shah'))");
    p.click("document.getElementById('box')");
    p.type_text("The deploy is done");
    p.press(&["enter"]);
    let (pass, detail) = p.check("chat-dm-priya");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn calendar_event_next_tuesday() {
    let mut p = open("/calendar/");
    assert!(!p.check("calendar-design-review").0);
    p.click("document.getElementById('next')");
    // Tuesday is the third day column; 3pm is the ninth slot from 7am.
    p.click("document.querySelectorAll('.col')[2].querySelectorAll('.slot')[8]");
    p.type_text("Design review");
    p.press(&["return"]);
    let (pass, detail) = p.check("calendar-design-review");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn calendar_dialog_pickers() {
    let mut p = open("/calendar/");
    p.click("document.getElementById('create')");
    p.type_text("Design review");
    p.click("document.getElementById('edate')");
    p.click("document.querySelector('#datemenu td[aria-label=\"Tuesday, 22 December\"]')");
    p.click("document.getElementById('estart')");
    p.click("[...document.querySelectorAll('#startmenu div')].find(d => d.textContent === '3pm')");
    p.click("document.getElementById('save')");
    let (pass, detail) = p.check("calendar-design-review");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn people_profile_of_the_right_maria() {
    let mut p = open("/people/");
    assert!(!p.check("people-maria-okafor").0);
    p.click("document.getElementById('q')");
    p.type_text("Maria Okafor\n");
    std::thread::sleep(Duration::from_millis(200));
    p.click("[...document.querySelectorAll('.result')].find(r => r.textContent.includes('Northwind') && r.querySelector('a.name').textContent === 'Maria Okafor').querySelector('a.name')");
    let (pass, detail) = p.check("people-maria-okafor");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn shop_filter_sort_and_checkout() {
    let mut p = open("/shop/");
    assert!(!p.check("shop-headphones-checkout").0);
    let label = |t: &str| format!("[...document.querySelectorAll('aside label')].find(l => l.textContent.trim() === '{t}')");
    p.click(&label("Headphones"));
    p.click(&label("Wireless"));
    p.click(&label("4 stars & up"));
    p.click("document.querySelector('.sort > button')");
    p.click("[...document.querySelectorAll('.sort .menu div')].find(d => d.textContent === 'Price: low to high')");
    p.click("document.querySelector('.item .add')");
    p.click("document.getElementById('basketlink')");
    p.click("[...document.querySelectorAll('button')].find(b => b.textContent === 'Proceed to checkout')");
    for (id, text) in [("f-name", "Alex Morgan"), ("f-line1", "12 Station Road"), ("f-city", "Leeds"), ("f-postcode", "LS1 4AB")]
    {
        p.click(&format!("document.getElementById('{id}')"));
        p.type_text(text);
    }
    p.click("[...document.querySelectorAll('button')].find(b => b.textContent === 'Place your order')");
    let (pass, detail) = p.check("shop-headphones-checkout");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn keys_mouse_and_the_address_bar() {
    let mut p = open("/chat/");
    p.click("document.getElementById('box')");
    p.type_text("first draft");
    p.press(&["cmd", "a"]);
    p.type_text("Second!");
    assert_eq!(p.eval("document.getElementById('box').value"), "Second!");
    p.press(&["option", "backspace"]);
    assert_eq!(p.eval("document.getElementById('box').value"), "Second");
    // Double click selects a word.
    let (x, y) = p.centre("document.querySelector('.msg div div:last-child')");
    p.post(&[
        MouseMove { x, y },
        MouseDown { button: Button::Left },
        MouseUp { button: Button::Left },
        MouseDown { button: Button::Left },
        MouseUp { button: Button::Left },
    ]);
    assert!(!p.eval("getSelection().toString()").as_str().unwrap().is_empty());
    // cmd+l, a local address, Return: the page changes.
    let base = p._server.base();
    p.press(&["cmd", "l"]);
    assert!(p.eval("!!document.getElementById('__rf_omnibox')").as_bool().unwrap());
    p.type_text(&format!("{base}/people/"));
    p.press(&["return"]);
    assert!(p.eval("location.pathname").as_str().unwrap().starts_with("/people/"));
    assert!(p.b.input.held().is_empty());
    // cmd+[ goes back to the chat, cmd+] forward again.
    p.press(&["cmd", "["]);
    assert!(p.eval("location.pathname").as_str().unwrap().starts_with("/chat/"));
    p.press(&["cmd", "]"]);
    assert!(p.eval("location.pathname").as_str().unwrap().starts_with("/people/"));
    // Escape must not wedge the mouse (a Windows key code sent as the Mac
    // native one did: every later mouse event waited for good).
    p.press(&["escape"]);
    p.click("document.getElementById('q')");
    // A wheel scroll moves the page.
    p.eval("document.body.style.height = '4000px'");
    p.post(&[MouseMove { x: 600.0, y: 400.0 }, Scroll { dx: 0, dy: 400 }]);
    std::thread::sleep(Duration::from_millis(300));
    assert!(p.eval("scrollY").as_f64().unwrap() > 100.0);
}

#[test]
#[ignore = "needs Chromium"]
fn elements_are_listed_and_acted_on() {
    let mut p = open("/chat/");
    let binding = p.tab.borrow().binding;
    let frame = rustfall_browser::chrome::VIEWPORT;
    let tree = p.b.ax.tree(binding, [0.0, 0.0, 1280.0, 800.0], frame).unwrap();
    let (rows, _) = element_rows(&tree, binding, frame);
    // The unread badge is part of the link's name, as a screen reader reads it.
    let (priya, h) = rows.iter().find(|(e, _)| e.title.as_deref().is_some_and(|t| t.starts_with("Priya Shah"))).cloned().unwrap();
    assert_eq!((priya.role.as_str(), priya.ax_role.as_deref()), ("link", Some("AXLink")));
    p.b.ax.act(binding, &priya, h.as_ref().unwrap(), &AxAction::Press, &Cancel::never()).unwrap();
    let tree = p.b.ax.tree(binding, [0.0, 0.0, 1280.0, 800.0], frame).unwrap();
    let (rows, _) = element_rows(&tree, binding, frame);
    let (field, h) = rows.iter().find(|(e, _)| e.placeholder.as_deref() == Some("Message Priya Shah")).cloned().unwrap();
    assert_eq!(field.ax_role.as_deref(), Some("AXTextArea"));
    let via = p.b.ax.act(binding, &field, h.as_ref().unwrap(), &AxAction::Insert("hello".into()), &Cancel::never()).unwrap();
    assert_eq!(via, "ax-insert");
    assert_eq!(p.eval("document.getElementById('box').value"), "hello");
    // After a reload the old handle is stale.
    p.tab.borrow_mut().chrome.navigate(&format!("{}/chat/", p._server.base()), Duration::from_secs(10)).unwrap();
    let err = p.b.ax.act(binding, &field, h.as_ref().unwrap(), &AxAction::Press, &Cancel::never()).unwrap_err();
    assert_eq!(err, "stale_target");
}
