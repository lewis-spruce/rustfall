//! Tasks and their steps, for History. Kept in
//! Application Support as JSON (last 200 tasks).

use std::time::{SystemTime, UNIX_EPOCH};

use rustfall_client_core::lines::{self, Line};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Done,
    Active,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub id: String,
    pub line: String,
    /// Plain words: `Typed "Jev"`.
    pub text: String,
    pub status: StepStatus,
    /// From announce to result, ms.
    pub ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub title: String,
    /// active | queued | paused | done | stopped | declined
    pub state: String,
    /// Unix seconds.
    pub started: f64,
    pub ended: Option<f64>,
    pub mode: String,
    #[serde(default)]
    pub steps: Vec<Step>,
}

impl TaskRecord {
    pub fn duration(&self, now: f64) -> f64 {
        self.ended.unwrap_or(now) - self.started
    }
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Plain words for a command line ("click 712 116" -> "Clicked").
pub fn words(line: &str) -> String {
    let quoted = |prefix: &str| line.strip_prefix(prefix).map(|r| r.trim().trim_matches('"').to_string());
    if let Some(t) = quoted("say ") {
        return format!("Said \"{t}\"");
    }
    if let Some(t) = quoted("done") {
        return if t.is_empty() { "Done".into() } else { t };
    }
    match lines::parse(line) {
        Ok(Line::Type { text }) | Ok(Line::TypeElement { text, .. }) => format!("Typed \"{text}\""),
        Ok(Line::Click { .. }) => "Clicked".into(),
        Ok(Line::Double { .. }) => "Double-clicked".into(),
        Ok(Line::Press { keys }) => format!("Pressed {}", keys.join("+")),
        Ok(Line::Scroll { .. }) => "Scrolled".into(),
        Ok(Line::Drag { .. }) => "Dragged".into(),
        Ok(Line::Move { .. }) => "Moved".into(),
        Ok(Line::Wait { ms }) => format!("Waited {ms} ms"),
        Ok(Line::PressElement { .. }) => "Pressed".into(),
        Ok(Line::FocusElement { .. }) => "Focused".into(),
        Ok(Line::Open { name }) => format!("Opened {name}"),
        Ok(Line::PointAt { label, .. }) | Ok(Line::PointElement { label, .. }) => {
            if label.is_empty() {
                "Pointed".into()
            } else {
                format!("Pointed at \"{label}\"")
            }
        }
        Ok(Line::Circle { .. }) => "Circled".into(),
        Ok(Line::Arrow { .. }) => "Drew an arrow".into(),
        Ok(Line::Highlight { .. }) => "Highlighted".into(),
        Ok(Line::ClearInk) => "Cleared the drawings".into(),
        _ => line.to_string(),
    }
}

/// What a line is doing now, for the cursor's pill ("press cmd+l" ->
/// "Pressing cmd+l"). None for lines that do nothing on screen.
pub fn doing(line: &str) -> Option<String> {
    let short = |s: &str| {
        let s: String = s.chars().take(22).collect();
        if s.chars().count() < 22 { s } else { format!("{s}…") }
    };
    Some(match lines::parse(line).ok()? {
        Line::Type { text } | Line::TypeElement { text, .. } => format!("Typing {}", short(&text)),
        Line::Click { .. } => "Clicking".into(),
        Line::Double { .. } => "Double-clicking".into(),
        Line::Press { keys } => format!("Pressing {}", keys.join("+")),
        Line::Hold { key } => format!("Holding {key}"),
        Line::Scroll { .. } => "Scrolling".into(),
        Line::Drag { .. } => "Dragging".into(),
        Line::Move { .. } => "Moving".into(),
        Line::PressElement { .. } => "Pressing".into(),
        Line::FocusElement { .. } => "Focusing".into(),
        Line::Open { name } => format!("Opening {}", short(&name)),
        _ => return None,
    })
}

/// "8.4 s", "14 s", "3 min", "2 h".
pub fn format_duration(s: f64) -> String {
    if s < 10.0 {
        format!("{s:.1} s")
    } else if s < 60.0 {
        format!("{s:.0} s")
    } else if s < 3600.0 {
        format!("{:.0} min", s / 60.0)
    } else {
        format!("{:.0} h", s / 3600.0)
    }
}

/// The task list and its bookkeeping from session events.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct History {
    pub tasks: Vec<TaskRecord>,
}

impl History {
    pub fn current(&self) -> Option<&TaskRecord> {
        self.tasks.iter().find(|t| t.state == "active")
    }

    /// `task.updated`.
    pub fn task(&mut self, id: &str, state: &str, title: &str, mode: &str, at: f64) {
        let ended = matches!(state, "done" | "stopped" | "declined");
        if let Some(t) = self.tasks.iter_mut().find(|t| t.id == id) {
            t.state = state.into();
            t.title = title.into();
            if ended && t.ended.is_none() {
                t.ended = Some(at);
            }
        } else {
            self.tasks.insert(
                0,
                TaskRecord {
                    id: id.into(),
                    title: title.into(),
                    state: state.into(),
                    started: at,
                    ended: ended.then_some(at),
                    mode: mode.into(),
                    steps: Vec::new(),
                },
            );
        }
        self.tasks.truncate(200);
    }

    /// A command is about to run in the active task.
    pub fn command(&mut self, cmd_id: &str, line: &str) {
        if let Some(t) = self.tasks.iter_mut().find(|t| t.state == "active") {
            t.steps.push(Step { id: cmd_id.into(), line: line.into(), text: words(line), status: StepStatus::Active, ms: None });
        }
    }

    /// Its result.
    pub fn result(&mut self, cmd_id: &str, ok: bool, ms: Option<f64>) {
        for t in &mut self.tasks {
            if let Some(s) = t.steps.iter_mut().find(|s| s.id == cmd_id) {
                s.status = if ok { StepStatus::Done } else { StepStatus::Failed };
                s.ms = ms;
                return;
            }
        }
    }

    /// An interrupted session leaves no task active.
    pub fn stop_active(&mut self, at: f64) {
        for t in self.tasks.iter_mut().filter(|t| t.state == "active") {
            t.state = "stopped".into();
            t.ended = Some(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_words_for_lines() {
        assert_eq!(words("click 712 116"), "Clicked");
        assert_eq!(words("type \"Jev\""), "Typed \"Jev\"");
        assert_eq!(words("press cmd+a"), "Pressed cmd+a");
        assert_eq!(words("say \"hello\""), "Said \"hello\"");
        assert_eq!(words("done \"Check the results\""), "Check the results");
        assert_eq!(doing("press cmd+l").as_deref(), Some("Pressing cmd+l"));
        assert_eq!(doing("open \"Zen\"").as_deref(), Some("Opening Zen"));
        assert_eq!(doing("type \"https://lichess.org/analysis\"").as_deref(), Some("Typing https://lichess.org/an…"));
        assert_eq!(doing("say \"hi\""), None);
        assert_eq!(doing("wait 500"), None);
        assert_eq!(format_duration(8.42), "8.4 s");
        assert_eq!(format_duration(600.0), "10 min");
    }

    #[test]
    fn tasks_and_steps_follow_events() {
        let mut h = History::default();
        h.task("t1", "active", "Search for Jev", "dry-run", 10.0);
        h.command("c1", "click 1 2");
        h.result("c1", true, Some(120.0));
        h.command("c2", "type \"x\"");
        assert_eq!(h.current().unwrap().steps.len(), 2);
        assert_eq!(h.current().unwrap().steps[0].status, StepStatus::Done);
        h.task("t1", "done", "Search for Jev", "dry-run", 12.5);
        assert!(h.current().is_none());
        assert_eq!(h.tasks[0].duration(99.0), 2.5);
        h.task("t2", "active", "Next", "dry-run", 13.0);
        h.stop_active(14.0);
        assert_eq!(h.tasks[0].state, "stopped");
    }
}
