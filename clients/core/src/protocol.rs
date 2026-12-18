//! Client <-> brain wire contract, v1. The source of truth is
//! `protocol/rustfall-protocol.v1.json`; `clients/core/tests/spec.rs` checks this file
//! against it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SESSION_PATH: &str = "/v1/session";
pub const DEFAULT_BRAIN_URL: &str = "ws://127.0.0.1:8765/v1/session";

pub mod ev {
    // client -> brain
    pub const SESSION_CREATE: &str = "session.create";
    pub const INPUT_TEXT_APPEND: &str = "input.text.append";
    pub const INPUT_AUDIO_END: &str = "input.audio.end";
    pub const COMMAND_RESULTS: &str = "computer.command.results";
    pub const INPUT_NACK: &str = "computer.input.nack";
    pub const TASK_ACTIVATE: &str = "task.activate";
    pub const TASK_DISMISS: &str = "task.dismiss";
    pub const TASK_FINISH: &str = "task.finish";
    pub const CONFIRM_REPLY: &str = "confirm.reply";
    pub const CLIENT_STATE: &str = "client.state";
    pub const FRAME_META: &str = "media.frame.meta";
    pub const LIVE_START: &str = "live.start";
    pub const LIVE_STOP: &str = "live.stop";
    pub const AX_RESULT: &str = "ax.result";
    pub const AX_ELEMENTS: &str = "ax.elements";
    pub const MEMORY_GET: &str = "memory.get";
    pub const MEMORY_SET: &str = "memory.set";
    pub const MEMORY_CLEAR: &str = "memory.clear";
    // brain -> client
    pub const SESSION_CREATED: &str = "session.created";
    pub const LABEL_UPDATED: &str = "computer.label.updated";
    pub const COMMANDS: &str = "computer.commands";
    pub const SAFETY_STARTED: &str = "computer.safety.started";
    pub const SAFETY_FINISHED: &str = "computer.safety.finished";
    pub const CONFIRM_REQUEST: &str = "confirm.request";
    pub const INK_DRAW: &str = "ink.draw";
    pub const SAY: &str = "say";
    pub const TASK_UPDATED: &str = "task.updated";
    pub const CLOCK_REPORT: &str = "clock.report";
    pub const ERROR: &str = "error";
    pub const LIVE_STATE: &str = "live.state";
    pub const LIVE_TRANSCRIPT: &str = "live.transcript";
    pub const LIVE_ACTIVITY: &str = "live.activity";
    pub const AX_QUERY: &str = "ax.query";
    pub const MEMORY_STATE: &str = "memory.state";
    pub const TASK_INPUT: &str = "task.input";
}

pub const CLIENT_TO_BRAIN: [&str; 18] = [
    ev::SESSION_CREATE,
    ev::INPUT_TEXT_APPEND,
    ev::INPUT_AUDIO_END,
    ev::COMMAND_RESULTS,
    ev::INPUT_NACK,
    ev::TASK_ACTIVATE,
    ev::TASK_DISMISS,
    ev::TASK_FINISH,
    ev::CONFIRM_REPLY,
    ev::CLIENT_STATE,
    ev::FRAME_META,
    ev::LIVE_START,
    ev::LIVE_STOP,
    ev::AX_RESULT,
    ev::AX_ELEMENTS,
    ev::MEMORY_GET,
    ev::MEMORY_SET,
    ev::MEMORY_CLEAR,
];
pub const BRAIN_TO_CLIENT: [&str; 17] = [
    ev::SESSION_CREATED,
    ev::LABEL_UPDATED,
    ev::COMMANDS,
    ev::SAFETY_STARTED,
    ev::SAFETY_FINISHED,
    ev::CONFIRM_REQUEST,
    ev::INK_DRAW,
    ev::SAY,
    ev::TASK_UPDATED,
    ev::CLOCK_REPORT,
    ev::ERROR,
    ev::LIVE_STATE,
    ev::LIVE_TRANSCRIPT,
    ev::LIVE_ACTIVITY,
    ev::AX_QUERY,
    ev::MEMORY_STATE,
    ev::TASK_INPUT,
];

/// Capabilities a client may advertise: `ax.elements` needs a bound target,
/// `ax.elements.frontmost` is element tables of the frontmost app for a
/// whole-screen client, `live` and `voice.out` a UI that plays the agent's voice.
pub const CAPABILITIES: [&str; 5] = ["ax.query", "ax.elements", "ax.elements.frontmost", "live", "voice.out"];

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Plan every event, post nothing. The default.
    #[default]
    DryRun,
    /// Act on the bound target app only, without the user's pointer.
    Background,
    /// Post real input; needs explicit drive consent.
    Drive,
    /// Explain, point and draw; never act (no input, no accessibility action, no open).
    Guide,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::DryRun => "dry-run",
            Mode::Background => "background",
            Mode::Drive => "drive",
            Mode::Guide => "guide",
        }
    }
    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "dry-run" => Some(Mode::DryRun),
            "background" => Some(Mode::Background),
            "drive" => Some(Mode::Drive),
            "guide" => Some(Mode::Guide),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Envelope {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default)]
    pub ts: f64,
    pub data: Value,
}

// ------------------------------------------------------------------ client -> brain

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub width_pt: f64,
    pub height_pt: f64,
    pub scale: f64,
    pub origin: [f64; 2],
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SessionCreate {
    pub client: String,
    pub displays: Vec<DisplayInfo>,
    pub modes: Vec<Mode>,
    pub mode: Mode,
    pub input_backend: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_app: Option<String>,
    pub capabilities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive_consent: Option<bool>,
    /// "screen" (full screen) or "app" (Private mode).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<String>,
    /// Some(false) when the user turned confirmations off; omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmations: Option<bool>,
    /// Some(true) when the user wants to watch the work (see the schema);
    /// omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_work: Option<bool>,
    /// Some(true) in fast mode (see the schema); omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast: Option<bool>,
    /// Some(true) in foreman mode (see the schema); omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foreman: Option<bool>,
}

/// `input.text.append`. While a task runs, the text steers it, unless it
/// starts a new task ("also ...", "after that ...") or `queue` is true: then
/// it is queued. `queue: Some(false)` always steers.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct InputTextAppend {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<bool>,
}

/// `memory.set`: each part given replaces that part of what rustfall remembers.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct MemorySet {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferences: Option<Vec<String>>,
    /// app name -> notes (at most 10 apps, 5 lines of 200 characters)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_notes: Option<std::collections::BTreeMap<String, Vec<String>>>,
}

/// `memory.clear`: `scope` is "all" (default), "preferences" or "app_notes";
/// with `app`, only that app's notes.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct MemoryClear {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct LiveStart {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct FrameMeta {
    pub seq: u32,
    pub width: u32,
    pub height: u32,
    pub display: u32,
    pub scale: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_rect: Option<Vec<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<[f64; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CommandResult {
    pub cmd_id: String,
    pub ok: bool,
    pub at: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed: Option<Value>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct CommandResults {
    pub results: Vec<CommandResult>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum NackScope {
    UserInput,
    Escape,
    Permission,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct InputNack {
    pub scope: NackScope,
    pub cmd_ids: Vec<String>,
    pub released: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ConfirmReply {
    pub confirm_id: String,
    pub approved: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ClientState {
    pub held: Vec<String>,
    /// The target's name when it is frontmost, else null: never another app's name.
    pub frontmost_app: Option<String>,
    pub pointer: Point,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive_consent: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct AxElement {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// `Some(false)` for a disabled element; omitted when enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// The platform role (macOS: AXTextField) behind the normalized `role`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ax_role: Option<String>,
    /// The platform subrole; AXSecureTextField marks a password field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subrole: Option<String>,
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AxElements {
    pub table: String,
    pub frame_seq: u32,
    pub frame: [u32; 2],
    /// The app the table was read from: set by a whole-screen client (the frontmost app).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elements: Option<Vec<AxElement>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unchanged: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AxResult {
    pub query_id: String,
    pub app: Option<String>,
    pub elements: Vec<AxElement>,
    /// The target's on-screen windows, `[x, y, w, h]` in frame pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows: Option<Vec<[i64; 4]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<[u32; 2]>,
}

// ------------------------------------------------------------------ brain -> client

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SessionCreated {
    pub session: String,
    pub brain: String,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub decider: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LabelUpdated {
    pub label: String,
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct Target {
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub display: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ElementRef {
    pub table: String,
    pub n: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WireCommand {
    pub cmd_id: String,
    pub line: String,
    #[serde(default)]
    pub seq: Option<u32>,
    #[serde(default)]
    pub frame_seq: Option<u32>,
    #[serde(default)]
    pub mode: Option<Mode>,
    #[serde(default)]
    pub target: Option<Target>,
    #[serde(default)]
    pub element: Option<ElementRef>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Commands {
    pub cmds: Vec<WireCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    /// The frame every command without its own `frame_seq` was planned on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_seq: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ConfirmRequest {
    pub confirm_id: String,
    #[serde(default)]
    pub cmd_id: Option<String>,
    pub summary: String,
    pub countdown_s: f64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Say {
    pub text: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ErrorEvent {
    pub code: String,
    pub message: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AxQuery {
    pub query_id: String,
    #[serde(default)]
    pub app: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TaskUpdated {
    pub task_id: Value,
    /// active, queued, paused, done, stopped or declined.
    pub state: String,
    pub title: String,
    /// How the run ended (done, stuck, error, timeout, max_turns, stopped, declined, ...).
    #[serde(default)]
    pub outcome: Option<String>,
}

/// `task.input`: text sent while a task ran was steered into it or queued.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TaskInput {
    #[serde(default)]
    pub task_id: Option<Value>,
    /// "steered" or "queued"
    pub action: String,
    pub text: String,
    /// for "queued": 1 runs next
    #[serde(default)]
    pub position: Option<u32>,
}

/// `memory.state`: the user's memory, after memory.get / set / clear.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct MemoryState {
    pub preferences: Vec<String>,
    pub app_notes: std::collections::BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub limits: Option<Value>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct InkDraw {
    /// circle, rect, arrow, line, text or clear.
    pub shape: String,
    /// Frame pixels of the latest frame: x, y, w, h, r, text, ...
    pub params: Value,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LiveState {
    pub on: bool,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub fps: Option<f64>,
    #[serde(default)]
    pub audio_rate: Option<u32>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LiveTranscript {
    /// user or agent.
    pub role: String,
    pub text: String,
    #[serde(default)]
    pub r#final: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LiveActivity {
    /// user or agent.
    pub who: String,
    pub active: bool,
    #[serde(default)]
    pub interrupted: Option<bool>,
}

/// A decoded brain event. Events this client does not act on stay `Other`.
#[derive(Debug, Clone, PartialEq)]
pub enum BrainEvent {
    SessionCreated(SessionCreated),
    Label(LabelUpdated),
    Commands(Commands),
    ConfirmRequest(ConfirmRequest),
    Say(Say),
    Error(ErrorEvent),
    AxQuery(AxQuery),
    TaskUpdated(TaskUpdated),
    /// Text sent while a task ran was steered into it or queued.
    TaskInput(TaskInput),
    /// What rustfall remembers, after `memory.get`, `memory.set` or `memory.clear`.
    MemoryState(MemoryState),
    Ink(InkDraw),
    LiveState(LiveState),
    LiveTranscript(LiveTranscript),
    LiveActivity(LiveActivity),
    Other(String),
}

impl BrainEvent {
    pub fn parse(text: &str) -> Result<BrainEvent, String> {
        let env: Envelope = serde_json::from_str(text).map_err(|e| format!("bad envelope: {e}"))?;
        fn data<T: serde::de::DeserializeOwned>(env: &Envelope) -> Result<T, String> {
            serde_json::from_value(env.data.clone()).map_err(|e| format!("bad {} data: {e}", env.kind))
        }
        Ok(match env.kind.as_str() {
            ev::SESSION_CREATED => BrainEvent::SessionCreated(data(&env)?),
            ev::LABEL_UPDATED => BrainEvent::Label(data(&env)?),
            ev::COMMANDS => BrainEvent::Commands(data(&env)?),
            ev::CONFIRM_REQUEST => BrainEvent::ConfirmRequest(data(&env)?),
            ev::SAY => BrainEvent::Say(data(&env)?),
            ev::ERROR => BrainEvent::Error(data(&env)?),
            ev::AX_QUERY => BrainEvent::AxQuery(data(&env)?),
            ev::TASK_UPDATED => BrainEvent::TaskUpdated(data(&env)?),
            ev::TASK_INPUT => BrainEvent::TaskInput(data(&env)?),
            ev::MEMORY_STATE => BrainEvent::MemoryState(data(&env)?),
            ev::INK_DRAW => BrainEvent::Ink(data(&env)?),
            ev::LIVE_STATE => BrainEvent::LiveState(data(&env)?),
            ev::LIVE_TRANSCRIPT => BrainEvent::LiveTranscript(data(&env)?),
            ev::LIVE_ACTIVITY => BrainEvent::LiveActivity(data(&env)?),
            other if BRAIN_TO_CLIENT.contains(&other) => BrainEvent::Other(other.to_string()),
            other => return Err(format!("unknown event {other}")),
        })
    }
}

/// One client envelope as JSON text.
pub fn encode(kind: &str, session: Option<&str>, ts: f64, id: u64, data: &impl Serialize) -> String {
    let env = Envelope {
        kind: kind.to_string(),
        id: Some(format!("evt_{id:016x}")),
        session: session.map(str::to_string),
        ts,
        data: serde_json::to_value(data).expect("payload serializes"),
    };
    serde_json::to_string(&env).expect("envelope serializes")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn modes_use_wire_names() {
        assert_eq!(serde_json::to_string(&Mode::DryRun).unwrap(), "\"dry-run\"");
        assert_eq!(Mode::parse("drive"), Some(Mode::Drive));
        assert_eq!(Mode::parse("guide"), Some(Mode::Guide));
        assert_eq!(Mode::default(), Mode::DryRun);
    }

    #[test]
    fn parses_commands_and_rejects_unknown_events() {
        let text = r#"{"type":"computer.commands","id":"e","session":"s","ts":1,
            "data":{"cmds":[{"cmd_id":"c1","line":"click 10 20","seq":3,"frame_seq":3,"mode":"dry-run",
            "target":{"x":10,"y":20,"display":1}}]}}"#;
        match BrainEvent::parse(text).unwrap() {
            BrainEvent::Commands(c) => {
                assert_eq!(c.cmds[0].mode, Some(Mode::DryRun));
                assert_eq!(c.cmds[0].target.unwrap().display, Some(1));
            }
            other => panic!("{other:?}"),
        }
        assert!(BrainEvent::parse(r#"{"type":"nope","data":{}}"#).is_err());
        assert_eq!(
            BrainEvent::parse(r#"{"type":"clock.report","data":{"cmd_id":"c"}}"#).unwrap(),
            BrainEvent::Other("clock.report".into())
        );
    }

    #[test]
    fn parses_task_input_and_memory_state() {
        let steered = r#"{"type":"task.input","id":"e","session":"s","ts":1,
            "data":{"task_id":3,"action":"steered","text":"use the blue one"}}"#;
        assert_eq!(
            BrainEvent::parse(steered).unwrap(),
            BrainEvent::TaskInput(TaskInput {
                task_id: Some(json!(3)),
                action: "steered".into(),
                text: "use the blue one".into(),
                position: None
            })
        );
        let queued = r#"{"type":"task.input","id":"e","session":"s","ts":1,
            "data":{"task_id":"4","action":"queued","text":"also open the calendar","position":2}}"#;
        match BrainEvent::parse(queued).unwrap() {
            BrainEvent::TaskInput(i) => assert_eq!((i.action.as_str(), i.position), ("queued", Some(2))),
            other => panic!("{other:?}"),
        }
        // A brain that leaves the optional parts out still parses.
        let bare = r#"{"type":"task.input","data":{"action":"steered","text":"x"}}"#;
        assert!(matches!(BrainEvent::parse(bare).unwrap(), BrainEvent::TaskInput(i) if i.task_id.is_none()));
        let memory = r#"{"type":"memory.state","id":"e","session":"s","ts":1,"data":{
            "preferences":["Use British English"],"app_notes":{"mail":["Sign emails with Best, Sam"]},
            "limits":{"preferences_chars":2000,"apps":10,"app_lines":5,"app_line_chars":200}}}"#;
        match BrainEvent::parse(memory).unwrap() {
            BrainEvent::MemoryState(m) => {
                assert_eq!(m.preferences, ["Use British English"]);
                assert_eq!(m.app_notes["mail"], ["Sign emails with Best, Sam"]);
                assert_eq!(m.limits.unwrap()["apps"], 10);
            }
            other => panic!("{other:?}"),
        }
        assert!(BrainEvent::parse(r#"{"type":"memory.state","data":{"preferences":"no"}}"#).is_err());
    }

    #[test]
    fn task_updated_carries_the_outcome() {
        let t = r#"{"type":"task.updated","data":{"task_id":2,"state":"stopped","title":"Tidy","outcome":"stuck"}}"#;
        match BrainEvent::parse(t).unwrap() {
            BrainEvent::TaskUpdated(t) => assert_eq!((t.state.as_str(), t.outcome.as_deref()), ("stopped", Some("stuck"))),
            other => panic!("{other:?}"),
        }
        let old = r#"{"type":"task.updated","data":{"task_id":2,"state":"done","title":"Tidy"}}"#;
        assert!(matches!(BrainEvent::parse(old).unwrap(), BrainEvent::TaskUpdated(t) if t.outcome.is_none()));
    }
}
