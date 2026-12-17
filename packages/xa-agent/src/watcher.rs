use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::{broadcast, watch};
use tracing::{debug, trace, warn};
use xa_agent_protocol::AgentMessage;

use crate::hook_bridge::SharedDialogDedup;
use crate::suppress::{DialogSuppressor, LocalTriggerMatcher};

const MAX_SEEN_DIALOGS: usize = 64;
const MAX_VOICEPRINTS: usize = 64;
const MAX_READ_PER_POLL: usize = 256 * 1024;
const MAX_LINE_BYTES: usize = 64 * 1024;
const HEAD_CHECKPOINT_LEN: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceEvent {
    pub dialog_id: String,
    pub text: String,
    pub voiceprint_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstructionEvent {
    VoiceCommand(VoiceEvent),
    FactoryOutputStarted {
        dialog_id: String,
        namespace: String,
        name: String,
    },
}

#[derive(Debug, Deserialize)]
struct LogLine {
    header: LogHeader,
    #[serde(default)]
    payload: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct LogHeader {
    dialog_id: String,
    namespace: String,
    name: String,
}

#[derive(Debug, Deserialize)]
struct RecognizePayload {
    #[serde(default)]
    is_final: bool,
    #[serde(default)]
    results: Vec<RecognizeItem>,
}

#[derive(Debug, Deserialize)]
struct RecognizeItem {
    #[serde(default)]
    text: String,
}

#[derive(Debug, Deserialize)]
struct VoiceprintPayload {
    #[serde(default)]
    result: VoiceprintResult,
}

#[derive(Debug, Default, Deserialize)]
struct VoiceprintResult {
    #[serde(default)]
    nick_name: String,
}

/// Stateful incremental reader for `/tmp/mico_aivs_lab/instruction.log`.
/// Tolerates file absence, truncation (including fast truncate-and-regrow when
/// the leading 128-byte header containing `dialog_id` changes), and inode
/// rotation. Buffers incomplete trailing bytes safely with bounded memory so
/// multi-byte UTF-8 characters are never split mid-sequence.
pub struct InstructionLogPoller {
    path: PathBuf,
    last_inode: Option<u64>,
    offset: u64,
    head_prefix: Vec<u8>,
    line_buf: Vec<u8>,
    discarding_long_line: bool,
    seen_dialogs: HashSet<String>,
    seen_order: VecDeque<String>,
    voiceprints: HashMap<String, String>,
    voiceprint_order: VecDeque<String>,
}

impl InstructionLogPoller {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            last_inode: None,
            offset: 0,
            head_prefix: Vec::new(),
            line_buf: Vec::new(),
            discarding_long_line: false,
            seen_dialogs: HashSet::new(),
            seen_order: VecDeque::new(),
            voiceprints: HashMap::new(),
            voiceprint_order: VecDeque::new(),
        }
    }

    /// Position the poller at the current EOF without replaying any existing
    /// history, regardless of how large the existing log file is.
    pub fn seek_to_end(&mut self) {
        let mut file = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(_) => {
                self.reset_file_state();
                return;
            }
        };
        let Ok(meta) = file.metadata() else {
            return;
        };
        let file_len = meta.len();
        self.last_inode = get_inode(&meta);
        self.offset = file_len;
        self.line_buf.clear();
        self.discarding_long_line = false;
        self.head_prefix.clear();

        let prefix_len = (file_len as usize).min(HEAD_CHECKPOINT_LEN);
        if prefix_len > 0 {
            let mut buf = vec![0u8; prefix_len];
            if file.read_exact(&mut buf).is_ok() {
                self.head_prefix = buf;
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn poll_once(&mut self) -> Vec<VoiceEvent> {
        self.poll_events()
            .into_iter()
            .filter_map(|e| match e {
                InstructionEvent::VoiceCommand(v) => Some(v),
                InstructionEvent::FactoryOutputStarted { .. } => None,
            })
            .collect()
    }

    pub fn poll_events(&mut self) -> Vec<InstructionEvent> {
        let mut file = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                self.reset_file_state();
                return Vec::new();
            }
            Err(err) => {
                warn!(error = %err, path = %self.path.display(), "failed to open instruction.log");
                return Vec::new();
            }
        };

        let meta = match file.metadata() {
            Ok(m) => m,
            Err(err) => {
                warn!(error = %err, path = %self.path.display(), "failed to stat instruction.log");
                return Vec::new();
            }
        };

        let inode = get_inode(&meta);
        let file_len = meta.len();

        let rotated = self.last_inode.is_some() && self.last_inode != inode;
        let truncated = file_len < self.offset;
        let head_changed = if !rotated && !truncated && !self.head_prefix.is_empty() {
            let mut probe = vec![0u8; self.head_prefix.len()];
            match file.read_exact(&mut probe) {
                Ok(()) => probe != self.head_prefix,
                Err(_) => true,
            }
        } else {
            false
        };

        if rotated || truncated || head_changed {
            debug!(
                rotated,
                truncated,
                head_changed,
                prev_offset = self.offset,
                file_len,
                "instruction.log rotated or overwritten, resetting offset"
            );
            self.offset = 0;
            self.head_prefix.clear();
            self.line_buf.clear();
            self.discarding_long_line = false;
        }
        self.last_inode = inode;

        if file_len == self.offset {
            return Vec::new();
        }

        if let Err(err) = file.seek(SeekFrom::Start(self.offset)) {
            warn!(error = %err, "failed to seek instruction.log");
            return Vec::new();
        }

        let mut chunk = Vec::new();
        match file
            .by_ref()
            .take(MAX_READ_PER_POLL as u64)
            .read_to_end(&mut chunk)
        {
            Ok(0) => return Vec::new(),
            Ok(n) => {
                if self.offset == 0 && !chunk.is_empty() {
                    let prefix_len = chunk.len().min(HEAD_CHECKPOINT_LEN);
                    self.head_prefix.clear();
                    self.head_prefix.extend_from_slice(&chunk[..prefix_len]);
                } else if self.head_prefix.len() < HEAD_CHECKPOINT_LEN {
                    let need = HEAD_CHECKPOINT_LEN - self.head_prefix.len();
                    let take = chunk.len().min(need);
                    self.head_prefix.extend_from_slice(&chunk[..take]);
                }
                self.offset += n as u64;
            }
            Err(err) => {
                warn!(error = %err, "failed to read instruction.log");
                return Vec::new();
            }
        }

        let complete_lines = self.ingest_chunk(&chunk);
        self.process_batch(&complete_lines)
    }

    fn ingest_chunk(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        let mut start = 0;

        while start < chunk.len() {
            if let Some(rel_nl) = chunk[start..].iter().position(|&b| b == b'\n') {
                let end = start + rel_nl;
                if self.discarding_long_line {
                    self.discarding_long_line = false;
                    self.line_buf.clear();
                } else {
                    let segment = &chunk[start..end];
                    if self.line_buf.len() + segment.len() <= MAX_LINE_BYTES {
                        if self.line_buf.is_empty() {
                            let s = String::from_utf8_lossy(segment);
                            let trimmed = s.trim();
                            if !trimmed.is_empty() {
                                lines.push(trimmed.to_string());
                            }
                        } else {
                            self.line_buf.extend_from_slice(segment);
                            let s = String::from_utf8_lossy(&self.line_buf);
                            let trimmed = s.trim();
                            if !trimmed.is_empty() {
                                lines.push(trimmed.to_string());
                            }
                            self.line_buf.clear();
                        }
                    } else {
                        warn!(
                            max_bytes = MAX_LINE_BYTES,
                            "dropping oversized line in instruction.log"
                        );
                        self.line_buf.clear();
                    }
                }
                start = end + 1;
            } else {
                // Trailing incomplete line without '\n'
                if !self.discarding_long_line {
                    let rem = &chunk[start..];
                    if self.line_buf.len() + rem.len() <= MAX_LINE_BYTES {
                        self.line_buf.extend_from_slice(rem);
                    } else {
                        warn!(
                            max_bytes = MAX_LINE_BYTES,
                            "discarding oversized incomplete line in instruction.log"
                        );
                        self.line_buf.clear();
                        self.discarding_long_line = true;
                    }
                }
                break;
            }
        }

        lines
    }

    fn process_batch(&mut self, lines: &[String]) -> Vec<InstructionEvent> {
        let mut speech_lines = Vec::with_capacity(lines.len());
        let mut factory_outputs = Vec::new();
        for line in lines {
            match serde_json::from_str::<LogLine>(line) {
                Ok(v) if v.header.namespace == "SpeechRecognizer" => speech_lines.push(v),
                Ok(v)
                    if (v.header.namespace == "SpeechSynthesizer"
                        && matches!(v.header.name.as_str(), "Speak" | "SpeakStream"))
                        || (v.header.namespace == "AudioPlayer" && v.header.name == "Play") =>
                {
                    if !v.header.dialog_id.is_empty() {
                        factory_outputs.push(InstructionEvent::FactoryOutputStarted {
                            dialog_id: v.header.dialog_id,
                            namespace: v.header.namespace,
                            name: v.header.name,
                        });
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    trace!(error = %err, "ignoring non-JSON or malformed line in instruction.log");
                }
            }
        }

        // First pass: capture voiceprints in this batch regardless of line ordering.
        for item in &speech_lines {
            if item.header.name == "VoiceprintRecognizeResult" {
                if let Ok(vp) = serde_json::from_value::<VoiceprintPayload>(item.payload.clone()) {
                    if !vp.result.nick_name.is_empty() {
                        self.record_voiceprint(item.header.dialog_id.clone(), vp.result.nick_name);
                    }
                }
            }
        }

        // Second pass: emit deduplicated final recognize results first so suppression
        // is armed before any same-batch FactoryOutputStarted event is processed.
        let mut events = Vec::new();
        for item in speech_lines {
            if item.header.name != "RecognizeResult" {
                continue;
            }
            let Ok(rec) = serde_json::from_value::<RecognizePayload>(item.payload) else {
                continue;
            };
            if !rec.is_final {
                continue;
            }
            let text = rec
                .results
                .first()
                .map(|r| r.text.trim().to_string())
                .unwrap_or_default();
            if text.is_empty() {
                continue;
            }
            if !self.mark_dialog_seen(&item.header.dialog_id) {
                continue;
            }
            let voiceprint_name = self
                .voiceprints
                .remove(&item.header.dialog_id)
                .unwrap_or_default();

            events.push(InstructionEvent::VoiceCommand(VoiceEvent {
                dialog_id: item.header.dialog_id,
                text,
                voiceprint_name,
            }));
        }

        events.extend(factory_outputs);
        events
    }

    fn reset_file_state(&mut self) {
        self.last_inode = None;
        self.offset = 0;
        self.head_prefix.clear();
        self.line_buf.clear();
        self.discarding_long_line = false;
    }

    fn record_voiceprint(&mut self, dialog_id: String, nick_name: String) {
        if !self.voiceprints.contains_key(&dialog_id) {
            self.voiceprint_order.push_back(dialog_id.clone());
        }
        self.voiceprints.insert(dialog_id, nick_name);
        while self.voiceprint_order.len() > MAX_VOICEPRINTS {
            if let Some(oldest) = self.voiceprint_order.pop_front() {
                self.voiceprints.remove(&oldest);
            }
        }
    }

    fn mark_dialog_seen(&mut self, dialog_id: &str) -> bool {
        if self.seen_dialogs.contains(dialog_id) {
            return false;
        }
        let id = dialog_id.to_string();
        self.seen_dialogs.insert(id.clone());
        self.seen_order.push_back(id);
        while self.seen_order.len() > MAX_SEEN_DIALOGS {
            if let Some(oldest) = self.seen_order.pop_front() {
                self.seen_dialogs.remove(&oldest);
                self.voiceprints.remove(&oldest);
            }
        }
        true
    }
}

#[cfg(unix)]
fn get_inode(meta: &std::fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(meta.ino())
}

#[cfg(not(unix))]
fn get_inode(_meta: &std::fs::Metadata) -> Option<u64> {
    None
}

pub fn spawn_instruction_watcher(
    path: PathBuf,
    poll_interval: Duration,
    event_tx: broadcast::Sender<AgentMessage>,
    matcher: LocalTriggerMatcher,
    suppressor: DialogSuppressor,
    dedup: SharedDialogDedup,
    poll_enabled: Arc<AtomicBool>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut poller = InstructionLogPoller::new(&path);
        // Jump directly to current EOF on startup so arbitrarily large stale logs aren't replayed.
        poller.seek_to_end();

        loop {
            let sleep_dur = if poll_enabled.load(Ordering::Relaxed) {
                poll_interval
            } else {
                // Dormant while `aivs_hook` or `xa_voice` is active; wakes promptly on hot-switch.
                Duration::from_millis(500)
            };
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(sleep_dur) => {
                    if !poll_enabled.load(Ordering::Relaxed) {
                        poller.seek_to_end();
                        continue;
                    }
                    let events = poller.poll_events();
                    for evt in events {
                        match evt {
                            InstructionEvent::VoiceCommand(v) => {
                                if !dedup.mark_if_new(&v.dialog_id) {
                                    continue;
                                }
                                let local_match = matcher.matches(&v.text);
                                tracing::info!(
                                    dialog_id = %v.dialog_id,
                                    local_preempt = local_match,
                                    "detected final voice command (instruction.log)"
                                );
                                if local_match {
                                    suppressor.begin(&v.dialog_id).await;
                                    let _ = event_tx.send(AgentMessage::PreemptEvent {
                                        counts: None,
                                        stage: "fallback_mute".to_string(),
                                        dialog_id: v.dialog_id.clone(),
                                        namespace: "SpeechRecognizer".to_string(),
                                        name: "RecognizeResult".to_string(),
                                        detail: "log_poll".to_string(),
                                    });
                                }
                                let _ = event_tx.send(AgentMessage::VoiceCommand {
                                    dialog_id: v.dialog_id,
                                    text: v.text,
                                    voiceprint_name: v.voiceprint_name,
                                    wake_word: None,
                                    target_skill: None,
                                });
                            }
                            InstructionEvent::FactoryOutputStarted {
                                dialog_id,
                                namespace,
                                name,
                            } => {
                                if suppressor.is_suppressed(&dialog_id).await {
                                    let _ = event_tx.send(AgentMessage::PreemptEvent {
                                        counts: None,
                                        stage: "fallback_stop".to_string(),
                                        dialog_id: dialog_id.clone(),
                                        namespace: namespace.clone(),
                                        name: name.clone(),
                                        detail: "log_poll".to_string(),
                                    });
                                }
                                suppressor.on_factory_output(&dialog_id, &namespace, &name).await;
                            }
                        }
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parses_final_result_and_deduplicates_across_truncation() {
        let dir = std::env::temp_dir().join(format!("xa_watcher_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("instruction.log");

        let mut poller = InstructionLogPoller::new(&log_path);
        assert!(poller.poll_once().is_empty());

        let mut f = std::fs::File::create(&log_path).unwrap();
        writeln!(
            f,
            r#"{{"header":{{"dialog_id":"d1","id":"1","name":"VoiceprintRecognizeResult","namespace":"SpeechRecognizer"}},"payload":{{"result":{{"id":"u1","nick_name":"Alice"}}}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"header":{{"dialog_id":"d1","id":"2","name":"RecognizeResult","namespace":"SpeechRecognizer"}},"payload":{{"is_final":false,"results":[{{"text":"播放"}}]}}}}"#
        )
        .unwrap();

        let full_line = concat!(
            r#"{"header":{"dialog_id":"d1","id":"3","name":"RecognizeResult","namespace":"SpeechRecognizer"},"payload":{"is_final":true,"results":[{"text":"播放音乐"}]}}"#,
            "\n"
        )
        .as_bytes();
        // Split right in the middle of a 3-byte Chinese UTF-8 character ("播")
        let split_at = full_line
            .windows("播".len())
            .position(|w| w == "播".as_bytes())
            .unwrap()
            + 1;
        f.write_all(&full_line[..split_at]).unwrap();
        f.flush().unwrap();

        assert!(poller.poll_once().is_empty());

        f.write_all(&full_line[split_at..]).unwrap();
        f.flush().unwrap();

        let events = poller.poll_once();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].dialog_id, "d1");
        assert_eq!(events[0].text, "播放音乐");
        assert_eq!(events[0].voiceprint_name, "Alice");

        assert!(poller.poll_once().is_empty());

        // Truncate and regrow to a LONGER file on the same inode (fast overwrite)
        let longer_content = concat!(
            r#"{"header":{"dialog_id":"d2","id":"4","name":"RecognizeResult","namespace":"SpeechRecognizer"},"payload":{"is_final":true,"results":[{"text":"今天是周几请问一下现在的天气和日程安排"}]}}"#,
            "\n",
            r#"{"header":{"dialog_id":"d2","id":"5","name":"VoiceprintRecognizeResult","namespace":"SpeechRecognizer"},"payload":{"result":{"id":"u2","nick_name":"Bob"}}}"#,
            "\n",
            r#"{"header":{"dialog_id":"d3","id":"6","name":"RecognizeResult","namespace":"SpeechRecognizer"},"payload":{"is_final":true,"results":[{"text":"打开台式机"}]}}"#,
            "\n"
        );
        std::fs::write(&log_path, longer_content).unwrap();

        let events2 = poller.poll_once();
        assert_eq!(events2.len(), 2);
        assert_eq!(events2[0].dialog_id, "d2");
        assert_eq!(events2[0].voiceprint_name, "Bob");
        assert_eq!(events2[1].dialog_id, "d3");
        assert_eq!(events2[1].text, "打开台式机");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drops_oversized_line_without_unbounded_memory_growth() {
        let mut poller = InstructionLogPoller::new("/nonexistent");
        let huge = vec![b'x'; MAX_LINE_BYTES + 1024];
        assert!(poller.ingest_chunk(&huge).is_empty());
        assert!(poller.line_buf.is_empty());
        assert!(poller.discarding_long_line);

        let lines = poller.ingest_chunk(b"rest_of_huge\n{\"ok\":true}\n");
        assert_eq!(lines, vec!["{\"ok\":true}"]);
        assert!(!poller.discarding_long_line);
    }

    #[test]
    fn bounds_voiceprint_cache_on_orphan_dialogs() {
        let mut poller = InstructionLogPoller::new("/nonexistent");
        for i in 0..(MAX_VOICEPRINTS + 20) {
            poller.record_voiceprint(format!("dlg-{i}"), format!("user-{i}"));
        }
        assert!(poller.voiceprints.len() <= MAX_VOICEPRINTS);
        assert!(poller.voiceprint_order.len() <= MAX_VOICEPRINTS);
    }

    #[test]
    fn detects_factory_speak_and_play_after_recognize() {
        let mut poller = InstructionLogPoller::new("/nonexistent");
        let lines = vec![
            r#"{"header":{"dialog_id":"dlg-99","id":"1","name":"Speak","namespace":"SpeechSynthesizer"},"payload":{"text":"抱歉"}}"#.to_string(),
            r#"{"header":{"dialog_id":"dlg-99","id":"2","name":"RecognizeResult","namespace":"SpeechRecognizer"},"payload":{"is_final":true,"results":[{"text":"问一下量子力学"}]}}"#.to_string(),
            r#"{"header":{"dialog_id":"dlg-99","id":"3","name":"Play","namespace":"AudioPlayer"},"payload":{}}"#.to_string(),
        ];
        let events = poller.process_batch(&lines);
        assert_eq!(events.len(), 3);
        // RecognizeResult is emitted first so suppression is armed before same-batch Speak/Play
        assert!(matches!(&events[0], InstructionEvent::VoiceCommand(v) if v.dialog_id == "dlg-99"));
        assert!(matches!(
            &events[1],
            InstructionEvent::FactoryOutputStarted { dialog_id, namespace, name }
                if dialog_id == "dlg-99" && namespace == "SpeechSynthesizer" && name == "Speak"
        ));
        assert!(matches!(
            &events[2],
            InstructionEvent::FactoryOutputStarted { dialog_id, namespace, name }
                if dialog_id == "dlg-99" && namespace == "AudioPlayer" && name == "Play"
        ));
    }
}
