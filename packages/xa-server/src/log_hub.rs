use serde::Deserialize;
use std::{
    collections::VecDeque,
    sync::{Arc, RwLock},
};
use xa_log::{LogLayer, Record};
const LIMIT: usize = 2000;

#[derive(Debug, Deserialize, Default)]
pub struct LogQuery {
    pub tail: Option<usize>,
    pub category: Option<String>,
    pub level: Option<String>,
    pub q: Option<String>,
    pub device_id: Option<String>,
    pub backend: Option<String>,
    pub skill_id: Option<String>,
    pub session_id: Option<String>,
    pub dialog_id: Option<String>,
    pub playback_id: Option<String>,
    pub media_session_id: Option<String>,
    pub event: Option<String>,
    #[serde(default)]
    pub conversations: bool,
}
#[derive(Default)]
struct Buffer {
    next: u64,
    entries: VecDeque<Record>,
}
#[derive(Default, Clone)]
pub struct ServerLogHub(Arc<RwLock<Buffer>>);
impl ServerLogHub {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn layer(&self) -> LogLayer<impl Fn(Record) + Send + Sync + 'static> {
        let hub = self.clone();
        LogLayer(move |mut record: Record| {
            let mut guard = hub.0.write().unwrap_or_else(|e| e.into_inner());
            guard.next += 1;
            record.id = guard.next;
            if guard.entries.len() >= LIMIT {
                guard.entries.pop_front();
            }
            guard.entries.push_back(record);
        })
    }
    pub fn query(&self, q: &LogQuery) -> Vec<Record> {
        let limit = q.tail.unwrap_or(300).clamp(1, LIMIT);
        let level = q.level.as_deref().and_then(level_rank).unwrap_or(0);
        let keyword = q.q.as_deref().unwrap_or("").trim().to_lowercase();
        let filters = [
            ("device_id", &q.device_id),
            ("skill_id", &q.skill_id),
            ("backend", &q.backend),
            ("session_id", &q.session_id),
            ("dialog_id", &q.dialog_id),
            ("playback_id", &q.playback_id),
            ("media_session_id", &q.media_session_id),
        ];
        let guard = self.0.read().unwrap_or_else(|e| e.into_inner());
        let mut entries: Vec<_> = guard
            .entries
            .iter()
            .rev()
            .filter(|e| {
                level_rank(&e.level).unwrap_or(0) >= level
                    && q.category
                        .as_ref()
                        .is_none_or(|c| c == "all" || c == &e.category)
                    && q.event.as_ref().is_none_or(|v| v == &e.event)
                    && (!q.conversations
                        || (e.ids.contains_key("session_id") && e.ids.contains_key("dialog_id")))
                    && filters.iter().all(|(k, v)| {
                        v.as_deref()
                            .is_none_or(|s| e.ids.get(*k).and_then(|v| v.as_str()) == Some(s))
                    })
                    && (keyword.is_empty()
                        || serde_json::to_string(e)
                            .unwrap_or_default()
                            .to_lowercase()
                            .contains(&keyword))
            })
            .take(limit)
            .cloned()
            .collect();
        entries.reverse();
        entries
    }
    pub fn clear(&self, skill: Option<&str>) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .retain(|e| {
                skill.is_some_and(|s| e.ids.get("skill_id").and_then(|v| v.as_str()) != Some(s))
            });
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

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    #[test]
    fn category_is_independent_of_words_and_level_is_ordered() {
        let hub = ServerLogHub::new();
        let sub = tracing_subscriber::registry().with(hub.layer());
        tracing::subscriber::with_default(sub, || {
            tracing::info!(target:"xa_server::devices",device_id="room",backend="agent","speaker connected");
            tracing::warn!(target:"xa_server::speaker::conversation",skill_id="echo","play_url");
            tracing::debug!(target:"xa_server::playback","no keywords");
            tracing::info!(target:"xa_backend::cloud",category="playback",event_name="tts.ack","speech");
        });
        let entries = hub.query(&LogQuery::default());
        assert_eq!(
            entries
                .iter()
                .map(|e| e.category.as_str())
                .collect::<Vec<_>>(),
            ["connection", "conversation", "playback", "playback"]
        );
        let result = hub.query(&LogQuery {
            level: Some("INFO".into()),
            backend: Some("cloud".into()),
            category: Some("playback".into()),
            ..Default::default()
        });
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].event, "tts.ack");
        hub.clear(Some("echo"));
        assert_eq!(hub.query(&LogQuery::default()).len(), 3);
        hub.clear(None);
        assert!(hub.query(&LogQuery::default()).is_empty());
    }

    #[test]
    fn ring_retains_latest_entries_in_id_order() {
        let hub = ServerLogHub::new();
        let sub = tracing_subscriber::registry().with(hub.layer());
        tracing::subscriber::with_default(sub, || {
            for n in 0..=LIMIT {
                tracing::info!(n, "entry");
            }
        });
        let rows = hub.query(&LogQuery {
            tail: Some(LIMIT + 1),
            ..Default::default()
        });
        assert_eq!(rows.len(), LIMIT);
        assert_eq!(rows[0].id, 2);
        assert_eq!(rows.last().unwrap().id, LIMIT as u64 + 1);
    }
}
