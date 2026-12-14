//! Messages from the hunter back to the Node backend.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

/// Fire-and-forget notifications (state changes, heartbeats, auth rotation).
#[async_trait]
pub trait EventSink: Send + Sync {
    async fn emit(&self, event: Value);
}

/// Final booking delegated to the user's worker. The reply is one of
/// `confirmed | conflict | manual | unauthorized | failed`.
#[async_trait]
pub trait WorkerBooker: Send + Sync {
    async fn book(&self, request: Value, timeout: Duration) -> Result<Value, String>;
}

/// Posts events and booking requests to the Node backend's internal route.
pub struct HttpCallback {
    http: reqwest::Client,
    url: String,
    secret: String,
}

impl HttpCallback {
    pub fn new(url: String, secret: String) -> Self {
        Self { http: reqwest::Client::new(), url, secret }
    }

    async fn post(&self, body: &Value, timeout: Duration) -> Result<Value, String> {
        let resp = self
            .http
            .post(&self.url)
            .header("x-hunter-secret", &self.secret)
            .timeout(timeout)
            .json(body)
            .send()
            .await
            .map_err(|e| if e.is_timeout() { "timeout".to_string() } else { "callback unreachable".to_string() })?;
        let status = resp.status();
        let value: Value = resp.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Ok(value)
        } else {
            Err(format!("callback HTTP {}", status.as_u16()))
        }
    }
}

#[async_trait]
impl EventSink for HttpCallback {
    async fn emit(&self, event: Value) {
        if let Err(e) = self.post(&event, Duration::from_secs(10)).await {
            let kind = event.get("type").and_then(Value::as_str).unwrap_or("?");
            tracing::warn!(kind, error = %e, "hunter event delivery failed");
        }
    }
}

#[async_trait]
impl WorkerBooker for HttpCallback {
    async fn book(&self, request: Value, timeout: Duration) -> Result<Value, String> {
        self.post(&request, timeout).await
    }
}

/// Logs events when no callback URL is configured.
pub struct LogSink;

#[async_trait]
impl EventSink for LogSink {
    async fn emit(&self, event: Value) {
        tracing::info!(event = %event, "hunter event");
    }
}

#[async_trait]
impl WorkerBooker for LogSink {
    async fn book(&self, _request: Value, _timeout: Duration) -> Result<Value, String> {
        Err("no HUNTER_CALLBACK_URL configured for worker bookings".into())
    }
}

/// Collects events in memory; used by tests.
#[derive(Default, Clone)]
pub struct MemorySink {
    pub events: Arc<Mutex<Vec<Value>>>,
}

impl MemorySink {
    pub fn of_type(&self, kind: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some(kind))
            .cloned()
            .collect()
    }
}

#[async_trait]
impl EventSink for MemorySink {
    async fn emit(&self, event: Value) {
        self.events.lock().unwrap().push(event);
    }
}

pub fn event(kind: &str, session_id: Option<&str>, data: Value) -> Value {
    let mut base = json!({ "type": kind, "ts": chrono::Utc::now().to_rfc3339() });
    if let Some(id) = session_id {
        base["sessionId"] = json!(id);
    }
    if let (Value::Object(target), Value::Object(extra)) = (&mut base, data) {
        target.extend(extra);
    }
    base
}
