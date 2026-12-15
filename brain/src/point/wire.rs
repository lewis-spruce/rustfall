//! dexter-server wire format (protocol 106): msgpack maps over one WebSocket.
//!
//! Client to server: config, view, warmup, session_begin, instruction, obs,
//! session_end, keepalive. Server to client: server_config, view_set,
//! view_refused, warmup_done, session_ready, obs_ack, actions, session_ended.
//! Every map carries "type". Decoding is strict: anything malformed is a
//! `WireError`, so a bad or hostile server cannot inject odd values.

use std::fmt;

use rmpv::Value;

pub const PROTOCOL_VERSION: i64 = 106;
/// x, y (0..1 of the capture), left, right, scroll
pub const STATE_WIDTH: usize = 5;
pub const ROW_WIDTH: usize = 5;
pub const STEP_STATUSES: [&str; 3] = ["none", "complete", "impossible"];
pub const MAX_ROWS: usize = 64;

/// One action row: x, y, left, right, scroll.
pub type Row = [f64; ROW_WIDTH];

/// The server sent something this client does not accept.
#[derive(Debug, Clone, PartialEq)]
pub struct WireError(pub String);

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WireError {}

fn err<T>(msg: impl Into<String>) -> Result<T, WireError> {
    Err(WireError(msg.into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
}

impl Rect {
    pub fn new(x: i64, y: i64, w: i64, h: i64) -> Self {
        Rect { x, y, w, h }
    }
    pub fn to_map(&self) -> Value {
        map(vec![("x", self.x.into()), ("y", self.y.into()), ("w", self.w.into()), ("h", self.h.into())])
    }
}

impl fmt::Display for Rect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Rect(x={}, y={}, w={}, h={})", self.x, self.y, self.w, self.h)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServerConfig {
    pub control_hz: i64,
    pub request_stride: i64,
    pub images_per_request: i64,
    pub image_stride: i64,
    pub image_on_every_capture: bool,
    pub button_threshold: f64,
    pub cursor_deadzone: f64,
    pub scroll_threshold: f64,
    pub scroll_gain: f64,
    pub combine: String,
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Actions {
    pub session_id: String,
    pub rows: Vec<Row>,
    pub first_frame_id: i64,
    pub read_frame_id: i64,
    pub inference_ms: f64,
    pub step_status: Option<String>,
}

/// One decoded server message.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerMsg {
    ServerConfig(ServerConfig),
    ViewSet(Rect),
    ViewRefused(String),
    WarmupDone,
    Keepalive,
    SessionReady(String),
    SessionEnded(String),
    ObsAck(String, i64),
    Actions(Actions),
}

impl ServerMsg {
    pub fn kind(&self) -> &'static str {
        match self {
            ServerMsg::ServerConfig(_) => "server_config",
            ServerMsg::ViewSet(_) => "view_set",
            ServerMsg::ViewRefused(_) => "view_refused",
            ServerMsg::WarmupDone => "warmup_done",
            ServerMsg::Keepalive => "keepalive",
            ServerMsg::SessionReady(_) => "session_ready",
            ServerMsg::SessionEnded(_) => "session_ended",
            ServerMsg::ObsAck(..) => "obs_ack",
            ServerMsg::Actions(_) => "actions",
        }
    }
}

/// `^[A-Za-z0-9_-]{1,64}$`
pub fn valid_session_id(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

// ------------------------------------------------------------------- encode
fn map(fields: Vec<(&str, Value)>) -> Value {
    Value::Map(fields.into_iter().map(|(k, v)| (Value::from(k), v)).collect())
}

/// A msgpack map with "type" first, then `fields` in order (like Python's packb).
pub fn pack(kind: &str, fields: Vec<(&str, Value)>) -> Vec<u8> {
    let mut all = vec![("type", Value::from(kind))];
    all.extend(fields);
    let mut out = Vec::new();
    rmpv::encode::write_value(&mut out, &map(all)).expect("writing to a Vec cannot fail");
    out
}

pub fn config(package_version: &str) -> Vec<u8> {
    pack(
        "config",
        vec![
            ("protocol_version", PROTOCOL_VERSION.into()),
            ("package_version", package_version.into()),
            ("platform", "macos".into()),
            ("features", Value::Array(vec![])),
        ],
    )
}

pub fn view(display: Rect, wanted: Rect) -> Vec<u8> {
    pack("view", vec![("display", display.to_map()), ("wanted", wanted.to_map())])
}

pub fn warmup(jpeg: &[u8]) -> Vec<u8> {
    pack("warmup", vec![("frame", Value::Binary(jpeg.to_vec()))])
}

/// session_begin or session_end.
pub fn session(kind: &str, session_id: &str) -> Result<Vec<u8>, WireError> {
    if !matches!(kind, "session_begin" | "session_end") || !valid_session_id(session_id) {
        return err("bad session message");
    }
    Ok(pack(kind, vec![("session_id", session_id.into())]))
}

pub fn instruction(session_id: &str, text: &str, frame_id: i64) -> Result<Vec<u8>, WireError> {
    if text.trim().is_empty() {
        return err("blank instruction");
    }
    Ok(pack("instruction", vec![("session_id", session_id.into()), ("text", text.into()), ("frame_id", frame_id.into())]))
}

pub fn obs(session_id: &str, jpeg: &[u8], state: &[f64; STATE_WIDTH], frame_id: i64, t: f64, request: bool) -> Vec<u8> {
    pack(
        "obs",
        vec![
            ("session_id", session_id.into()),
            ("frame", Value::Binary(jpeg.to_vec())),
            ("state", Value::Array(state.iter().map(|v| Value::F64(*v)).collect())),
            ("frame_id", frame_id.into()),
            ("t", Value::F64(t)),
            ("request", Value::Boolean(request)),
        ],
    )
}

pub fn keepalive() -> Vec<u8> {
    pack("keepalive", vec![])
}

// ------------------------------------------------------------------- decode
/// A decoded map: string keys only (the last duplicate wins, as in Python).
struct Map<'a>(Vec<(&'a str, &'a Value)>);

impl<'a> Map<'a> {
    fn from(v: &'a Value) -> Option<Self> {
        let Value::Map(entries) = v else { return None };
        let mut out = Vec::with_capacity(entries.len());
        for (k, v) in entries {
            out.push((k.as_str()?, v));
        }
        Some(Map(out))
    }
    fn get(&self, name: &str) -> Option<&'a Value> {
        self.0.iter().rev().find(|(k, _)| *k == name).map(|(_, v)| *v)
    }
    fn field(&self, name: &str) -> Result<&'a Value, WireError> {
        self.get(name).ok_or_else(|| WireError(format!("missing field '{name}'")))
    }
    fn str(&self, name: &str) -> Result<&'a str, WireError> {
        self.field(name)?.as_str().ok_or_else(|| wrong(name))
    }
    fn bool(&self, name: &str) -> Result<bool, WireError> {
        self.field(name)?.as_bool().ok_or_else(|| wrong(name))
    }
    fn map(&self, name: &str) -> Result<Map<'a>, WireError> {
        Map::from(self.field(name)?).ok_or_else(|| wrong(name))
    }
    fn int(&self, name: &str, low: i64, high: i64) -> Result<i64, WireError> {
        let v = self.field(name)?;
        let Value::Integer(i) = v else {
            return Err(wrong(name));
        };
        match i.as_i64() {
            Some(n) if (low..=high).contains(&n) => Ok(n),
            _ => err(format!("field '{name}' out of range")),
        }
    }
    fn int53(&self, name: &str) -> Result<i64, WireError> {
        self.int(name, -(1 << 53), 1 << 53)
    }
    fn num(&self, name: &str) -> Result<f64, WireError> {
        num(self.field(name)?, name)
    }
    fn session_id(&self) -> Result<String, WireError> {
        let sid = self.str("session_id")?;
        if !valid_session_id(sid) {
            return err("bad session id");
        }
        Ok(sid.to_string())
    }
}

fn wrong(name: &str) -> WireError {
    WireError(format!("field '{name}' has the wrong type"))
}

fn num(v: &Value, name: &str) -> Result<f64, WireError> {
    let f = match v {
        Value::Integer(i) => i.as_f64().ok_or_else(|| wrong(name))?,
        Value::F32(f) => *f as f64,
        Value::F64(f) => *f,
        _ => return Err(wrong(name)),
    };
    if !f.is_finite() {
        return err(format!("field '{name}' must be a finite number"));
    }
    Ok(f)
}

fn rect(raw: &Map) -> Result<Rect, WireError> {
    let lim = 1 << 20;
    let r = Rect::new(raw.int("x", -lim, lim)?, raw.int("y", -lim, lim)?, raw.int("w", -lim, lim)?, raw.int("h", -lim, lim)?);
    if r.w < 1 || r.h < 1 {
        return err("rect needs a positive size");
    }
    Ok(r)
}

fn value_repr(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Nil) => "None".into(),
        Some(Value::String(s)) => crate::pyfmt::py_repr(s.as_str().unwrap_or("")),
        Some(Value::Boolean(b)) => if *b { "True" } else { "False" }.into(),
        Some(other) => other.to_string(),
    }
}

/// One server message. Errors are `WireError`s.
pub fn decode(data: &[u8]) -> Result<ServerMsg, WireError> {
    let mut cur = data;
    let value = match rmpv::decode::read_value(&mut cur) {
        Ok(v) if cur.is_empty() => v,
        _ => return err("not msgpack"),
    };
    let raw = Map::from(&value).ok_or_else(|| WireError("missing field 'type'".into()))?;
    let kind = raw.str("type")?;
    Ok(match kind {
        "server_config" => {
            let pv = raw.get("protocol_version");
            let ok = match pv {
                Some(Value::Integer(i)) => i.as_i64() == Some(PROTOCOL_VERSION),
                Some(Value::F64(f)) => *f == PROTOCOL_VERSION as f64,
                Some(Value::F32(f)) => *f as f64 == PROTOCOL_VERSION as f64,
                _ => false,
            };
            if !ok {
                return err(format!("server speaks protocol {}, this client {PROTOCOL_VERSION}", value_repr(pv)));
            }
            let (sched, play, combine) = (raw.map("image_schedule")?, raw.map("play")?, raw.map("combine")?);
            ServerMsg::ServerConfig(ServerConfig {
                control_hz: raw.int("control_hz", 1, 240)?,
                request_stride: sched.int("request_stride", 1, 1000)?,
                images_per_request: sched.int("images_per_request", 1, 1000)?,
                image_stride: sched.int("image_stride", 1, 1000)?,
                image_on_every_capture: sched.bool("image_on_every_capture")?,
                button_threshold: play.num("button_threshold")?,
                cursor_deadzone: play.num("cursor_deadzone")?,
                scroll_threshold: play.num("scroll_threshold")?,
                scroll_gain: play.num("scroll_gain")?,
                combine: combine.str("name")?.to_string(),
                model: raw.get("model").and_then(Value::as_str).map(str::to_string),
            })
        }
        "view_set" => ServerMsg::ViewSet(rect(&raw.map("capture")?)?),
        "view_refused" => ServerMsg::ViewRefused(raw.str("reason")?.chars().take(300).collect()),
        "warmup_done" => ServerMsg::WarmupDone,
        "keepalive" => ServerMsg::Keepalive,
        "session_ready" => ServerMsg::SessionReady(raw.session_id()?),
        "session_ended" => ServerMsg::SessionEnded(raw.session_id()?),
        "obs_ack" => ServerMsg::ObsAck(raw.session_id()?, raw.int53("frame_id")?),
        "actions" => {
            let Value::Array(rows) = raw.field("rows")? else {
                return Err(wrong("rows"));
            };
            if !(1..=MAX_ROWS).contains(&rows.len()) {
                return err("actions need 1 to 64 rows");
            }
            let mut parsed = Vec::with_capacity(rows.len());
            for row in rows {
                let Value::Array(vals) = row else {
                    return err("an action row needs 5 values");
                };
                if vals.len() != ROW_WIDTH {
                    return err("an action row needs 5 values");
                }
                let mut r = [0.0; ROW_WIDTH];
                for (slot, v) in r.iter_mut().zip(vals) {
                    *slot = num(v, "v")?;
                }
                parsed.push(r);
            }
            let status = match raw.get("step_status") {
                None | Some(Value::Nil) => None,
                Some(Value::String(s)) if s.as_str().is_some_and(|s| STEP_STATUSES.contains(&s)) => {
                    s.as_str().map(str::to_string)
                }
                other => return err(format!("unknown step_status {}", value_repr(other))),
            };
            let out = Actions {
                session_id: raw.session_id()?,
                rows: parsed,
                first_frame_id: raw.int53("first_frame_id")?,
                read_frame_id: raw.int53("read_frame_id")?,
                inference_ms: raw.num("inference_ms")?,
                step_status: status,
            };
            if out.first_frame_id <= out.read_frame_id {
                return err("first_frame_id must be after read_frame_id");
            }
            ServerMsg::Actions(out)
        }
        other => {
            return err(format!("unexpected message {}", crate::pyfmt::py_repr(other)));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// Bytes as Python's `msgpack.packb(..., use_bin_type=True)` writes them.
    #[test]
    fn encoding_matches_python_msgpack() {
        assert_eq!(
            hex(&config("freefall-0.1.0")),
            "85a474797065a6636f6e666967b070726f746f636f6c5f76657273696f6e6aaf7061636b6167655f76657273696f6eae6672656566616c6c2d302e312e30a8706c6174666f726da56d61636f73a8666561747572657390"
        );
        assert_eq!(
            hex(&obs("ff_ab", &[1, 2], &[0.5, 0.25, 0.0, 1.0, -3.0], 300, 10.0, true)),
            "87a474797065a36f6273aa73657373696f6e5f6964a566665f6162a56672616d65c4020102a5737461746595cb3fe0000000000000cb3fd0000000000000cb0000000000000000cb3ff0000000000000cbc008000000000000a86672616d655f6964cd012ca174cb4024000000000000a772657175657374c3"
        );
        assert_eq!(
            hex(&view(Rect::new(0, 0, 400, 300), Rect::new(-5, 80, 70000, 140))),
            "83a474797065a476696577a7646973706c617984a17800a17900a177cd0190a168cd012ca677616e74656484a178fba17950a177ce00011170a168cc8c"
        );
        assert_eq!(
            hex(&instruction("s1", "Click", 0).unwrap()),
            "84a474797065ab696e737472756374696f6eaa73657373696f6e5f6964a27331a474657874a5436c69636ba86672616d655f696400"
        );
    }

    #[test]
    fn encode_guards() {
        assert!(session("session_begin", "../x").is_err());
        assert!(session("obs", "s1").is_err());
        assert!(instruction("s1", "  ", 0).is_err());
    }
}
