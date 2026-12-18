//! Per-run bridge from the streaming planner to an acknowledging client:
//! the wire gate (verdicts and confirmations as protocol events), the wire
//! sink (commands go to the client and wait for its result) and the hooks
//! that number commands and report their clocks.

use std::collections::HashSet;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::session::Session;
use crate::act::events::OsEvent;
use crate::act::executor::{CommandSink, DryRunBackend, ExecResult, Executor};
use crate::brain::planner::{Brain, DispatchHooks, TimingRef};
use crate::capture::gate::decode_jpeg;
use crate::capture::ring::FrameSource;
use crate::commands::{Args, COORD_VERBS, Command, ELEMENT_REF_VERBS, GUIDE_VERBS, describe_command, is_mutating};
use crate::decide::base::Decider;
use crate::error::{Error, Result};
use crate::safety::gate::{ConfirmFn, SafetyGate, Verdict, VerdictFn};
use crate::safety::killswitch::KillSwitch;
use crate::types::Frame;

pub const DRY_RUN_ONLY: &str = "The Demo model is scripted and runs in dry-run only. \
Switch to Dry-run, or pick a real model for Background or Drive.";

/// A scripted (fake:) planner asked to act outside dry-run.
pub fn dry_run_only() -> Error {
    Error::new("DryRunOnly", DRY_RUN_ONLY)
}

/// True for providers that replay a fixed script instead of looking at the screen.
pub fn scripted(spec: &str) -> bool {
    spec.split(':').next().unwrap_or("").trim().eq_ignore_ascii_case("fake")
}

/// Where a command lands, in frame pixels, with the frame's display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub x: i64,
    pub y: i64,
    pub display: i64,
}

impl Target {
    pub fn to_json(self) -> Value {
        json!({"x": self.x, "y": self.y, "display": self.display})
    }
}

fn frame_display(frame: &Frame) -> i64 {
    frame.meta.get("display").and_then(Value::as_i64).unwrap_or(0)
}

fn el_int(el: &crate::commands::Element, k: &str) -> i64 {
    el.get(k).and_then(Value::as_i64).unwrap_or(0)
}

/// (x, y) and, for two-point commands, (x2, y2).
type Points = ((i64, i64), Option<(i64, i64)>);

fn points(args: &Args) -> Option<Points> {
    match *args {
        Args::Xy { x, y }
        | Args::Click { x, y, .. }
        | Args::Scroll { x, y, .. }
        | Args::Rect { x, y, .. }
        | Args::Circle { x, y, .. }
        | Args::PointAt { x, y, .. } => Some(((x, y), None)),
        Args::Line { x1, y1, x2, y2 } => Some(((x1, y1), Some((x2, y2)))),
        _ => None,
    }
}

pub fn target(cmd: &Command, frame: &Frame) -> Option<Target> {
    let display = frame_display(frame);
    if ELEMENT_REF_VERBS.contains(&cmd.verb.as_str()) {
        let el = cmd.element()?;
        let (w, h) = (el_int(el, "w"), el_int(el, "h"));
        return Some(Target { x: el_int(el, "x") + w.div_euclid(2), y: el_int(el, "y") + h.div_euclid(2), display });
    }
    if !COORD_VERBS.contains(&cmd.verb.as_str()) {
        return None;
    }
    let ((x, y), _) = points(&cmd.args)?;
    Some(Target { x, y, display })
}

/// Pixels of `jpeg` inside `[x0, x1) x [y0, y1)`; outside the image reads as black.
fn crop(jpeg: &[u8], (x0, y0, x1, y1): (i64, i64, i64, i64)) -> Option<Vec<u8>> {
    let img = decode_jpeg(jpeg).ok()?;
    let (w, h) = (i64::from(img.width()), i64::from(img.height()));
    let mut out = Vec::with_capacity(((x1 - x0).max(0) * (y1 - y0).max(0) * 3) as usize);
    for y in y0..y1 {
        for x in x0..x1 {
            if (0..w).contains(&x) && (0..h).contains(&y) {
                out.extend_from_slice(&img.get_pixel(x as u32, y as u32).0);
            } else {
                out.extend_from_slice(&[0, 0, 0]);
            }
        }
    }
    Some(out)
}

/// The command was planned on `frame`, but `latest` is newer, more than
/// 1.5 s passed and the screen around its target changed (or the capture
/// area did): its coordinates may point at something else now.
pub fn stale(cmd: &Command, frame: &Frame, latest: Option<&Frame>, now: f64) -> bool {
    if ELEMENT_REF_VERBS.contains(&cmd.verb.as_str()) {
        return false; // the client re-reads the element itself before acting
    }
    let Some(latest) = latest else { return false };
    let Some(point) = target(cmd, frame) else { return false };
    if latest.seq == frame.seq && Arc::ptr_eq(&latest.jpeg, &frame.jpeg) || now - frame.t <= 1.5 {
        return false;
    }
    let display = |f: &Frame| f.meta.get("display").cloned();
    if (frame.width, frame.height, display(frame)) != (latest.width, latest.height, display(latest)) {
        return true;
    }
    if frame.jpeg == latest.jpeg {
        return false;
    }
    let (x, y) = (point.x, point.y);
    let (u, v) = points(&cmd.args).and_then(|(_, p2)| p2).unwrap_or((x, y));
    let bx = (x.min(u) - 8, y.min(v) - 8, x.max(u) + 9, y.max(v) + 9);
    crop(&frame.jpeg, bx) != crop(&latest.jpeg, bx)
}

/// The safety gate of a client session. `risk_check = "off"` only applies to
/// dry runs: in Background and Drive, sends, deletes, purchases, payments and
/// credentials are always risk-checked, whatever the config file says; they
/// ask first unless the user turned confirmations off in the app.
pub fn wire_gate(session: &Arc<Session>, decider: Option<Arc<dyn Decider>>) -> SafetyGate {
    let cfg = session.cfg();
    let live = session.mode() != "dry-run";
    let mut gate = SafetyGate::new(decider);
    gate.live = live;
    gate.threshold = cfg.risk_threshold;
    gate.timeout_s = cfg.risk_timeout_s;
    gate.mode = if live { "mutating".into() } else { cfg.risk_check.clone() };
    gate.confirmations = session.confirmations();
    gate.fast_clicks = session.fast();
    *gate.held.lock().unwrap() = session.held();
    let s = session.clone();
    let confirm: ConfirmFn = Arc::new(move |cmd: Command, _verdict: Verdict| {
        let s = s.clone();
        Box::pin(async move { ask(&s, &cmd).await }) as BoxFuture<'static, bool>
    });
    gate.confirm = Some(confirm);
    let s = session.clone();
    let on_verdict: VerdictFn = Arc::new(move |_cmd: Command, v: Verdict| {
        let s = s.clone();
        Box::pin(async move {
            let outcome = if v.action == "deny" { "block" } else { v.action.as_str() };
            s.emit(
                "computer.safety.finished",
                json!({"cmd_id": s.cmd_id(), "outcome": outcome, "risk": v.risk, "reason": v.reason}),
            );
        }) as BoxFuture<'static, ()>
    });
    gate.on_verdict = Some(on_verdict);
    gate
}

async fn ask(s: &Arc<Session>, cmd: &Command) -> bool {
    let key = super::session::new_id("");
    s.label("Waiting for you");
    let held = s.held();
    let mut summary = describe_command(cmd);
    if !held.is_empty() {
        let mut keys: Vec<String> = held.into_iter().collect();
        keys.sort();
        summary += &format!(" (held: {})", keys.join(", "));
    }
    let data = json!({"confirm_id": key, "cmd_id": s.cmd_id(), "summary": summary, "countdown_s": 60});
    let approved = s.request(&key, "confirm.request", 60.0, data).await;
    s.label("Working");
    approved == Some(Value::Bool(true))
}

/// Sends each command to the client and waits for its result. A local
/// session (MCP without the app) records the OS events instead.
pub struct WireSink {
    s: Arc<Session>,
    local: Executor,
    /// Set when a scripted planner drives this sink: its lines never leave dry-run.
    scripted: bool,
}

impl WireSink {
    pub fn new(session: &Arc<Session>, scripted: bool) -> Self {
        let local = Executor::new(Box::new(DryRunBackend::new()), session.clock, Some(Arc::new(KillSwitch::default())), false);
        local.held.lock().unwrap().keys = session.client_held();
        WireSink { s: session.clone(), local, scripted }
    }

    async fn run(&self, cmd: &Command, frame: Option<&Frame>) -> Result<ExecResult> {
        let s = &self.s;
        let mode = s.mode();
        let err = |e: &str| {
            let mut r = ExecResult { command: cmd.clone(), events: vec![], posted_t: None, injected: false, error: None };
            r.error = Some(e.to_string());
            Ok(r)
        };
        if self.scripted && !s.scripted_ok(&mode) {
            return err("dry_run_only");
        }
        if mode == "guide" && !GUIDE_VERBS.contains(&cmd.verb.as_str()) {
            // The brain refuses these first; this holds even if a caller skips it.
            return err("guide_mode: Guide never acts");
        }
        if cmd.verb == "say" {
            s.emit("say", json!({"text": cmd.text().unwrap_or("")}));
        }
        if cmd.verb == "task" || cmd.verb == "note" {
            s.publish_tasks();
        }
        if s.is_local() {
            let res = self.local.run(cmd, frame).await?;
            if let (Args::Scroll { dx, dy, .. }, None) = (&cmd.args, &res.error) {
                s.set_last_scroll(*dx, *dy);
            }
            return Ok(res);
        }
        s.validate_mode(&mode)?;
        let Some(frame) = frame else { return err("no frame") };
        if stale(cmd, frame, s.ring.newest().as_ref(), s.clock.now()) {
            return err("stale_target");
        }
        if let Args::Rect { x, y, w, h } = cmd.args {
            if cmd.verb == "inspect" {
                let params = json!({"x": x, "y": y, "w": w, "h": h});
                s.emit("ink.draw", json!({"shape": "rect", "params": params, "color": "#4285ff", "ttl_ms": 1200}));
            }
        }
        let cmd_id = s.cmd_id();
        let mut item = json!({"cmd_id": cmd_id, "line": cmd.raw, "seq": frame.seq, "frame_seq": frame.seq, "mode": mode});
        if let Some(t) = target(cmd, frame) {
            item["target"] = t.to_json();
        }
        if let Args::Element { el, table, .. } = &cmd.args {
            let Some(table) = table else { return err("no element table") };
            // The client resolves #N in this table and re-reads the element.
            item["element"] = json!({"table": table, "n": el});
        }
        s.label("Working");
        let reply = s.request(&cmd_id, "computer.commands", 30.0, json!({"cmds": [item]})).await;
        let reply = reply.unwrap_or(Value::Null);
        if reply.get("ok") != Some(&Value::Bool(true)) {
            let e = reply.get("error").and_then(Value::as_str).filter(|e| !e.is_empty());
            return err(e.unwrap_or("no acknowledgement"));
        }
        if is_mutating(&cmd.verb) {
            s.push_acted(&cmd.verb, &cmd.raw);
        }
        if let Args::Scroll { dx, dy, .. } = cmd.args {
            s.set_last_scroll(dx, dy); // "again" / "a little more" repeat it (instant commands)
        }
        Ok(ExecResult { command: cmd.clone(), events: vec![], posted_t: Some(s.clock.now()), injected: false, error: None })
    }
}

impl CommandSink for WireSink {
    fn held_describe(&self) -> String {
        if !self.s.is_local() {
            self.local.held.lock().unwrap().keys = self.s.client_held();
        }
        self.local.held_describe()
    }
    fn killswitch(&self) -> Arc<KillSwitch> {
        self.local.killswitch.clone()
    }
    fn execute<'a>(&'a self, cmd: &'a Command, frame: Option<&'a Frame>) -> BoxFuture<'a, Result<ExecResult>> {
        Box::pin(self.run(cmd, frame))
    }
    fn release_all(&self) -> Vec<OsEvent> {
        self.local.release_all()
    }
}

/// Numbers each command, announces its safety check and reports its clocks.
/// A failed or denied command no longer ends the run: the planner drops the
/// rest of that turn and tells the model. The run stops here only when the
/// user stopped it, the session cannot act in this mode, the client went
/// silent, or the safety gate denied something in Drive. A stale target
/// waits for a fresh frame first.
pub struct WireHooks {
    pub s: Arc<Session>,
}

/// Client results that end the run: the user stopped it, or nothing here can act.
fn fatal_error(e: &str) -> bool {
    e.starts_with("bad_command: stopped")
        || e == "dry_run_only"
        || e.starts_with("guide_mode")
        || e == "no frame"
        || e == "no acknowledgement"
}

fn report(s: &Session, cmd_id: &str, timing: &TimingRef) {
    let c = timing.lock().unwrap().clocks();
    s.emit(
        "clock.report",
        json!({
            "cmd_id": cmd_id, "obs": c.observation, "net": c.transport, "inf": c.inference, "line": c.line,
            "disp": c.dispatch, "app": c.app_response, "fb": c.feedback,
        }),
    );
}

impl DispatchHooks for WireHooks {
    fn before<'a>(&'a self, _brain: &'a Brain, _cmd: &'a Command) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let cmd_id = self.s.next_cmd_id();
            self.s.emit("computer.safety.started", json!({"cmd_id": cmd_id}));
        })
    }

    fn after<'a>(&'a self, brain: &'a Brain, _cmd: &'a Command, timing: &'a TimingRef, frame: &'a Frame) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let s = &self.s;
            let held: HashSet<String> = brain.gate.held.lock().unwrap().clone();
            s.set_held(held);
            let cmd_id = s.cmd_id();
            let (error, denied) = {
                let mut t = timing.lock().unwrap();
                t.extra.set("cmd_id", cmd_id.as_str());
                (t.extra_str("error").map(str::to_string), t.extra_str("verdict") == Some("deny"))
            };
            report(s, &cmd_id, timing);
            if error.is_some() || denied {
                brain.clear_done();
                let killswitch = brain.executor.killswitch();
                if error.as_deref() == Some("stale_target") {
                    let seq = frame.seq;
                    if s.ring.wait_for(|f| f.seq > seq, 5.0).await.is_none() {
                        killswitch.trigger("no fresh frame");
                    }
                } else if let Some(e) = error.as_deref().filter(|e| fatal_error(e)) {
                    killswitch.trigger(e);
                } else if denied && s.mode() == "drive" {
                    killswitch.trigger("command failed or denied");
                }
            }
        })
    }

    /// Re-send clocks that gained an app response or feedback since.
    fn turn_done<'a>(&'a self, brain: &'a Brain) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for t in brain.timings() {
                let (cmd_id, mark) = {
                    let g = t.lock().unwrap();
                    let Some(app) = g.app_response_t else { continue };
                    let Some(cmd_id) = g.extra_str("cmd_id") else { continue };
                    let mark = format!("{app:?}/{:?}", g.feedback_t);
                    if g.extra_str("reported") == Some(mark.as_str()) {
                        continue;
                    }
                    (cmd_id.to_string(), mark)
                };
                report(&self.s, &cmd_id, &t);
                t.lock().unwrap().extra.set("reported", mark);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::fatal_error;

    #[test]
    fn only_stops_and_dead_ends_end_the_run() {
        for e in
            ["bad_command: stopped by the user", "dry_run_only", "guide_mode: Guide never acts", "no frame", "no acknowledgement"]
        {
            assert!(fatal_error(e), "{e}");
        }
        for e in ["stale_target", "no element table", "bad_command: element 7 not found", "element vanished", "no_pointer"] {
            assert!(!fatal_error(e), "{e}: the model can recover from this");
        }
    }
}
