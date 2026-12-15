//! MCP tool calls go to the running brain's app session over its control
//! channel; with no brain or no app connected, to a local session that
//! captures the screen itself and acts only in dry-run.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
#[cfg(not(unix))]
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use super::Backend;
use crate::config::{Overrides, load_config};
use crate::error::{Error, Result};
use crate::server::{Session, socket_path};

pub type LocalFactory = Box<dyn Fn() -> Result<Arc<Session>> + Send + Sync>;

pub struct Bridge {
    pub home: PathBuf,
    pub port: u16,
    /// Builds the local session (default: the user's config, no client).
    pub local_factory: LocalFactory,
    local: Mutex<Option<Arc<Session>>>,
}

fn os_err(e: std::io::Error) -> Error {
    Error::new("OSError", e.to_string())
}

impl Bridge {
    pub fn new(home: PathBuf, port: u16) -> Self {
        let factory: LocalFactory = Box::new(|| {
            let cfg = load_config(None, &Overrides::default()).map_err(|e| Error::value(e.to_string()))?;
            Ok(Session::new(cfg, None))
        });
        Self::with_local(home, port, factory)
    }

    pub fn with_local(home: PathBuf, port: u16, local_factory: LocalFactory) -> Self {
        Bridge { home, port, local_factory, local: Mutex::new(None) }
    }

    /// The local session, if one was started.
    pub fn local(&self) -> Option<Arc<Session>> {
        self.local.lock().unwrap().clone()
    }

    async fn close_local(&self) {
        let local = self.local.lock().unwrap().take();
        if let Some(s) = local {
            s.close().await;
        }
    }

    async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(stream: S, request: &Value) -> Result<Value> {
        let (read, mut write) = tokio::io::split(stream);
        let mut line = request.to_string().into_bytes();
        line.push(b'\n');
        write.write_all(&line).await.map_err(os_err)?;
        write.flush().await.map_err(os_err)?;
        let mut reply = Vec::new();
        BufReader::new(read).read_until(b'\n', &mut reply).await.map_err(os_err)?;
        serde_json::from_slice(&reply).map_err(|e| Error::value(e.to_string()))
    }

    /// Ask the running brain. None: no brain answers on this port.
    #[cfg(unix)]
    async fn remote(&self, request: Value) -> Result<Option<Value>> {
        let path = socket_path(&self.home, self.port)?;
        let stream = match tokio::net::UnixStream::connect(&path).await {
            Ok(s) => s,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => {
                return Ok(None);
            }
            Err(e) => return Err(os_err(e)),
        };
        Self::exchange(stream, &request).await.map(Some)
    }

    #[cfg(not(unix))]
    async fn remote(&self, mut request: Value) -> Result<Option<Value>> {
        let path = socket_path(&self.home, self.port)?;
        // Missing, stale or malformed endpoint file: no brain is running.
        let Ok(raw) = std::fs::read_to_string(&path) else { return Ok(None) };
        let Ok(endpoint) = serde_json::from_str::<Value>(&raw) else { return Ok(None) };
        let (Some(port), Some(token)) = (endpoint["port"].as_u64(), endpoint["token"].as_str()) else {
            return Ok(None);
        };
        let connect = tokio::net::TcpStream::connect(("127.0.0.1", port as u16));
        let Ok(Ok(stream)) = tokio::time::timeout(Duration::from_secs(5), connect).await else { return Ok(None) };
        request["token"] = Value::String(token.to_string());
        let reply = Self::exchange(stream, &request).await?;
        if reply.get("error").and_then(Value::as_str) == Some("unauthorized") {
            return Ok(Some(Value::Object(Map::new()))); // endpoint file from an older run
        }
        Ok(Some(reply))
    }

    pub async fn call(&self, op: &str, args: Map<String, Value>) -> Result<Value> {
        let mut request = args.clone();
        request.insert("op".into(), Value::String(op.to_string()));
        let remote = self.remote(Value::Object(request)).await?;
        if let Some(reply) = remote {
            if let Some(e) = reply.get("error") {
                return Err(Error::value(e.as_str().unwrap_or("control request failed").to_string()));
            }
            if let Some(v) = reply.get("value") {
                self.close_local().await;
                return Ok(v.clone());
            }
        }
        let existing = self.local.lock().unwrap().clone();
        let session = match existing {
            Some(s) => s,
            None => {
                let s = (self.local_factory)()?;
                *self.local.lock().unwrap() = Some(s.clone());
                s
            }
        };
        session.call(op, &args).await
    }
}

impl Backend for Bridge {
    fn call<'a>(&'a self, op: &'a str, args: Map<String, Value>) -> BoxFuture<'a, Result<Value>> {
        Box::pin(Bridge::call(self, op, args))
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.close_local())
    }
}
