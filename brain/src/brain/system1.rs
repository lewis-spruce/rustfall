//! System 1's hands and eyes: read the accessibility table as text, wait for
//! it to show something, find an element by its words, and run command lines
//! it wrote itself. No model calls here.

use std::time::Duration;

use super::planner::Brain;
use crate::commands::{Element, element_name, quote};
use crate::elements::ElementTable;
use crate::error::Result;
use crate::pyfmt::{J, py_round, take_chars};
use crate::safety::gate::Hints;

/// How often System 1 looks at the newest table while it waits.
const POLL: Duration = Duration::from_millis(40);

fn num(el: &Element, k: &str) -> f64 {
    el.get(k).and_then(serde_json::Value::as_f64).unwrap_or(0.0)
}

/// One table entry as System 1 reads it: its text and centre in frame pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Text {
    pub text: String,
    pub cx: f64,
    pub cy: f64,
    pub role: String,
}

/// An element's name, or else its value, with its centre.
pub fn text_of(el: &Element) -> Text {
    let name = element_name(el);
    let text = if name.trim().is_empty() {
        el.get("value").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_string()
    } else {
        name.trim().to_string()
    };
    let role = el.get("role").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
    Text { text, cx: num(el, "x") + num(el, "w") / 2.0, cy: num(el, "y") + num(el, "h") / 2.0, role }
}

/// Every element's name and value (each its own entry when both are set).
pub fn texts(table: &ElementTable) -> Vec<Text> {
    let mut out = Vec::new();
    for (_, el) in &table.elements {
        let t = text_of(el);
        let value = el.get("value").and_then(serde_json::Value::as_str).unwrap_or("").trim();
        if !value.is_empty() && value != t.text {
            out.push(Text { text: value.to_string(), ..t.clone() });
        }
        if !t.text.is_empty() {
            out.push(t);
        }
    }
    out
}

/// What the page says, without the browser's tab list: the words a
/// "something changed" wait compares.
pub fn page_words(ts: &[Text]) -> Vec<String> {
    ts.iter().filter(|t| !is_tab(&t.role)).map(|t| t.text.clone()).collect()
}

pub fn is_tab(role: &str) -> bool {
    matches!(role, "tab" | "radiobutton" | "AXRadioButton" | "AXTab")
}

impl Brain {
    /// Milliseconds since `t0` (session clock seconds).
    pub(crate) fn ms_since(&self, t0: f64) -> f64 {
        py_round((self.clock.now() - t0) * 1000.0, 1)
    }

    /// One System 1 event in the run log (`s1.*`), with the ms it took.
    pub(crate) fn s1_log(&self, what: &str, t0: f64, fields: J) {
        let mut j = fields.with("ms", self.ms_since(t0));
        j.set("what", what);
        self.log("s1", j);
    }

    pub(crate) fn tables_received(&self) -> u64 {
        self.elements.as_ref().map_or(0, |e| e.received())
    }

    pub(crate) fn table_now(&self) -> Option<ElementTable> {
        self.elements.as_ref()?.latest()
    }

    /// The newest table read after `after` (a `tables_received` count) that
    /// passes `ok`, waiting up to `timeout`.
    pub(crate) async fn table_where(
        &self,
        after: u64,
        timeout: Duration,
        ok: impl Fn(&ElementTable, &[Text]) -> bool,
    ) -> Option<(ElementTable, Vec<Text>)> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.tables_received() > after {
                if let Some(t) = self.table_now() {
                    let ts = texts(&t);
                    if ok(&t, &ts) {
                        return Some((t, ts));
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline || self.killswitch.stopped() || self.is_interrupted() {
                self.log(
                    "s1",
                    J::obj()
                        .with("what", "wait_timeout")
                        .with("waited_s", timeout.as_secs_f64())
                        .with("seen", self.table_summary()),
                );
                return None;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// What the newest table shows, briefly, for the run log: its app, size,
    /// age in tables, tab titles and first texts.
    pub(crate) fn table_summary(&self) -> String {
        let Some(t) = self.table_now() else { return "no table".into() };
        let ts = texts(&t);
        let tabs: Vec<String> = ts.iter().filter(|x| is_tab(&x.role)).map(|x| take_chars(&x.text, 40).to_string()).collect();
        let first: Vec<String> =
            ts.iter().filter(|x| !is_tab(&x.role)).take(25).map(|x| take_chars(&x.text, 30).to_string()).collect();
        format!(
            "app={} elements={} received={} tabs=[{}] texts=[{}]",
            t.app.as_deref().unwrap_or("?"),
            t.len(),
            self.tables_received(),
            tabs.join(" | "),
            first.join(" | ")
        )
    }

    /// The best element for some words: an exact name first, then one that
    /// starts with them, then one that contains them; actionable roles win
    /// ties, then the smallest.
    pub(crate) fn find_element(table: &ElementTable, words: &str) -> Option<Element> {
        let want = words.trim().to_lowercase();
        if want.is_empty() {
            return None;
        }
        let score = |el: &Element| -> Option<(u8, u8, i64)> {
            let t = text_of(el).text.to_lowercase();
            let rank = if t == want {
                0
            } else if t.starts_with(&want) {
                1
            } else if t.contains(&want) {
                2
            } else {
                return None;
            };
            let role = el.get("role").and_then(serde_json::Value::as_str).unwrap_or("");
            let acts = crate::elements::ACTIONABLE.contains(&role) || ["button", "link", "tab", "radiobutton"].contains(&role);
            Some((rank, if acts { 0 } else { 1 }, (num(el, "w") * num(el, "h")) as i64))
        };
        table.elements.iter().filter_map(|(_, el)| score(el).map(|s| (s, el))).min_by_key(|(s, _)| *s).map(|(_, el)| el.clone())
    }

    /// Click an element's centre, telling the gate what is under the click.
    pub(crate) async fn click_element(&self, el: &Element) -> Result<bool> {
        let (x, y) = ((num(el, "x") + num(el, "w") / 2.0).round(), (num(el, "y") + num(el, "h") / 2.0).round());
        let hints = Hints { under: Some(el.clone()), ..Default::default() };
        self.run_lines(&[format!("click {x} {y}")], &[hints]).await
    }

    /// Open a web address the way a person does: browser to the front, a new
    /// tab, type the address, Return.
    pub(crate) async fn open_url(&self, url: &str) -> Result<bool> {
        let lines =
            ["open \"default browser\"".to_string(), "press cmd+t".into(), format!("type {}", quote(url)), "press return".into()];
        self.run_lines(&lines, &[]).await
    }
}
