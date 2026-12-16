//! Shared value types used across providers, deciders, capture and the brain.

use std::sync::{Arc, OnceLock};

use base64::Engine as _;
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

/// One chat message. `content` is plain text; images travel separately.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

impl Message {
    pub fn new(role: Role, content: impl Into<String>) -> Self {
        Message { role, content: content.into() }
    }
    pub fn system(content: impl Into<String>) -> Self {
        Message::new(Role::System, content)
    }
    pub fn user(content: impl Into<String>) -> Self {
        Message::new(Role::User, content)
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Message::new(Role::Assistant, content)
    }
}

/// Where a captured display sits in global screen space. The main display
/// starts at (0, 0) and Y grows downward. Quartz points on macOS, physical
/// pixels on Windows (scale 1).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayGeometry {
    pub display_id: u32,
    pub x: f64,
    pub y: f64,
    pub width_pt: f64,
    pub height_pt: f64,
    /// backing pixels per point (Retina = 2)
    pub scale: f64,
    pub is_main: bool,
}

impl DisplayGeometry {
    pub fn new(display_id: u32, x: f64, y: f64, width_pt: f64, height_pt: f64, scale: f64) -> Self {
        DisplayGeometry { display_id, x, y, width_pt, height_pt, scale, is_main: true }
    }
}

/// One captured, downscaled, JPEG-encoded screen frame.
#[derive(Debug, Clone)]
pub struct Frame {
    pub jpeg: Arc<Vec<u8>>,
    /// screenshot pixel space the model sees (<= 1280 long edge)
    pub width: u32,
    pub height: u32,
    /// session clock seconds at capture
    pub t: f64,
    pub seq: u64,
    pub display: Option<DisplayGeometry>,
    /// passed the change gate
    pub changed: bool,
    /// change score vs previous kept frame (0..255)
    pub diff: f64,
    pub label: String,
    pub meta: Map<String, Value>,
    /// base64 of `jpeg`, made once and shared by clones (every decider and
    /// provider call used to encode the same bytes again)
    b64: Arc<OnceLock<String>>,
}

impl Frame {
    pub fn new(jpeg: Vec<u8>, width: u32, height: u32, t: f64) -> Self {
        Frame {
            jpeg: Arc::new(jpeg),
            width,
            height,
            t,
            seq: 0,
            display: None,
            changed: true,
            diff: 0.0,
            label: String::new(),
            meta: Map::new(),
            b64: Arc::new(OnceLock::new()),
        }
    }

    pub fn with_display(mut self, d: DisplayGeometry) -> Self {
        self.display = Some(d);
        self
    }

    pub fn mime(&self) -> &'static str {
        "image/jpeg"
    }

    /// The JPEG as base64, encoded on first use.
    pub fn b64_str(&self) -> &str {
        self.b64.get_or_init(|| base64::engine::general_purpose::STANDARD.encode(self.jpeg.as_slice()))
    }

    pub fn b64(&self) -> String {
        self.b64_str().to_string()
    }

    pub fn data_url(&self) -> String {
        format!("data:image/jpeg;base64,{}", self.b64_str())
    }

    pub fn meta_f64(&self, key: &str) -> Option<f64> {
        self.meta.get(key).and_then(Value::as_f64)
    }
}

/// Optional function/tool description. The planner drives models with the
/// line-command grammar, so most adapters ignore tools.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}
