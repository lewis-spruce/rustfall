//! Monotonic session clock and the six per-action clocks.
//!
//! The six clocks for one action (all milliseconds):
//!
//! - observation: frame captured -> request sent (age of the newest frame the
//!   model sees, includes encode time)
//! - transport: request sent -> response headers received
//! - inference: response headers -> first token of this command's line
//! - dispatch: line complete -> OS event posted (or mapped, in dry-run);
//!   includes the safety gate and any risk decision
//! - app_response: event posted -> first changed frame after it
//! - feedback: that changed frame -> next planner request that includes it
//!
//! `line` (first token of the line -> newline) is also recorded.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::pyfmt::{J, py_round};

pub const CLOCKS: [&str; 6] = ["observation", "transport", "inference", "dispatch", "app_response", "feedback"];

/// Seconds since session start on the monotonic clock.
#[derive(Debug, Clone, Copy)]
pub struct SessionClock {
    pub t0: Instant,
    pub t0_wall: f64,
}

impl Default for SessionClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionClock {
    pub fn new() -> Self {
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        SessionClock { t0: Instant::now(), t0_wall: wall }
    }

    pub fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }

    /// A monotonic instant as session seconds (negative before the start).
    pub fn from_instant(&self, at: Instant) -> f64 {
        if at >= self.t0 { (at - self.t0).as_secs_f64() } else { -(self.t0 - at).as_secs_f64() }
    }

    pub fn wall(&self, t: f64) -> f64 {
        self.t0_wall + t
    }
}

pub fn ms(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(py_round((b - a) * 1000.0, 1)),
        _ => None,
    }
}

/// The derived millisecond clocks of one action, in log order.
#[derive(Debug, Clone, PartialEq)]
pub struct Clocks {
    pub observation: Option<f64>,
    pub transport: Option<f64>,
    pub inference: Option<f64>,
    pub dispatch: Option<f64>,
    pub app_response: Option<f64>,
    pub feedback: Option<f64>,
    pub line: Option<f64>,
    pub total: Option<f64>,
}

impl Clocks {
    pub fn get(&self, name: &str) -> Option<f64> {
        match name {
            "observation" => self.observation,
            "transport" => self.transport,
            "inference" => self.inference,
            "dispatch" => self.dispatch,
            "app_response" => self.app_response,
            "feedback" => self.feedback,
            "line" => self.line,
            "total" => self.total,
            _ => None,
        }
    }

    pub fn to_json(&self) -> J {
        J::obj()
            .with("observation", self.observation)
            .with("transport", self.transport)
            .with("inference", self.inference)
            .with("dispatch", self.dispatch)
            .with("app_response", self.app_response)
            .with("feedback", self.feedback)
            .with("line", self.line)
            .with("total", self.total)
    }
}

/// Session-clock marks (seconds) for one command. Derived ms via `clocks()`.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionTiming {
    pub turn: i64,
    pub index: i64,
    pub command: String,
    pub frame_t: Option<f64>,
    pub request_t: Option<f64>,
    pub headers_t: Option<f64>,
    pub line_start_t: Option<f64>,
    pub line_done_t: Option<f64>,
    pub dispatched_t: Option<f64>,
    pub app_response_t: Option<f64>,
    pub feedback_t: Option<f64>,
    /// verdict, risk, risk_ms, risk_backend, error, app_frame_seq (ordered)
    pub extra: J,
}

impl ActionTiming {
    pub fn new(turn: i64, index: i64, command: impl Into<String>) -> Self {
        ActionTiming {
            turn,
            index,
            command: command.into(),
            frame_t: None,
            request_t: None,
            headers_t: None,
            line_start_t: None,
            line_done_t: None,
            dispatched_t: None,
            app_response_t: None,
            feedback_t: None,
            extra: J::obj(),
        }
    }

    pub fn extra_str(&self, key: &str) -> Option<&str> {
        match self.extra.get(key) {
            Some(J::Str(s)) => Some(s),
            _ => None,
        }
    }

    pub fn clocks(&self) -> Clocks {
        let headers = self.headers_t.or(self.request_t);
        Clocks {
            observation: ms(self.frame_t, self.request_t),
            transport: ms(self.request_t, self.headers_t),
            inference: ms(headers, self.line_start_t),
            dispatch: ms(self.line_done_t, self.dispatched_t),
            app_response: ms(self.dispatched_t, self.app_response_t),
            feedback: ms(self.app_response_t, self.feedback_t),
            line: ms(self.line_start_t, self.line_done_t),
            total: ms(self.frame_t, self.dispatched_t),
        }
    }

    pub fn format(&self) -> String {
        let c = self.clocks();
        let f = |v: Option<f64>, short: &str| match v {
            None => format!("{short}=-"),
            Some(v) => format!("{short}={v:.0}"),
        };
        [
            f(c.observation, "obs"),
            f(c.transport, "net"),
            f(c.inference, "inf"),
            f(c.line, "line"),
            f(c.dispatch, "disp"),
            f(c.app_response, "app"),
            f(c.feedback, "fb"),
            f(c.total, "total"),
        ]
        .join(" ")
            + " ms"
    }

    /// The `timing` log record body (without `t` and `type`).
    pub fn to_json(&self) -> J {
        J::obj()
            .with("turn", self.turn)
            .with("index", self.index)
            .with("command", self.command.as_str())
            .with("frame_t", self.frame_t)
            .with("request_t", self.request_t)
            .with("headers_t", self.headers_t)
            .with("line_start_t", self.line_start_t)
            .with("line_done_t", self.line_done_t)
            .with("dispatched_t", self.dispatched_t)
            .with("app_response_t", self.app_response_t)
            .with("feedback_t", self.feedback_t)
            .with("extra", self.extra.clone())
            .with("clocks", self.clocks().to_json())
    }

    /// Rebuild from a `timing` log record (replay). Missing fields are None.
    pub fn from_record(ev: &serde_json::Value) -> Self {
        let f = |k: &str| ev.get(k).and_then(serde_json::Value::as_f64);
        let i = |k: &str| ev.get(k).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|x| x as i64))).unwrap_or(0);
        ActionTiming {
            turn: i("turn"),
            index: i("index"),
            command: ev
                .get("command")
                .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
                .unwrap_or_default(),
            frame_t: f("frame_t"),
            request_t: f("request_t"),
            headers_t: f("headers_t"),
            line_start_t: f("line_start_t"),
            line_done_t: f("line_done_t"),
            dispatched_t: f("dispatched_t"),
            app_response_t: f("app_response_t"),
            feedback_t: f("feedback_t"),
            extra: ev.get("extra").map(J::from_value).unwrap_or_else(J::obj),
        }
    }
}
