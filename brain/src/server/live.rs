//! The session as a live agent's host: frames, protocol events, the safety
//! gate for its `act` tool and the task list for `task`.

use std::sync::{Arc, Weak};

use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::session::Session;
use crate::live::{LiveFrames, LiveHost};

/// Holds the session weakly: the session owns the agent, not the reverse.
pub struct Host(pub Weak<Session>);

impl Host {
    fn s(&self) -> Option<Arc<Session>> {
        self.0.upgrade()
    }
}

impl LiveHost for Host {
    fn now(&self) -> f64 {
        self.s().map(|s| s.clock.now()).unwrap_or(0.0)
    }
    fn frames(&self) -> Arc<dyn LiveFrames> {
        match self.s() {
            Some(s) => s.ring.clone(),
            None => Arc::new(crate::capture::ring::FrameRing::new(1)),
        }
    }
    fn emit(&self, kind: &str, data: Value) -> BoxFuture<'_, ()> {
        if let Some(s) = self.s() {
            s.emit(kind, data);
        }
        Box::pin(async {})
    }
    fn emit_media(&self, channel: u8, data: Vec<u8>) -> BoxFuture<'_, ()> {
        if let Some(s) = self.s() {
            s.emit_media(channel, &data);
        }
        Box::pin(async {})
    }
    fn live_act(&self, lines: Vec<String>) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            match self.s() {
                Some(s) => s.live_act(lines).await,
                None => vec!["error: session closed".into()],
            }
        })
    }
    fn start_task(&self, text: String) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            let s = self.s().ok_or("session closed")?;
            s.start(&text, None, None, None, None).map_err(|e| e.message)
        })
    }
    fn add_task(&self, text: String) -> BoxFuture<'_, i64> {
        Box::pin(async move {
            let Some(s) = self.s() else { return 0 };
            let id = s.tasks.add(&text, false).map(|t| t.id).unwrap_or(0);
            s.publish_tasks();
            id
        })
    }
    fn stop(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(s) = self.s() {
                s.stop(true).await;
            }
        })
    }
    fn describe_tasks(&self) -> Vec<Value> {
        let Some(s) = self.s() else { return vec![] };
        s.tasks.list(None).unwrap_or_default().into_iter().filter_map(|t| s.describe(Some(t)).ok()).collect()
    }
    fn wait_delegate(&self, task_id: i64) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            let Some(s) = self.s() else { return json!({}) };
            while s.busy() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            s.tasks.get(task_id).ok().and_then(|t| s.describe(t).ok()).unwrap_or_else(|| json!({}))
        })
    }
}
