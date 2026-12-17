//! Shared log encoding for the server and standalone skill processes.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{cell::RefCell, future::Future, time::SystemTime};
use tracing::{
    field::{Field, Visit},
    Event, Subscriber,
};
use tracing_subscriber::{layer::Context, Layer};

pub type Fields = Map<String, Value>;
const IDS: &[&str] = &[
    "device_id",
    "backend",
    "session_id",
    "dialog_id",
    "skill_id",
    "playback_id",
    "media_session_id",
    "elapsed_ms",
    "stream",
];

tokio::task_local! { static CURRENT: RefCell<Fields>; }

pub fn current() -> Fields {
    CURRENT
        .try_with(|ctx| ctx.borrow().clone())
        .unwrap_or_default()
}
pub fn set(key: &str, value: impl Into<Value>) {
    let _ = CURRENT.try_with(|ctx| ctx.borrow_mut().insert(key.into(), value.into()));
}
pub fn with_fields<T>(fields: Fields, f: impl FnOnce() -> T) -> T {
    CURRENT.sync_scope(RefCell::new(fields), f)
}
pub fn scope<F: Future>(fields: Fields, task: F) -> impl Future<Output = F::Output> {
    CURRENT.scope(RefCell::new(fields), task)
}
pub fn inherit<F: Future>(task: F) -> impl Future<Output = F::Output> {
    scope(current(), task)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub id: u64,
    pub ts_ms: u64,
    pub level: String,
    pub target: String,
    pub category: String,
    pub event: String,
    pub message: String,
    #[serde(default)]
    pub fields: Fields,
    #[serde(flatten)]
    pub ids: Fields,
}

fn is_zero(id: &u64) -> bool {
    *id == 0
}
#[derive(Default)]
struct Visitor(Fields);
impl Visit for Visitor {
    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) {
        self.record_str(f, &format!("{v:?}"))
    }
    fn record_str(&mut self, f: &Field, v: &str) {
        self.0.insert(f.name().into(), Value::from(v));
    }
    fn record_bool(&mut self, f: &Field, v: bool) {
        self.0.insert(f.name().into(), v.into());
    }
    fn record_u64(&mut self, f: &Field, v: u64) {
        self.0.insert(f.name().into(), v.into());
    }
    fn record_i64(&mut self, f: &Field, v: i64) {
        self.0.insert(f.name().into(), v.into());
    }
    fn record_f64(&mut self, f: &Field, v: f64) {
        self.0.insert(f.name().into(), v.into());
    }
}
fn take(fields: &mut Fields, key: &str, default: &str) -> String {
    fields
        .remove(key)
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| default.into())
}
fn category(target: &str) -> &'static str {
    if target.starts_with("xa_server::speaker::conversation") {
        return "conversation";
    }
    match target.split("::").take(2).last().unwrap_or("") {
        "agent" | "cloud" | "devices" | "agent_dist" | "xiaomi_cloud" => "connection",
        "voice_engine" => "conversation",
        "playback" | "speaker" => "playback",
        "audio_proxy" => "audio",
        "skills" => "skill",
        _ if target.starts_with("xa_skill") => "skill",
        _ => "system",
    }
}
impl Record {
    fn from_event(ev: &Event<'_>) -> Self {
        let meta = ev.metadata();
        let mut visitor = Visitor::default();
        ev.record(&mut visitor);
        let mut fields = current();
        // Explicit voice and media context wins over incidental fields from a handler.
        if fields.contains_key("media_session_id") || fields.contains_key("session_id") {
            visitor.0.remove("session_id");
        }
        for (key, value) in visitor.0 {
            fields.entry(key).or_insert(value);
        }
        let target = meta.target();
        let mut record = Self {
            id: 0,
            ts_ms: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            level: meta.level().to_string(),
            target: target.into(),
            category: take(&mut fields, "category", category(target)),
            event: take(&mut fields, "event_name", "log"),
            message: take(&mut fields, "message", ""),
            fields,
            ids: Fields::new(),
        };
        if let Some(skill) = record.fields.remove("skill") {
            record.fields.entry("skill_id").or_insert(skill);
        }
        if let Some(line) = record
            .fields
            .remove("skill_line")
            .and_then(|v| v.as_str().map(str::to_owned))
        {
            // Keep the parent-assigned skill ID, stream and receipt time.
            record.message = line.clone();
            if let Ok(Value::Object(mut child)) = serde_json::from_str(&line) {
                if child.get("message").is_some_and(Value::is_string) {
                    record.message = take(&mut child, "message", "");
                    record.event = take(&mut child, "event", "skill.output");
                    record.target = take(&mut child, "target", "skill");
                    if let Some(Value::Object(extra)) = child.remove("fields") {
                        child.extend(extra);
                    }
                    for (k, v) in child {
                        if !matches!(
                            k.as_str(),
                            "id" | "level" | "category" | "ts_ms" | "skill_id" | "stream"
                        ) && !v.is_object()
                            && !v.is_array()
                        {
                            if record.fields.len() < 64 {
                                record.fields.insert(k, v);
                            }
                        }
                    }
                }
            }
        }
        for (name, kind) in [
            ("xa_backend::agent", "agent"),
            ("xa_backend::cloud", "cloud"),
        ] {
            if target.starts_with(name) {
                record.fields.insert("backend".into(), kind.into());
            }
        }
        if record.message.is_empty() {
            record.message = record.event.clone();
        }
        for &key in IDS {
            if let Some(v) = record.fields.remove(key) {
                if (key == "elapsed_ms" && v.is_u64()) || (key != "elapsed_ms" && v.is_string()) {
                    record.ids.insert(key.into(), v);
                }
            }
        }
        record
    }
    pub fn print(&self) {
        use std::io::Write;
        if let Ok(line) = serde_json::to_string(self) {
            let _ = writeln!(std::io::stdout().lock(), "{line}");
        }
    }
}
pub struct LogLayer<F>(pub F);
impl<S: Subscriber, F: Fn(Record) + Send + Sync + 'static> Layer<S> for LogLayer<F> {
    fn on_event(&self, ev: &Event<'_>, _: Context<'_, S>) {
        (self.0)(Record::from_event(ev));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;
    #[test]
    fn preserves_original_fields_and_parent_assigned_identity() {
        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let output = records.clone();
        let layer = LogLayer(move |r: Record| output.lock().unwrap().push(r));
        let sub = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(sub, || {
            tracing::info!(
                authorization = "Bearer PRIVATE",
                url = "https://example.local/PRIVATE",
                "fetch /audio/reply/PRIVATE"
            );
            tracing::info!(
                skill_id = "actual",
                stream = "stderr",
                skill_line = r#"{"level":"INFO","message":"ok","skill_id":"fake","fields":{"token":"PRIVATE","elapsed_ms":12}}"#
            );
            tracing::info!(
                error = "failed http://example.local/path?sig=PRIVATE",
                "error"
            );
        });
        let rows = records.lock().unwrap();
        assert_eq!(rows[1].ids["skill_id"], "actual");
        assert_eq!(rows[1].ids["elapsed_ms"], 12);
        assert_eq!(rows[0].message, "fetch /audio/reply/PRIVATE");
        assert_eq!(rows[0].fields["url"], "https://example.local/PRIVATE");
        assert_eq!(rows[1].fields["token"], "PRIVATE");
        assert_eq!(
            rows[2].fields["error"],
            "failed http://example.local/path?sig=PRIVATE"
        );
    }
}
