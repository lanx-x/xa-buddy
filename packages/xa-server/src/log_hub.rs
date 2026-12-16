use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

const MAX_SERVER_LOG_ENTRIES: usize = 2000;

#[derive(Debug, Clone, Serialize)]
pub struct ServerLogEntry {
    pub id: u64,
    pub ts_ms: u64,
    pub level: String,
    pub target: String,
    /// `"cloud"` | `"skill"` | `"playback"` | `"voice"` | `"device"` | `"system"`
    pub category: String,
    pub message: String,
}

#[derive(Clone)]
pub struct ServerLogHub {
    inner: Arc<RwLock<VecDeque<ServerLogEntry>>>,
    next_id: Arc<AtomicU64>,
}

impl ServerLogHub {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(VecDeque::with_capacity(256))),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn layer(&self) -> ServerLogLayer {
        ServerLogLayer { hub: self.clone() }
    }

    pub fn push(&self, level: &Level, target: &str, message: String) {
        let category = classify_category(target, &message).to_string();
        let entry = ServerLogEntry {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            ts_ms: xa_agent_protocol::now_ms(),
            level: level.as_str().to_string(),
            target: target.to_string(),
            category,
            message,
        };
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.push_back(entry);
        while guard.len() > MAX_SERVER_LOG_ENTRIES {
            guard.pop_front();
        }
    }

    pub fn query(
        &self,
        tail: usize,
        category: Option<&str>,
        min_level: Option<&str>,
        keyword: Option<&str>,
    ) -> Vec<ServerLogEntry> {
        let limit = tail.clamp(1, MAX_SERVER_LOG_ENTRIES);
        let cat = category
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all");
        let min_rank = min_level.and_then(level_rank).unwrap_or(0);
        let kw = keyword
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut matched: Vec<ServerLogEntry> = guard
            .iter()
            .filter(|e| {
                if let Some(c) = cat {
                    if e.category != c {
                        return false;
                    }
                }
                if level_rank(&e.level).unwrap_or(0) < min_rank {
                    return false;
                }
                if let Some(ref k) = kw {
                    if !e.message.to_ascii_lowercase().contains(k)
                        && !e.target.to_ascii_lowercase().contains(k)
                        && !e.category.contains(k)
                    {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect();
        if matched.len() > limit {
            matched = matched.split_off(matched.len() - limit);
        }
        matched
    }

    pub fn clear(&self) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
}

pub struct ServerLogLayer {
    hub: ServerLogHub,
}

impl<S: Subscriber> Layer<S> for ServerLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let target = meta.target();
        if !(target.starts_with("xa_server") || target.starts_with("xa_backend")) {
            return;
        }
        let mut visitor = FieldFormatter::default();
        event.record(&mut visitor);
        let msg = visitor.finish();
        if msg.trim().is_empty() {
            return;
        }
        self.hub.push(meta.level(), target, msg);
    }
}

#[derive(Default)]
struct FieldFormatter {
    message: Option<String>,
    fields: String,
}

impl FieldFormatter {
    fn finish(self) -> String {
        match (self.message, self.fields.is_empty()) {
            (Some(m), true) => m,
            (Some(m), false) => format!("{m} {}", self.fields),
            (None, _) => self.fields,
        }
    }
}

impl Visit for FieldFormatter {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        } else {
            if !self.fields.is_empty() {
                self.fields.push(' ');
            }
            let _ = write!(&mut self.fields, "{}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            if !self.fields.is_empty() {
                self.fields.push(' ');
            }
            let _ = write!(&mut self.fields, "{}={value}", field.name());
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if !self.fields.is_empty() {
            self.fields.push(' ');
        }
        let _ = write!(&mut self.fields, "{}={value}", field.name());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if !self.fields.is_empty() {
            self.fields.push(' ');
        }
        let _ = write!(&mut self.fields, "{}={value}", field.name());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        if !self.fields.is_empty() {
            self.fields.push(' ');
        }
        let _ = write!(&mut self.fields, "{}={value}", field.name());
    }
}

fn level_rank(level: &str) -> Option<u8> {
    match level.trim().to_ascii_uppercase().as_str() {
        "TRACE" => Some(1),
        "DEBUG" => Some(2),
        "INFO" => Some(3),
        "WARN" | "WARNING" => Some(4),
        "ERROR" => Some(5),
        _ => None,
    }
}

fn classify_category(target: &str, message: &str) -> &'static str {
    let m = message.to_ascii_lowercase();
    if target.contains("cloud") || m.contains("xiaomi cloud") || m.contains("mina") {
        return "cloud";
    }
    if target.contains("::speaker")
        || m.contains("play_url")
        || m.contains("speak")
        || m.contains("playback")
    {
        return "playback";
    }
    if target.contains("skills") {
        return "skill";
    }
    if target.contains("voice") || m.contains("voice command") || m.contains("wake") {
        return "voice";
    }
    if target.contains("xa_backend::agent")
        || target.contains("agent_dist")
        || target.contains("devices")
    {
        return "device";
    }
    "system"
}
