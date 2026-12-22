use serde::{Deserialize, Serialize};

pub use xa_speaker_types::*;

/// Skill manifest parsed from `skills/<skill_id>/skill.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillManifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_server_version: Option<String>,
    #[serde(default)]
    pub permissions: Vec<String>,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Optional skill icon: emoji (e.g. "🎵"), relative asset path inside skill dir (e.g. "icon.svg"), or http(s)/data URL.
    #[serde(default)]
    pub icon: Option<String>,
    pub entrypoint: String,
    /// Omit for native packages. Python scripts declare "python".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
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

/// Encoded audio. Files are package-relative. Streams are read from the private HTTP listener.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AudioSource {
    Url {
        url: String,
        #[serde(default)]
        direct: bool,
    },
    File {
        path: String,
    },
    Stream {
        id: String,
    },
    /// Raw PCM bytes from the skill's private audio listener, streamed directly to the speaker.
    PcmStream {
        id: String,
        sample_rate: u32,
        channels: u8,
        /// Sample format understood by the speaker's PCM player (currently `S16_LE`).
        format: String,
    },
}
impl AudioSource {
    pub fn url(url: impl Into<String>) -> Self {
        Self::Url {
            url: url.into(),
            direct: false,
        }
    }
    pub fn file(path: impl Into<String>) -> Self {
        Self::File { path: path.into() }
    }
    pub fn stream(id: impl Into<String>) -> Self {
        Self::Stream { id: id.into() }
    }
    pub fn pcm_stream(
        id: impl Into<String>,
        sample_rate: u32,
        channels: u8,
        format: impl Into<String>,
    ) -> Self {
        Self::PcmStream {
            id: id.into(),
            sample_rate,
            channels,
            format: format.into(),
        }
    }
}

/// Presence requests another voice turn after this reply finishes.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExpectReply {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout_secs: Option<u64>,
}

// An optional field may be omitted, but an explicit null is not a value.
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum HttpRequestResponseMode {
    Ignore,
    #[default]
    Auto,
}

/// Ordered speaker operations for one voice turn. The server binds each source before execution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum VoiceAction {
    Speak {
        text: String,
        /// Optional native TTS voice id, used when the target speaker advertises
        /// `speaker_caps.native_tts.per_request_voice`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voice: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        expect_reply: Option<ExpectReply>,
    },
    #[serde(rename = "play_audio")]
    Audio {
        source: AudioSource,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        expect_reply: Option<ExpectReply>,
    },
    PlayMedia {
        source: AudioSource,
        #[serde(default)]
        title: String,
        #[serde(default)]
        duration_sec: Option<u64>,
        #[serde(default)]
        seek_ms: Option<u64>,
        #[serde(default = "default_true")]
        resumable: bool,
    },
    SendUdp {
        packet: UdpDatagram,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<String>,
    },
    SetVolume {
        value: u8,
    },
    Pause {},
    Resume {},
    Stop {},
    /// Request the server to open a bidirectional audio session with this skill.
    /// Only valid as the sole action of a `/invoke/voice` response and requires the
    /// `realtime_audio` permission plus a supporting speaker.
    #[serde(rename = "open_audio_session")]
    OpenAudioSession {},
    /// Invoke another running skill with a synthetic voice utterance. Only allowed in
    /// `/invoke/voice` responses; the server expands it into the target skill's actions.
    #[serde(rename = "invoke_skill")]
    InvokeSkill {
        skill_id: String,
        text: String,
    },
    /// Pause the action sequence for `duration_ms` before continuing.
    #[serde(rename = "delay")]
    Delay {
        duration_ms: u64,
    },
    /// Send an HTTP request at this point in an ordered voice action sequence.
    /// Depending on `response_mode`, the response may yield speech or follow-up actions
    /// executed in place; any failure stops later actions.
    #[serde(rename = "http_request")]
    HttpRequest {
        #[serde(default = "default_http_method")]
        method: String,
        url: String,
        #[serde(default)]
        headers: std::collections::BTreeMap<String, String>,
        #[serde(default)]
        body: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        #[serde(default)]
        retries: u8,
        #[serde(default)]
        response_mode: HttpRequestResponseMode,
        #[serde(default)]
        allow_udp: bool,
    },
}

fn default_http_method() -> String {
    "POST".to_string()
}

impl VoiceAction {
    pub fn reply_options(&self) -> Option<&ExpectReply> {
        match self {
            Self::Speak { expect_reply, .. } | Self::Audio { expect_reply, .. } => {
                expect_reply.as_ref()
            }
            _ => None,
        }
    }

    pub fn validate_non_voice(actions: &[Self]) -> Result<(), &'static str> {
        Self::validate_sequence(actions)?;
        if actions.last().and_then(Self::reply_options).is_some() {
            return Err("只有语音回调可以请求追问");
        }
        if actions.iter().any(|action| {
            matches!(
                action,
                Self::InvokeSkill { .. }
                    | Self::HttpRequest { .. }
                    | Self::OpenAudioSession {}
            )
        }) {
            return Err("只有语音响应可以调用其他技能、发送 HTTP 请求或开启实时音频会话");
        }
        Ok(())
    }

    pub fn permission(&self) -> Option<&'static str> {
        match self {
            Self::Speak { .. } | Self::Audio { .. } => None,
            Self::OpenAudioSession {} => Some("realtime_audio"),
            Self::PlayMedia { .. } => Some("play_media"),
            Self::SendUdp { .. } => Some("send_udp"),
            Self::SetVolume { .. } => Some("set_volume"),
            Self::Pause {} | Self::Resume {} | Self::Stop {} => Some("media_control"),
            Self::InvokeSkill { .. } | Self::HttpRequest { .. } => Some("compose"),
            Self::Delay { .. } => None,
        }
    }
    pub fn validate_sequence(actions: &[Self]) -> Result<(), &'static str> {
        Self::validate_sequence_limit(actions, 16)
    }
    /// Validate a flattened orchestration plan (up to 32 leaf actions).
    pub fn validate_expanded_sequence(actions: &[Self]) -> Result<(), &'static str> {
        Self::validate_sequence_limit(actions, 32)
    }
    /// Validate an ordered action sequence with an explicit maximum length.
    /// Used for expanded skill-orchestration plans whose total exceeds one skill's 16-action limit.
    pub fn validate_sequence_limit(actions: &[Self], max: usize) -> Result<(), &'static str> {
        if actions.is_empty() || actions.len() > max {
            return Err(if max == 16 {
                "需要 1 至 16 个动作"
            } else {
                "动作数量超出限制"
            });
        }
        if actions
            .iter()
            .any(|action| matches!(action, Self::OpenAudioSession {}))
            && actions.len() != 1
        {
            return Err("开启实时音频会话必须作为唯一动作");
        }
        for (i, action) in actions.iter().enumerate() {
            if action.reply_options().is_some() && i + 1 != actions.len() {
                return Err("请求追问的动作必须放在最后");
            }
            match action {
                Self::Speak { text, .. } if text.trim().is_empty() => {
                    return Err("播报文字不能为空")
                }
                Self::InvokeSkill { skill_id, text } => {
                    if skill_id.is_empty()
                        || skill_id.len() > 64
                        || !skill_id
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                    {
                        return Err("目标技能 ID 无效");
                    }
                    if text.trim().is_empty() {
                        return Err("调用技能文本不能为空");
                    }
                }
                Self::Delay { duration_ms } => {
                    if !(1..=60_000).contains(duration_ms) {
                        return Err("延迟时间应在 1 到 60000 毫秒之间");
                    }
                }
                Self::HttpRequest {
                    method,
                    url,
                    headers,
                    retries,
                    ..
                } => {
                    if !matches!(
                        method.trim().to_ascii_uppercase().as_str(),
                        "GET" | "POST" | "PUT" | "PATCH" | "DELETE"
                    ) {
                        return Err("不支持的 HTTP 请求方法");
                    }
                    let lower = url.trim().to_ascii_lowercase();
                    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
                        return Err("HTTP 请求地址无效");
                    }
                    if headers.keys().any(|key| key.trim().is_empty()) {
                        return Err("HTTP 请求头名称不能为空");
                    }
                    if *retries > 5 {
                        return Err("HTTP 重试次数不能超过 5 次");
                    }
                }
                Self::SendUdp { packet, via } => {
                    if via.as_deref() == Some("server") {
                        packet.validate_server()?
                    } else {
                        packet.validate()?
                    }
                }
                Self::PlayMedia { .. } if i + 1 != actions.len() => {
                    return Err("媒体播放必须放在最后")
                }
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
#[serde(deny_unknown_fields)]
pub struct VoiceInvokeResponse {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<VoiceAction>,
    pub handled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventInvokeRequest {
    pub device_id: String,
    pub event: PlaybackEvent,
    pub status: PlaybackStatus,
}

/// Canonical audio format description exchanged on the realtime audio WebSocket.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioStreamFormat {
    pub sample_rate: u32,
    pub channels: u8,
    pub format: String,
}

/// Control messages sent by the core to a skill's `/invoke/audio` WebSocket.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AudioSessionServerMessage {
    #[serde(rename = "session.start")]
    SessionStart {
        session_id: String,
        device_id: String,
        #[serde(default)]
        dialog_id: Option<String>,
        duplex: AudioDuplex,
        input: AudioStreamFormat,
        output: AudioStreamFormat,
    },
    /// Sent when the effective duplex mode changes mid-session (for example if
    /// server-side AEC3 fails after startup and the session degrades to
    /// half-duplex gating).
    #[serde(rename = "session.duplex_changed")]
    SessionDuplexChanged {
        session_id: String,
        duplex: AudioDuplex,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

fn default_audio_output_sample_rate() -> u32 {
    24_000
}

fn default_audio_output_channels() -> u8 {
    1
}

fn default_audio_output_format() -> String {
    "S16_LE".to_string()
}

/// Control messages sent by a skill over `/invoke/audio`. Binary frames carry PCM.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AudioSessionClientMessage {
    #[serde(rename = "audio.output.config")]
    OutputConfig {
        #[serde(default = "default_audio_output_sample_rate")]
        sample_rate: u32,
        #[serde(default = "default_audio_output_channels")]
        channels: u8,
        #[serde(default = "default_audio_output_format")]
        format: String,
    },
    #[serde(rename = "audio.output.done", alias = "playback.done")]
    OutputDone,
    #[serde(rename = "audio.output.cancel", alias = "playback.cancel")]
    OutputCancel,
    #[serde(rename = "session.end", alias = "session.stop")]
    SessionEnd,
    #[serde(rename = "error")]
    Error {
        #[serde(default)]
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CronInvokeRequest {
    pub cron_id: String,
    /// Scheduled instant, RFC 3339 with the server local offset.
    pub triggered_at: String,
}

/// Scheduled work can target one speaker. An empty result needs no speaker or grant.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CronInvokeResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    pub actions: Vec<VoiceAction>,
}

/// An event response is bound to the device in the original event.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EventInvokeResponse {
    pub actions: Vec<VoiceAction>,
}

// ============================================================================
// Skill -> Core Internal API Payloads
// ============================================================================

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VoiceInteractionState {
    Idle,
    Monitoring,
    Listening,
    Processing,
    Speaking,
    Recording,
    Muted,
    Unavailable,
}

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
    pub mic_recording: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_interaction_state: Option<VoiceInteractionState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_audio_uploading: Option<bool>,
    #[serde(default)]
    pub sn: Option<String>,
    #[serde(default)]
    pub mac: Option<String>,
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub speaker_caps: SpeakerCapabilities,
    #[serde(default)]
    pub voice_input_mode: Option<VoiceInputMode>,
    #[serde(default)]
    pub tts_voice: Option<String>,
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

/// Installed skill metadata exposed to running skills through `GET /internal/v1/skills`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CoreSkillSummary {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub enabled: bool,
    pub running: bool,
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
    /// `"playing"` | `"paused_by_user"` | `"suspended"` | `"starting"` | `"awaiting_next_track"` | `"idle"`
    pub state: String,
    /// Whether the media owner can restore this session after a pause or interruption.
    #[serde(default)]
    pub resumable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionRequest {
    pub device_id: String,
    pub actions: Vec<VoiceAction>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ActionResult {
    pub media_session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct CoreDynamicTriggersRequest {
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub regex: Vec<String>,
}

fn default_true() -> bool {
    true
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
            serde_json::from_str(r#"{"handled":true,"actions":[{"type":"speak","text":"好的"}]}"#)
                .unwrap();
        assert!(resp.handled);
        assert_eq!(resp.actions.len(), 1);
        assert!(resp.reply_options().is_none());
    }

    #[test]
    fn audio_reply_round_trips_without_text() {
        let json = r#"{"handled":true,"actions":[{"type":"play_audio","source":{"type":"file","path":"seg1.mp3"},"expect_reply":{}}]}"#;
        let resp: VoiceInvokeResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.reply_options(), Some(&ExpectReply::default()));
        assert_eq!(
            serde_json::from_value::<VoiceInvokeResponse>(serde_json::to_value(&resp).unwrap())
                .unwrap(),
            resp
        );
    }

    #[test]
    fn pcm_stream_audio_source_wire_contract() {
        let source = AudioSource::pcm_stream("sdk_1", 24_000, 1, "S16_LE");
        let json = serde_json::to_value(&source).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "type": "pcm_stream",
                "id": "sdk_1",
                "sample_rate": 24000,
                "channels": 1,
                "format": "S16_LE"
            })
        );
        assert_eq!(serde_json::from_value::<AudioSource>(json).unwrap(), source);
    }

    #[test]
    fn follow_up_is_voice_only_and_terminal() {
        use serde_json::{from_value, json};
        let ask: VoiceAction =
            from_value(json!({"type":"speak","text":"继续吗","expect_reply":{"timeout_secs":30}}))
                .unwrap();
        let ordered = [VoiceAction::Pause {}, ask.clone()];
        assert!(VoiceAction::validate_sequence(&ordered).is_ok());
        assert_eq!(ask.reply_options().unwrap().timeout_secs, Some(30));
        assert!(VoiceAction::validate_non_voice(&ordered).is_err());
        assert!(VoiceAction::validate_sequence(&[ask, VoiceAction::Stop {}]).is_err());
        for bad in [
            json!({"type":"speak","text":"?","expect_reply":true}),
            json!({"type":"speak","text":"?","expect_reply":null}),
            json!({"type":"speak","text":"?","expect_reply":{"timeout_secs":null}}),
            json!({"type":"speak","text":"?","expect_reply":{"timeout":30}}),
            json!({"type":"play_media","source":{"type":"file","path":"a.mp3"},"expect_reply":{}}),
            json!({"type":"pause","expect_reply":{}}),
        ] {
            assert!(from_value::<VoiceAction>(bad).is_err());
        }
        for bad in [
            json!({"handled":true,"continue_session":true}),
            json!({"handled":true,"session_timeout_secs":60}),
            json!({"handled":true,"expect_reply":{}}),
        ] {
            assert!(from_value::<VoiceInvokeResponse>(bad).is_err());
        }
    }

    #[test]
    fn action_sequence_roundtrip_and_limits() {
        use VoiceAction::*;
        let response = VoiceInvokeResponse::sequence(vec![
            SetVolume { value: 100 },
            Pause {},
            Audio {
                expect_reply: None,
                source: AudioSource::url("https://example.local/sample"),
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
    fn open_audio_session_is_sole_voice_action_with_permission() {
        use serde_json::json;
        let action: VoiceAction =
            serde_json::from_value(json!({"type":"open_audio_session"})).unwrap();
        assert!(matches!(action, VoiceAction::OpenAudioSession {}));
        assert_eq!(action.permission(), Some("realtime_audio"));
        assert_eq!(
            serde_json::to_value(&action).unwrap(),
            json!({"type":"open_audio_session"})
        );
        assert!(VoiceAction::validate_sequence(std::slice::from_ref(&action)).is_ok());
        assert!(VoiceAction::validate_non_voice(std::slice::from_ref(&action)).is_err());
        let with_speak = vec![
            action,
            VoiceAction::Speak {
                text: "你好".into(),
                voice: None,
                expect_reply: None,
            },
        ];
        assert!(VoiceAction::validate_sequence(&with_speak).is_err());
    }

    #[test]
    fn speak_voice_is_optional_on_the_wire() {
        use serde_json::json;
        let plain: VoiceAction =
            serde_json::from_value(json!({"type":"speak","text":"你好"})).unwrap();
        assert!(matches!(plain, VoiceAction::Speak { voice: None, .. }));
        let plain_json = serde_json::to_value(&plain).unwrap();
        assert!(plain_json.get("voice").is_none());

        let voiced: VoiceAction =
            serde_json::from_value(json!({"type":"speak","text":"你好","voice":"XiaoMi_M88"}))
                .unwrap();
        assert!(matches!(
            &voiced,
            VoiceAction::Speak { voice: Some(voice), .. } if voice == "XiaoMi_M88"
        ));
        assert_eq!(
            serde_json::to_value(&voiced).unwrap()["voice"],
            "XiaoMi_M88"
        );
    }

    #[test]
    fn invoke_skill_wire_and_context_rules() {
        use serde_json::json;
        let action: VoiceAction = serde_json::from_value(json!({
            "type": "invoke_skill",
            "skill_id": "schedule",
            "text": "今天有什么日程"
        }))
        .unwrap();
        assert_eq!(action.permission(), Some("compose"));
        assert_eq!(
            serde_json::to_value(&action).unwrap(),
            json!({"type":"invoke_skill","skill_id":"schedule","text":"今天有什么日程"})
        );
        // Allowed as part of a voice sequence, including a final follow-up from the target.
        let voice = vec![
            VoiceAction::Speak {
                voice: None,
                text: "早上好".into(),
                expect_reply: None,
            },
            action.clone(),
        ];
        assert!(VoiceAction::validate_sequence(&voice).is_ok());
        assert!(VoiceAction::validate_expanded_sequence(&voice).is_ok());
        // Non-voice responses reject orchestration.
        assert!(VoiceAction::validate_non_voice(&[action]).is_err());
        // Invalid fields.
        for bad in [
            json!({"type":"invoke_skill","skill_id":"","text":"x"}),
            json!({"type":"invoke_skill","skill_id":"bad id","text":"x"}),
            json!({"type":"invoke_skill","skill_id":"rules","text":"  "}),
        ] {
            assert!(serde_json::from_value::<VoiceAction>(bad).is_ok());
        }
        for bad in [
            VoiceAction::InvokeSkill {
                skill_id: String::new(),
                text: "x".into(),
            },
            VoiceAction::InvokeSkill {
                skill_id: "bad id".into(),
                text: "x".into(),
            },
            VoiceAction::InvokeSkill {
                skill_id: "rules".into(),
                text: " ".into(),
            },
        ] {
            assert!(VoiceAction::validate_sequence(&[bad]).is_err());
        }
        // Expanded limit allows more than 16 but rejects more than 32.
        let many = vec![VoiceAction::Pause {}; 20];
        assert!(VoiceAction::validate_sequence(&many).is_err());
        assert!(VoiceAction::validate_expanded_sequence(&many).is_ok());
        let too_many = vec![VoiceAction::Pause {}; 33];
        assert!(VoiceAction::validate_expanded_sequence(&too_many).is_err());
        let http: VoiceAction = serde_json::from_value(json!({
            "type": "http_request",
            "url": "http://example.local/api/switch",
            "headers": {"X-Token": "secret"},
            "body": "{\"input\":\"hdmi1\"}"
        }))
        .unwrap();
        assert_eq!(http.permission(), Some("compose"));
        assert_eq!(
            serde_json::to_value(&http).unwrap(),
            json!({
                "type":"http_request",
                "method":"POST",
                "url":"http://example.local/api/switch",
                "headers":{"X-Token":"secret"},
                "body":"{\"input\":\"hdmi1\"}",
                "retries":0,
                "response_mode":"auto",
                "allow_udp":false
            })
        );
        let delay: VoiceAction = serde_json::from_value(json!({
            "type": "delay",
            "duration_ms": 1500
        }))
        .unwrap();
        assert_eq!(delay.permission(), None);
        assert_eq!(
            serde_json::to_value(&delay).unwrap(),
            json!({"type":"delay","duration_ms":1500})
        );
        assert!(VoiceAction::validate_sequence(&[
            VoiceAction::Speak {
                voice: None,
                text: "稍等".into(),
                expect_reply: None
            },
            delay.clone(),
            http.clone()
        ])
        .is_ok());
        assert!(VoiceAction::validate_sequence(&[VoiceAction::Delay { duration_ms: 0 }]).is_err());
        let too_many_retries: VoiceAction = serde_json::from_value(json!({
            "type": "http_request",
            "url": "http://example.local",
            "retries": 6
        }))
        .unwrap();
        assert!(VoiceAction::validate_sequence(&[too_many_retries]).is_err());
        let ignore: VoiceAction = serde_json::from_value(json!({
            "type":"http_request",
            "url":"http://example.local/api/switch",
            "timeout_ms":3000,
            "response_mode":"ignore",
            "allow_udp":true
        }))
        .unwrap();
        assert!(VoiceAction::validate_sequence(&[ignore]).is_ok());
        assert!(VoiceAction::validate_sequence(&[
            VoiceAction::Speak {
                voice: None,
                text: "打游戏".into(),
                expect_reply: None
            },
            http.clone()
        ])
        .is_ok());
        assert!(VoiceAction::validate_non_voice(&[http.clone()]).is_err());
        for bad in [
            json!({"type":"http_request","method":"TRACE","url":"http://example.local"}),
            json!({"type":"http_request","url":"ftp://example.local/x"}),
            json!({"type":"http_request","url":"http://example.local","headers":{" ": "x"}}),
        ] {
            let action: VoiceAction = serde_json::from_value(bad).unwrap();
            assert!(VoiceAction::validate_sequence(&[action]).is_err());
        }
    }

    #[test]
    fn cron_and_event_wire_contracts() {
        use serde_json::{from_value, json, to_value};
        let empty = json!({"actions":[]});
        assert_eq!(to_value(CronInvokeResponse::default()).unwrap(), empty);
        assert_eq!(to_value(EventInvokeResponse::default()).unwrap(), empty);
        let scheduled = json!({"device_id":"default","actions":[{"type":"speak","text":"提醒"}]});
        assert_eq!(
            to_value(from_value::<CronInvokeResponse>(scheduled.clone()).unwrap()).unwrap(),
            scheduled
        );
        assert!(from_value::<EventInvokeResponse>(scheduled).is_err());
        for invalid in [
            json!({"ok":true}),
            json!({"actions":[],"handled":true}),
            json!({"actions":[],"continue_session":true}),
            json!({"actions":[],"force":true}),
        ] {
            assert!(from_value::<CronInvokeResponse>(invalid.clone()).is_err());
            assert!(from_value::<EventInvokeResponse>(invalid).is_err());
        }
    }

    #[test]
    fn reject_authority_and_old_reply_fields() {
        assert!(
            serde_json::from_str::<VoiceInvokeResponse>(r#"{"handled":true,"reply":"old"}"#)
                .is_err()
        );
        assert!(serde_json::from_str::<ActionRequest>(
            r#"{"device_id":"d","actions":[{"type":"pause"}],"force":true}"#
        )
        .is_err());
    }

    #[test]
    fn audio_session_control_messages_roundtrip() {
        use serde_json::json;
        let start = AudioSessionServerMessage::SessionStart {
            session_id: "as-1".into(),
            device_id: "dev-1".into(),
            dialog_id: Some("dlg-1".into()),
            duplex: AudioDuplex::Half,
            input: AudioStreamFormat {
                sample_rate: 16_000,
                channels: 1,
                format: "S16_LE".into(),
            },
            output: AudioStreamFormat {
                sample_rate: 24_000,
                channels: 1,
                format: "S16_LE".into(),
            },
        };
        let value = serde_json::to_value(&start).unwrap();
        assert_eq!(value["type"], "session.start");
        assert_eq!(value["duplex"], "half");
        assert_eq!(value["input"]["sample_rate"], 16_000);
        assert_eq!(
            serde_json::from_value::<AudioSessionServerMessage>(value).unwrap(),
            start
        );

        let changed = AudioSessionServerMessage::SessionDuplexChanged {
            session_id: "as-1".into(),
            duplex: AudioDuplex::Half,
            reason: Some("server_aec_unavailable".into()),
        };
        let changed_value = serde_json::to_value(&changed).unwrap();
        assert_eq!(changed_value["type"], "session.duplex_changed");
        assert_eq!(changed_value["duplex"], "half");
        assert_eq!(changed_value["reason"], "server_aec_unavailable");
        assert_eq!(
            serde_json::from_value::<AudioSessionServerMessage>(changed_value).unwrap(),
            changed
        );

        let config: AudioSessionClientMessage = serde_json::from_value(json!({
            "type": "audio.output.config",
            "sample_rate": 24000,
            "channels": 1,
            "format": "S16_LE"
        }))
        .unwrap();
        assert_eq!(
            config,
            AudioSessionClientMessage::OutputConfig {
                sample_rate: 24_000,
                channels: 1,
                format: "S16_LE".into(),
            }
        );
        for raw in [
            json!({"type": "audio.output.done"}),
            json!({"type": "playback.done"}),
        ] {
            assert_eq!(
                serde_json::from_value::<AudioSessionClientMessage>(raw).unwrap(),
                AudioSessionClientMessage::OutputDone
            );
        }
        for raw in [
            json!({"type": "audio.output.cancel"}),
            json!({"type": "playback.cancel"}),
        ] {
            assert_eq!(
                serde_json::from_value::<AudioSessionClientMessage>(raw).unwrap(),
                AudioSessionClientMessage::OutputCancel
            );
        }
        for raw in [
            json!({"type": "session.end"}),
            json!({"type": "session.stop"}),
        ] {
            assert_eq!(
                serde_json::from_value::<AudioSessionClientMessage>(raw).unwrap(),
                AudioSessionClientMessage::SessionEnd
            );
        }
        assert_eq!(
            serde_json::from_value::<AudioSessionClientMessage>(
                json!({"type": "error", "message": "boom"})
            )
            .unwrap(),
            AudioSessionClientMessage::Error {
                message: "boom".into(),
            }
        );
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaResponse {
    pub actions: Vec<VoiceAction>,
}

impl VoiceInvokeResponse {
    pub fn reply_options(&self) -> Option<&ExpectReply> {
        self.actions.last().and_then(VoiceAction::reply_options)
    }

    pub fn transcript(&self) -> String {
        self.actions
            .iter()
            .filter_map(|step| {
                if let VoiceAction::Speak { text, .. } = step {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn sequence(actions: Vec<VoiceAction>) -> Result<Self, &'static str> {
        VoiceAction::validate_sequence(&actions)?;
        Ok(Self {
            handled: true,
            actions,
        })
    }

    pub fn from_source(source: AudioSource) -> Self {
        Self {
            handled: true,
            actions: vec![VoiceAction::Audio {
                source,
                expect_reply: None,
            }],
        }
    }
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            handled: true,
            actions: vec![VoiceAction::Speak {
                voice: None,
                text: text.into(),
                expect_reply: None,
            }],
        }
    }
    pub fn optional_text(text: Option<String>) -> Self {
        text.filter(|s| !s.trim().is_empty())
            .map(Self::text)
            .unwrap_or_else(|| Self {
                handled: true,
                ..Self::default()
            })
    }
}
