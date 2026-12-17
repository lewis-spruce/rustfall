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
        self.check_in("default", name)
    }
    fn check_in(&self, suite_name: &str, name: &str) -> (bool, String) {
        let s = suite::load(&suite::named_path(suite_name)).unwrap();
        let t = s.tasks.iter().find(|t| t.name == name).unwrap();
        eval::check(&mut self.tab.borrow_mut(), &t.check)
    }
    fn hard(&self, name: &str) -> (bool, String) {
        self.check_in("hard", name)
    }
    /// Move the pointer over the element `js` finds (hover menus).
    fn hover(&mut self, js: &str) {
        let (x, y) = self.centre(js);
        self.post(&[MouseMove { x, y }]);
    }
    /// Run a hard-suite task's setup the way the harness does: then reload.
    fn setup(&mut self, name: &str) {
        let s = suite::load(&suite::named_path("hard")).unwrap();
        let t = s.tasks.iter().find(|t| t.name == name).unwrap();
        let mut tab = self.tab.borrow_mut();
        tab.chrome.cdp.eval(&suite::check_expression(t.setup.as_deref().unwrap())).unwrap();
        tab.chrome.cdp.call("Page.reload", serde_json::json!({})).unwrap();
        tab.chrome.cdp.wait_loaded(Duration::from_secs(15));
    }
}

/// `[...document.querySelectorAll(sel)].find(e => e.textContent.trim() === text)`
fn by_text(sel: &str, text: &str) -> String {
    format!("[...document.querySelectorAll('{sel}')].find(e => e.textContent.trim() === {})", serde_json::json!(text))
}

fn starts(sel: &str, text: &str) -> String {
    format!("[...document.querySelectorAll('{sel}')].find(e => e.textContent.trim().startsWith({}))", serde_json::json!(text))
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

// Golden paths for the hard suite: each task can be done with the input a
// model has, and its check flips from fail to pass.

#[test]
#[ignore = "needs Chromium"]
fn hard_chat_thread_reply() {
    let mut p = open("/chat/");
    assert!(!p.hard("chat-thread-reply").0);
    p.click(&starts("nav a", "# deploys"));
    let row = "[...document.querySelectorAll('#msgs .msg')].find(m => m.textContent.includes('2.14 on staging looks good'))";
    p.hover(row);
    p.click(&format!("{row}.querySelector('.acts button')"));
    p.click("document.getElementById('tbox')");
    p.type_text("Prod is out");
    p.press(&["return"]);
    let (pass, detail) = p.hard("chat-thread-reply");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn hard_chat_edit_typo() {
    let mut p = open("/chat/");
    assert!(!p.hard("chat-edit-typo").0);
    p.click(&starts("nav a", "# design"));
    let row = "[...document.querySelectorAll('#msgs .msg')].find(m => m.textContent.includes('Figam'))";
    p.hover(row);
    p.click(&format!("{row}.querySelector('button[aria-label=\"Edit message\"]')"));
    p.press(&["cmd", "a"]);
    p.type_text("Looks great! Can we get the new icons into Figma before the Friday release?");
    p.press(&["return"]);
    let (pass, detail) = p.hard("chat-edit-typo");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn hard_chat_to_calendar() {
    let mut p = open("/chat/");
    assert!(!p.hard("chat-to-calendar-q1-review").0);
    // The launcher reaches the calendar on the same origin.
    p.click("document.querySelector('#__apps > button')");
    p.click(&starts("#__apps a", "Calendar"));
    std::thread::sleep(Duration::from_millis(500));
    p.click("document.getElementById('create')");
    p.type_text("Q1 planning review");
    p.click("document.getElementById('edate')");
    p.click("document.querySelector('#datemenu button[aria-label=\"Next month\"]')");
    p.click("document.querySelector('#datemenu td[aria-label=\"Wednesday, 6 January\"]')");
    p.click("document.getElementById('estart')");
    p.click(&by_text("#startmenu div", "2:30pm"));
    p.click("document.getElementById('save')");
    let (pass, detail) = p.hard("chat-to-calendar-q1-review");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn hard_calendar_move_dentist() {
    let mut p = open("/calendar/");
    assert!(!p.hard("calendar-move-dentist").0);
    p.click("document.getElementById('next')");
    p.click("document.querySelector('.ev[title=\"Dentist\"]')");
    p.click("document.getElementById('edate')");
    p.click("document.querySelector('#datemenu td[aria-label=\"Thursday, 24 December\"]')");
    p.click("document.getElementById('save')");
    let (pass, detail) = p.hard("calendar-move-dentist");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn hard_shop_keyboard_variant_coupon() {
    let mut p = open("/shop/");
    assert!(!p.hard("shop-keyboard-variant-coupon").0);
    p.click("document.querySelector('a[href=\"#/p/ks-k2\"]')");
    p.click("document.querySelector('button[aria-label^=\"Switches\"]')");
    p.click(&by_text(".dd .menu.on div", "Brown (tactile)"));
    p.click("document.querySelector('button[aria-label^=\"Layout\"]')");
    p.click(&by_text(".dd .menu.on div", "UK (ISO)"));
    p.click(&by_text("button", "Add to basket"));
    p.click(&by_text("button", "Add to basket"));
    p.click("document.getElementById('basketlink')");
    p.click(&by_text("button", "Proceed to checkout"));
    for (id, text) in [("f-name", "Alex Morgan"), ("f-line1", "12 Station Road"), ("f-city", "Leeds"), ("f-postcode", "LS1 4AB")]
    {
        p.click(&format!("document.getElementById('{id}')"));
        p.type_text(text);
    }
    p.click(&starts("label", "Express"));
    p.click("document.getElementById('f-coupon')");
    p.type_text("WINTER10");
    p.click(&by_text("button", "Apply"));
    assert!(p.eval("document.body.innerText.includes('This code has expired')").as_bool().unwrap());
    p.press(&["cmd", "a"]);
    p.click("document.getElementById('f-coupon')");
    p.press(&["cmd", "a"]);
    p.type_text("NWTEAM15");
    p.click(&by_text("button", "Apply"));
    p.click(&by_text("button", "Place your order"));
    let (pass, detail) = p.hard("shop-keyboard-variant-coupon");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn hard_shop_basket_edit() {
    let mut p = open("/shop/");
    p.setup("shop-basket-edit");
    assert!(!p.hard("shop-basket-edit").0);
    assert_eq!(p.eval("document.getElementById('basketlink').textContent"), "Basket (4)");
    p.click("document.getElementById('basketlink')");
    p.click("document.querySelector('button[aria-label=\"Delete: BoomBox Mini Bluetooth Speaker\"]')");
    p.click("document.querySelector('button[aria-label=\"Increase quantity: Glide M3 Wireless Mouse\"]')");
    p.click(&by_text("button", "Proceed to checkout"));
    for (id, text) in [("f-name", "Alex Morgan"), ("f-line1", "12 Station Road"), ("f-city", "Leeds"), ("f-postcode", "LS1 4AB")]
    {
        p.click(&format!("document.getElementById('{id}')"));
        p.type_text(text);
    }
    p.click(&by_text("button", "Place your order"));
    let (pass, detail) = p.hard("shop-basket-edit");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn hard_board_move_card() {
    let mut p = open("/board/");
    assert!(!p.hard("board-move-card").0);
    // Near the bottom of a column that scrolls.
    let (x, y) = p.centre("document.querySelector('.cards')");
    p.post(&[MouseMove { x, y }, Scroll { dx: 0, dy: 600 }]);
    std::thread::sleep(Duration::from_millis(300));
    p.click("document.querySelector('.card[data-id=\"c13\"]')");
    p.click("document.querySelector('button[aria-label^=\"Move to list\"]')");
    p.click(&by_text(".menu.on div", "In progress"));
    p.click("document.querySelector('button[aria-label^=\"Assignee\"]')");
    p.click(&by_text(".menu.on div", "Alex Morgan"));
    p.click("document.querySelector('button[aria-label^=\"Due date\"]')");
    p.click("document.querySelector('.menu.on button[aria-label=\"Next month\"]')");
    p.click("document.querySelector('.menu.on td[aria-label=\"Fri 8 Jan 2027\"]')");
    p.click("document.querySelector('button[aria-label=\"Close\"]')");
    let (pass, detail) = p.hard("board-move-card");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn hard_board_restore_archived() {
    let mut p = open("/board/");
    assert!(!p.hard("board-restore-archived").0);
    p.click("document.getElementById('tab-archive')");
    p.click("document.querySelector('button[aria-label=\"Restore: Billing export to CSV\"]')");
    p.click("document.getElementById('tab-board')");
    p.click("document.querySelector('.card[data-id=\"c20\"]')");
    p.click("document.querySelector('button[aria-label^=\"Move to list\"]')");
    p.click(&by_text(".menu.on div", "To do"));
    p.press(&["escape"]);
    let (pass, detail) = p.hard("board-restore-archived");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn hard_people_connect_manchester() {
    let mut p = open("/people/");
    assert!(!p.hard("people-connect-manchester").0);
    p.click("document.getElementById('q')");
    p.type_text("Northwind Manchester\n");
    std::thread::sleep(Duration::from_millis(200));
    for name in ["Maria Okafor", "Maria Okonkwo", "Daniel Okafor"] {
        p.click(&format!("document.querySelector('button[aria-label=\"Invite {name} to connect\"]')"));
    }
    let (pass, detail) = p.hard("people-connect-manchester");
    assert!(pass, "{detail}");
}

#[test]
#[ignore = "needs Chromium"]
fn hard_board_drag_to_top() {
    let mut p = open("/board/");
    assert!(!p.hard("board-drag-to-top").0);
    // Both cards are on screen at the start: read where, without scrolling.
    let at = |id: &str| {
        let v = p.eval(&format!(
            "(() => {{ const r = document.querySelector('.card[data-id=\"{id}\"]').getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }})()"
        ));
        (v[0].as_f64().unwrap(), v[1].as_f64().unwrap())
    };
    let ((x0, y0), (x1, y1)) = (at("c6"), at("c1"));
    let mut drag = vec![MouseMove { x: x0, y: y0 }, MouseDown { button: Button::Left }];
    for i in 1..=10 {
        let f = f64::from(i) / 10.0;
        drag.push(MouseMove { x: x0 + (x1 - x0) * f, y: y0 + (y1 - 20.0 - y0) * f });
    }
    drag.push(MouseUp { button: Button::Left });
    p.post(&drag);
    assert!(!p.eval("document.getElementById('modal').classList.contains('on')").as_bool().unwrap());
    let (pass, detail) = p.hard("board-drag-to-top");
    assert!(pass, "{detail}");
    // A press without a drag still opens the card.
    p.click("document.querySelector('.card[data-id=\"c2\"]')");
    assert!(p.eval("document.getElementById('modal').classList.contains('on')").as_bool().unwrap());
}

#[test]
#[ignore = "needs Chromium"]
fn answers_are_matched_in_the_page() {
    let p = open("/people/");
    let m = |answer: &str| {
        let js = suite::answer_expression(answer, "tailspin", Some("fabrikam|contoso"));
        suite::verdict(&p.eval(&js)).0
    };
    assert!(m("She was at Tailspin Toys before Northwind."));
    assert!(!m("Fabrikam"));
    assert!(!m("Either Tailspin Toys or Fabrikam"));
    let bad = suite::verdict(&p.eval(&suite::answer_expression("x", "(", None)));
    assert!(!bad.0 && bad.1.contains("bad answer regex"), "{bad:?}");
}
