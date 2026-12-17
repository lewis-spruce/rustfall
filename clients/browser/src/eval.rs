//! `rustfall-browser eval`: run a task suite end to end and judge each task
//! by a check in the page.
//!
//! Per task: a fresh headless browser on the start page, a fresh brain (when
//! the harness spawns it), one client session in Background mode so input
//! is really posted (to the headless page only), the task text, then frames
//! and the brain's commands until the task ends or its time is up. Then the
//! task's check runs in the page. The model's own "done" never counts.
//!
//! Confirmations the brain asks for are approved by default, as a user who
//! wants the task done would (`--confirm deny|off` to change that); each is
//! recorded.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use rustfall_client_core::privacy::CaptureScope;
use rustfall_client_core::protocol::{BrainEvent, CommandResult, ConfirmRequest, Mode};
use rustfall_client_core::session::{Client, ClientConfig};
use rustfall_client_core::transport::WsTransport;
use rustfall_client_core::ui::{Ui, UiEvent};
use serde::Serialize;
use serde_json::{Value, json};

use crate::backends::{self, APP_NAME, Tab};
use crate::brain::{self, SpawnedBrain};
use crate::chrome::Chrome;
use crate::sites;
use crate::suite::{self, Suite, Task};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Whole screen, like the Mac app: the model sees pixels only.
    Screen,
    /// Private mode bound to the browser: the model also gets the element table.
    App,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    Approve,
    Deny,
    /// Tell the brain not to ask (its deny rules still apply).
    Off,
}

#[derive(Debug, Clone)]
pub struct EvalArgs {
    pub suite: PathBuf,
    pub brain: Option<String>,
    /// `rustfall serve` arguments; None with no `brain` means the defaults.
    pub spawn: Option<String>,
    pub only: Vec<String>,
    pub out: Option<PathBuf>,
    pub scope: Scope,
    pub confirm: Confirm,
    pub stretch: bool,
    pub offline: bool,
    pub timeout: Option<u64>,
    pub frame_interval: Duration,
}

pub const USAGE: &str =
    "usage: rustfall-browser eval [--suite FILE] [--brain ws://127.0.0.1:PORT/v1/session | --spawn-brain \"SERVE ARGS\"]
                             [--only NAME]... [--out DIR] [--scope screen|app] [--confirm approve|deny|off]
                             [--no-stretch] [--offline] [--timeout SECONDS]

  --spawn-brain   start target/release/rustfall serve per task with these arguments
                  (default when no --brain: \"--provider chatgpt: --decider local\")
  --only          run only these tasks (repeatable, or comma separated)
  --out           results folder (default target/browser-eval/<time>)
  --scope         screen (default, pixels only, like the Mac app) or app (Private mode: element table too)
  --confirm       answer the brain's confirmations: approve (default), deny, or off (brain never asks)
  --no-stretch    skip stretch tasks;  --offline  skip tasks that need the internet";

pub fn parse_args(args: &[String]) -> Result<EvalArgs, String> {
    let mut a = EvalArgs {
        suite: suite::default_path(),
        brain: None,
        spawn: None,
        only: Vec::new(),
        out: None,
        scope: Scope::Screen,
        confirm: Confirm::Approve,
        stretch: true,
        offline: false,
        timeout: None,
        frame_interval: Duration::from_secs(1),
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value\n{USAGE}"));
        match flag.as_str() {
            "--suite" => a.suite = value()?.into(),
            "--brain" => a.brain = Some(value()?),
            "--spawn-brain" => a.spawn = Some(value()?),
            "--only" => a.only.extend(value()?.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty())),
            "--out" => a.out = Some(value()?.into()),
            "--scope" => {
                a.scope = match value()?.as_str() {
                    "screen" => Scope::Screen,
                    "app" => Scope::App,
                    _ => return Err("scope is screen or app".into()),
                }
            }
            "--confirm" => {
                a.confirm = match value()?.as_str() {
                    "approve" => Confirm::Approve,
                    "deny" => Confirm::Deny,
                    "off" => Confirm::Off,
                    _ => return Err("confirm is approve, deny or off".into()),
                }
            }
            "--no-stretch" => a.stretch = false,
            "--offline" => a.offline = true,
            "--timeout" => a.timeout = Some(value()?.parse().map_err(|_| "timeout is whole seconds")?),
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    if a.brain.is_some() && a.spawn.is_some() {
        return Err("give --brain or --spawn-brain, not both".into());
    }
    if a.brain.is_none() && a.spawn.is_none() {
        a.spawn = Some(brain::DEFAULT_ARGS.into());
    }
    Ok(a)
}

/// The tasks to run, in suite order.
pub fn select<'a>(suite: &'a Suite, a: &EvalArgs) -> Result<Vec<&'a Task>, String> {
    if let Some(missing) = a.only.iter().find(|n| !suite.tasks.iter().any(|t| &t.name == *n)) {
        return Err(format!("no task {missing} in the suite"));
    }
    Ok(suite
        .tasks
        .iter()
        .filter(|t| a.only.is_empty() || a.only.contains(&t.name))
        .filter(|t| a.stretch || !t.stretch || a.only.contains(&t.name))
        .filter(|t| !a.offline || !t.online)
        .collect())
}

/// What one task's session saw, filled in by [`EvalUi`].
#[derive(Debug, Default, Serialize)]
pub struct Record {
    /// Every line the brain sent, in order, with its command id.
    pub lines: Vec<(String, String)>,
    pub said: Vec<String>,
    pub confirms: Vec<String>,
    pub errors: Vec<String>,
    pub tasks: Vec<Value>,
}

pub struct EvalUi {
    pub record: Rc<RefCell<Record>>,
    pub approve: bool,
}

impl Ui for EvalUi {
    fn confirm(&mut self, r: &ConfirmRequest) -> Option<bool> {
        self.record.borrow_mut().confirms.push(format!("{} -> {}", r.summary, if self.approve { "approved" } else { "denied" }));
        Some(self.approve)
    }
    fn event(&mut self, e: UiEvent) {
        let mut r = self.record.borrow_mut();
        match e {
            UiEvent::Command { cmd_id, line, .. } => r.lines.push((cmd_id, line)),
            UiEvent::Say(s) => r.said.push(s),
            UiEvent::Error(e) => r.errors.push(format!("{}: {}", e.code, e.message)),
            UiEvent::Task(t) => r.tasks.push(json!({"state": t.state, "outcome": t.outcome, "title": t.title})),
            _ => {}
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TaskResult {
    pub name: String,
    pub task: String,
    pub stretch: bool,
    pub pass: bool,
    pub detail: String,
    /// done, stopped, declined, paused, timeout, or error.
    pub end: String,
    pub outcome: Option<String>,
    pub wall_s: f64,
    /// Planner turns, from the brain's run log (None without one).
    pub turns: Option<u32>,
    /// `computer.commands` messages the brain sent.
    pub batches: u32,
    pub commands: usize,
    pub failed_commands: usize,
    pub url: String,
    pub error: Option<String>,
    pub said: Vec<String>,
    pub lines: Vec<(String, String)>,
    pub results: Vec<CommandResult>,
    pub confirms: Vec<String>,
    pub brain_errors: Vec<String>,
    pub task_updates: Vec<Value>,
    pub client_notes: Vec<String>,
    pub screenshot: Option<String>,
    pub run_logs: Vec<String>,
}

fn timestamp() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm), UTC.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Run the suite; the process exit code (0 when every non-stretch task passed).
pub fn run(a: &EvalArgs) -> Result<i32, String> {
    let suite = suite::load(&a.suite)?;
    let tasks = select(&suite, a)?;
    if tasks.is_empty() {
        return Err("no tasks to run".into());
    }
    let out = a
        .out
        .clone()
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/browser-eval").join(timestamp()));
    std::fs::create_dir_all(&out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    let out = out.canonicalize().map_err(|e| e.to_string())?;
    let server = sites::Server::start(sites::default_root())?;
    let bin = if a.spawn.is_some() { Some(brain::find_bin()?) } else { None };
    println!("eval: {} task(s), sites on {}, results in {}", tasks.len(), server.base(), out.display());
    let mut results = Vec::new();
    for t in tasks {
        let dir = out.join(&t.name);
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        println!("-- {}: {}", t.name, t.task);
        let started = Instant::now();
        let mut r = run_task(t, a, &server.base(), bin.as_deref(), &dir).unwrap_or_else(|e| failed(t, e));
        if r.wall_s == 0.0 {
            r.wall_s = started.elapsed().as_secs_f64();
        }
        r.run_logs = list_logs(&dir.join("runs"));
        if !r.run_logs.is_empty() {
            r.turns = Some(r.run_logs.iter().map(|p| count_turns(&std::fs::read_to_string(p).unwrap_or_default())).sum());
        }
        let text = serde_json::to_string_pretty(&r).unwrap_or_default();
        std::fs::write(dir.join("result.json"), text).map_err(|e| e.to_string())?;
        println!(
            "   {} ({}) in {:.0}s, {} turns{}",
            if r.pass { "PASS" } else { "FAIL" },
            r.end,
            r.wall_s,
            r.turns.map_or("?".into(), |t| t.to_string()),
            if r.detail.is_empty() { String::new() } else { format!(": {}", r.detail) }
        );
        results.push(r);
    }
    let table = table(&results);
    println!("\n{table}");
    let summary = json!({
        "suite": a.suite.display().to_string(),
        "scope": format!("{:?}", a.scope).to_lowercase(),
        "brain": a.brain.clone().unwrap_or_else(|| format!("spawned: {}", a.spawn.clone().unwrap_or_default())),
        "tasks": results,
    });
    std::fs::write(out.join("results.json"), serde_json::to_string_pretty(&summary).unwrap_or_default())
        .map_err(|e| e.to_string())?;
    std::fs::write(out.join("results.txt"), &table).map_err(|e| e.to_string())?;
    println!("results: {}", out.join("results.json").display());
    Ok(if results.iter().filter(|r| !r.stretch).all(|r| r.pass) { 0 } else { 1 })
}

fn failed(t: &Task, error: String) -> TaskResult {
    TaskResult {
        name: t.name.clone(),
        task: t.task.clone(),
        stretch: t.stretch,
        pass: false,
        detail: String::new(),
        end: "error".into(),
        outcome: None,
        wall_s: 0.0,
        turns: None,
        batches: 0,
        commands: 0,
        failed_commands: 0,
        url: String::new(),
        error: Some(error),
        said: vec![],
        lines: vec![],
        results: vec![],
        confirms: vec![],
        brain_errors: vec![],
        task_updates: vec![],
        client_notes: vec![],
        screenshot: None,
        run_logs: vec![],
    }
}

/// Planner turns in one brain run log (JSONL, one `"type": "turn"` per turn).
pub fn count_turns(jsonl: &str) -> u32 {
    jsonl.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|v| v["type"] == "turn").count() as u32
}

fn list_logs(runs: &Path) -> Vec<String> {
    let mut v: Vec<String> =
        std::fs::read_dir(runs).map(|d| d.flatten().map(|e| e.path().display().to_string()).collect()).unwrap_or_default();
    v.sort();
    v
}

/// The results as a fixed-width table.
pub fn table(results: &[TaskResult]) -> String {
    let w = results.iter().map(|r| r.name.len()).max().unwrap_or(4).max(4);
    let mut s = format!("{:w$}  {:6}  {:9}  {:>6}  {:>5}  {:>8}  detail\n", "task", "result", "end", "time", "turns", "cmds ok");
    for r in results {
        let name = if r.stretch { format!("{}*", r.name) } else { r.name.clone() };
        let detail = r.error.clone().unwrap_or_else(|| r.detail.clone());
        s.push_str(&format!(
            "{name:w$}  {:6}  {:9}  {:>5.0}s  {:>5}  {:>8}  {}\n",
            if r.pass { "PASS" } else { "FAIL" },
            r.end,
            r.wall_s,
            r.turns.map_or("?".into(), |t| t.to_string()),
            format!("{}/{}", r.commands - r.failed_commands, r.commands),
            detail.chars().take(100).collect::<String>()
        ));
    }
    let main: Vec<_> = results.iter().filter(|r| !r.stretch).collect();
    s.push_str(&format!(
        "passed {}/{} (stretch tasks marked * not counted)\n",
        main.iter().filter(|r| r.pass).count(),
        main.len()
    ));
    s
}

/// Run the check in the page: pass and what it said.
pub fn check(tab: &mut Tab, check: &str) -> (bool, String) {
    match tab.chrome.cdp.eval(&suite::check_expression(check)) {
        Ok(v) => suite::verdict(&v),
        Err(e) => (false, format!("check failed: {e}")),
    }
}

fn run_task(t: &Task, a: &EvalArgs, site_base: &str, bin: Option<&Path>, dir: &Path) -> Result<TaskResult, String> {
    let tab = Tab::new(Chrome::launch()?);
    {
        let mut tb = tab.borrow_mut();
        let frames = dir.join("frames");
        std::fs::create_dir_all(&frames).map_err(|e| e.to_string())?;
        tb.frames_dir = Some(frames);
        tb.chrome.navigate(&t.url(site_base), Duration::from_secs(20))?;
        if let Some(setup) = &t.setup {
            tb.chrome.cdp.eval(&suite::check_expression(setup)).map_err(|e| format!("setup: {e}"))?;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    // A pass before anything ran means the check is wrong, not the model right.
    let (already, _) = check(&mut tab.borrow_mut(), &t.check);
    if already {
        return Err("the check passes before the task started: fix the suite".into());
    }
    let spawned = match (bin, &a.spawn) {
        (Some(bin), Some(args)) => Some(SpawnedBrain::start(bin, &brain::split_args(args), dir)?),
        _ => None,
    };
    let url = spawned.as_ref().map(SpawnedBrain::url).or(a.brain.clone()).ok_or("no brain")?;
    let record = Rc::new(RefCell::new(Record::default()));
    let mut cfg = ClientConfig::new(crate::CLIENT_NAME);
    cfg.mode = Mode::Background;
    cfg.confirmations = a.confirm != Confirm::Off;
    let binding = tab.borrow().binding;
    cfg.scope = match a.scope {
        Scope::Screen => CaptureScope::FullScreen { display: 1 },
        Scope::App => CaptureScope::Private { display: 1, binding, name: APP_NAME.into() },
    };
    let transport = WsTransport::connect(&url, Duration::from_secs(10))?;
    let ui = EvalUi { record: record.clone(), approve: a.confirm != Confirm::Deny };
    let mut client = Client::new(cfg, transport, backends::backends(&tab)).with_ui(Box::new(ui));
    let started = Instant::now();
    client.start(Duration::from_secs(15))?;
    let timeout = Duration::from_secs(a.timeout.unwrap_or(t.timeout_s));
    let (end, outcome, batches, error) = drive(&mut client, &t.task, timeout, a.frame_interval);
    let wall_s = started.elapsed().as_secs_f64();
    let results = client.results.clone();
    let notes = client.log.clone();
    client.release_input();
    drop(client);
    drop(spawned);
    // Let what the last command started finish before judging.
    std::thread::sleep(Duration::from_millis(1500));
    let mut tb = tab.borrow_mut();
    let _ = tb.chrome.cdp.poll_events();
    let (pass, detail) = check(&mut tb, &t.check);
    let url = tb.url();
    let shot = dir.join("final.jpg");
    let screenshot = match tb.chrome.cdp.screenshot_jpeg(85) {
        Ok(jpeg) => std::fs::write(&shot, jpeg).ok().map(|_| shot.display().to_string()),
        Err(_) => None,
    };
    let rec = record.borrow();
    Ok(TaskResult {
        name: t.name.clone(),
        task: t.task.clone(),
        stretch: t.stretch,
        pass,
        detail,
        end,
        outcome,
        wall_s,
        turns: None,
        batches,
        commands: results.len(),
        failed_commands: results.iter().filter(|r| !r.ok).count(),
        url,
        error,
        said: rec.said.clone(),
        lines: rec.lines.clone(),
        results,
        confirms: rec.confirms.clone(),
        brain_errors: rec.errors.clone(),
        task_updates: rec.tasks.clone(),
        client_notes: notes,
        screenshot,
        run_logs: vec![],
    })
}

/// Send the task, then frames and the brain's commands until the task ends
/// or `timeout`. Rebatches (end, outcome, batches, error).
fn drive<T: rustfall_client_core::transport::Transport>(
    c: &mut Client<T>,
    text: &str,
    timeout: Duration,
    interval: Duration,
) -> (String, Option<String>, u32, Option<String>) {
    let until = Instant::now() + timeout;
    let mut batches = 0;
    let step = |c: &mut Client<T>| -> Result<(), String> {
        c.capture_once()?;
        c.send_text(text)
    };
    if let Err(e) = step(c) {
        return ("error".into(), None, 0, Some(e));
    }
    let mut last_frame = Instant::now();
    while Instant::now() < until {
        match c.pump(Duration::from_millis(50)) {
            Ok(Some(BrainEvent::TaskUpdated(t))) if matches!(t.state.as_str(), "done" | "stopped" | "declined" | "paused") => {
                return (t.state.clone(), t.outcome.clone(), batches, None);
            }
            Ok(Some(BrainEvent::Commands(_))) => {
                batches += 1;
                // The brain waits to see what its commands did: a frame soon.
                last_frame =
                    Instant::now().checked_sub(interval.saturating_sub(Duration::from_millis(300))).unwrap_or(last_frame);
            }
            Ok(_) => {}
            Err(e) => return ("error".into(), None, batches, Some(e)),
        }
        if !c.stopped() && last_frame.elapsed() >= interval {
            if let Err(e) = c.capture_once() {
                return ("error".into(), None, batches, Some(e));
            }
            last_frame = Instant::now();
        }
    }
    ("timeout".into(), None, batches, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn spawns_the_chatgpt_brain_unless_told_otherwise() {
        let a = parse_args(&[]).unwrap();
        assert_eq!((a.spawn.as_deref(), a.scope, a.confirm), (Some(brain::DEFAULT_ARGS), Scope::Screen, Confirm::Approve));
        let a = parse_args(&s(&["--brain", "ws://127.0.0.1:9/v1/session", "--only", "a,b", "--only", "c"])).unwrap();
        assert_eq!((a.spawn, a.only), (None, s(&["a", "b", "c"])));
        assert!(parse_args(&s(&["--brain", "x", "--spawn-brain", "y"])).is_err());
        assert!(parse_args(&s(&["--scope", "window"])).is_err());
        assert_eq!(parse_args(&s(&["--scope", "app", "--confirm", "off"])).unwrap().confirm, Confirm::Off);
    }

    #[test]
    fn selection_honours_only_stretch_and_offline() {
        let suite = suite::load(&suite::default_path()).unwrap();
        let names = |a: &EvalArgs| select(&suite, a).unwrap().iter().map(|t| t.name.clone()).collect::<Vec<_>>();
        let mut a = parse_args(&[]).unwrap();
        let all = names(&a);
        a.stretch = false;
        assert!(names(&a).len() < all.len());
        a.offline = true;
        assert!(names(&a).iter().all(|n| !n.starts_with("lichess")));
        a.only = vec![all[0].clone()];
        assert_eq!(names(&a), [all[0].clone()]);
        a.only = vec!["nope".into()];
        assert!(select(&suite, &a).is_err());
    }

    #[test]
    fn the_table_counts_only_main_tasks() {
        let t = Task {
            name: "x".into(),
            task: "t".into(),
            start_url: "/".into(),
            check: "true".into(),
            setup: None,
            timeout_s: 1,
            stretch: false,
            online: false,
            notes: None,
        };
        let mut a = failed(&t, "boom".into());
        let mut b = failed(&Task { name: "win".into(), stretch: true, ..t.clone() }, String::new());
        a.pass = false;
        b.pass = true;
        let s = table(&[a, b]);
        assert!(s.contains("win*") && s.contains("boom") && s.contains("passed 0/1"), "{s}");
    }

    #[test]
    fn timestamps_are_sortable() {
        let t = timestamp();
        assert_eq!(t.len(), 15);
        assert!(t.starts_with("20"));
    }

    #[test]
    fn turns_come_from_the_run_log() {
        let log = "{\"type\": \"task_start\"}\n{\"type\": \"turn\", \"turn\": 1}\nnot json\n{\"type\": \"turn_done\"}\n{\"type\": \"turn\", \"turn\": 2}\n";
        assert_eq!(count_turns(log), 2);
        assert_eq!(count_turns(""), 0);
    }
}
