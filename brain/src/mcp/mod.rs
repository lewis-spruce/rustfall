//! rustfall MCP tools over stdio or loopback HTTP. The app is the only live
//! input backend: tools go to the running brain's session through its
//! control channel, or to a local dry-run session when no app is connected.
//!
//! The server is a small JSON-RPC 2.0 handler (initialize, ping, tools/list,
//! tools/call). HTTP is stateless streamable HTTP at `/mcp` on 127.0.0.1,
//! behind a bearer token (`RUSTFALL_MCP_TOKEN`).

pub mod bridge;
pub mod http;

use std::sync::{Arc, LazyLock};

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

pub use bridge::Bridge;

use crate::error::{Error, Result};
use crate::server::Session;

/// The nine tools, with the input and output schemas MCP clients see.
pub static TOOLS: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("tools.json")).expect("tools.json"));

/// Protocol versions this server speaks, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MODES: &[&str] = &["dry-run", "background", "drive", "guide"];

/// Where tool calls go: a session (`Session::call` ops).
pub trait Backend: Send + Sync {
    fn call<'a>(&'a self, op: &'a str, args: Map<String, Value>) -> BoxFuture<'a, Result<Value>>;
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

impl Backend for Arc<Session> {
    fn call<'a>(&'a self, op: &'a str, args: Map<String, Value>) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move { Session::call(self, op, &args).await })
    }
}

pub struct Server {
    pub backend: Arc<dyn Backend>,
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

fn text(t: String) -> Value {
    json!({"type": "text", "text": t})
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

/// A dict result: one JSON text block.
fn dict_result(v: Value) -> Value {
    json!({"content": [text(pretty(&v))], "isError": false})
}

/// A list result: one block per item, plus the list as structured content.
fn list_result(v: Value) -> Value {
    let items = v.as_array().cloned().unwrap_or_default();
    let content: Vec<Value> = items
        .iter()
        .map(|i| match i {
            Value::String(s) => text(s.clone()),
            other => text(pretty(other)),
        })
        .collect();
    json!({"content": content, "structuredContent": {"result": items}, "isError": false})
}

fn tool_error(name: &str, message: &str) -> Value {
    json!({"content": [text(format!("Error executing tool {name}: {message}"))], "isError": true})
}

/// Python's `json.dumps` layout (", " and ": "), for the observe text.
fn py_dumps(v: &Value) -> String {
    crate::pyfmt::J::from_value(v).dumps()
}

fn bad(m: &str) -> Error {
    Error::value(m.to_string())
}

fn want_str(args: &Map<String, Value>, k: &str) -> Result<String> {
    args.get(k)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| bad(&format!("{k}: Input should be a valid string")))
}

fn want_opt_str(args: &Map<String, Value>, k: &str) -> Result<Value> {
    match args.get(k) {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(Value::String(s)) => Ok(Value::String(s.clone())),
        Some(_) => Err(bad(&format!("{k}: Input should be a valid string"))),
    }
}

fn want_mode(v: Option<&Value>, optional: bool) -> Result<Value> {
    match v {
        None | Some(Value::Null) if optional => Ok(Value::Null),
        Some(Value::String(m)) if MODES.contains(&m.as_str()) => Ok(Value::String(m.clone())),
        _ => Err(bad("mode: Input should be 'dry-run', 'background', 'drive' or 'guide'")),
    }
}

fn want_lines(args: &Map<String, Value>) -> Result<Value> {
    match args.get("lines") {
        Some(Value::Array(a)) if a.iter().all(Value::is_string) => Ok(Value::Array(a.clone())),
        _ => Err(bad("lines: Input should be a valid list of strings")),
    }
}

fn want_questions(args: &Map<String, Value>) -> Result<Value> {
    let Some(Value::Array(qs)) = args.get("questions") else {
        return Err(bad("questions: Input should be a valid list"));
    };
    let mut out = Vec::new();
    for q in qs {
        let q = q.as_object().ok_or_else(|| bad("questions: Input should be a valid dictionary"))?;
        let kind = q.get("kind").and_then(Value::as_str).filter(|k| ["predicate", "choice", "score"].contains(k));
        let options = match q.get("options") {
            None | Some(Value::Null) => Value::Null,
            Some(Value::Array(a)) if a.iter().all(Value::is_string) => Value::Array(a.clone()),
            Some(_) => return Err(bad("options: Input should be a valid list of strings")),
        };
        let levels = match q.get("levels") {
            None | Some(Value::Null) => Value::Null,
            Some(l) if l.as_i64().is_some_and(|n| (2..=10).contains(&n)) => l.clone(),
            Some(_) => return Err(bad("levels: Input should be an integer from 2 to 10")),
        };
        out.push(json!({
            "name": want_str(q, "name")?,
            "kind": kind.ok_or_else(|| bad("kind: Input should be 'predicate', 'choice' or 'score'"))?,
            "instructions": want_str(q, "instructions")?,
            "options": options,
            "levels": levels,
        }));
    }
    Ok(Value::Array(out))
}

impl Server {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        Server { backend }
    }

    /// Run one tool. Errors become an `isError` result, as MCP expects.
    pub async fn call_tool(&self, name: &str, args: &Map<String, Value>) -> Value {
        match self.run_tool(name, args).await {
            Ok(v) => v,
            Err(e) => tool_error(name, &e.message),
        }
    }

    async fn run_tool(&self, name: &str, a: &Map<String, Value>) -> Result<Value> {
        let b = &self.backend;
        Ok(match name {
            "rustfall_observe" => {
                let mut data = obj(b.call("observe", Map::new()).await?);
                let jpeg = data.remove("jpeg").and_then(|j| j.as_str().map(str::to_string)).unwrap_or_default();
                let content = [
                    text(py_dumps(&Value::Object(data))),
                    json!({"type": "image", "data": jpeg, "mimeType": "image/jpeg"}),
                ];
                json!({"content": content, "isError": false})
            }
            "rustfall_run_task" => {
                let args = json!({
                    "text": want_str(a, "text")?, "mode": want_mode(a.get("mode"), true)?,
                    "provider": want_opt_str(a, "provider")?, "decider": want_opt_str(a, "decider")?,
                });
                dict_result(b.call("run_task", obj(args)).await?)
            }
            "rustfall_task_status" => {
                let id = a
                    .get("id")
                    .filter(|i| i.is_i64())
                    .cloned()
                    .ok_or_else(|| bad("id: Input should be a valid integer"))?;
                dict_result(b.call("task_status", obj(json!({"id": id}))).await?)
            }
            "rustfall_tasks" => list_result(b.call("tasks", Map::new()).await?),
            "rustfall_act" => list_result(b.call("act", obj(json!({"lines": want_lines(a)?}))).await?),
            "rustfall_point" => {
                let instruction = want_str(a, "instruction")?;
                let quoted = instruction.replace('\\', "\\\\").replace('"', "\\\"");
                list_result(b.call("act", obj(json!({"lines": [format!("point \"{quoted}\"")]}))).await?)
            }
            "rustfall_decide" => list_result(b.call("decide", obj(json!({"questions": want_questions(a)?}))).await?),
            "rustfall_stop" => dict_result(b.call("stop", Map::new()).await?),
            "rustfall_set_mode" => {
                dict_result(b.call("set_mode", obj(json!({"mode": want_mode(a.get("mode"), false)?}))).await?)
            }
            _ => return Err(bad(&format!("Unknown tool: {name}"))),
        })
    }

    /// One JSON-RPC message in; the response out (None for notifications).
    pub async fn handle(&self, msg: &Value) -> Option<Value> {
        let Some(m) = msg.as_object() else {
            return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
        };
        let id = m.get("id").cloned();
        let method = m.get("method").and_then(Value::as_str);
        let (Some(id), Some(method)) = (id, method) else {
            // A notification (initialized, cancelled) or a response: nothing to say.
            return None;
        };
        let params = m.get("params").and_then(Value::as_object).cloned().unwrap_or_default();
        let result = match method {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
                let version = PROTOCOL_VERSIONS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOL_VERSIONS[1]);
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "rustfall", "version": crate::VERSION},
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({"tools": *TOOLS}),
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str) else {
                    return Some(rpc_error(id, -32602, "missing tool name"));
                };
                if !TOOLS.as_array().is_some_and(|t| t.iter().any(|t| t["name"] == name)) {
                    return Some(rpc_error(id, -32602, &format!("Unknown tool: {name}")));
                }
                let args = params.get("arguments").and_then(Value::as_object).cloned().unwrap_or_default();
                self.call_tool(name, &args).await
            }
            _ => return Some(rpc_error(id, -32601, "Method not found")),
        };
        Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }
}

pub fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Serve MCP over stdio (one JSON-RPC message per line) until stdin closes.
pub async fn run_stdio(server: Arc<Server>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(v) = rx.recv().await {
            let mut line = v.to_string().into_bytes();
            line.push(b'\n');
            if out.write_all(&line).await.is_err() || out.flush().await.is_err() {
                break;
            }
        }
    });
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                let _ = tx.send(rpc_error(Value::Null, -32700, "Parse error"));
                continue;
            }
        };
        // Tool calls can take a while (an act waits for the app): answer each
        // request on its own task, so ping and stop are never stuck behind one.
        let (server, tx) = (server.clone(), tx.clone());
        tokio::spawn(async move {
            if let Some(reply) = server.handle(&msg).await {
                let _ = tx.send(reply);
            }
        });
    }
    server.backend.close().await;
    drop(tx);
    let _ = writer.await;
}
