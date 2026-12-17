//! The coworker side of a request: text typed while a task runs (steered
//! in, or queued), the queue behind it, and how a run ended in one calm
//! line. Pure and unit tested: the app feeds it the brain's `task.updated`,
//! `task.input` and `error` events and shows what it says on the composer.
//!
//! The brain stays the authority on what runs; this only decides what the
//! person sees and which button, if any, goes with it.

/// How long "Added" and "Queued" stay on the pill.
pub const FEEDBACK_SECONDS: f64 = 2.6;
/// How long "Cancelled" stays (nothing for the person to do about it).
pub const DECLINED_SECONDS: f64 = 4.0;
/// Longest reason shown for an error.
const REASON_CHARS: usize = 70;

/// What the brain did with text sent while a task ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feedback {
    Steered,
    /// Queued behind the running task; 1 runs next.
    Queued(Option<u32>),
}

impl Feedback {
    pub fn text(self) -> String {
        match self {
            Feedback::Steered => "Added".into(),
            Feedback::Queued(Some(n)) if n > 1 => format!("Queued · {}", ordinal(n)),
            Feedback::Queued(Some(_)) => "Queued · next".into(),
            Feedback::Queued(None) => "Queued".into(),
        }
    }
}

/// 2 -> "2nd", 11 -> "11th", 22 -> "22nd".
pub fn ordinal(n: u32) -> String {
    let suffix = match (n % 100, n % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// How a run ended without finishing.
#[derive(Debug, Clone, PartialEq)]
pub enum End {
    /// Nothing it tried worked: it wants to be told how to go on.
    Stuck,
    /// The person said no to a confirmation, which ends the run.
    Declined,
    /// The time or turn budget ran out: it can carry on.
    OutOfTime,
    /// The run failed; the reason.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ending {
    pub end: End,
    /// The task, so Continue can resume it.
    pub task: Option<String>,
}

/// The one button that goes with an ending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Continue,
    Retry,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::Continue => "Continue",
            Action::Retry => "Retry",
        }
    }
    pub fn id(self) -> &'static str {
        match self {
            Action::Continue => "continue",
            Action::Retry => "retry",
        }
    }
}

impl Ending {
    /// One calm line.
    pub fn line(&self) -> String {
        match &self.end {
            End::Stuck => "Got stuck — tell me how to go on".into(),
            End::Declined => "Cancelled — you said no".into(),
            End::OutOfTime => "Ran out of time — Continue?".into(),
            End::Failed(why) => why.clone(),
        }
    }

    pub fn action(&self) -> Option<Action> {
        match self.end {
            End::OutOfTime if self.task.is_some() => Some(Action::Continue),
            End::Failed(_) => Some(Action::Retry),
            _ => None,
        }
    }

    /// Words the editor's placeholder takes while waiting for the reply.
    pub fn wants_reply(&self) -> bool {
        self.end == End::Stuck
    }
}

/// `task.updated`'s states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Active,
    Queued,
    Paused,
    Done,
    Stopped,
    Declined,
}

impl TaskState {
    pub fn parse(s: &str) -> Option<TaskState> {
        Some(match s {
            "active" => TaskState::Active,
            "queued" => TaskState::Queued,
            "paused" => TaskState::Paused,
            "done" => TaskState::Done,
            "stopped" => TaskState::Stopped,
            "declined" => TaskState::Declined,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Flow {
    /// The task running now.
    task: Option<String>,
    /// Queued tasks, in the order the brain reported them.
    queue: Vec<String>,
    feedback: Option<(Feedback, f64)>,
    ending: Option<(Ending, f64)>,
    /// The brain's last error text, for the task that fails next.
    reason: Option<String>,
    /// What the person last asked. Memory only: never saved.
    last_request: Option<String>,
    now: f64,
}

impl Flow {
    pub fn new() -> Flow {
        Flow::default()
    }

    /// The person asked for something (a new request or one added to a run).
    pub fn asked(&mut self, text: &str) {
        self.last_request = Some(text.to_string());
        self.ending = None;
        self.reason = None;
    }

    pub fn last_request(&self) -> Option<&str> {
        self.last_request.as_deref()
    }

    /// `task.updated`.
    pub fn task(&mut self, id: &str, state: TaskState, outcome: Option<&str>) {
        self.queue.retain(|q| q != id);
        match state {
            TaskState::Queued => self.queue.push(id.to_string()),
            TaskState::Active => {
                self.task = Some(id.to_string());
                self.ending = None;
                self.reason = None;
            }
            TaskState::Done => {
                if self.task.as_deref() == Some(id) {
                    self.task = None;
                }
            }
            // Paused is an old task from an earlier run: only the running one matters.
            TaskState::Paused => {}
            TaskState::Stopped | TaskState::Declined => {
                if self.task.as_deref().is_some_and(|t| t != id) {
                    return;
                }
                self.task = None;
                let end = match (state, outcome) {
                    (TaskState::Declined, _) | (_, Some("declined")) => Some(End::Declined),
                    (_, Some("stuck")) => Some(End::Stuck),
                    (_, Some("timeout" | "max_turns")) => Some(End::OutOfTime),
                    (_, Some("error")) => Some(End::Failed(self.reason.take().unwrap_or_else(|| "Something went wrong".into()))),
                    _ => None, // stopped by the person: nothing to say
                };
                if let Some(end) = end {
                    self.ending = Some((Ending { end, task: Some(id.to_string()) }, self.now));
                }
            }
        }
    }

    /// `task.input`: text sent during a run was steered in or queued.
    pub fn input(&mut self, action: &str, position: Option<u32>) {
        let f = match action {
            "steered" => Feedback::Steered,
            "queued" => Feedback::Queued(position),
            _ => return,
        };
        self.feedback = Some((f, self.now));
    }

    /// The brain's `error`: shown when no task is running to fail with it.
    pub fn error(&mut self, message: &str) {
        let why: String = message.trim().chars().take(REASON_CHARS).collect();
        if why.is_empty() {
            return;
        }
        if self.task.is_none() && self.queue.is_empty() {
            self.ending = Some((Ending { end: End::Failed(why), task: None }, self.now));
        } else {
            self.reason = Some(why);
        }
    }

    /// The run was stopped (Stop, Esc twice) or the session ended.
    pub fn stopped(&mut self) {
        self.task = None;
        self.queue.clear();
        self.feedback = None;
        if self.ending.as_ref().is_some_and(|(e, _)| e.end == End::Declined) {
            return;
        }
        self.reason = None;
    }

    /// Dismiss the ending (Continue or Retry was pressed).
    pub fn clear_ending(&mut self) -> Option<Ending> {
        self.ending.take().map(|(e, _)| e)
    }

    pub fn tick(&mut self, now: f64) {
        self.now = now;
        if self.feedback.is_some_and(|(_, at)| now - at > FEEDBACK_SECONDS) {
            self.feedback = None;
        }
        if self.ending.as_ref().is_some_and(|(e, at)| e.end == End::Declined && now - at > DECLINED_SECONDS) {
            self.ending = None;
        }
    }

    pub fn feedback(&self) -> Option<Feedback> {
        self.feedback.map(|(f, _)| f)
    }

    pub fn ending(&self) -> Option<&Ending> {
        self.ending.as_ref().map(|(e, _)| e)
    }

    /// A task runs: text typed now is added to it.
    pub fn running(&self) -> bool {
        self.task.is_some()
    }

    /// Tasks waiting behind the running one.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended(f: &mut Flow, state: TaskState, outcome: &str) {
        f.task("1", TaskState::Active, None);
        f.task("1", state, Some(outcome));
    }

    #[test]
    fn steered_and_queued_feedback_shows_briefly() {
        let mut f = Flow::new();
        f.tick(10.0);
        f.input("steered", None);
        assert_eq!(f.feedback().map(Feedback::text).as_deref(), Some("Added"));
        f.tick(10.0 + FEEDBACK_SECONDS + 0.1);
        assert_eq!(f.feedback(), None);
        f.input("queued", Some(2));
        assert_eq!(f.feedback().map(Feedback::text).as_deref(), Some("Queued · 2nd"));
        assert_eq!(Feedback::Queued(Some(1)).text(), "Queued · next");
        assert_eq!(Feedback::Queued(None).text(), "Queued");
        f.input("something else", None);
        assert_eq!(f.feedback(), Some(Feedback::Queued(Some(2))), "an unknown action changes nothing");
        assert_eq!([ordinal(2), ordinal(3), ordinal(11), ordinal(22), ordinal(104)], ["2nd", "3rd", "11th", "22nd", "104th"]);
    }

    #[test]
    fn the_queue_follows_the_brain_and_text_goes_into_a_running_task() {
        let mut f = Flow::new();
        assert!(!f.running());
        f.task("1", TaskState::Active, None);
        f.task("2", TaskState::Queued, None);
        f.task("3", TaskState::Queued, None);
        assert!((f.running(), f.queued()) == (true, 2));
        f.task("1", TaskState::Done, Some("done"));
        assert!(!f.running(), "between tasks");
        f.task("2", TaskState::Active, None);
        assert_eq!((f.running(), f.queued()), (true, 1), "the next one left the queue");
        f.stopped();
        assert_eq!((f.running(), f.queued()), (false, 0));
    }

    #[test]
    fn endings_are_one_calm_line_with_the_right_button() {
        let mut f = Flow::new();
        ended(&mut f, TaskState::Stopped, "stuck");
        let e = f.ending().unwrap();
        assert_eq!((e.line().as_str(), e.action(), e.wants_reply()), ("Got stuck — tell me how to go on", None, true));
        ended(&mut f, TaskState::Stopped, "timeout");
        let e = f.ending().unwrap();
        assert_eq!((e.line().as_str(), e.action()), ("Ran out of time — Continue?", Some(Action::Continue)));
        assert_eq!(e.task.as_deref(), Some("1"));
        ended(&mut f, TaskState::Stopped, "max_turns");
        assert_eq!(f.ending().unwrap().end, End::OutOfTime);
        f.tick(100.0);
        ended(&mut f, TaskState::Declined, "declined");
        let e = f.ending().unwrap();
        assert_eq!((e.line().as_str(), e.action()), ("Cancelled — you said no", None));
        f.tick(101.0);
        assert!(f.ending().is_some(), "still there a moment on");
        f.tick(100.0 + DECLINED_SECONDS + 0.1);
        assert_eq!(f.ending(), None, "declined fades; nothing to do about it");
    }

    #[test]
    fn an_error_names_its_reason_and_offers_retry() {
        let mut f = Flow::new();
        f.asked("open Mail and draft a reply");
        f.task("7", TaskState::Active, None);
        f.error("The model returned an unreadable reply");
        assert!(f.ending().is_none(), "the task ends first");
        f.task("7", TaskState::Stopped, Some("error"));
        let e = f.ending().unwrap();
        assert_eq!((e.line().as_str(), e.action()), ("The model returned an unreadable reply", Some(Action::Retry)));
        assert_eq!(f.last_request(), Some("open Mail and draft a reply"), "kept in memory for Retry");
        f.asked("open Mail and draft a reply");
        assert!(f.ending().is_none(), "a new ask clears it");
        ended(&mut f, TaskState::Stopped, "error");
        assert_eq!(f.ending().unwrap().line(), "Something went wrong", "no reason given");
        // An error with nothing running is its own ending.
        let mut g = Flow::new();
        g.error(&"x".repeat(200));
        assert_eq!(g.ending().unwrap().line().chars().count(), REASON_CHARS);
        assert_eq!(g.ending().unwrap().action(), Some(Action::Retry));
        assert_eq!(g.clear_ending().map(|e| e.end), Some(End::Failed("x".repeat(REASON_CHARS))));
    }

    #[test]
    fn stopping_and_stale_tasks_say_nothing() {
        let mut f = Flow::new();
        f.task("1", TaskState::Active, None);
        f.task("1", TaskState::Stopped, None);
        assert_eq!(f.ending(), None, "stopped by the person");
        f.task("2", TaskState::Active, None);
        f.task("9", TaskState::Stopped, Some("stuck"));
        assert!(f.ending().is_none() && f.running(), "another task's end is not this run's");
        f.task("2", TaskState::Stopped, Some("stuck"));
        assert!(f.ending().is_some());
        f.task("3", TaskState::Active, None);
        assert!(f.ending().is_none(), "the next run clears it");
        f.task("4", TaskState::Paused, None);
        assert!(f.running(), "an old paused task changes nothing");
    }
}
