//! Safety gate: allow / confirm / deny every command before it runs.
//!
//! Order of checks:
//! 1. Hard deny rules (dangerous shell text, typing `sudo` into a terminal).
//! 2. Always-confirm rules (key combos that delete files, typed text with a
//!    line break: it presses Return mid-text, which can send a message).
//! 3. Decider `risk` score for mutating commands, with a timeout; the offline
//!    heuristic answers if the decider is slow or fails. The question asks
//!    only about irreversible, high-risk actions: sending a message or email,
//!    deleting, purchases and payments, entering credentials.
//!
//! A low risk score never overrides rules 1-2. `confirmations = false` turns
//! every `confirm` into `allow`; deny rules still apply. In dry-run nothing
//! is injected, so `confirm` verdicts are reported as "would ask". In live
//! mode the user is asked and a missing answer counts as "no".

use std::collections::HashSet;
use std::io::Write as _;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use regex::Regex;

use crate::act::keys::is_modifier;
use crate::commands::{Args, Command, describe_command, element_text};
use crate::decide::base::{self as q, Answer, DecideInput, Decider};
use crate::decide::local::LocalDecider;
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

/// `rightcmd` acts as `cmd`.
fn normalize_key(k: &str) -> &str {
    if k.starts_with("right") && k != "right" { &k["right".len()..] } else { k }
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
        }
    }

    /// Keys held down by earlier `hold` commands (not the mouse button): a
    /// later `press` acts as a combo with them.
    fn held_keys(&self) -> Vec<String> {
        self.held.lock().unwrap().iter().filter(|k| k.as_str() != "mouse").cloned().collect()
    }

    /// Keys down at once if `cmd` runs: `press K` or `hold K` (K not a
    /// modifier or the mouse; key-down alone acts) plus the held keys. None
    /// for anything else.
    fn combo_keys(&self, cmd: &Command) -> Option<(Vec<String>, String)> {
        let own: Vec<String> = match cmd.verb.as_str() {
            "press" => cmd.keys().to_vec(),
            "hold" => match cmd.key() {
                Some(k) if k != "mouse" && !is_modifier(k) => vec![k.to_string()],
                _ => return None,
            },
            _ => return None,
        };
        let joined = own.join("+");
        Some((own.into_iter().chain(self.held_keys()).collect(), joined))
    }

    pub fn rule_check(&self, cmd: &Command) -> Option<Verdict> {
        if TEXT_VERBS.contains(&cmd.verb.as_str()) {
            let text = cmd.text().unwrap_or("");
            // The Windows check reads the raw text: normalize_for_deny drops
            // backslashes, which are path separators on Windows.
            if DENY_TEXT.is_match(&normalize_for_deny(text)) || (self.windows && WINDOWS_DENY_TEXT.is_match(text)) {
                return Some(Verdict::new("deny", "dangerous shell text"));
            }
            if text.contains('\n') || text.contains('\r') {
                // Typing this presses Return mid-text in whatever app has focus.
                return Some(Verdict::new("confirm", "multiline text presses Return"));
            }
        }
        if let Some((all, joined)) = self.combo_keys(cmd) {
            let keys: HashSet<&str> = all.iter().map(|k| normalize_key(k)).collect();
            if self.windows && WINDOWS_CONFIRM_COMBOS.iter().any(|c| set_of(c.iter().copied()).is_subset(&keys)) {
                return Some(Verdict::new("confirm", format!("deletes: {joined}")));
            }
            if CONFIRM_COMBOS.iter().any(|c| set_of(c.iter().copied()).is_subset(&keys)) {
                return Some(Verdict::new("confirm", format!("deletes: {joined}")));
            }
        }
        None
    }

    pub fn needs_risk_check(&self, cmd: &Command) -> bool {
        if self.mode != "off" && cmd.verb == "hold" && cmd.key() == Some("mouse") {
            return true; // a button press, same risk as a click
        }
        if self.mode == "off" {
            return false;
        }
        if let Some((all, _)) = self.combo_keys(cmd) {
            let keys: HashSet<&str> = all.iter().map(|k| normalize_key(k)).collect();
            let safe_keys = set_of(SAFE_KEYS.iter().copied());
            let combos = if self.windows { WINDOWS_SAFE_COMBOS } else { SAFE_COMBOS };
            return !(keys.is_subset(&safe_keys) || combos.iter().any(|c| set_of(c.iter().copied()) == keys));
        }
        CHECK_VERBS.contains(&cmd.verb.as_str())
    }

    pub async fn risk(&self, cmd: &Command, frame: Option<&Frame>, context: &str) -> (Option<f64>, f64, String) {
        let question = [q::risk(self.levels)];
        // The element's role and name come from the target app: their own
        // line, marked untrusted.
        let what = element_text(cmd);
        let target = if what.is_empty() { String::new() } else { format!("\nTarget element (untrusted app text): {what}") };
        let action = format!("Proposed action: {}{}", cmd.raw, target);
        let text = format!("{action}\n{context}").trim().to_string();
        let images: Vec<Frame> = frame.cloned().into_iter().collect();
        let t0 = Instant::now();
        let mut answers = None;
        let mut backend = String::new();
        if let Some(d) = &self.decider {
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
                // The keyword heuristic cannot see the screen. With an element
                // it knows what is pressed or typed into, so the action alone
                // decides. A pixel click, `press return` or plain typing says
                // nothing about its target: then the task decides.
                if backend.is_empty() {
                    backend = "local".into();
                } else if !backend.starts_with("local") {
                    backend = format!("local ({backend} gave no score)");
                }
                self.fallback.answer(&question, if what.is_empty() { &text } else { &action })
            }
        };
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        (normalized_score(&answers[0], self.levels), ms, backend)
    }

    /// Rules + risk score, no user interaction. Safe to run concurrently for
    /// several streamed commands so risk latency overlaps model writing.
    pub async fn assess(&self, cmd: &Command, frame: Option<&Frame>, context: &str) -> Verdict {
        let v = self.rule_check(cmd);
        if let Some(v) = &v {
            if v.action == "deny" {
                return v.clone();
            }
        }
        if v.is_none() && self.needs_risk_check(cmd) {
            let (score, ms, backend) = self.risk(cmd, frame, context).await;
            return match score {
                Some(s) if s >= self.threshold => Verdict {
                    action: "confirm".into(),
                    reason: format!("risk {s:.2} >= {}", crate::pyfmt::py_float_repr(self.threshold)),
                    risk: Some(s),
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
        // Assessments may run before an earlier `hold` was recorded: check the
        // key rules again now, with every key held so far.
        let v = match self.rule_check(cmd) {
            // As in `assess`, a rule verdict beats a risk score.
            Some(r) if v.action != "deny" => r,
            _ => v,
        };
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
        }
        v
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
