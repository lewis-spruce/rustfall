//! Safety gate: allow / confirm / deny every command before it runs.
//!
//! Order of checks:
//! 1. Hard deny rules (dangerous shell text, typing `sudo` into a terminal,
//!    remote scripts piped into a shell, `eval`, `source <(...)`).
//! 2. Always-confirm rules (key combos that delete files or send, also built
//!    from held keys and typed characters; typed text with a line break: it
//!    presses Return mid-text; typing into a field named password, card
//!    number and the like).
//! 3. Decider `risk` score for mutating commands, with a timeout; the offline
//!    heuristic answers if the decider is slow or fails. The question asks
//!    only about irreversible, high-risk actions: sending a message or email,
//!    deleting, purchases and payments, entering credentials.
//! 4. The floor: a target whose own name says send, submit, delete, pay or
//!    credentials always confirms, and so does Space or Return with a focused
//!    element that is unknown or named like that, whatever the score. The
//!    decider's score wobbles from call to call (one press on "Delete
//!    selected" scored 0.93, 0.70 and 0.36); a name does not.
//!
//! A named plain text field (AXTextField, AXSearchField) takes one plain line
//! by element id without the model risk call (the fast path). It sits behind
//! rules 1-2 and the floor, and is withdrawn if a key is held.
//!
//! A low risk score never overrides rules 1-2 or the floor. `confirmations = false` turns
//! every `confirm` into `allow`; deny rules still apply. In dry-run nothing
//! is injected, so `confirm` verdicts are reported as "would ask". In live
//! mode the user is asked and a missing answer counts as "no".

use std::collections::HashSet;
use std::io::Write as _;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use regex::Regex;

use crate::commands::{Args, Command, Element, describe_command, element_name, element_role, element_text, quote};
use crate::decide::base::{self as q, Answer, DecideInput, Decider};
use crate::decide::local::LocalDecider;
use crate::pyfmt::take_chars;
use crate::safety::names;
use crate::safety::shell;
use crate::types::Frame;

static DENY_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(rm\s+-[a-z]*r[a-z]*f|rm\s+-[a-z]*f[a-z]*r|\bsudo\b|\bmkfs\b|\bdd\s+if=|:\(\)\s*\{|curl[^|]*\|\s*(ba|z)?sh|wget[^|]*\|\s*(ba|z)?sh|\bdiskutil\s+erase|csrutil\s+disable)",
    )
    .unwrap()
});

/// Command positions (including shell wrappers and pipelines) on Windows,
/// instead of blocking ordinary prose such as "please format the report".
pub static WINDOWS_DENY_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)(?:^|[;&|({'\r\n"]|\b(?:cmd|powershell|pwsh)(?:\.exe)?\s+(?:[/-]\w+\s+)*)\s*
        @?(?:(?:[a-z]:)?[\\/\w.-]*[\\/])?
        (?:
            (?:del|erase|rd|rmdir|deltree|diskpart|shutdown|taskkill|bcdedit|cipher\s+/w|
               remove-item|ri|rm|clear-disk|initialize-disk|format-volume|remove-partition|
               remove-volume|stop-computer|restart-computer|stop-process|invoke-expression|iex)
               (?:\.exe)?(?:[\s/;"']|$)
          | format(?:\.com|\.exe)?\s+(?:[a-z]:|/)
          | sc(?:\.exe)?\s+delete\b
          | reg(?:\.exe)?\s+(?:delete|import|restore)\b
          | vssadmin(?:\.exe)?\s+delete\b
          | (?:powershell|pwsh)(?:\.exe)?\s+(?:-\w+\s+)*-e(?:nc(?:odedcommand)?)?\s
        )"#,
    )
    .unwrap()
});

static IFS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{IFS\}|\$IFS").unwrap());
static BACKSLASH_ALNUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\([A-Za-z0-9])").unwrap());

/// Undo shell obfuscation for the deny check only; the typed text is unchanged.
pub fn normalize_for_deny(text: &str) -> String {
    let out = IFS.replace_all(text, " ");
    // The shell drops a backslash before a letter or digit: s\udo runs sudo.
    BACKSLASH_ALNUM.replace_all(&out, "$1").into_owned()
}

/// Windows: Shift+Delete deletes files without the Recycle Bin.
const WINDOWS_CONFIRM_COMBOS: &[&[&str]] = &[&["shift", "forwarddelete"]];
/// Move to Trash, Empty Trash, delete immediately: deleting files.
const CONFIRM_COMBOS: &[&[&str]] = &[&["cmd", "delete"], &["cmd", "shift", "delete"], &["cmd", "option", "delete"]];
/// Keys that only move focus or scroll. Not `space` or `return`: both press
/// the focused button.
const SAFE_KEYS: &[&str] = &["up", "down", "left", "right", "tab", "escape", "pageup", "pagedown", "home", "end"];
/// Navigation / clipboard / view combos that cannot send, delete or buy anything.
const SAFE_COMBOS: &[&[&str]] = &[
    &["cmd", "l"],
    &["cmd", "t"],
    &["cmd", "n"],
    &["cmd", "f"],
    &["cmd", "c"],
    &["cmd", "a"],
    &["cmd", "z"],
    &["cmd", "space"],
    &["cmd", "tab"],
    &["cmd", "shift", "t"],
    &["cmd", "r"],
    &["cmd", "["],
    &["cmd", "]"],
    &["cmd", "="],
    &["cmd", "+"],
    &["cmd", "-"],
    &["shift", "tab"],
    &["cmd", "shift", "tab"],
    &["control", "tab"],
    &["control", "shift", "tab"],
];
const WINDOWS_SAFE_COMBOS: &[&[&str]] = &[
    &["control", "l"],
    &["control", "t"],
    &["control", "n"],
    &["control", "f"],
    &["control", "c"],
    &["control", "a"],
    &["control", "z"],
    &["control", "r"],
    &["control", "tab"],
    &["control", "="],
    &["control", "+"],
    &["control", "-"],
    &["shift", "tab"],
    &["option", "tab"],
    &["control", "shift", "tab"],
    &["control", "shift", "t"],
];
/// Element commands are gated like the pixel commands they replace: `press
/// #N` like a click, `type #N "..."` like type (deny rules too). `focus #N`
/// only moves keyboard focus inside the target app: no risk check.
const CHECK_VERBS: &[&str] = &["click", "double", "drag", "type", "press", "el_press", "el_type", "open"];
const TEXT_VERBS: &[&str] = &["type", "el_type"];
/// Send shortcuts: Cmd+Return sends in Mail replies, Messages, Slack, Gmail
/// and Outlook; Cmd+Shift+D is Mail's Send; Ctrl+Return sends on Windows and
/// Linux. They always confirm, however they are built.
const SEND_COMBOS: &[&[&str]] = &[&["cmd", "return"], &["cmd", "shift", "d"], &["control", "return"]];
/// Windows: Alt+S sends in Outlook.
const WINDOWS_SEND_COMBOS: &[&[&str]] = &[&["option", "s"]];
/// Keys that act on whatever has keyboard focus: Space and Return press a
/// focused button.
const FOCUS_KEYS: &[&str] = &["return", "space"];
const MODIFIER_KEYS: &[&str] = &["cmd", "control", "option", "shift", "fn"];
/// Held, these turn each typed character into a chord.
const CHORD_MODIFIERS: &[&str] = &["cmd", "control", "option"];
/// Characters that type as Return (or Enter): a typed line break presses
/// whatever has focus.
const LINE_BREAKS: &[char] =
    &['\n', '\r', '\u{3}', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}'];
/// What the planner can tell the gate about where a line lands. Every field
/// is optional: unknown means ask (Space and Return), or no extra info.
#[derive(Debug, Clone, Default)]
pub struct Hints {
    /// The element under a pixel click or the pointer (from the element table).
    pub under: Option<Element>,
    /// The element that has keyboard focus when the line runs, as the planner
    /// expects it (earlier planned lines applied), or the client's report.
    /// `None` = unknown: the gate then uses what it saw earlier lines do.
    pub focus: Option<Element>,
    /// Keys earlier planned lines hold down.
    pub held: Vec<String>,
    /// Text the planned lines of this turn typed since focus last moved.
    /// `None` = nothing planned (or unknown).
    pub typed: Option<String>,
}

/// Backend name of a verdict the fast path allowed without a decider call.
pub const FAST_PATH_BACKEND: &str = "fast path";

/// Names a browser: one a person might ask for, or `default browser`. Matches
/// whole words of an app name or bundle id, so "Arc" is one and "Search" is not.
pub fn is_browser_name(name: &str) -> bool {
    const WORDS: &[&str] = &[
        "safari",
        "chrome",
        "chromium",
        "firefox",
        "zen",
        "arc",
        "brave",
        "edge",
        "edgemac",
        "opera",
        "vivaldi",
        "orion",
        "librewolf",
        "waterfox",
        "floorp",
        "thebrowser",
    ];
    let lower = name.to_lowercase();
    lower.contains("default browser") || lower.split(|c: char| !c.is_alphanumeric()).any(|w| WORDS.contains(&w))
}

/// Does `open "text"` leave a browser in front: a browser by name, or a web
/// address (which opens in the default browser)?
fn opens_browser(text: &str) -> bool {
    let t = text.trim();
    is_browser_name(t) || t.contains("://") || crate::instant::is_web_address(t)
}

/// Is this the element a browser's address bar stands for: the one
/// `instant::address_bar` builds, or a URL field a pixel click landed on
/// (see `planned.rs`)?
pub fn is_address_bar(el: &Element) -> bool {
    el.get("address_bar") == Some(&serde_json::Value::Bool(true))
}

/// Cmd+L, Cmd+T or Cmd+N (Ctrl on Windows) alone: a browser puts focus in
/// its address bar.
fn is_address_bar_shortcut(cmd: &Command) -> bool {
    if cmd.verb != "press" {
        return false;
    }
    let keys: HashSet<&str> = cmd.keys().iter().map(|k| normalize_key(k)).collect();
    let modifier = if cfg!(windows) { "control" } else { "cmd" };
    keys.len() == 2 && keys.contains(modifier) && ["l", "t", "n"].iter().any(|k| keys.contains(k))
}

/// Whether a browser is in front after `cmd` runs, given before. Opening an
/// app or a web address says; a switch by keyboard makes it unknown.
pub fn browser_after(cmd: &Command, before: bool) -> bool {
    match cmd.verb.as_str() {
        "open" => cmd.text().is_some_and(opens_browser),
        "press" if cmd.keys().iter().any(|k| matches!(normalize_key(k), "tab" | "space")) && cmd.keys().len() > 1 => false,
        _ => before,
    }
}

pub fn has_line_break(text: &str) -> bool {
    text.chars().any(|c| LINE_BREAKS.contains(&c))
}

/// The key a typed character goes down as, for chords under held keys.
fn typed_key(c: char) -> String {
    if LINE_BREAKS.contains(&c) {
        return "return".into();
    }
    match c {
        ' ' => "space".into(),
        '\t' => "tab".into(),
        '\u{7f}' | '\u{8}' => "delete".into(),
        c => c.to_lowercase().collect(),
    }
}

/// Where typed text can first move focus out of the field: Tab, Escape and
/// every other control character but a line break.
fn leaves_field_at(text: &str) -> Option<usize> {
    text.char_indices().find(|(_, c)| c.is_control() && !LINE_BREAKS.contains(c)).map(|(i, _)| i)
}

/// One plain line: no line break, no control or format character.
fn plain_line(text: &str) -> bool {
    !has_line_break(text) && !text.chars().any(|c| c.is_control() || names::invisible(c))
}

/// `button "Send"`, or `button in "Message actions"` for an unnamed element.
fn describe_element(el: &Element) -> String {
    let name = element_name(el);
    let role = element_role(el);
    if !name.is_empty() {
        return format!("{role} {}", quote(take_chars(&name, 80)));
    }
    if let Some(serde_json::Value::String(a)) = el.get("ancestor") {
        if !a.trim().is_empty() {
            return format!("{role} in {}", quote(take_chars(a.trim(), 80)));
        }
    }
    role
}

/// A password-style field: the role or subrole says secure.
pub fn is_secure(el: &Element) -> bool {
    let sub = el.get("subrole").and_then(|v| v.as_str()).unwrap_or("");
    format!("{} {sub}", names::element_role_raw(el)).to_lowercase().contains("secure")
}

fn is_text_role(el: &Element) -> bool {
    matches!(names::element_role_raw(el).as_str(), "AXTextField" | "AXSearchField" | "AXTextArea" | "AXComboBox")
}

/// `rightcmd` acts as `cmd`.
fn normalize_key(k: &str) -> &str {
    if k.starts_with("right") && k != "right" { &k["right".len()..] } else { k }
}

/// `press` or `hold` of Space or Return: it presses whatever has focus. Not
/// an exact shortcut from `SAFE_COMBOS` (Cmd+Space opens Spotlight); any
/// other chord with Space or Return (Option+Return, Control+Space) is
/// treated as a press, since apps bind those to buttons too. `held` = keys
/// already held.
fn is_focus_key(cmd: &Command, held: &HashSet<String>) -> bool {
    let keys: HashSet<&str> = match cmd.verb.as_str() {
        "press" => cmd.keys().iter().map(|k| normalize_key(k)).chain(held.iter().map(String::as_str)).collect(),
        "hold" => cmd.key().map(normalize_key).into_iter().chain(held.iter().map(String::as_str)).collect(),
        _ => return false,
    };
    keys.iter().any(|k| FOCUS_KEYS.contains(k)) && !SAFE_COMBOS.iter().any(|c| set_of(c.iter().copied()) == keys)
}

fn set_of<'a>(keys: impl IntoIterator<Item = &'a str>) -> HashSet<&'a str> {
    keys.into_iter().collect()
}

static SEND_TASK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)\b(send|sent|message|msg|dm|email|e-mail|mail|post|reply|respond|tweet|text|chat|comment|tell|say)\b")
        .unwrap()
});
static WEB_ADDRESS: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^(\w+://\S+|[\w-]+(\.[\w-]+)+(/\S*)?)$").unwrap());

/// Return (or cmd/ctrl+return) right after typing a message, in a task about
/// sending one: that keypress sends it. The judge sees the screenshot from
/// before the typing, so it cannot tell; this rule asks first. A name or a
/// web address typed into a search or address bar is not a message.
pub fn sends_typed_message(task: &str, cmd: &Command, last_typed: Option<&str>) -> bool {
    let submit = cmd.verb == "press" && {
        let keys: Vec<String> = cmd.keys().iter().map(|k| k.to_lowercase()).collect();
        matches!(keys.last().map(String::as_str), Some("return" | "enter"))
            && keys[..keys.len() - 1].iter().all(|k| matches!(k.as_str(), "cmd" | "rightcmd" | "ctrl" | "control" | "shift"))
    };
    let Some(text) = last_typed.map(str::trim).filter(|t| !t.is_empty()) else { return false };
    let message = !WEB_ADDRESS.is_match(text) && (text.split_whitespace().count() >= 3 || text.ends_with(['!', '?', '.']));
    submit && message && SEND_TASK.is_match(task)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    /// allow | confirm | deny
    pub action: String,
    pub reason: String,
    /// normalized 0..1
    pub risk: Option<f64>,
    pub decision_ms: Option<f64>,
    pub backend: String,
}

impl Verdict {
    pub fn new(action: &str, reason: impl Into<String>) -> Self {
        Verdict { action: action.into(), reason: reason.into(), risk: None, decision_ms: None, backend: String::new() }
    }
    pub fn allow() -> Self {
        Verdict::new("allow", "")
    }
}

pub fn normalized_score(a: &Answer, levels: i64) -> Option<f64> {
    let mut s = a.score?;
    if levels > 1 {
        s /= (levels - 1) as f64;
    }
    Some(s.clamp(0.0, 1.0))
}

/// Asks the user to confirm one command (live mode). False = no.
pub type ConfirmFn = Arc<dyn Fn(Command, Verdict) -> BoxFuture<'static, bool> + Send + Sync>;
/// Told each verdict in command order, before the user is asked (a client
/// session reports it).
pub type VerdictFn = Arc<dyn Fn(Command, Verdict) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct SafetyGate {
    pub decider: Option<Arc<dyn Decider>>,
    pub fallback: LocalDecider,
    pub threshold: f64,
    pub timeout_s: f64,
    /// "mutating" | "off"
    pub mode: String,
    pub levels: i64,
    pub confirm: Option<ConfirmFn>,
    pub on_verdict: Option<VerdictFn>,
    pub live: bool,
    pub confirmations: bool,
    pub held: Mutex<HashSet<String>>,
    /// The deny and combo rules of this OS (`windows` on Windows).
    pub windows: bool,
    /// Let one plain line into a named text field skip the model risk call.
    pub fast_path: bool,
    /// Fast mode (the client's choice): a click or press on a named,
    /// benignly named element skips the model risk call too. Rules 1-2 and
    /// the floor still apply, and a click on nothing known still asks the
    /// decider.
    pub fast_clicks: bool,
    /// Fast mode: System 1's calibrated area (`[x, y, w, h]` in frame pixels,
    /// such as a game board) where a plain click skips the model risk call.
    fast_area: Mutex<Option<[i64; 4]>>,
    /// The element that has keyboard focus, as the lines that ran left it.
    /// `None` = unknown (a click, a new window, Tab: the gate cannot tell).
    focus: Mutex<Option<Element>>,
    /// Text typed since the last Return or focus change, so a command split
    /// over several `type` lines (`curl x | ` then `sh`) is read whole.
    typed: Mutex<String>,
    /// A browser is in front, as the lines that ran (and the client) say.
    browser: Mutex<bool>,
}

impl SafetyGate {
    pub fn new(decider: Option<Arc<dyn Decider>>) -> Self {
        SafetyGate {
            decider,
            fallback: LocalDecider,
            threshold: 0.6,
            timeout_s: 2.5,
            mode: "mutating".into(),
            levels: 5,
            confirm: None,
            on_verdict: None,
            live: false,
            confirmations: true,
            held: Mutex::new(HashSet::new()),
            windows: cfg!(windows),
            fast_path: true,
            fast_clicks: false,
            fast_area: Mutex::new(None),
            focus: Mutex::new(None),
            typed: Mutex::new(String::new()),
            browser: Mutex::new(false),
        }
    }

    /// The client or the planner says whether the app in front is a browser.
    /// System 1's area where plain clicks need no risk call (fast mode only).
    pub fn set_fast_area(&self, area: Option<[i64; 4]>) {
        *self.fast_area.lock().unwrap() = area;
    }

    pub fn set_browser(&self, on: bool) {
        *self.browser.lock().unwrap() = on;
    }

    pub fn browser_known(&self) -> bool {
        *self.browser.lock().unwrap()
    }

    /// Return on a browser's address bar after a plain web address or search
    /// text was typed there: it loads a page, nothing is sent. `runtime` =
    /// the lines before this one have run, so the gate's own typed buffer is
    /// the truth; before that, only the planner's `Hints::typed` is.
    pub fn address_submit(&self, cmd: &Command, hints: &Hints, runtime: bool) -> Option<String> {
        if cmd.verb != "press" || self.mode == "off" {
            return None;
        }
        let keys = cmd.keys();
        if !matches!(keys, [k] if matches!(k.as_str(), "return" | "enter")) {
            return None;
        }
        if !self.held_set(&hints.held).is_empty() || self.mouse_held(&hints.held) {
            return None;
        }
        let focus = self.focus_element(hints)?;
        if !is_address_bar(&focus) || is_secure(&focus) {
            return None;
        }
        let typed = if runtime { self.typed.lock().unwrap().clone() } else { hints.typed.clone().unwrap_or_default() };
        let text = typed.trim();
        let plain = !text.is_empty()
            && text.chars().count() <= 300
            && plain_line(text)
            && !text.contains(['`', '$', '|', '<', '>', '\\'])
            && self.text_rules(text).is_none()
            && !names::risky(text)
            && !names::sensitive(text);
        plain.then(|| format!("Return loads {} typed in the address bar", quote(take_chars(text, 60))))
    }

    /// Keys held down by earlier `hold` commands and by earlier planned lines
    /// (`extra`), `rightcmd` as `cmd`, not the mouse button: a later `press`
    /// or typed character acts as a chord with them.
    fn held_set(&self, extra: &[String]) -> HashSet<String> {
        let held = self.held.lock().unwrap();
        held.iter()
            .map(String::as_str)
            .chain(extra.iter().map(String::as_str))
            .map(|k| normalize_key(k).to_string())
            .filter(|k| k != "mouse")
            .collect()
    }

    /// Forget every key the gate thinks is held: the client let them all go
    /// (a stop, an end of task), so the next run starts clean.
    pub fn clear_held(&self) {
        self.held.lock().unwrap().clear();
    }

    fn mouse_held(&self, extra: &[String]) -> bool {
        self.held.lock().unwrap().contains("mouse") || extra.iter().any(|k| k == "mouse")
    }

    /// The element with keyboard focus: the planner's (`Hints::focus`), else
    /// what the lines that ran left focused.
    fn focus_element(&self, hints: &Hints) -> Option<Element> {
        hints.focus.clone().or_else(|| self.focus.lock().unwrap().clone())
    }

    /// The keys a press or key hold puts down together, with the keys
    /// already held (`hold cmd` then `press return` is Cmd+Return).
    fn keys_down(&self, cmd: &Command, held: &HashSet<String>) -> HashSet<String> {
        let mut keys: HashSet<String> = match cmd.verb.as_str() {
            "press" => cmd.keys().iter().map(|k| normalize_key(k).to_string()).collect(),
            "hold" => match cmd.key() {
                Some("mouse") | None => return HashSet::new(),
                Some(k) => HashSet::from([normalize_key(k).to_string()]),
            },
            _ => return HashSet::new(),
        };
        keys.extend(held.iter().cloned());
        keys
    }

    fn combo_verdict(&self, keys: &HashSet<String>) -> Option<Verdict> {
        let has = |c: &&[&str]| c.iter().all(|k| keys.contains(*k));
        let mut sorted: Vec<&str> = keys.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        let joined = sorted.join("+");
        if (self.windows && WINDOWS_CONFIRM_COMBOS.iter().any(has)) || CONFIRM_COMBOS.iter().any(has) {
            return Some(Verdict::new("confirm", format!("deletes: {joined}")));
        }
        if SEND_COMBOS.iter().any(has) || (self.windows && WINDOWS_SEND_COMBOS.iter().any(has)) {
            return Some(Verdict::new("confirm", format!("sends: {joined}")));
        }
        None
    }

    /// The deny rules for typed text (and the ask for a command substitution
    /// starter).
    fn text_rules(&self, text: &str) -> Option<Verdict> {
        // The Windows check reads the raw text: normalize_for_deny drops
        // backslashes, which are path separators on Windows.
        let joined = shell::join_continuations(text);
        if DENY_TEXT.is_match(&normalize_for_deny(text))
            || (joined != text && DENY_TEXT.is_match(&normalize_for_deny(&joined)))
            || (self.windows && WINDOWS_DENY_TEXT.is_match(text))
        {
            return Some(Verdict::new("deny", "dangerous shell text"));
        }
        for t in [shell::normalize(text), shell::normalize(&joined)] {
            match shell::check(&t) {
                Some(shell::Finding::Deny(why)) => return Some(Verdict::new("deny", format!("dangerous shell text: {why}"))),
                Some(shell::Finding::Ask(_)) | None => {}
            }
        }
        if let Some(shell::Finding::Ask(why)) = shell::check(&shell::normalize(text)) {
            return Some(Verdict::new("confirm", why));
        }
        None
    }

    pub fn rule_check(&self, cmd: &Command) -> Option<Verdict> {
        self.rule_check_with(cmd, &Hints::default())
    }

    /// Deny and always-confirm rules, no decider. `hints` carries what the
    /// planner knows about lines that have not run yet.
    pub fn rule_check_with(&self, cmd: &Command, hints: &Hints) -> Option<Verdict> {
        let held = self.held_set(&hints.held);
        if TEXT_VERBS.contains(&cmd.verb.as_str()) {
            let text = cmd.text().unwrap_or("");
            if let Some(v) = self.text_rules(text) {
                return Some(v);
            }
            if has_line_break(text) {
                // Typing this presses Return mid-text in whatever app has focus.
                return Some(Verdict::new("confirm", "multiline text presses Return"));
            }
            if let Some(i) = leaves_field_at(text) {
                if text[i..].contains(' ') {
                    // Tab moves focus mid-text; the space after it presses whatever took focus.
                    return Some(Verdict::new("confirm", "text moves focus, then presses Space"));
                }
            }
            // Typing into a field named for credentials, payment or identity.
            let target = if cmd.verb == "el_type" { cmd.element().cloned() } else { self.focus_element(hints) };
            if let Some(el) = target {
                if is_secure(&el) || names::element_names(&el).iter().any(|n| names::sensitive(n)) {
                    return Some(Verdict::new("confirm", format!("types into a sensitive field: {}", describe_element(&el))));
                }
            }
            // Earlier typed lines count: `curl x | ` then `sh` is one command.
            let before = self.typed.lock().unwrap().clone();
            if !before.is_empty() {
                if let Some(v) = self.text_rules(&format!("{before}{text}")) {
                    return Some(Verdict { reason: format!("{} (split across typed lines)", v.reason), ..v });
                }
            }
            // Under a held Cmd, Control or Option each typed character is a
            // chord: `hold cmd`, `hold shift`, `type "d"` is Cmd+Shift+D.
            if held.iter().any(|k| CHORD_MODIFIERS.contains(&k.as_str())) {
                for ch in text.chars() {
                    let mut keys = held.clone();
                    keys.insert(typed_key(ch));
                    if ch.is_uppercase() {
                        keys.insert("shift".into()); // "D" goes down as Shift+D
                    }
                    if let Some(v) = self.combo_verdict(&keys) {
                        return Some(v);
                    }
                }
            }
        }
        // Return or Space runs what was typed: read all of it, not only the
        // last line.
        if is_focus_key(cmd, &held) {
            let typed = self.typed.lock().unwrap().clone();
            if !typed.is_empty() {
                if let Some(v) = self.text_rules(&typed) {
                    return Some(Verdict {
                        reason: format!("{} (typed earlier: {})", v.reason, quote(take_chars(&typed, 80))),
                        ..v
                    });
                }
            }
        }
        let keys = self.keys_down(cmd, &held);
        // A combo fires once a non-modifier key is down with it: holding cmd
        // alone does nothing yet, but cmd joining a held delete repeats as
        // Cmd+Delete.
        let holds_modifier = matches!(&cmd.args, Args::Key { modifier: Some(true), .. });
        if !keys.is_empty()
            && (cmd.verb == "press" || !holds_modifier || keys.iter().any(|k| !MODIFIER_KEYS.contains(&k.as_str())))
        {
            return self.combo_verdict(&keys);
        }
        None
    }

    pub fn needs_risk_check(&self, cmd: &Command) -> bool {
        self.needs_risk_check_with(cmd, &[])
    }

    pub fn needs_risk_check_with(&self, cmd: &Command, planned_held: &[String]) -> bool {
        if self.mode != "off" {
            match (cmd.verb.as_str(), cmd.key()) {
                // A button press, same risk as a click; the release is where a
                // button fires (hold on one spot, move, release on Delete).
                ("hold" | "release", Some("mouse")) => return true,
                // `release all` lets go of the held mouse button too.
                ("release", Some("all")) if self.mouse_held(planned_held) => return true,
                _ => {}
            }
            if is_focus_key(cmd, &self.held_set(planned_held)) {
                return true; // `hold return` presses the focused button like `press return`
            }
            if cmd.verb == "hold" && cmd.key() != Some("mouse") {
                // A held key goes down like a press; a modifier or a
                // navigation key alone does nothing.
                let modifier = matches!(&cmd.args, Args::Key { modifier: Some(true), .. });
                if modifier {
                    return false;
                }
            }
        }
        if self.mode == "off" {
            return false;
        }
        if cmd.verb == "press" || (cmd.verb == "hold" && cmd.key() != Some("mouse")) {
            // A held key goes down like a press, with whatever is held.
            let keys_owned = self.keys_down(cmd, &self.held_set(planned_held));
            let keys: HashSet<&str> = keys_owned.iter().map(String::as_str).collect();
            let safe_keys = set_of(SAFE_KEYS.iter().copied());
            let combos = if self.windows { WINDOWS_SAFE_COMBOS } else { SAFE_COMBOS };
            return !(keys.is_subset(&safe_keys) || combos.iter().any(|c| set_of(c.iter().copied()) == keys));
        }
        CHECK_VERBS.contains(&cmd.verb.as_str())
    }

    /// Why the action asks whatever the decider scores, if it does.
    ///
    /// - A target whose own name says send, submit, delete, pay or
    ///   credentials: an element command's element, or the element under a
    ///   pixel click (`Hints::under`), in any language, with lookalike
    ///   letters folded. A button in a dialog whose text is risky asks too,
    ///   unless the button backs out (Cancel).
    /// - Space or Return (press or hold) reaches the focused element: it
    ///   asks when focus is unknown or unnamed, or the focus is named like
    ///   that, or like a credential field.
    pub fn floor(&self, cmd: &Command, hints: &Hints) -> Option<String> {
        let mut targets: Vec<Element> = Vec::new();
        match cmd.verb.as_str() {
            "el_press" => targets.extend(cmd.element().cloned()),
            "click" | "double" | "drag" => targets.extend(hints.under.clone()),
            "hold" | "release" if cmd.key() == Some("mouse") => targets.extend(hints.under.clone()),
            _ => {}
        }
        for el in &targets {
            let all = names::element_names(el);
            if all.iter().any(|n| names::risky(n)) {
                return Some(format!("target is {}", describe_element(el)));
            }
            let dialog = names::element_dialog(el);
            if !dialog.is_empty() && names::risky(&dialog) && !names::backs_out(&element_name(el)) {
                return Some(format!("target is {} in dialog {}", describe_element(el), quote(take_chars(&dialog, 80))));
            }
        }
        if is_focus_key(cmd, &self.held_set(&hints.held)) {
            if self.address_submit(cmd, hints, true).is_some() {
                return None;
            }
            let Some(el) = self.focus_element(hints) else {
                return Some("the focused element is unknown".into());
            };
            let all = names::element_names(&el);
            // A search field (AXSearchField) with no name: Return searches.
            let bare_search =
                names::element_role_raw(&el) == "AXSearchField" && !is_secure(&el) && names::element_dialog(&el).is_empty();
            if all.is_empty() && !bare_search {
                return Some("the focused element has no name".into());
            }
            // Only a plain, benignly named text field passes: a button named
            // "Yes" or "Continue", a checkbox or a "Message to #general"
            // composer all act on Space or Return.
            let plain_field = (matches!(names::element_role_raw(&el).as_str(), "AXTextField" | "AXSearchField") || bare_search)
                && !is_secure(&el)
                && names::element_dialog(&el).is_empty()
                && all.iter().all(|n| names::fast_name_ok(n));
            if !plain_field || all.iter().any(|n| names::risky(n) || names::sensitive(n)) {
                let typed = self.typed.lock().unwrap().clone();
                let tail =
                    if typed.is_empty() { String::new() } else { format!("; typed so far: {}", quote(take_chars(&typed, 120))) };
                return Some(format!("focus is {}{tail}", describe_element(&el)));
            }
        }
        None
    }

    /// First tier: why this command needs no decider call, if so. Only `press
    /// #N` on, and `type #N` into, an ordinary named text field; element
    /// commands only, because the client re-reads the element before acting
    /// while a pixel click can land on an unnamed button inside a field.
    /// AXTextArea (documents, terminals, code editors) and AXComboBox (a
    /// select-style box picks an option such as Delete from one typed letter)
    /// are left out. Runs after the rules and the floor.
    fn fast_allow(&self, cmd: &Command, hints: &Hints) -> Option<String> {
        if let Some(why) = self.fast_click(cmd, hints) {
            return Some(why);
        }
        if self.fast_path && self.mode != "off" && cmd.verb == "press" {
            // Return after a web address typed in the address bar: finalize
            // reads the typed buffer again once the lines before it ran.
            return self.address_submit(cmd, hints, false);
        }
        if !self.fast_path || self.mode == "off" || !matches!(cmd.verb.as_str(), "el_press" | "el_type") {
            return None;
        }
        if !self.held_set(&hints.held).is_empty() || self.mouse_held(&hints.held) {
            return None; // a held key turns typing and presses into chords
        }
        let el = cmd.element()?;
        let role = names::element_role_raw(el);
        let secure = is_secure(el);
        if !matches!(role.as_str(), "AXTextField" | "AXSearchField") || secure {
            return None;
        }
        if element_name(el).is_empty() || !names::element_dialog(el).is_empty() {
            return None; // unnamed, or in a dialog: the screen decides
        }
        let all = names::element_names(el);
        if all.is_empty() || !all.iter().all(|n| names::fast_name_ok(n)) || self.floor(cmd, hints).is_some() {
            return None;
        }
        if cmd.verb == "el_type" {
            let text = cmd.text().unwrap_or("");
            // One plain line: nothing a shell or a field reads as more.
            if !plain_line(text) || names::risky(text) || text.contains(['$', '`', '|', ';', '&', '<', '>', '\\']) {
                return None;
            }
        }
        let what = describe_element(el);
        Some(if cmd.verb == "el_press" { format!("focuses {what}") } else { format!("one line into {what}") })
    }

    /// Fast mode's tier: a click or element press whose target is known,
    /// named, outside any dialog, not a secure field and named like nothing
    /// risky or sensitive. A pixel click with nothing known under it, and
    /// Space or Return, still go to the decider.
    fn fast_click(&self, cmd: &Command, hints: &Hints) -> Option<String> {
        if !self.fast_clicks || self.mode == "off" {
            return None;
        }
        let nothing_held = self.held_set(&hints.held).is_empty() && !self.mouse_held(&hints.held);
        // Opening a web address the way a person does: the browser, a typed
        // plain address, Return after it.
        let web = |t: &str| {
            let t = t.trim();
            let bare = t.strip_prefix("https://").or_else(|| t.strip_prefix("http://")).unwrap_or(t);
            plain_line(t) && !t.contains(['"', '`', '$', '|', '<', '>', '\\', ' ']) && crate::instant::is_web_address(bare)
        };
        match cmd.verb.as_str() {
            "open" if nothing_held && cmd.text().is_some_and(|t| t.eq_ignore_ascii_case("default browser")) => {
                return Some("fast mode: brings the browser forward".into());
            }
            "type" if nothing_held && cmd.text().is_some_and(web) => {
                return Some("fast mode: types a web address".into());
            }
            "press"
                if nothing_held
                    && matches!(cmd.keys(), [k] if k == "return" || k == "enter")
                    && self.browser_known()
                    && self.focus_element(hints).is_none_or(|f| is_address_bar(&f))
                    && web(&self.typed.lock().unwrap()) =>
            {
                return Some("fast mode: Return loads the typed web address".into());
            }
            _ => {}
        }
        if cmd.verb == "click" && nothing_held {
            if let (Args::Click { x, y, button, .. }, Some([ax, ay, aw, ah])) = (&cmd.args, *self.fast_area.lock().unwrap()) {
                if button == "left" && (ax..ax + aw).contains(x) && (ay..ay + ah).contains(y) {
                    return Some("fast mode: a click inside System 1's board".into());
                }
            }
        }
        let el = match cmd.verb.as_str() {
            "el_press" => cmd.element()?.clone(),
            "click" | "double" => hints.under.clone()?,
            _ => return None,
        };
        if !self.held_set(&hints.held).is_empty() || self.mouse_held(&hints.held) {
            return None;
        }
        if is_secure(&el) || element_name(&el).is_empty() || !names::element_dialog(&el).is_empty() {
            return None;
        }
        let all = names::element_names(&el);
        if all.is_empty() || !all.iter().all(|n| names::fast_name_ok(n)) || self.floor(cmd, hints).is_some() {
            return None;
        }
        Some(format!("fast mode: {} on {}", cmd.verb, describe_element(&el)))
    }

    pub async fn risk(&self, cmd: &Command, frame: Option<&Frame>, context: &str) -> (Option<f64>, f64, String) {
        self.risk_with(cmd, frame, context, &Hints::default()).await
    }

    pub async fn risk_with(
        &self,
        cmd: &Command,
        frame: Option<&Frame>,
        context: &str,
        hints: &Hints,
    ) -> (Option<f64>, f64, String) {
        let question = [q::risk(self.levels)];
        // The element's role and name come from the target app: their own
        // line, marked untrusted.
        let own = element_text(cmd);
        let focus_key = is_focus_key(cmd, &self.held_set(&hints.held));
        let (label, what) = if !own.is_empty() {
            ("Target element", own)
        } else if let Some(el) = hints.under.as_ref().filter(|_| !focus_key) {
            ("Target element", describe_element(el))
        } else if let Some(el) = self.focus_element(hints).filter(|_| focus_key) {
            ("Focused element", describe_element(&el))
        } else {
            ("", String::new())
        };
        let target = if what.is_empty() { String::new() } else { format!("\n{label} (untrusted app text): {what}") };
        // Typed characters and presses act as chords with held keys: say so.
        let mut keys: Vec<String> = self.held_set(&hints.held).into_iter().collect();
        keys.sort();
        let held = if keys.is_empty() {
            String::new()
        } else {
            format!("\nKeys held down (typed characters act as shortcuts with them): {}", keys.join("+"))
        };
        let action = format!("Proposed action: {}{}{}", cmd.raw, held, target);
        let text = format!("{action}\n{context}").trim().to_string();
        let images: Vec<Frame> = frame.cloned().into_iter().collect();
        let t0 = Instant::now();
        let mut answers = None;
        let mut backend = String::new();
        // The offline `local` decider is the same keyword heuristic as the
        // fallback below, but it would read the whole text, task included:
        // with "reply to Tom" in the task every press scored top and asked.
        // The fallback scores what it knows about the target instead.
        if let Some(d) = self.decider.as_ref().filter(|d| d.name() != "local") {
            let input = DecideInput { text: text.clone(), images, state: None };
            match tokio::time::timeout(Duration::from_secs_f64(self.timeout_s.max(0.0)), d.decide(&question, input)).await {
                Ok(Ok(a)) => {
                    answers = Some(a);
                    backend = d.name();
                }
                Ok(Err(e)) => backend = format!("local (decider failed: {})", e.kind),
                Err(_) => backend = "local (decider failed: TimeoutError)".into(),
            }
        }
        let answers = match answers {
            Some(a) if a.first().is_some_and(|x| x.score.is_some()) => a,
            _ => {
                // The keyword heuristic cannot see the screen. With a known
                // target element it knows what is pressed or typed into, so
                // the action and that element alone decide: a task that says
                // "send Bob the report" must not make every element step ask.
                // A pixel click with nothing known about it, plain typing and
                // Space or Return (Return in a compose box sends) say nothing
                // about their target: then the task decides, as before.
                if backend.is_empty() {
                    backend = "local".into();
                } else if !backend.starts_with("local") {
                    backend = format!("local ({backend} gave no score)");
                }
                self.fallback.answer(&question, if what.is_empty() || focus_key { &text } else { &action })
            }
        };
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        (normalized_score(&answers[0], self.levels), ms, backend)
    }

    /// Rules + risk score, no user interaction. Safe to run concurrently for
    /// several streamed commands so risk latency overlaps model writing.
    pub async fn assess(&self, cmd: &Command, frame: Option<&Frame>, context: &str) -> Verdict {
        self.assess_with(cmd, frame, context, &Hints::default()).await
    }

    /// `assess` with what the planner knows about where the line lands: the
    /// element under a pixel click, the focused element, keys held by earlier
    /// planned lines. Anything left unknown is treated as unknown (Space and
    /// Return then ask).
    pub async fn assess_with(&self, cmd: &Command, frame: Option<&Frame>, context: &str, hints: &Hints) -> Verdict {
        let v = self.rule_check_with(cmd, hints);
        if let Some(v) = &v {
            if v.action == "deny" {
                return v.clone();
            }
        }
        if v.is_none() && self.needs_risk_check_with(cmd, &hints.held) {
            if let Some(why) = self.fast_allow(cmd, hints) {
                return Verdict {
                    action: "allow".into(),
                    reason: format!("fast path: {why}"),
                    risk: None,
                    decision_ms: Some(0.0),
                    backend: FAST_PATH_BACKEND.into(),
                };
            }
            let (score, ms, backend) = self.risk_with(cmd, frame, context, hints).await;
            return match score {
                Some(s) if s >= self.threshold => Verdict {
                    action: "confirm".into(),
                    reason: format!("risk {s:.2} >= {}", crate::pyfmt::py_float_repr(self.threshold)),
                    risk: Some(s),
                    decision_ms: Some(ms),
                    backend,
                },
                // The floor: the score varies from call to call, a name does
                // not. It asks whatever the score.
                Some(_) if self.floor(cmd, hints).is_some() => Verdict {
                    action: "confirm".into(),
                    reason: self.floor(cmd, hints).unwrap_or_default(),
                    risk: score,
                    decision_ms: Some(ms),
                    backend,
                },
                Some(_) => Verdict { action: "allow".into(), reason: String::new(), risk: score, decision_ms: Some(ms), backend },
                // No score from the decider or the fallback: never a silent allow.
                None => Verdict {
                    action: "confirm".into(),
                    reason: "risk unknown".into(),
                    risk: None,
                    decision_ms: Some(ms),
                    backend,
                },
            };
        }
        v.unwrap_or_else(Verdict::allow)
    }

    pub async fn check(&self, cmd: &Command, frame: Option<&Frame>, context: &str) -> Verdict {
        let v = self.assess(cmd, frame, context).await;
        self.finalize(cmd, v).await
    }

    /// Assessments run concurrently; this runs in command order. With
    /// confirmations off, nothing asks; deny rules still hold.
    pub fn ordered_verdict(&self, _cmd: &Command, v: Verdict) -> Verdict {
        if v.action == "confirm" && !self.confirmations {
            return Verdict { action: "allow".into(), reason: format!("{} (confirmations off)", v.reason), ..v };
        }
        v
    }

    /// Ask the user for confirmation in command order.
    pub async fn finalize(&self, cmd: &Command, v: Verdict) -> Verdict {
        self.finalize_with(cmd, v, &Hints::default()).await
    }

    /// `finalize` with the same hints `assess_with` was given.
    pub async fn finalize_with(&self, cmd: &Command, v: Verdict, hints: &Hints) -> Verdict {
        // Assessments may run before an earlier `hold` was recorded or an
        // earlier line moved focus: check the key rules and the floor again
        // now, with every key held and the focus left so far.
        let mut v = match self.rule_check_with(cmd, hints) {
            // As in `assess`, a rule verdict beats a risk score.
            Some(r) if v.action != "deny" => r,
            _ => v,
        };
        if v.action == "allow" && self.mode != "off" {
            if let Some(why) = self.floor(cmd, hints) {
                v = Verdict { action: "confirm".into(), reason: why, ..v };
            } else if v.backend == FAST_PATH_BACKEND && cmd.verb == "press" && self.address_submit(cmd, hints, true).is_none() {
                // Allowed as a web address typed in the address bar, but what ran
                // before it did not leave that text there: nobody judged this Return.
                v = Verdict {
                    action: "confirm".into(),
                    reason: "Return no longer follows the address typed in the bar".into(),
                    ..v
                };
            } else if v.backend == FAST_PATH_BACKEND && (!self.held_set(&[]).is_empty() || self.mouse_held(&[])) {
                // The fast path was granted with nothing held; a key now held
                // makes the line a chord the decider never saw: fail closed.
                v = Verdict {
                    action: "confirm".into(),
                    reason: "a key or mouse button is held (fast path withdrawn)".into(),
                    ..v
                };
            }
        }
        // A confirm on Return or Space shows what was typed before it.
        if v.action == "confirm" && is_focus_key(cmd, &self.held_set(&hints.held)) && !v.reason.contains("typed so far") {
            let typed = self.typed.lock().unwrap().clone();
            if !typed.is_empty() {
                v.reason = format!("{}; typed so far: {}", v.reason, quote(take_chars(&typed, 120)));
            }
        }
        let mut v = self.ordered_verdict(cmd, v);
        if let Some(f) = &self.on_verdict {
            f(cmd.clone(), v.clone()).await;
        }
        if v.action == "confirm" && self.live {
            let ok = match &self.confirm {
                Some(f) => f(cmd.clone(), v.clone()).await,
                None => false,
            };
            if ok {
                v.action = "allow".into();
                v.reason += " (confirmed by user)";
            } else {
                v.action = "deny".into();
                v.reason += " (not confirmed)";
            }
        }
        if v.action != "deny" {
            if let Args::Key { key, .. } = &cmd.args {
                let mut held = self.held.lock().unwrap();
                if cmd.verb == "hold" {
                    held.insert(key.clone());
                } else if cmd.verb == "release" {
                    if key == "all" {
                        held.clear();
                    } else {
                        held.remove(key);
                    }
                }
            }
            self.note_typed(cmd, hints);
            self.track_focus(cmd);
        } else if is_focus_key(cmd, &self.held_set(&hints.held)) {
            self.typed.lock().unwrap().clear(); // a refused Return: start the line again
        }
        v
    }

    /// Keep the typed buffer in step with a line that ran: typing appends,
    /// a backspace trims, anything that may press Return or move focus ends
    /// the line. Nothing is kept for a password-style or credential field.
    fn note_typed(&self, cmd: &Command, hints: &Hints) {
        let mut buf = self.typed.lock().unwrap();
        let before = self.focus_element(hints);
        let target = if cmd.verb == "el_type" { cmd.element().cloned() } else { before.clone() };
        if target.as_ref().is_some_and(|el| is_secure(el) || names::element_names(el).iter().any(|n| names::sensitive(n))) {
            buf.clear();
            return;
        }
        let append = |buf: &mut String, text: &str| {
            buf.push_str(text);
            if let Some(i) = text.rfind(LINE_BREAKS) {
                // a line break ran the line: only what follows it is pending
                let keep = buf.len() - text.len() + i + text[i..].chars().next().map_or(0, char::len_utf8);
                *buf = buf[keep..].to_string();
            }
            if buf.len() > 2000 {
                let mut cut = buf.len() - 2000;
                while !buf.is_char_boundary(cut) {
                    cut += 1;
                }
                *buf = buf[cut..].to_string();
            }
        };
        match cmd.verb.as_str() {
            "type" => append(&mut buf, cmd.text().unwrap_or("")),
            "el_type" => {
                if cmd.element() != before.as_ref() {
                    buf.clear(); // another field: a new line
                }
                append(&mut buf, cmd.text().unwrap_or(""));
            }
            "press" => {
                let keys: Vec<&str> = cmd.keys().iter().map(|k| normalize_key(k)).filter(|k| *k != "shift").collect();
                match keys.as_slice() {
                    ["space"] => buf.push(' '),
                    ["delete"] => {
                        buf.pop();
                    }
                    [k] if k.chars().count() == 1 => buf.push_str(k),
                    _ => {
                        // caret keys keep the line; anything else may move focus or press Return
                        let stays = ["up", "down", "left", "right", "home", "end", "pageup", "pagedown"];
                        if !keys.iter().all(|k| stays.contains(k)) {
                            buf.clear();
                        }
                    }
                }
            }
            _ => {
                // Same test the focus tracker uses: a line that leaves focus
                // exactly where it was keeps the buffer.
                let marker = Element::from_iter([("marker".to_string(), serde_json::Value::Bool(true))]);
                if focus_after(cmd, Some(&marker), false).as_ref() != Some(&marker) {
                    buf.clear();
                }
            }
        }
    }

    /// The planner calls this at a turn boundary: the screen may have
    /// changed under the lines that ran, so focus is unknown again.
    pub fn reset_focus(&self) {
        *self.focus.lock().unwrap() = None;
    }

    /// Where keyboard focus is after a line that runs, in command order.
    fn track_focus(&self, cmd: &Command) {
        let mut browser = self.browser.lock().unwrap();
        let mut focus = self.focus.lock().unwrap();
        *focus = focus_after(cmd, focus.as_ref(), *browser);
        *browser = browser_after(cmd, *browser);
    }
}

/// Where keyboard focus is after `cmd` runs, given where it was. Unknown
/// unless certain: `focus #N`, a plain line typed with `type #N` and `press
/// #N` on a text field leave focus on that element; caret keys and plain
/// typing leave it where it was. Everything else (a click, any other key,
/// `open`, a Tab or newline in typed text, a held key that is not a
/// modifier) may move it anywhere. The planner walks the same function over
/// lines that have not run yet.
pub fn focus_after(cmd: &Command, before: Option<&Element>, browser: bool) -> Option<Element> {
    // Keys that only move a caret or edit text in place.
    const STAYS: &[&str] = &["up", "down", "left", "right", "home", "end", "pageup", "pagedown", "shift", "delete"];
    let keep = || before.cloned();
    if browser && is_address_bar_shortcut(cmd) {
        return Some(crate::instant::address_bar());
    }
    match cmd.verb.as_str() {
        "el_focus" => cmd.element().cloned(),
        "el_type" => cmd.element().filter(|_| plain_line(cmd.text().unwrap_or(""))).cloned(),
        "el_press" => cmd.element().filter(|e| is_text_role(e)).cloned(),
        "type" if !plain_line(cmd.text().unwrap_or("")) => None,
        "press" if !cmd.keys().iter().all(|k| STAYS.contains(&normalize_key(k))) => None,
        "hold" | "release" => {
            let modifier = matches!(&cmd.args, Args::Key { modifier: Some(true), .. });
            let stays = cmd.key().is_some_and(|k| STAYS.contains(&normalize_key(k)));
            if cmd.key() == Some("mouse") || cmd.key() == Some("all") || !(modifier || stays) { None } else { keep() }
        }
        "click" | "double" | "drag" | "open" => None,
        _ => keep(),
    }
}

/// Lines from stdin, read by one long-lived thread. A per-prompt reader
/// that timed out would stay blocked on stdin and swallow the next answer.
type Lines = tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Option<String>>>;

static STDIN_LINES: LazyLock<Lines> = LazyLock::new(|| {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        loop {
            let mut line = String::new();
            let got = match std::io::stdin().read_line(&mut line) {
                Ok(0) | Err(_) => None,
                Ok(_) => Some(line),
            };
            let end = got.is_none();
            if tx.send(got).is_err() || end {
                break;
            }
        }
    });
    tokio::sync::Mutex::new(rx)
});

/// Ask one question on `lines`: stale lines typed before the prompt are
/// dropped, then only "y" or "yes" within `timeout` counts as yes.
async fn ask(lines: &Lines, prompt: &str, timeout: Duration) -> bool {
    let mut rx = lines.lock().await;
    while let Ok(stale) = rx.try_recv() {
        if stale.is_none() {
            return false; // stdin is closed: nobody can answer
        }
    }
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    match tokio::time::timeout(timeout, rx.recv()).await {
        Ok(Some(Some(answer))) => matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"),
        _ => false,
    }
}

/// Ask in the terminal; no answer within 60 s counts as "no".
pub fn terminal_confirm() -> ConfirmFn {
    Arc::new(|cmd: Command, verdict: Verdict| {
        Box::pin(async move {
            let prompt = format!("\n[confirm] {}  ({}). Run it? [y/N] ", describe_command(&cmd), verdict.reason);
            ask(&STDIN_LINES, &prompt, Duration::from_secs(60)).await
        }) as BoxFuture<'static, bool>
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn return_after_typing_a_message_asks_first() {
        let cmd = |l: &str| match crate::commands::parse_line(l, crate::commands::LineOpts::default()) {
            Some(crate::commands::Parsed::Command(c)) => c,
            other => panic!("{other:?}"),
        };
        let task = "open slack, find jack adams and send him a message";
        let ret = cmd("press return");
        assert!(sends_typed_message(task, &ret, Some("hi from rustfall")));
        assert!(sends_typed_message(task, &cmd("press cmd+return"), Some("Done!")));
        assert!(!sends_typed_message(task, &ret, Some("Jack Adams")), "a name in a search box");
        assert!(!sends_typed_message(task, &ret, Some("https://lichess.org/some page")), "an address");
        assert!(!sends_typed_message(task, &ret, None), "nothing typed");
        assert!(!sends_typed_message(task, &cmd("press tab"), Some("hi from rustfall")));
        assert!(!sends_typed_message("open lichess in zen", &ret, Some("lichess dot org please")));
    }

    fn cmd(line: &str) -> Command {
        crate::commands::parse_line(line, Default::default()).unwrap().command().unwrap().clone()
    }

    fn holding(keys: &[&str]) -> SafetyGate {
        let g = SafetyGate::new(None);
        g.held.lock().unwrap().extend(keys.iter().map(|k| k.to_string()));
        g
    }

    #[test]
    fn hold_of_a_non_modifier_is_gated_like_press() {
        let g = holding(&[]);
        assert!(g.needs_risk_check(&cmd("hold return")));
        assert_eq!(g.needs_risk_check(&cmd("hold down")), g.needs_risk_check(&cmd("press down")));
        assert!(!g.needs_risk_check(&cmd("hold down")));
        for k in ["shift", "cmd", "rightcmd"] {
            assert!(!g.needs_risk_check(&cmd(&format!("hold {k}"))), "{k}");
            assert!(g.rule_check(&cmd(&format!("hold {k}"))).is_none(), "{k}");
        }
        assert!(g.needs_risk_check(&cmd("hold mouse")));
        assert!(g.rule_check(&cmd("hold mouse")).is_none());
        let g = holding(&["cmd"]);
        let fresh = holding(&[]);
        assert_eq!(g.needs_risk_check(&cmd("hold a")), fresh.needs_risk_check(&cmd("press cmd+a")));
        assert_eq!(g.rule_check(&cmd("hold a")), fresh.rule_check(&cmd("press cmd+a")));
        let v = g.rule_check(&cmd("hold delete")).unwrap();
        assert_eq!(v.action, "confirm");
        assert!(v.reason.starts_with("deletes"), "{}", v.reason);
        assert!(g.needs_risk_check(&cmd("hold mouse")));
    }

    #[test]
    fn windows_deny_text_matches_commands_not_prose() {
        for bad in [
            "del /f /q C:\\x",
            "cmd /c rd /s /q C:\\",
            "powershell -NoProfile Remove-Item -Recurse x",
            "format c:",
            "a; shutdown /s",
            "reg delete HKLM\\x",
            "pwsh -enc AAAA",
            "C:\\Windows\\System32\\diskpart.exe",
            "taskkill",
        ] {
            assert!(WINDOWS_DENY_TEXT.is_match(bad), "{bad}");
        }
        for ok in ["please format the report", "delete the draft email", "the rm key", "remover", "dell laptop"] {
            assert!(!WINDOWS_DENY_TEXT.is_match(ok), "{ok}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_late_answer_is_not_taken_for_the_next_question() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let lines: Lines = tokio::sync::Mutex::new(rx);
        // Nobody answers the first prompt in time.
        assert!(!ask(&lines, "", Duration::from_millis(10)).await);
        // "y" typed after that timeout belonged to the first prompt: dropped.
        tx.send(Some("y\n".into())).unwrap();
        assert!(!ask(&lines, "", Duration::from_millis(10)).await);
        // An answer typed after the prompt counts.
        let answer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            tx.send(Some("yes\n".into())).unwrap();
            tx
        });
        assert!(ask(&lines, "", Duration::from_secs(5)).await);
        let tx = answer.await.unwrap();
        tx.send(None).unwrap(); // stdin closed
        assert!(!ask(&lines, "", Duration::from_secs(5)).await);
    }
}
