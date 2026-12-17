use serde::{Deserialize, Serialize};

pub use xa_speaker_types::*;

/// Skill manifest parsed from `skills/<skill_id>/skill.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Optional skill icon: emoji (e.g. "🎵"), relative asset path inside skill dir (e.g. "icon.svg"), or http(s)/data URL.
    #[serde(default)]
    pub icon: Option<String>,
    pub entrypoint: String,
    /// Optional one-time setup command executed inside the skill directory before
    /// starting `entrypoint` (e.g. `"uv sync --frozen"`). Re-run only when `version`
    /// or `setup` changes; skipped on subsequent restarts.
    #[serde(default)]
    pub setup: Option<String>,
    #[serde(default)]
    pub ui_dir: Option<String>,
    #[serde(default)]
    pub triggers: SkillTriggers,
    #[serde(default)]
    pub crons: Vec<SkillCron>,
    #[serde(default)]
    pub config_schema: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SkillTriggers {
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub regex: Vec<String>,
    #[serde(default)]
    pub events: Vec<String>,
    /// Dedicated custom wake words routed directly to this skill in `xa_voice` mode.
    #[serde(default)]
    pub wake_words: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillCron {
    pub id: String,
    pub expr: String,
}

// ============================================================================
// Core -> Skill Callback Payloads
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceInvokeRequest {
    pub backend: Option<BackendKind>,
    /// Correlates all turns of this conversation.
    pub session_id: String,
    pub device_id: String,
    pub dialog_id: String,
    pub text: String,
    #[serde(default)]
    pub voiceprint_name: String,
    /// True when this utterance was routed to the skill because it holds an active
    /// multi-turn voice session on `device_id` (rather than matching a fresh trigger).
    #[serde(default)]
    pub in_session: bool,
}

/// Short audio clip accessible to the server for one dialog turn.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceReplyAudio {
    pub url: String,
    /// Opt out of the server relay for a URL reachable directly by the speaker.
    #[serde(default)]
    pub direct: bool,
}

/// Ordered speaker operations for one voice turn. Audio always uses the server relay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum VoiceAction {
    Speak { text: String },
    Audio { url: String },
    SetVolume { value: u8 },
    Pause {},
    Resume {},
    Stop {},
}

impl VoiceAction {
    pub fn validate_sequence(actions: &[Self]) -> Result<(), &'static str> {
        if !(1..=16).contains(&actions.len()) {
            return Err("需要 1 至 16 个动作");
        }
        for (i, action) in actions.iter().enumerate() {
            match action {
                Self::Speak { text } if text.trim().is_empty() => return Err("播报文字不能为空"),
                Self::Audio { url } if url.trim().is_empty() => return Err("音频地址不能为空"),
                Self::SetVolume { value } if *value > 100 => return Err("音量应在 0 到 100 之间"),
                Self::Resume {} | Self::Stop {} if i + 1 != actions.len() => {
                    return Err("恢复或停止播放必须放在最后")
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct VoiceInvokeResponse {
    /// Mutually exclusive with reply and reply_audio.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<VoiceAction>,
    pub handled: bool,
    #[serde(default)]
    pub reply: Option<String>,
    /// Takes precedence over text TTS. `reply` can still provide a transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_audio: Option<VoiceReplyAudio>,
    /// When true, Core keeps an active multi-turn voice session on this device for
    /// this skill so follow-up utterances route directly without repeating trigger prefixes,
    /// and automatically reopens the speaker microphone on drivers that support it.
    #[serde(default)]
    pub continue_session: bool,
    /// Optional idle timeout in seconds for the multi-turn session (Core defaults to 60s).
    #[serde(default)]
    pub session_timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventInvokeRequest {
    pub device_id: String,
    pub event: PlaybackEvent,
    pub status: PlaybackStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CronInvokeRequest {
    pub cron_id: String,
    pub triggered_at: String,
}

// ============================================================================
// Skill -> Core Internal API Payloads
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreDeviceSummary {
    #[serde(default)]
    pub activity: Option<String>,
    #[serde(default)]
    pub connection: String,
    #[serde(default)]
    pub turn_id: u64,
    pub device_id: String,
    pub name: String,
    pub model: String,
    pub online: bool,
    pub mode: BackendKind,
    pub playback_status: PlaybackStatus,
    #[serde(default)]
    pub volume: Option<u8>,
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub agent_version: Option<String>,
    #[serde(default)]
    pub firmware_version: Option<String>,
    #[serde(default)]
    pub mic_muted: Option<bool>,
    #[serde(default)]
    pub sn: Option<String>,
    #[serde(default)]
    pub mac: Option<String>,
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub speaker_caps: SpeakerCapabilities,
    #[serde(default)]
    pub input_provider_id: Option<String>,
    #[serde(default)]
    pub input_provider_active: Option<String>,
    #[serde(default)]
    pub input_provider_detail: Option<String>,
    #[serde(default)]
    pub agent_connected: bool,
    #[serde(default)]
    pub has_agent: bool,
    #[serde(default)]
    pub has_cloud: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub active_media: Option<ActiveMediaSummary>,
}

/// Business-agnostic summary of the current background media owner on a device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveMediaSummary {
    /// `"skill"` | `"factory"`
    pub owner_kind: String,
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub title: String,
    /// `"playing"` | `"paused_by_user"` | `"suspended"`
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreSpeakRequest {
    pub text: String,
    #[serde(default)]
    pub priority: Option<i32>,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub dialog_id: Option<String>,
    #[serde(default)]
    pub interrupt_first: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CorePlayUrlRequest {
    pub url: String,
    /// Bypass the server relay only for speaker-accessible sources.
    #[serde(default)]
    pub direct: bool,
    #[serde(default)]
    pub priority: Option<i32>,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub dialog_id: Option<String>,
    #[serde(default)]
    pub interrupt_first: Option<bool>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CoreControlAction {
    Play,
    Pause,
    Volume,
    GetStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreControlRequest {
    pub action: CoreControlAction,
    #[serde(default)]
    pub value: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct CoreDynamicTriggersRequest {
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub regex: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArbiterOutcome {
    pub accepted: bool,
    #[serde(default)]
    pub skipped_reason: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Skill -> Core request to start/advance/resume persistent background media on a device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreMediaPlayRequest {
    pub device_id: String,
    /// Optional existing session ID when advancing tracks or resuming an active session.
    /// If provided and no longer current, Core rejects with `skipped_reason = "stale_session"`.
    #[serde(default)]
    pub session_id: Option<String>,
    pub url: String,
    #[serde(default)]
    pub title: String,
    /// Optional track duration in seconds; when set (> 0), Core manages an EOF watchdog.
    #[serde(default)]
    pub duration_sec: Option<u64>,
    /// Optional resume offset in milliseconds (applied by drivers that support seek).
    #[serde(default)]
    pub seek_ms: Option<u64>,
    /// Whether Core should send `resume_requested` after transient interruptions finish.
    #[serde(default = "default_true")]
    pub resumable: bool,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub dialog_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreMediaPlayOutcome {
    pub accepted: bool,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub skipped_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreMediaStopRequest {
    pub device_id: String,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "reason", content = "by", rename_all = "snake_case")]
pub enum FocusLossReason {
    ReplacedBySkill(String),
    ReplacedByFactory,
    StoppedByUser,
    DeviceOffline,
}

/// Targeted Media Session lifecycle event delivered ONLY to the owning Skill (`POST /invoke/media`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum MediaEventKind {
    TrackFinished,
    ResumeRequested {
        #[serde(default)]
        position_ms: Option<u64>,
    },
    FocusLost {
        #[serde(flatten)]
        reason: FocusLossReason,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaEventRequest {
    pub device_id: String,
    pub session_id: String,
    #[serde(flatten)]
    pub kind: MediaEventKind,
}

/// Environment variable names injected by Core into Skill subprocesses.
pub mod env_vars {
    pub const SKILL_ID: &str = "XA_SKILL_ID";
    pub const SKILL_LISTEN_ADDR: &str = "XA_SKILL_LISTEN_ADDR";
    pub const CORE_API_URL: &str = "XA_CORE_API_URL";
    pub const SKILL_SECRET: &str = "XA_SKILL_SECRET";
    pub const DATA_DIR: &str = "XA_DATA_DIR";
    pub const CONFIG_PATH: &str = "XA_CONFIG_PATH";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_invoke_roundtrip() {
        let req = VoiceInvokeRequest {
            backend: Some(BackendKind::Agent),
            session_id: "session".into(),
            device_id: "lx06-1".into(),
            dialog_id: "dlg-1".into(),
            text: "唤醒台式机".into(),
            voiceprint_name: "alice".into(),
            in_session: true,
        };
        let raw = serde_json::to_string(&req).unwrap();
        let decoded: VoiceInvokeRequest = serde_json::from_str(&raw).unwrap();
        assert_eq!(req, decoded);

        let resp: VoiceInvokeResponse =
            serde_json::from_str(r#"{"handled":true,"reply":"好的"}"#).unwrap();
        assert!(resp.handled);
        assert!(resp.reply_audio.is_none());
        assert!(!resp.continue_session);
        assert!(resp.session_timeout_secs.is_none());
    }

    #[test]
    fn audio_reply_round_trips_without_text() {
        let json = r#"{"handled":true,"reply_audio":{"url":"https://example.local/a.mp3","direct":true},"continue_session":true}"#;
        let resp: VoiceInvokeResponse = serde_json::from_str(json).unwrap();
        assert!(resp.continue_session && resp.reply.is_none());
        assert!(resp.reply_audio.as_ref().unwrap().direct);
        assert_eq!(
            serde_json::from_value::<VoiceInvokeResponse>(serde_json::to_value(&resp).unwrap())
                .unwrap(),
            resp
        );
    }

    #[test]
    fn action_sequence_roundtrip_and_limits() {
        use VoiceAction::*;
        let response = VoiceInvokeResponse::sequence(vec![
            SetVolume { value: 100 },
            Pause {},
            Audio {
                url: "https://example.local/sample".into(),
            },
            Resume {},
        ])
        .unwrap();
        let json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["actions"][3], serde_json::json!({"type":"resume"}));
        assert_eq!(
            serde_json::from_value::<VoiceInvokeResponse>(json).unwrap(),
            response
        );
        assert!(VoiceInvokeResponse::sequence(vec![Pause {}; 16]).is_ok());
        assert!(VoiceInvokeResponse::sequence(vec![Pause {}; 17]).is_err());
        assert!(VoiceInvokeResponse::sequence(vec![Resume {}, Stop {}]).is_err());
    }

    #[test]
    fn core_speak_defaults() {
        let req: CoreSpeakRequest = serde_json::from_str(r#"{"text":"你好"}"#).unwrap();
        assert_eq!(req.text, "你好");
        assert!(!req.force);
        assert!(req.priority.is_none());
    }
}

impl VoiceInvokeResponse {
    pub fn sequence(actions: Vec<VoiceAction>) -> Result<Self, &'static str> {
        VoiceAction::validate_sequence(&actions)?;
        Ok(Self {
            handled: true,
            actions,
            ..Self::default()
        })
    }

    pub fn audio(url: impl Into<String>) -> Self {
        Self {
            handled: true,
            reply_audio: Some(VoiceReplyAudio {
                url: url.into(),
                direct: false,
            }),
            ..Default::default()
        }
    }
    pub fn continue_session(mut self) -> Self {
        self.continue_session = true;
        self
    }
}
