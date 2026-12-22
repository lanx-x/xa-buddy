use serde::Serialize;
use xa_agent_protocol::PlaybackStatus;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceChange {
    Connection,
    Playback,
    Refresh,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum SseEvent {
    DeviceStatus {
        change: DeviceChange,
        device_id: String,
        online: bool,
        playback_status: PlaybackStatus,
    },
    VoiceReceived {
        session_id: String,
        device_id: String,
        dialog_id: String,
        text: String,
    },
    MicOpened {
        session_id: String,
        device_id: String,
        dialog_id: String,
    },
    VoiceActivity {
        failed: bool,
        session_id: String,
        device_id: String,
        dialog_id: String,
        text: String,
        voiceprint_name: String,
        matched_skill: Option<String>,
        handled: bool,
        reply: Option<String>,
        elapsed_ms: u64,
    },
    UpdateChecked,
    UpdateAvailable {
        kind: String,
        id: String,
        version: String,
        message: String,
    },
    UpdateProgress {
        kind: String,
        id: String,
        version: String,
        message: String,
    },
    UpdateCompleted {
        kind: String,
        id: String,
        version: String,
        message: String,
    },
    UpdateFailed {
        kind: String,
        id: String,
        version: String,
        message: String,
    },
    SkillStatus {
        skill_id: String,
        status: String,
        error: Option<String>,
    },
    PreemptEvent {
        device_id: String,
        stage: String,
        dialog_id: String,
        namespace: String,
        name: String,
        detail: String,
    },
    WakeTestHit {
        device_id: String,
        wake_word: String,
        timestamp_ms: Option<i64>,
        score: Option<f32>,
    },
    VoiceStatus {
        input_mode: String,
        kws_connected: bool,
        last_error: Option<String>,
    },
}

impl SseEvent {
    pub fn event_name(&self) -> &'static str {
        match self {
            SseEvent::DeviceStatus { .. } => "device_status",
            SseEvent::VoiceReceived { .. } => "voice_received",
            SseEvent::MicOpened { .. } => "mic_opened",
            SseEvent::VoiceActivity { .. } => "voice_activity",
            SseEvent::UpdateChecked => "update_checked",
            SseEvent::UpdateAvailable { .. } => "update_available",
            SseEvent::UpdateProgress { .. } => "update_progress",
            SseEvent::UpdateCompleted { .. } => "update_completed",
            SseEvent::UpdateFailed { .. } => "update_failed",
            SseEvent::SkillStatus { .. } => "skill_status",
            SseEvent::PreemptEvent { .. } => "preempt_event",
            SseEvent::WakeTestHit { .. } => "wake_test_hit",
            SseEvent::VoiceStatus { .. } => "voice_status",
        }
    }
}
