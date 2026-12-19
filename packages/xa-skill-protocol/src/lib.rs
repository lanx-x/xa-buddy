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

/// Ordered speaker operations for one voice turn. The server binds each source before execution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum VoiceAction {
    Speak {
        text: String,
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
        Ok(())
    }

    pub fn permission(&self) -> Option<&'static str> {
        match self {
            Self::Speak { .. } | Self::Audio { .. } => None,
            Self::PlayMedia { .. } => Some("play_media"),
            Self::SendUdp { .. } => Some("send_udp"),
            Self::SetVolume { .. } => Some("set_volume"),
            Self::Pause {} | Self::Resume {} | Self::Stop {} => Some("media_control"),
        }
    }
    pub fn validate_sequence(actions: &[Self]) -> Result<(), &'static str> {
        if !(1..=16).contains(&actions.len()) {
            return Err("需要 1 至 16 个动作");
        }
        for (i, action) in actions.iter().enumerate() {
            if action.reply_options().is_some() && i + 1 != actions.len() {
                return Err("请求追问的动作必须放在最后");
            }
            match action {
                Self::Speak { text, .. } if text.trim().is_empty() => {
                    return Err("播报文字不能为空")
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
        assert_eq!(
            serde_json::from_value::<AudioSource>(json).unwrap(),
            source
        );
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
