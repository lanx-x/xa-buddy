use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

pub const PROTOCOL_VERSION: u8 = 1;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub const PCM_FRAME_MAGIC: [u8; 2] = [0x58, 0x41]; // "XA"
pub const PCM_FRAME_TYPE_AUDIO: u8 = 0x01;
pub const PCM_HEADER_LEN: usize = 8;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("binary frame too short: expected at least {PCM_HEADER_LEN} bytes, got {0}")]
    FrameTooShort(usize),
    #[error("invalid binary frame magic: {0:?}")]
    InvalidMagic([u8; 2]),
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),
    #[error("unknown binary frame type: {0}")]
    UnknownFrameType(u8),
    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

pub use xa_speaker_types::*;

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreemptCounts {
    pub speech: u32,
    pub display: u32,
    pub other: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceInfo {
    pub device_id: String,
    #[serde(default)]
    pub vendor: String,
    pub model: String,
    pub hostname: String,
    #[serde(default)]
    pub agent_arch: String,
    pub agent_version: String,
    #[serde(default)]
    pub speaker_caps: SpeakerCapabilities,
    #[serde(default)]
    pub sn: Option<String>,
    #[serde(default)]
    pub firmware_version: Option<String>,
    #[serde(default)]
    pub mic_muted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo_probe: Option<EchoProbeSummary>,
}

/// Diagnostic summary of the speaker's echo-reference capability probe.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum EchoProbeSummary {
    NotProbed,
    NotConfigured,
    Passed {
        frames: usize,
        /// RMS * 10 (tenths of an i16 unit) to preserve `Eq`.
        mic_rms_x10: u32,
        reference_rms_x10: u32,
        /// Normalized correlation * 1000 (permille).
        max_correlation_x1000: u32,
        best_lag_samples: i32,
    },
    Busy {
        reason: String,
    },
    Unsupported {
        reason: String,
    },
    RecoveryRequired {
        reason: String,
    },
}

// ============================================================================
// 2. WebSocket JSON Control & Event Envelope
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Envelope<T> {
    pub msg_id: String,
    pub ts_ms: u64,
    #[serde(flatten)]
    pub body: T,
}

impl<T> Envelope<T> {
    pub fn new(body: T, ts_ms: u64) -> Self {
        Self {
            msg_id: Uuid::new_v4().to_string(),
            ts_ms,
            body,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DialogPhase {
    Started,
    Finished,
}

/// Canonical wire format for echo-referenced microphone uplinks sent to
/// `xa-server` for server-side AEC3: 16 kHz, 2-channel `S16_LE`, with
/// channel 0 carrying the microphone signal and channel 1 carrying the
/// hardware-synchronized playback reference.
pub const ECHO_REF_SAMPLE_RATE: u32 = 16_000;
pub const ECHO_REF_CHANNELS: u8 = 2;
pub const ECHO_REF_FORMAT: &str = "S16_LE";
pub const ECHO_REF_MIC_CHANNEL: u8 = 0;
pub const ECHO_REF_REFERENCE_CHANNEL: u8 = 1;

/// Returns `true` when an `AudioUplinkStart` header conforms to the canonical
/// echo-reference wire contract (`16 kHz`, `2ch`, `S16_LE`, `s32_shift == 0`).
pub fn is_canonical_echo_reference_format(
    sample_rate: u32,
    channels: u8,
    format: &str,
    s32_shift: u8,
) -> bool {
    sample_rate == ECHO_REF_SAMPLE_RATE
        && channels == ECHO_REF_CHANNELS
        && format.eq_ignore_ascii_case(ECHO_REF_FORMAT)
        && s32_shift == 0
}

/// AEC tuning metadata for an uplink PCM stream that conforms to the canonical
/// echo-reference wire contract (`16 kHz`, `2ch`, `S16_LE`, channel 0 = mic,
/// channel 1 = hardware-synchronized playback reference).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EchoReferenceSpec {
    /// Optional post-AEC microphone gain in dB (0 = unity; e.g. 24 dB for raw
    /// unamplified MEMS microphones such as LX06).
    #[serde(default)]
    pub mic_gain_db: i8,
    /// Optional render power gain compensation in dB when hardware loopback is
    /// post-volume (0 = unity; e.g. 10 dB on LX06).
    #[serde(default)]
    pub render_gain_db: i8,
}

/// Authoritative binding returned in `CommandAck` when `AudioCaptureStart`
/// succeeds, identifying the exact uplink stream and echo-reference mode that
/// `xa-server` must bind and verify before starting a realtime audio session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioCaptureStarted {
    pub session_id: String,
    pub stream_id: u32,
    pub effective_duplex: AudioDuplex,
    #[serde(default)]
    pub echo_reference: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum AgentMessage {
    Hello(DeviceInfo),
    /// Reports updated runtime capabilities (for example after activation-time
    /// echo-reference probing completes or retries).
    CapabilitiesUpdated {
        speaker_caps: SpeakerCapabilities,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        echo_probe: Option<EchoProbeSummary>,
    },
    /// Reports a live change in the speaker's hardware microphone mute switch.
    MicState {
        muted: bool,
    },
    VoiceCommand {
        dialog_id: String,
        text: String,
        #[serde(default)]
        voiceprint_name: String,
        #[serde(default)]
        wake_word: Option<String>,
        #[serde(default)]
        target_skill: Option<String>,
    },
    PlaybackState {
        playback_id: Option<String>,
        status: PlaybackStatus,
        event: PlaybackEvent,
        #[serde(default)]
        position_ms: Option<u64>,
        #[serde(default)]
        duration_ms: Option<u64>,
    },
    /// Lifecycle signal for speaker dialogs (including unmatched factory dialogs).
    DialogEvent {
        dialog_id: String,
        phase: DialogPhase,
        #[serde(default)]
        is_factory: bool,
        #[serde(default)]
        estimated_tts_ms: Option<u64>,
    },
    /// Notifies server that official speaker firmware started persistent media playback
    /// (e.g. `AudioPlayer.Play` during an unmatched factory dialog).
    FactoryMediaStarted {
        dialog_id: String,
    },
    /// Observability event for edge voice interception / input provider diagnostics.
    PreemptEvent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        counts: Option<PreemptCounts>,
        stage: String,
        #[serde(default)]
        dialog_id: String,
        #[serde(default)]
        namespace: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        detail: String,
    },
    /// Reports the behavior-level voice input mode active on the speaker.
    InputModeStatus {
        mode: VoiceInputMode,
        #[serde(default)]
        detail: String,
    },
    /// Notifies server that speaker started raw PCM microphone uplink.
    AudioUplinkStart {
        stream_id: u32,
        sample_rate: u32,
        channels: u8,
        format: String,
        s32_shift: u8,
        /// Present when the uplink stream carries a hardware-synchronized
        /// playback reference channel for server-side echo cancellation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        echo_reference: Option<EchoReferenceSpec>,
    },
    /// Notifies server that speaker stopped raw PCM microphone uplink.
    AudioUplinkStop {
        stream_id: u32,
    },
    CommandAck {
        reply_to: String,
        ok: bool,
        #[serde(default)]
        error: Option<String>,
        /// Present when acknowledging `AudioCaptureStart` with a concrete
        /// uplink stream binding.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture_started: Option<AudioCaptureStarted>,
        /// Set when a hardware cleanup/rollback failure placed the speaker
        /// into global recovery mode; server must not silently retry or fall
        /// back to another capture mode until standby recovery succeeds.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        recovery_required: bool,
    },
    Ping,
    Pong,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InterruptMode {
    /// Lightweight pause/preempt (e.g., `mphelper pause`).
    Soft,
    /// Full restart of `mico_aivs_lab`.
    Hard,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackAction {
    Play,
    Pause,
    GetStatus,
    SetVolume { volume: u8 },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IndicatorState {
    Idle,
    Listening,
    Thinking,
    Speaking,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct RoutingMeta {
    #[serde(default)]
    pub dialog_id: Option<String>,
    #[serde(default)]
    pub playback_id: Option<String>,
    #[serde(default)]
    pub priority: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum ServerMessage {
    Interrupt {
        #[serde(flatten)]
        meta: RoutingMeta,
        mode: InterruptMode,
    },
    Speak {
        #[serde(flatten)]
        meta: RoutingMeta,
        text: String,
        #[serde(default)]
        interrupt_first: bool,
        /// Optional per-utterance native TTS voice id. Supported only when the
        /// speaker advertises `speaker_caps.native_tts.per_request_voice`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voice: Option<String>,
    },
    PlayUrl {
        #[serde(flatten)]
        meta: RoutingMeta,
        url: String,
        #[serde(default)]
        interrupt_first: bool,
        #[serde(default)]
        seek_ms: Option<u64>,
    },
    PlaybackCtrl {
        action: PlaybackAction,
    },
    SendUdp(UdpDatagram),
    StreamStart {
        #[serde(flatten)]
        meta: RoutingMeta,
        stream_id: u32,
        sample_rate: u32,
        channels: u8,
        /// ALSA format string, e.g., "S16_LE"
        format: String,
        #[serde(default)]
        interrupt_first: bool,
    },
    StreamEnd {
        stream_id: u32,
    },
    StreamCancel {
        stream_id: u32,
    },
    /// Server asks the speaker to start a microphone capture for a bidirectional
    /// audio session. The platform selects capture backend internally and emits
    /// `AudioUplinkStart` / binary frames / `AudioUplinkStop`.
    AudioCaptureStart {
        session_id: String,
        /// Requested duplex mode; absent means the speaker's preferred capability.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duplex: Option<AudioDuplex>,
    },
    /// Server asks the speaker to stop the audio-session capture. If an existing
    /// continuous audio input provider was reused this is a no-op on the speaker.
    AudioCaptureStop {
        session_id: String,
    },
    /// Push active specific skill triggers to `xa-agent` for optional local matching.
    SyncVoiceTriggers {
        #[serde(default)]
        keywords: Vec<String>,
        #[serde(default)]
        regex: Vec<String>,
    },
    /// Enable or disable temporary catch-all voice interception on the speaker
    /// during an active multi-turn skill session.
    SetVoiceCapture {
        active: bool,
    },
    /// Ask the speaker to programmatically open the microphone for a follow-up turn.
    ReopenMic,
    /// Server notifies speaker that it has claimed this dialog turn.
    DialogClaimed {
        dialog_id: String,
    },
    /// Server notifies speaker that this dialog turn has completed.
    DialogFinished {
        dialog_id: String,
        handled: bool,
    },
    /// Select the speaker's behavior-level voice input mode. The agent chooses
    /// concrete capture backends internally and rolls back on failure.
    SetInputMode {
        mode: VoiceInputMode,
    },
    /// Update the speaker's hardware dialog indicator (LED ring / status light / media ducking).
    SetIndicator {
        state: IndicatorState,
    },
    /// Instruct `xa-agent` to download a new binary, verify it, replace itself atomically, and restart.
    SelfUpdate {
        url: String,
        #[serde(default)]
        sha256: Option<String>,
        #[serde(default)]
        version: Option<String>,
    },
    Activate,
    /// Unmount hooks and stop polling, retaining the outbound management connection.
    EnterStandby,
    Ping,
    Pong,
}

// ============================================================================
// 3. WebSocket Binary Frame (Real-Time PCM Audio Stream)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcmFrame {
    pub stream_id: u32,
    pub payload: Vec<u8>,
}

impl PcmFrame {
    pub fn new(stream_id: u32, payload: Vec<u8>) -> Self {
        Self { stream_id, payload }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(PCM_HEADER_LEN + self.payload.len());
        buf.extend_from_slice(&PCM_FRAME_MAGIC);
        buf.push(PROTOCOL_VERSION);
        buf.push(PCM_FRAME_TYPE_AUDIO);
        buf.extend_from_slice(&self.stream_id.to_be_bytes());
        buf.extend_from_slice(&self.payload);
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < PCM_HEADER_LEN {
            return Err(ProtocolError::FrameTooShort(bytes.len()));
        }
        let magic = [bytes[0], bytes[1]];
        if magic != PCM_FRAME_MAGIC {
            return Err(ProtocolError::InvalidMagic(magic));
        }
        let version = bytes[2];
        if version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedVersion(version));
        }
        let frame_type = bytes[3];
        if frame_type != PCM_FRAME_TYPE_AUDIO {
            return Err(ProtocolError::UnknownFrameType(frame_type));
        }
        let stream_id = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let payload = bytes[PCM_HEADER_LEN..].to_vec();
        Ok(Self { stream_id, payload })
    }
}

/// Computes lowercase hex-encoded SHA-256 digest (FIPS 180-4) with zero external dependencies.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_voice_command_roundtrip() {
        let env = Envelope::new(
            AgentMessage::VoiceCommand {
                dialog_id: "dlg-001".to_string(),
                text: "播放音乐".to_string(),
                voiceprint_name: "".to_string(),
                wake_word: None,
                target_skill: None,
            },
            1700000000000,
        );
        let json = serde_json::to_string(&env).unwrap();
        assert!(json.contains("\"kind\":\"voice_command\""));
        let parsed: Envelope<AgentMessage> = serde_json::from_str(&json).unwrap();
        assert_eq!(env, parsed);
    }

    #[test]
    fn server_speak_roundtrip() {
        let env = Envelope::new(
            ServerMessage::Speak {
                meta: RoutingMeta {
                    dialog_id: Some("dlg-001".into()),
                    playback_id: Some("p1".into()),
                    priority: 10,
                },
                text: "你好世界".into(),
                interrupt_first: true,
                voice: Some("XiaoMi_M88".into()),
            },
            1700000000000,
        );
        let json = serde_json::to_string(&env).unwrap();
        assert!(json.contains("\"voice\":\"XiaoMi_M88\""));
        let parsed: Envelope<ServerMessage> = serde_json::from_str(&json).unwrap();
        assert_eq!(env, parsed);
    }

    #[test]
    fn audio_capture_messages_roundtrip() {
        for message in [
            ServerMessage::AudioCaptureStart {
                session_id: "as-1".into(),
                duplex: Some(AudioDuplex::Full),
            },
            ServerMessage::AudioCaptureStop {
                session_id: "as-1".into(),
            },
        ] {
            let env = Envelope::new(message, 1700000000000);
            let json = serde_json::to_string(&env).unwrap();
            let parsed: Envelope<ServerMessage> = serde_json::from_str(&json).unwrap();
            assert_eq!(env, parsed);
        }
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn canonical_echo_reference_contract_and_capabilities_update_roundtrip() {
        assert!(is_canonical_echo_reference_format(16_000, 2, "S16_LE", 0));
        assert!(is_canonical_echo_reference_format(16_000, 2, "s16_le", 0));
        assert!(!is_canonical_echo_reference_format(48_000, 2, "S16_LE", 0));
        assert!(!is_canonical_echo_reference_format(16_000, 1, "S16_LE", 0));
        assert!(!is_canonical_echo_reference_format(16_000, 2, "S32_LE", 16));
        assert!(!is_canonical_echo_reference_format(16_000, 2, "S16_LE", 8));

        let uplink = Envelope::new(
            AgentMessage::AudioUplinkStart {
                stream_id: 1001,
                sample_rate: ECHO_REF_SAMPLE_RATE,
                channels: ECHO_REF_CHANNELS,
                format: ECHO_REF_FORMAT.to_string(),
                s32_shift: 0,
                echo_reference: Some(EchoReferenceSpec {
                    mic_gain_db: 24,
                    render_gain_db: 10,
                }),
            },
            1700000000000,
        );
        let json = serde_json::to_string(&uplink).unwrap();
        let parsed: Envelope<AgentMessage> = serde_json::from_str(&json).unwrap();
        assert_eq!(uplink, parsed);

        let cap_update = Envelope::new(
            AgentMessage::CapabilitiesUpdated {
                speaker_caps: SpeakerCapabilities {
                    audio_session: Some(AudioSessionCapability {
                        duplex: AudioDuplex::Full,
                        echo_reference: true,
                    }),
                    ..Default::default()
                },
                echo_probe: Some(EchoProbeSummary::Passed {
                    frames: 7200,
                    mic_rms_x10: 239,
                    reference_rms_x10: 1528,
                    max_correlation_x1000: 381,
                    best_lag_samples: 43,
                }),
            },
            1700000000001,
        );
        let json = serde_json::to_string(&cap_update).unwrap();
        assert!(json.contains("\"kind\":\"capabilities_updated\""));
        let parsed: Envelope<AgentMessage> = serde_json::from_str(&json).unwrap();
        assert_eq!(cap_update, parsed);

        let ack = Envelope::new(
            AgentMessage::CommandAck {
                reply_to: "req-1".into(),
                ok: true,
                error: None,
                capture_started: Some(AudioCaptureStarted {
                    session_id: "as-1".into(),
                    stream_id: 1007,
                    effective_duplex: AudioDuplex::Full,
                    echo_reference: true,
                }),
                recovery_required: false,
            },
            1700000000002,
        );
        let json = serde_json::to_string(&ack).unwrap();
        assert!(json.contains("\"stream_id\":1007"));
        let parsed: Envelope<AgentMessage> = serde_json::from_str(&json).unwrap();
        assert_eq!(ack, parsed);

        let mic_state = Envelope::new(AgentMessage::MicState { muted: true }, 1700000000003);
        let json = serde_json::to_string(&mic_state).unwrap();
        assert!(json.contains("\"kind\":\"mic_state\""));
        let parsed: Envelope<AgentMessage> = serde_json::from_str(&json).unwrap();
        assert_eq!(mic_state, parsed);
    }

    #[test]
    fn pcm_frame_roundtrip_and_errors() {
        let frame = PcmFrame::new(42, vec![1, 2, 3, 4, 5]);
        let encoded = frame.encode();
        assert_eq!(&encoded[0..2], b"XA");
        let decoded = PcmFrame::decode(&encoded).unwrap();
        assert_eq!(frame, decoded);

        assert!(matches!(
            PcmFrame::decode(&[0x58, 0x41]),
            Err(ProtocolError::FrameTooShort(2))
        ));
        assert!(matches!(
            PcmFrame::decode(&[0x00, 0x00, 1, 1, 0, 0, 0, 1]),
            Err(ProtocolError::InvalidMagic([0, 0]))
        ));
    }
}
