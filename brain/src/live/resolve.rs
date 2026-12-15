//! Resolve a spoken target ("the search field", "the second result") to a
//! point. Cheapest first: the accessibility tree from the client, then a
//! choice question over the numbered AX table, then a grounding model on the
//! newest frame. The live model never sends raw coordinates it is unsure of.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::commands::{
    Args, GRID, LineOpts, NORM1000, POINTER, Parsed, coordinate_space, grid_to_frame, parse_line,
};
use crate::config::Config;
use crate::decide::base::{DecideInput, Decider, Kind, Question};
use crate::error::Result;
use crate::providers::base::{Provider, StreamRequest};
use crate::providers::get_provider;
use crate::pyfmt::py_repr;
use crate::types::{Frame, Message};

const TEXT_ROLES: &[&str] = &["AXTextField", "AXTextArea", "AXSearchField", "AXComboBox"];
const BUTTON_ROLES: &[&str] = &[
    "AXButton",
    "AXMenuButton",
    "AXPopUpButton",
    "AXLink",
    "AXCheckBox",
    "AXRadioButton",
    "AXTab",
    "AXMenuItem",
];
const ORDINALS: &[(&str, i64)] = &[
    ("first", 1),
    ("1st", 1),
    ("second", 2),
    ("2nd", 2),
    ("third", 3),
    ("3rd", 3),
    ("fourth", 4),
    ("4th", 4),
    ("fifth", 5),
    ("5th", 5),
    ("sixth", 6),
    ("6th", 6),
    ("seventh", 7),
    ("eighth", 8),
    ("ninth", 9),
    ("tenth", 10),
    ("last", -1),
];
const STOP: &[&str] = &[
    "the", "a", "an", "on", "in", "of", "to", "at", "for", "please", "that", "this", "it", "one",
    "item", "element", "named", "called", "labeled", "with", "list", "page", "screen", "window",
    "click", "open", "press", "tap",
];
const EXTRA_INTERACTIVE: &[&str] = &[
    "AXCell",
    "AXRow",
    "AXMenuBarItem",
    "AXDisclosureTriangle",
    "AXImage",
    "AXStaticText",
];

fn role_words(word: &str) -> Option<Vec<&'static str>> {
    Some(match word {
        "field" | "box" | "input" | "textbox" | "searchbox" | "bar" => TEXT_ROLES.to_vec(),
        "button" => BUTTON_ROLES.to_vec(),
        "link" => vec!["AXLink"],
        "checkbox" => vec!["AXCheckBox"],
        "tab" => vec!["AXTab", "AXRadioButton"],
        "menu" => vec![
            "AXMenuItem",
            "AXMenuButton",
            "AXPopUpButton",
            "AXMenuBarItem",
        ],
        _ => return None,
    })
}

fn interactive(role: &str) -> bool {
    TEXT_ROLES.contains(&role) || BUTTON_ROLES.contains(&role) || EXTRA_INTERACTIVE.contains(&role)
}

fn ordinal(word: &str) -> Option<i64> {
    ORDINALS.iter().find(|(w, _)| *w == word).map(|(_, n)| *n)
}

static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-z0-9]+").unwrap());

/// Lowercase words with a plural `s` dropped.
pub fn words(text: &str) -> Vec<String> {
    WORD.find_iter(&text.to_lowercase())
        .map(|m| {
            let w = m.as_str();
            if w.len() > 3 && w.ends_with('s') && !w.ends_with("ss") {
                w[..w.len() - 1].to_string()
            } else {
                w.to_string()
            }
        })
        .collect()
}

/// An AX candidate: role, title/label/placeholder/id/value, x y w h.
pub type Candidate = Map<String, Value>;

fn field(c: &Candidate, k: &str) -> String {
    match c.get(k) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => crate::providers::http::value_str(v),
    }
}

fn num(c: &Candidate, k: &str, default: f64) -> f64 {
    c.get(k).and_then(Value::as_f64).unwrap_or(default)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub x: i64,
    pub y: i64,
    pub label: String,
    /// "ax" | "ax+choice" | "grounder:<name>"
    pub via: String,
    pub ms: f64,
    pub score: f64,
    pub role: String,
}

impl Found {
    pub fn as_dict(&self) -> Value {
        json!({"x": self.x, "y": self.y, "label": self.label, "via": self.via, "ms": (self.ms * 10.0).round() / 10.0})
    }
}

pub fn candidate_text(c: &Candidate) -> String {
    ["title", "label", "placeholder", "id", "value"]
        .iter()
        .map(|k| field(c, k))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn describe(c: &Candidate) -> String {
    let name = ["title", "label", "placeholder", "id"]
        .iter()
        .map(|k| field(c, k))
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    format!("{} '{name}'", field(c, "role")).trim().to_string()
}

pub fn score_candidate(
    target_words: &[String],
    roles: Option<&BTreeSet<&str>>,
    c: &Candidate,
) -> f64 {
    let cw: BTreeSet<String> = words(&candidate_text(c)).into_iter().collect();
    let mut s = if target_words.is_empty() {
        if roles.is_some() { 0.6 } else { 0.0 }
    } else {
        let hit = target_words
            .iter()
            .filter(|w| {
                cw.contains(*w)
                    || cw.iter().any(|x| {
                        x.chars().count() > 2
                            && (x.starts_with(w.as_str()) || w.starts_with(x.as_str()))
                    })
            })
            .count();
        hit as f64 / target_words.len() as f64
    };
    let role = field(c, "role");
    if let Some(r) = roles {
        s = if r.contains(role.as_str()) {
            s + 0.3
        } else {
            s * 0.5
        };
    }
    if role == "AXStaticText" {
        s *= 0.8;
    } else if !interactive(&role) {
        s *= 0.6;
    }
    if num(c, "w", 1.0) <= 0.0 || num(c, "h", 1.0) <= 0.0 {
        s = 0.0;
    }
    s.min(1.0)
}

/// Best AX candidate for a description, with ordinals ("second result").
pub fn match_ax(
    target: &str,
    candidates: &[Candidate],
    threshold: f64,
) -> Option<(Candidate, f64)> {
    let toks = words(target);
    let ord = toks.iter().find_map(|t| ordinal(t));
    let mut roles: Option<BTreeSet<&str>> = None;
    for t in &toks {
        if let Some(r) = role_words(t) {
            roles.get_or_insert_with(BTreeSet::new).extend(r);
        }
    }
    let content: Vec<String> = toks
        .iter()
        .filter(|t| !STOP.contains(&t.as_str()) && ordinal(t).is_none() && role_words(t).is_none())
        .cloned()
        .collect();
    let scored: Vec<(f64, &Candidate)> = candidates
        .iter()
        .map(|c| (score_candidate(&content, roles.as_ref(), c), c))
        .filter(|(s, _)| *s > 0.0)
        .collect();
    if scored.is_empty() {
        return None;
    }
    let best = scored.iter().map(|(s, _)| *s).fold(f64::MIN, f64::max);
    if best < threshold {
        return None;
    }
    let Some(ord) = ord else {
        // max by (score, -y): the first maximum wins ties, like Python's max
        let mut pick = scored[0];
        for sc in &scored[1..] {
            let key = |x: &(f64, &Candidate)| (x.0, -num(x.1, "y", 0.0));
            if key(sc).partial_cmp(&key(&pick)) == Some(std::cmp::Ordering::Greater) {
                pick = *sc;
            }
        }
        return Some((pick.1.clone(), pick.0));
    };
    // Ordinals: among good matches keep the most common role (rows of results
    // rather than the heading that also says "results"), then count in
    // reading order.
    let group: Vec<&Candidate> = scored
        .iter()
        .filter(|(s, _)| *s >= best - 0.15)
        .map(|(_, c)| *c)
        .collect();
    let mut order: Vec<String> = vec![];
    let mut counts: HashMap<String, usize> = HashMap::new();
    for c in &group {
        let r = field(c, "role");
        if !counts.contains_key(&r) {
            order.push(r.clone());
        }
        *counts.entry(r).or_default() += 1;
    }
    let key = |r: &String| (counts[r], interactive(r) && r != "AXStaticText");
    let mut role = order[0].clone();
    for r in &order[1..] {
        if key(r) > key(&role) {
            role = r.clone();
        }
    }
    let mut rows: Vec<&Candidate> = group
        .into_iter()
        .filter(|c| field(c, "role") == role)
        .collect();
    rows.sort_by(|a, b| {
        let ka = (
            (num(a, "y", 0.0) / 8.0).round_ties_even() as i64,
            num(a, "x", 0.0),
        );
        let kb = (
            (num(b, "y", 0.0) / 8.0).round_ties_even() as i64,
            num(b, "x", 0.0),
        );
        ka.partial_cmp(&kb).unwrap_or(std::cmp::Ordering::Equal)
    });
    if rows.is_empty() {
        return None;
    }
    let i = if ord == -1 {
        rows.len() as i64 - 1
    } else {
        ord - 1
    };
    rows.get(i as usize).map(|c| ((*c).clone(), best))
}

/// Ask a vision model for one `click X Y` line on the newest frame.
pub struct ProviderGrounder {
    pub name: String,
    pub provider: Arc<dyn Provider>,
    pub calls: Mutex<u64>,
    pub tokens: Mutex<(i64, i64)>,
}

impl ProviderGrounder {
    pub fn new(spec: &str, config: &Config) -> Result<Self> {
        Ok(Self::with_provider(spec, get_provider(spec, config)?))
    }

    pub fn with_provider(name: &str, provider: Arc<dyn Provider>) -> Self {
        ProviderGrounder {
            name: name.into(),
            provider,
            calls: Mutex::new(0),
            tokens: Mutex::new((0, 0)),
        }
    }

    pub async fn locate(&self, target: &str, frame: &Frame) -> Result<Option<(i64, i64)>> {
        let grid = coordinate_space(self.provider.coordinate_space(), None)? == NORM1000;
        let units = if grid {
            format!("on a 0-{GRID} grid (0 0 top-left, {GRID} {GRID} bottom-right)")
        } else {
            format!(
                "in screenshot pixels (the screenshot is {}x{})",
                frame.width, frame.height
            )
        };
        let prompt = format!(
            "Click the center of: {target}.\nReply with exactly one line `click X Y` {units}, or `say \"not found\"` if it is not visible."
        );
        let msgs = vec![
            Message::system("You are a GUI grounding model. Output one command line only."),
            Message::user(prompt),
        ];
        *self.calls.lock().unwrap() += 1;
        let mut s = self.provider.stream(
            StreamRequest::new(msgs)
                .images(vec![frame.clone()])
                .max_tokens(60),
        );
        let mut text = String::new();
        while let Some(chunk) = s.next().await {
            text.push_str(&chunk?);
        }
        if let Some(t) = self.provider.timing() {
            let mut tk = self.tokens.lock().unwrap();
            tk.0 += t.input_tokens.unwrap_or(0);
            tk.1 += t.output_tokens.unwrap_or(0);
        }
        let (w, h) = (frame.width as i64, frame.height as i64);
        for line in text.lines() {
            let p = if grid {
                match parse_line(line, LineOpts::size(GRID + 1, GRID + 1)) {
                    Some(Parsed::Command(c)) => Some(grid_to_frame(&c, w, h)),
                    _ => None,
                }
            } else {
                parse_line(line, LineOpts::size(w, h)).and_then(|p| p.command().cloned())
            };
            if let Some(c) = p.filter(|c| POINTER.contains(&c.verb.as_str())) {
                match c.args {
                    Args::Xy { x, y } | Args::Click { x, y, .. } | Args::Scroll { x, y, .. } => {
                        return Ok(Some((x, y)));
                    }
                    _ => {}
                }
            }
        }
        Ok(None)
    }
}

/// Reads the client's accessibility tree (None = the client cannot answer).
pub type AxQuery = Arc<dyn Fn() -> BoxFuture<'static, Option<Vec<Candidate>>> + Send + Sync>;
pub type FrameFn = Arc<dyn Fn() -> Option<Frame> + Send + Sync>;

/// Tiers: AX fuzzy match (free, ms) -> a choice question over the numbered
/// AX table (text only) -> pixel grounder on the frame.
pub struct Resolver {
    pub ax_query: Option<AxQuery>,
    pub grounder: Option<ProviderGrounder>,
    pub frame: FrameFn,
    /// None disables the choice tier
    pub chooser: Option<Arc<dyn Decider>>,
    pub max_choices: usize,
    pub stats: Mutex<Vec<(&'static str, u64)>>,
}

impl Resolver {
    pub fn new(
        ax_query: Option<AxQuery>,
        grounder: Option<ProviderGrounder>,
        frame: FrameFn,
        chooser: Option<Arc<dyn Decider>>,
    ) -> Self {
        Resolver {
            ax_query,
            grounder,
            frame,
            chooser,
            max_choices: 40,
            stats: Mutex::new(vec![
                ("ax", 0),
                ("ax_choice", 0),
                ("grounder", 0),
                ("miss", 0),
            ]),
        }
    }

    fn bump(&self, k: &str) {
        if let Some(e) = self.stats.lock().unwrap().iter_mut().find(|(n, _)| *n == k) {
            e.1 += 1;
        }
    }

    pub fn stats_json(&self) -> Value {
        Value::Object(
            self.stats
                .lock()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.to_string(), json!(v)))
                .collect(),
        )
    }

    fn found(c: &Candidate, via: &str, t0: Instant, score: f64) -> Found {
        Found {
            x: (num(c, "x", 0.0) + num(c, "w", 0.0) / 2.0) as i64,
            y: (num(c, "y", 0.0) + num(c, "h", 0.0) / 2.0) as i64,
            label: describe(c),
            via: via.into(),
            ms: t0.elapsed().as_secs_f64() * 1000.0,
            score,
            role: field(c, "role"),
        }
    }

    async fn choose(&self, target: &str, cands: &[Candidate]) -> Option<Candidate> {
        let chooser = self.chooser.as_ref()?;
        let mut usable: Vec<&Candidate> = cands
            .iter()
            .filter(|c| num(c, "w", 0.0) > 0.0 && num(c, "h", 0.0) > 0.0)
            .take(self.max_choices)
            .collect();
        if usable.is_empty() {
            return None;
        }
        // Reading order, numbered, so "second" and "below X" are answerable.
        usable.sort_by(|a, b| {
            let ka = ((num(a, "y", 0.0) / 8.0).round_ties_even(), num(a, "x", 0.0));
            let kb = ((num(b, "y", 0.0) / 8.0).round_ties_even(), num(b, "x", 0.0));
            ka.partial_cmp(&kb).unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut options: Vec<String> = usable
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let v = field(c, "value");
                let tail = if v.is_empty() {
                    String::new()
                } else {
                    format!(" = {}", py_repr(&v.chars().take(40).collect::<String>()))
                };
                format!("{}. {}{tail}", i + 1, describe(c))
            })
            .collect();
        options.push("none of these".into());
        let q = Question {
            name: "target".into(),
            kind: Kind::Choice,
            instructions: format!(
                "Elements of the app on screen, in reading order (top to bottom). Which one does the user mean by: {}?",
                py_repr(target)
            ),
            options: Some(options.clone()),
            levels: None,
        };
        let answers = tokio::time::timeout(
            Duration::from_secs(6),
            chooser.decide(std::slice::from_ref(&q), DecideInput::default()),
        )
        .await
        .ok()?
        .ok()?;
        let a = answers.first()?;
        let choice = a
            .choice
            .as_ref()
            .filter(|c| !c.is_empty() && c.as_str() != "none of these")?;
        let p = a
            .probabilities
            .as_ref()
            .and_then(|ps| ps.iter().find(|(v, _)| v == choice).map(|(_, p)| *p))
            .unwrap_or(a.confidence.unwrap_or(1.0));
        if p < 0.4 {
            return None;
        }
        options
            .iter()
            .position(|o| o == choice)
            .and_then(|i| usable.get(i))
            .map(|c| (*c).clone())
    }

    /// AX first (retrying briefly: the element may be about to appear), then
    /// the choice tier, then the grounder.
    pub async fn find(&self, target: &str, wait_s: f64) -> Option<Found> {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs_f64(wait_s.max(0.0));
        let mut cands: Option<Vec<Candidate>> = None;
        if let Some(q) = &self.ax_query {
            loop {
                cands = q().await;
                let Some(cs) = &cands else { break }; // client cannot answer AX queries
                if let Some((c, s)) = match_ax(target, cs, 0.5) {
                    self.bump("ax");
                    return Some(Self::found(&c, "ax", t0, s));
                }
                if Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
        if let Some(cs) = cands.as_ref().filter(|c| !c.is_empty()) {
            if let Some(c) = self.choose(target, cs).await {
                self.bump("ax_choice");
                return Some(Self::found(&c, "ax+choice", t0, 0.8));
            }
        }
        if let (Some(g), Some(frame)) = (&self.grounder, (self.frame)()) {
            if let Ok(Ok(Some((x, y)))) =
                tokio::time::timeout(Duration::from_secs(15), g.locate(target, &frame)).await
            {
                self.bump("grounder");
                return Some(Found {
                    x,
                    y,
                    label: target.into(),
                    via: format!("grounder:{}", g.name),
                    ms: t0.elapsed().as_secs_f64() * 1000.0,
                    score: 0.7,
                    role: String::new(),
                });
            }
        }
        self.bump("miss");
        None
    }
}
