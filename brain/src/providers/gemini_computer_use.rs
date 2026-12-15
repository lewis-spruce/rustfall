//! Google Gemini Computer Use provider (`streamGenerateContent` SSE).
//!
//! Calls a Gemini computer-use model with the native `computerUse` tool,
//! maps its 0-999 grid coordinates into screenshot pixels and streams
//! Freefall command lines as each action arrives. Unknown or unsupported
//! actions (and blocked or unconfirmed safety decisions) become `say` lines;
//! nothing is silently dropped.

use std::sync::Arc;

use futures_util::StreamExt;
use serde_json::{Map, Value, json};

use super::base::{Provider, StreamRequest, StreamTiming, TextStream, TimingCell, timing_cell};
use super::http::{Transport, default_transport, sse_json, value_str};
use crate::act::keys::normalize_key;
use crate::commands::{MAX_TYPE_CHARS, MAX_WAIT_MS};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::pyfmt::{py_repr, py_round_int};
use crate::types::{Frame, Message, Role, ToolSpec};

pub const DEFAULT_MODEL: &str = "gemini-4-neon";
pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const DEFAULT_ENVIRONMENT: &str = "ENVIRONMENT_DESKTOP";
pub const GRID_SIZE: i64 = 1000;
pub const DEFAULT_SCROLL_MAGNITUDE: i64 = 300;

/// X11 / Playwright / W3C key names Gemini emits -> canonical key names.
const KEY_ALIASES: &[(&str, &str)] = &[
    ("control_l", "control"),
    ("control_r", "rightcontrol"),
    ("ctrl_l", "control"),
    ("ctrl_r", "rightcontrol"),
    ("shift_l", "shift"),
    ("shift_r", "rightshift"),
    ("alt_l", "option"),
    ("alt_r", "rightoption"),
    ("option_l", "option"),
    ("option_r", "rightoption"),
    ("super_l", "cmd"),
    ("super_r", "rightcmd"),
    ("meta_l", "cmd"),
    ("meta_r", "rightcmd"),
    ("command_l", "cmd"),
    ("command_r", "rightcmd"),
    ("caps_lock", "capslock"),
    ("arrow_left", "left"),
    ("arrow_right", "right"),
    ("arrow_up", "up"),
    ("arrow_down", "down"),
    ("kp_enter", "return"),
    ("linefeed", "return"),
    ("prior", "pageup"),
    ("next", "pagedown"),
    ("bracketleft", "["),
    ("bracketright", "]"),
    ("apostrophe", "'"),
    ("grave", "`"),
    ("audio_raise_volume", "volumeup"),
    ("audio_lower_volume", "volumedown"),
    ("audio_mute", "mute"),
];

/// Double-quoted single-line argument for the command grammar.
pub fn quote_arg(text: &str) -> String {
    let s = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\\n")
        .replace('\t', "\\t");
    format!("\"{s}\"")
}

pub fn format_say(text: &str) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    format!(
        "say {}",
        quote_arg(if cleaned.is_empty() {
            "action noted"
        } else {
            &cleaned
        })
    )
}

/// Python `repr()` of a JSON value, for messages.
fn repr(v: Option<&Value>) -> String {
    match v {
        None => "None".into(),
        Some(Value::String(s)) => py_repr(s),
        Some(other) => value_str(other),
    }
}

/// A JSON number (never a bool or string) as f64.
fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// Map a normalized 0-999 coordinate to `[0, size - 1]` screenshot pixels.
pub fn denormalize_coord(value: f64, size: i64) -> std::result::Result<i64, String> {
    if size <= 0 {
        return Err(format!("screenshot dimension must be positive, got {size}"));
    }
    if !value.is_finite() {
        return Err(format!("invalid coordinate: {value}"));
    }
    let clamped = value.clamp(0.0, (GRID_SIZE - 1) as f64);
    let px = ((clamped / GRID_SIZE as f64) * size as f64) as i64;
    Ok(px.clamp(0, size - 1))
}

/// `denormalize_coord` for a JSON value: bools, strings and nulls are invalid.
pub fn denormalize_value(value: &Value, size: i64) -> std::result::Result<i64, String> {
    match number(value) {
        Some(f) => denormalize_coord(f, size),
        None => Err(format!("invalid coordinate: {}", repr(Some(value)))),
    }
}

pub fn denormalize_point(
    x: f64,
    y: f64,
    width: i64,
    height: i64,
) -> std::result::Result<(i64, i64), String> {
    Ok((denormalize_coord(x, width)?, denormalize_coord(y, height)?))
}

/// Map a 0-999 scroll magnitude into positive screenshot pixels.
pub fn denormalize_magnitude(
    magnitude: &Value,
    axis_size: i64,
) -> std::result::Result<i64, String> {
    if axis_size <= 0 {
        return Err(format!("axis dimension must be positive, got {axis_size}"));
    }
    let m = number(magnitude)
        .filter(|f| f.is_finite())
        .ok_or_else(|| format!("invalid scroll magnitude: {}", repr(Some(magnitude))))?;
    let clamped = m.abs().clamp(0.0, GRID_SIZE as f64);
    Ok(py_round_int((clamped / GRID_SIZE as f64) * axis_size as f64).max(1))
}

/// Normalize a Gemini key name to a canonical key, or None.
pub fn normalize_gemini_key(raw: &str) -> Option<String> {
    if raw == " " {
        return Some("space".into());
    }
    let token = raw.trim().to_lowercase();
    if token.is_empty() {
        return None;
    }
    if token == "delete" {
        // X11 / Playwright `Delete` is forward delete; macOS Backspace is `BackSpace`.
        return Some("forwarddelete".into());
    }
    let token = KEY_ALIASES
        .iter()
        .find(|(a, _)| *a == token)
        .map(|(_, v)| v.to_string())
        .unwrap_or(token);
    let key = normalize_key(&token)?;
    Some(if cfg!(windows) && key == "delete" {
        "backspace".into()
    } else {
        key
    })
}

fn extract_xy(args: &Map<String, Value>, w: i64, h: i64, xk: &str, yk: &str) -> Option<(i64, i64)> {
    let (x, y) = (args.get(xk)?, args.get(yk)?);
    Some((denormalize_value(x, w).ok()?, denormalize_value(y, h).ok()?))
}

fn unsupported_say(name: &str, args: &Map<String, Value>, detail: &str) -> String {
    let mut bits = vec![format!("Unsupported Gemini action {name}")];
    if !detail.is_empty() {
        bits.push(detail.to_string());
    }
    if let Some(intent) = args
        .get("intent")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        bits.push(format!("intent: {intent}"));
    }
    format_say(&bits.join("; "))
}

fn key_arg(data: &Map<String, Value>) -> Option<String> {
    data.get("key")
        .and_then(Value::as_str)
        .and_then(normalize_gemini_key)
}

/// Convert one Gemini Computer Use function call into Freefall command lines.
/// Every returned line parses with `commands::parse_line`.
pub fn action_to_lines(
    name: &str,
    args: Option<&Value>,
    width: i64,
    height: i64,
    require_confirmation_blocks: bool,
) -> Vec<String> {
    let action = name.trim().to_lowercase();
    let empty = Map::new();
    let data = args.and_then(Value::as_object).unwrap_or(&empty);
    let xy = |xk: &str, yk: &str| extract_xy(data, width, height, xk, yk);
    let bad_xy = || vec![unsupported_say(&action, data, "missing or invalid x/y")];

    if let Some(Value::Object(safety)) = data.get("safety_decision") {
        let decision = safety
            .get("decision")
            .map(value_str)
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let explanation = match safety.get("explanation") {
            None | Some(Value::Null) => String::new(),
            Some(v) => value_str(v).trim().to_string(),
        };
        let with = |head: String| {
            if explanation.is_empty() {
                head
            } else {
                format!("{head}: {explanation}")
            }
        };
        if decision == "blocked" {
            return vec![format_say(&with(format!("Blocked action {action}")))];
        }
        if decision == "require_confirmation" && require_confirmation_blocks {
            return vec![format_say(&with(format!(
                "Confirmation required for {action}"
            )))];
        }
    }

    let point_cmd = |fmt: &dyn Fn(i64, i64) -> String| match xy("x", "y") {
        Some((x, y)) => vec![fmt(x, y)],
        None => bad_xy(),
    };
    match action.as_str() {
        "click" | "click_at" => return point_cmd(&|x, y| format!("click {x} {y}")),
        "double_click" => return point_cmd(&|x, y| format!("double {x} {y}")),
        "triple_click" => return point_cmd(&|x, y| format!("click {x} {y} left x3")),
        "right_click" => return point_cmd(&|x, y| format!("click {x} {y} right")),
        "middle_click" => return point_cmd(&|x, y| format!("click {x} {y} middle")),
        "move" | "hover_at" => return point_cmd(&|x, y| format!("move {x} {y}")),
        "drag_and_drop" => {
            let start = xy("start_x", "start_y").or_else(|| xy("x", "y"));
            let end = xy("end_x", "end_y").or_else(|| xy("destination_x", "destination_y"));
            return match (start, end) {
                (Some(s), Some(e)) => vec![format!("drag {} {} {} {}", s.0, s.1, e.0, e.1)],
                _ => vec![unsupported_say(
                    &action,
                    data,
                    "missing or invalid drag coordinates",
                )],
            };
        }
        "scroll" | "scroll_at" | "scroll_document" => {
            let centre = (width * 500 / GRID_SIZE, height * 500 / GRID_SIZE);
            let centre = denormalize_point(500.0, 500.0, width, height).unwrap_or(centre);
            let pt = if action == "scroll_document"
                && !data.contains_key("x")
                && !data.contains_key("y")
            {
                centre
            } else {
                xy("x", "y").unwrap_or(centre)
            };
            let direction = data
                .get("direction")
                .map(value_str)
                .unwrap_or_else(|| "down".into())
                .trim()
                .to_lowercase();
            let default_mag = json!(DEFAULT_SCROLL_MAGNITUDE);
            let raw_mag = data
                .get("magnitude_in_pixels")
                .or_else(|| data.get("magnitude"))
                .unwrap_or(&default_mag);
            let d = match direction.as_str() {
                "down" => denormalize_magnitude(raw_mag, height).map(|m| (0, m)),
                "up" => denormalize_magnitude(raw_mag, height).map(|m| (0, -m)),
                "right" => denormalize_magnitude(raw_mag, width).map(|m| (m, 0)),
                "left" => denormalize_magnitude(raw_mag, width).map(|m| (-m, 0)),
                _ => {
                    return vec![unsupported_say(
                        &action,
                        data,
                        &format!("unknown scroll direction {}", py_repr(&direction)),
                    )];
                }
            };
            return match d {
                Ok((dx, dy)) => vec![format!("scroll {} {} {dx} {dy}", pt.0, pt.1)],
                Err(e) => vec![unsupported_say(&action, data, &e)],
            };
        }
        "type" | "type_text_at" => {
            let mut lines = Vec::new();
            if data.contains_key("x") && data.contains_key("y") {
                match xy("x", "y") {
                    Some((x, y)) => lines.push(format!("click {x} {y}")),
                    None => return vec![unsupported_say(&action, data, "invalid x/y for type")],
                }
            }
            if truthy(data.get("clear_before_typing")) {
                lines.push(
                    if cfg!(windows) {
                        "press ctrl+a"
                    } else {
                        "press cmd+a"
                    }
                    .into(),
                );
                lines.push("press delete".into());
            }
            if let Some(text) = data
                .get("text")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                let chars: Vec<char> = text.chars().collect();
                for chunk in chars.chunks(MAX_TYPE_CHARS) {
                    lines.push(format!(
                        "type {}",
                        quote_arg(&chunk.iter().collect::<String>())
                    ));
                }
            }
            if truthy(data.get("press_enter")) {
                lines.push("press return".into());
            }
            if lines.is_empty() {
                return vec![unsupported_say(&action, data, "empty type text")];
            }
            return lines;
        }
        "press_key" | "key_down" | "key_up" => {
            let Some(norm) = key_arg(data) else {
                return vec![unsupported_say(
                    &action,
                    data,
                    &format!("unknown key {}", repr(data.get("key"))),
                )];
            };
            let verb = match action.as_str() {
                "press_key" => "press",
                "key_down" => "hold",
                _ => "release",
            };
            return vec![format!("{verb} {norm}")];
        }
        "hotkey" | "key_combination" => {
            let raw = data.get("keys");
            let parts: Vec<String> = match raw {
                Some(Value::String(s)) => s
                    .split('+')
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect(),
                Some(Value::Array(a)) => a.iter().map(value_str).collect(),
                _ => vec![],
            };
            if parts.is_empty() {
                return vec![unsupported_say(&action, data, "missing keys")];
            }
            let mut normalized = Vec::new();
            for p in &parts {
                match normalize_gemini_key(p) {
                    Some(n) => normalized.push(n),
                    None => {
                        let detail = format!("unknown key {} in {}", py_repr(p), repr(raw));
                        return vec![unsupported_say(&action, data, &detail)];
                    }
                }
            }
            return vec![format!("press {}", normalized.join("+"))];
        }
        "wait" | "wait_5_seconds" => {
            let one = json!(1);
            let five = json!(5);
            let raw = if action == "wait_5_seconds" {
                &five
            } else {
                data.get("seconds").unwrap_or(&one)
            };
            let Some(sec) = number(raw).filter(|f| f.is_finite()) else {
                return vec![unsupported_say(
                    &action,
                    data,
                    &format!("invalid seconds {}", repr(Some(raw))),
                )];
            };
            let ms = py_round_int(sec * 1000.0).clamp(0, MAX_WAIT_MS);
            return vec![format!("wait {ms}")];
        }
        "mouse_down" | "mouse_up" => {
            // `hold mouse` / `release mouse`, moving first when Gemini gives a point
            // (a move while the button is held becomes a drag in the executor).
            let mut button = data
                .get("button")
                .map(value_str)
                .unwrap_or_else(|| "left".into())
                .trim()
                .to_lowercase();
            if !["left", "right", "middle"].contains(&button.as_str()) {
                button = "left".into();
            }
            let mut lines = Vec::new();
            if data.contains_key("x") || data.contains_key("y") {
                match xy("x", "y") {
                    Some((x, y)) => lines.push(format!("move {x} {y}")),
                    None => return vec![unsupported_say(&action, data, "invalid x/y")],
                }
            }
            lines.push(if action == "mouse_down" {
                format!("hold mouse {button}")
            } else {
                "release mouse".into()
            });
            return lines;
        }
        _ => {}
    }

    let mut detail = Vec::new();
    match action.as_str() {
        "long_press" => {
            if let Some((x, y)) = xy("x", "y") {
                detail.push(format!("at ({x}, {y})"));
            }
        }
        "navigate" => {
            if let Some(u) = data.get("url").and_then(Value::as_str) {
                detail.push(format!("url={u}"));
            }
        }
        "open_app" => {
            if let Some(a) = data.get("app_name").and_then(Value::as_str) {
                detail.push(format!("app={a}"));
            }
        }
        _ => {}
    }
    let name = if action.is_empty() {
        "unknown"
    } else {
        action.as_str()
    };
    vec![unsupported_say(name, data, &detail.join(", "))]
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// Options for the `computerUse` tool and generation config.
#[derive(Debug, Clone)]
pub struct PayloadOpts {
    pub environment: String,
    pub excluded_predefined_functions: Vec<String>,
    pub enable_prompt_injection_detection: Option<bool>,
    pub thinking_level: Option<String>,
}

impl Default for PayloadOpts {
    fn default() -> Self {
        PayloadOpts {
            environment: DEFAULT_ENVIRONMENT.into(),
            excluded_predefined_functions: vec![],
            enable_prompt_injection_detection: None,
            thinking_level: None,
        }
    }
}

/// A `streamGenerateContent` request body with the `computerUse` tool.
pub fn build_payload(
    messages: &[Message],
    images: &[Frame],
    tools: &[ToolSpec],
    max_tokens: u32,
    opts: &PayloadOpts,
) -> Value {
    let system: Vec<&str> = messages
        .iter()
        .filter(|m| m.role == Role::System && !m.content.is_empty())
        .map(|m| m.content.as_str())
        .collect();
    let mut contents: Vec<Value> = messages
        .iter()
        .filter(|m| m.role != Role::System)
        .map(|m| json!({"role": if m.role == Role::Assistant { "model" } else { "user" }, "parts": [{"text": m.content}]}))
        .collect();
    if !images.is_empty() {
        if contents.last().is_none_or(|c| c["role"] != "user") {
            contents.push(json!({"role": "user", "parts": []}));
        }
        let mut parts: Vec<Value> = images
            .iter()
            .map(|f| json!({"inlineData": {"mimeType": f.mime(), "data": f.b64()}}))
            .collect();
        let last = contents.last_mut().unwrap();
        parts.extend(last["parts"].as_array().cloned().unwrap_or_default());
        last["parts"] = Value::Array(parts);
    }
    if contents.is_empty() {
        contents.push(json!({"role": "user", "parts": [{"text": "Inspect the screen and choose the next action."}]}));
    }
    let mut cu = json!({"environment": opts.environment});
    if !opts.excluded_predefined_functions.is_empty() {
        cu["excludedPredefinedFunctions"] = json!(opts.excluded_predefined_functions);
    }
    if let Some(b) = opts.enable_prompt_injection_detection {
        cu["enablePromptInjectionDetection"] = json!(b);
    }
    let mut request_tools = vec![json!({"computerUse": cu})];
    if !tools.is_empty() {
        let decls: Vec<Value> = tools
            .iter()
            .map(|t| {
                let mut d = json!({"name": t.name, "description": t.description});
                if truthy(Some(&t.parameters)) {
                    d["parameters"] = t.parameters.clone();
                }
                d
            })
            .collect();
        request_tools.push(json!({"functionDeclarations": decls}));
    }
    let mut gen_cfg = json!({"maxOutputTokens": max_tokens});
    if let Some(level) = opts.thinking_level.as_deref().filter(|s| !s.is_empty()) {
        gen_cfg["thinkingConfig"] = json!({"thinkingLevel": level});
    }
    let mut payload =
        json!({"contents": contents, "tools": request_tools, "generationConfig": gen_cfg});
    if !system.is_empty() {
        payload["systemInstruction"] = json!({"parts": [{"text": system.join("\n\n")}]});
    }
    payload
}

pub struct GeminiComputerUseProvider {
    pub model: String,
    key: Option<String>,
    pub base_url: String,
    pub default_width: u32,
    pub default_height: u32,
    pub opts: PayloadOpts,
    pub require_confirmation_blocks: bool,
    pub timing: TimingCell,
    pub transport: Option<Arc<dyn Transport>>,
}

impl GeminiComputerUseProvider {
    pub fn new(model: &str, key: Option<String>, base_url: &str) -> Self {
        let model = if model.is_empty() {
            DEFAULT_MODEL
        } else {
            model
        };
        let base = if base_url.is_empty() {
            DEFAULT_BASE_URL
        } else {
            base_url
        };
        GeminiComputerUseProvider {
            model: model.strip_prefix("models/").unwrap_or(model).to_string(),
            key,
            base_url: base.trim_end_matches('/').to_string(),
            default_width: 1280,
            default_height: 800,
            opts: PayloadOpts::default(),
            require_confirmation_blocks: true,
            timing: timing_cell(),
            transport: None,
        }
    }
    pub fn with_transport(mut self, t: Arc<dyn Transport>) -> Self {
        self.transport = Some(t);
        self
    }
}

impl Provider for GeminiComputerUseProvider {
    fn name(&self) -> String {
        format!("gemini-computer-use:{}", self.model)
    }
    fn timing(&self) -> Option<StreamTiming> {
        Some(*self.timing.lock().unwrap())
    }
    fn stream(&self, req: StreamRequest) -> TextStream {
        let setup = (|| -> Result<_> {
            let key = self
                .key
                .clone()
                .ok_or_else(|| Error::provider("no Gemini API key (set GEMINI_API_KEY)"))?;
            let transport = match &self.transport {
                Some(t) => t.clone(),
                None => default_transport()?,
            };
            Ok((key, transport))
        })();
        let (width, height) = match req.images.last() {
            Some(f) => (f.width as i64, f.height as i64),
            None => (self.default_width as i64, self.default_height as i64),
        };
        let url = format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            self.base_url, self.model
        );
        let payload = build_payload(
            &req.messages,
            &req.images,
            &req.tools,
            req.max_tokens,
            &self.opts,
        );
        let timing = self.timing.clone();
        let confirm = self.require_confirmation_blocks;
        Box::pin(async_stream::try_stream! {
            let (key, transport) = setup?;
            *timing.lock().unwrap() = StreamTiming::new();
            let headers = vec![("x-goog-api-key".to_string(), key), ("content-type".to_string(), "application/json".to_string())];
            let mut buffer = String::new();
            let flush = |buf: &mut String| -> Option<String> {
                let combined = buf.trim().to_string();
                buf.clear();
                (!combined.is_empty()).then(|| format_say(&combined) + "\n")
            };
            let mut events = sse_json(transport, url, headers, payload, Some(timing.clone()));
            while let Some(ev) = events.next().await {
                let ev = ev?;
                if let Some(err) = ev.get("error") {
                    let status = [err.get("status"), err.get("code")]
                        .into_iter()
                        .flatten()
                        .find(|v| truthy(Some(v)))
                        .map(value_str)
                        .unwrap_or_else(|| "unknown".into());
                    Err(Error::provider(format!("Gemini Computer Use error: {status}")))?;
                }
                if let Some(Value::Object(usage)) = ev.get("usageMetadata") {
                    let mut t = timing.lock().unwrap();
                    if let Some(n) = usage.get("promptTokenCount").and_then(Value::as_i64) {
                        t.input_tokens = Some(n);
                    }
                    if let Some(n) = usage.get("candidatesTokenCount").and_then(Value::as_i64) {
                        t.output_tokens = Some(n);
                    }
                }
                let cands = ev.get("candidates").and_then(Value::as_array).cloned().unwrap_or_default();
                for cand in &cands {
                    let parts = cand.get("content").and_then(|c| c.get("parts")).and_then(Value::as_array).cloned().unwrap_or_default();
                    for part in &parts {
                        if truthy(part.get("thought")) {
                            continue;
                        }
                        let fc = part.get("functionCall").filter(|v| truthy(Some(v))).or_else(|| part.get("function_call"));
                        if let Some(Value::Object(fc)) = fc {
                            if let Some(p) = flush(&mut buffer) {
                                timing.lock().unwrap().mark_token();
                                yield p;
                            }
                            let name = fc.get("name").map(value_str).unwrap_or_default();
                            for line in action_to_lines(&name, fc.get("args"), width, height, confirm) {
                                timing.lock().unwrap().mark_token();
                                yield line + "\n";
                            }
                            continue;
                        }
                        if let Some(text) = part.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                            buffer.push_str(text);
                            if text.contains('\n') {
                                if let Some(p) = flush(&mut buffer) {
                                    timing.lock().unwrap().mark_token();
                                    yield p;
                                }
                            }
                        }
                    }
                }
            }
            if let Some(p) = flush(&mut buffer) {
                timing.lock().unwrap().mark_token();
                yield p;
            }
            timing.lock().unwrap().mark_done();
        })
    }
}

pub fn create(model: &str, config: &Config) -> Result<GeminiComputerUseProvider> {
    Ok(GeminiComputerUseProvider::new(
        model,
        config.api_key("gemini"),
        &config.base_url("gemini")?,
    ))
}
