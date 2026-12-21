pub mod agent;
pub mod cloud;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use xa_agent_protocol::{
    AudioCaptureStarted, AudioDuplex, AudioSessionCapability, DeviceInfo, DialogPhase,
    IndicatorState, InterruptMode, PcmFrame, PlaybackAction, PlaybackEvent, PlaybackStatus,
    RoutingMeta, ServerMessage,
};
use xa_speaker_types::BackendKind;

pub use agent::AgentBackend;
pub use cloud::{
    QrLoginSession, QrPollOutcome, XiaomiCloudBackend, XiaomiCloudClient, XiaomiCloudCredentials,
    XiaomiCloudDevice,
};

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("device `{0}` is offline")]
    Offline(String),
    #[error("command timed out after {0}ms")]
    Timeout(u64),
    #[error("agent rejected command: {0}")]
    CommandFailed(String),
    #[error("agent hardware requires recovery: {0}")]
    HardwareRecoveryRequired(String),
    #[error("capability unsupported by this backend: {0}")]
    Unsupported(String),
    #[error("transport error: {0}")]
    Transport(String),
}

pub type BackendResult<T> = Result<T, BackendError>;

/// Stable identity of one underlying transport connection. `NONE` is used by
/// backends that do not maintain a persistent connection (for example cloud).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct ConnectionId(pub u64);

impl ConnectionId {
    pub const NONE: Self = Self(0);

    pub const fn get(self) -> u64 {
        self.0
    }

    pub const fn is_some(self) -> bool {
        self.0 != 0
    }
}

impl std::fmt::Display for ConnectionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Reliable snapshot of the currently active audio uplink on a backend
/// connection. Used to rebuild AudioBus state after a broadcast lag without
/// relying on a potentially dropped `AudioUplinkStart` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UplinkStreamState {
    pub connection_generation: ConnectionId,
    pub stream_generation: u64,
    pub stream_id: u32,
    pub sample_rate: u32,
    pub channels: u8,
    pub format: String,
    pub s32_shift: u8,
    pub echo_reference: Option<xa_agent_protocol::EchoReferenceSpec>,
}

/// Versioned snapshot of the uplink stream lifecycle on one connection.
/// `revision` increments monotonically on every `AudioUplinkStart` and
/// `AudioUplinkStop`, ensuring an older `active: None` snapshot can never
/// erase a newer stream during concurrent reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UplinkSnapshot {
    pub connection_generation: ConnectionId,
    pub revision: u64,
    pub active: Option<UplinkStreamState>,
}

/// Atomic snapshot of a backend's connectivity and currently active uplink.
/// Backends that own a transport connection must produce all fields under one
/// lock so callers cannot mix a connection generation with an uplink from a
/// replacement connection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BackendBindingSnapshot {
    pub connection: ConnectionId,
    pub online: bool,
    pub uplink: UplinkSnapshot,
}

/// Static behavioral capabilities of a backend driver. This is separate from
/// `SpeakerCapabilities` (which describes hardware capabilities reported by a
/// connected speaker): these flags tell the server which lifecycle and
/// orchestration semantics the transport protocol itself provides.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackendCapabilities {
    /// Maintains a persistent transport connection with a non-NONE
    /// `ConnectionId` and tracks online/offline transitions.
    pub persistent_session: bool,
    /// Requires an explicit server-driven `activate` call after connecting.
    pub managed_activation: bool,
    /// Accepts server-pushed voice preempt triggers (`sync_voice_triggers`).
    pub voice_triggers: bool,
    /// Supports switching microphone input mode (`set_input_mode`).
    pub input_mode_control: bool,
    /// `speak()` acknowledges before playback completes, so the server must
    /// estimate TTS duration before sequencing or resuming background media.
    pub async_speak_completion: bool,
    /// Reply commands during an active dialog must set `interrupt_first`
    /// because the backend does not stop prior playback automatically.
    pub explicit_reply_interrupt: bool,
    /// Unhandled factory dialogs are tracked with a timing window and
    /// interrupt foreground playback instead of a local dialog lifecycle.
    pub factory_dialog_window: bool,
}

impl BackendCapabilities {
    pub const NONE: Self = Self {
        persistent_session: false,
        managed_activation: false,
        voice_triggers: false,
        input_mode_control: false,
        async_speak_completion: false,
        explicit_reply_interrupt: false,
        factory_dialog_window: false,
    };

    pub const fn agent() -> Self {
        Self {
            persistent_session: true,
            managed_activation: true,
            voice_triggers: true,
            input_mode_control: true,
            async_speak_completion: false,
            explicit_reply_interrupt: false,
            factory_dialog_window: false,
        }
    }

    pub const fn cloud() -> Self {
        Self {
            persistent_session: false,
            managed_activation: false,
            voice_triggers: false,
            input_mode_control: false,
            async_speak_completion: true,
            explicit_reply_interrupt: true,
            factory_dialog_window: true,
        }
    }
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    Connected {
        source: BackendKind,
        device_id: String,
        info: DeviceInfo,
        connection_generation: ConnectionId,
    },
    CapabilitiesUpdated {
        device_id: String,
        speaker_caps: xa_agent_protocol::SpeakerCapabilities,
        echo_probe: Option<xa_agent_protocol::EchoProbeSummary>,
    },
    MicState {
        device_id: String,
        muted: bool,
    },
    Disconnected {
        source: BackendKind,
        device_id: String,
        connection_generation: ConnectionId,
    },
    VoiceCommand {
        device_id: String,
        dialog_id: String,
        text: String,
        voiceprint_name: String,
        wake_word: Option<String>,
        target_skill: Option<String>,
    },
    PlaybackState {
        playback_id: Option<String>,
        device_id: String,
        status: PlaybackStatus,
        event: PlaybackEvent,
        position_ms: Option<u64>,
        duration_ms: Option<u64>,
    },
    DialogEvent {
        device_id: String,
        dialog_id: String,
        phase: DialogPhase,
        is_factory: bool,
        estimated_tts_ms: Option<u64>,
    },
    FactoryMediaStarted {
        device_id: String,
        dialog_id: String,
    },
    PreemptEvent {
        counts: Option<xa_agent_protocol::PreemptCounts>,
        device_id: String,
        stage: String,
        dialog_id: String,
        namespace: String,
        name: String,
        detail: String,
    },
    InputModeStatus {
        device_id: String,
        mode: xa_speaker_types::VoiceInputMode,
        detail: String,
    },
    AudioUplinkStart {
        device_id: String,
        connection_generation: ConnectionId,
        uplink_revision: u64,
        stream_generation: u64,
        stream_id: u32,
        sample_rate: u32,
        channels: u8,
        format: String,
        s32_shift: u8,
        echo_reference: Option<xa_agent_protocol::EchoReferenceSpec>,
    },
    AudioUplinkFrame {
        device_id: String,
        connection_generation: ConnectionId,
        stream_generation: u64,
        stream_id: u32,
        payload: Vec<u8>,
    },
    AudioUplinkStop {
        device_id: String,
        connection_generation: ConnectionId,
        uplink_revision: u64,
        stream_generation: u64,
        stream_id: u32,
    },
}

#[derive(Debug, Clone)]
pub struct SpeakCmd {
    pub text: String,
    /// Optional per-utterance native TTS voice id.
    pub voice: Option<String>,
    pub meta: RoutingMeta,
    pub interrupt_first: bool,
}

#[derive(Debug, Clone)]
pub struct PlayUrlCmd {
    pub url: String,
    pub meta: RoutingMeta,
    pub interrupt_first: bool,
    pub seek_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct PcmStreamParams {
    pub sample_rate: u32,
    pub channels: u8,
    pub format: String,
    pub meta: RoutingMeta,
    pub interrupt_first: bool,
}

#[derive(Debug)]
pub(crate) enum OutboundFrame {
    Text(String),
    Binary(Vec<u8>),
}

const PCM_STREAM_FINISH_TIMEOUT: Duration = Duration::from_secs(15);
const PCM_STREAM_CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) type PendingAcks =
    Arc<Mutex<HashMap<String, oneshot::Sender<BackendResult<Option<AudioCaptureStarted>>>>>>;

struct StreamAckGuard {
    pending_acks: PendingAcks,
    msg_id: String,
}

impl Drop for StreamAckGuard {
    fn drop(&mut self) {
        let mut pending = self.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
        pending.remove(&self.msg_id);
    }
}

/// Active PCM audio stream handle writing raw PCM chunks to a speaker backend.
pub struct PcmStreamHandle {
    stream_id: u32,
    out_tx: mpsc::Sender<OutboundFrame>,
    pending_acks: PendingAcks,
    closed: bool,
}

impl PcmStreamHandle {
    pub(crate) fn new(
        stream_id: u32,
        out_tx: mpsc::Sender<OutboundFrame>,
        pending_acks: PendingAcks,
    ) -> Self {
        Self {
            stream_id,
            out_tx,
            pending_acks,
            closed: false,
        }
    }

    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    /// Creates a handle whose transport is already closed. Used by server-side
    /// tests to simulate an unacknowledged stream release without a backend.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn detached_for_test(stream_id: u32) -> Self {
        let (out_tx, out_rx) = mpsc::channel(1);
        drop(out_rx);
        Self::new(
            stream_id,
            out_tx,
            Arc::new(Mutex::new(HashMap::new())),
        )
    }

    pub async fn write_chunk(&self, pcm_bytes: Vec<u8>) -> BackendResult<()> {
        let encoded = PcmFrame::new(self.stream_id, pcm_bytes).encode();
        self.out_tx
            .send(OutboundFrame::Binary(encoded))
            .await
            .map_err(|_| BackendError::Transport("stream session closed".into()))
    }

    async fn request_ack(
        &self,
        body: ServerMessage,
        timeout: Duration,
    ) -> BackendResult<()> {
        let env = xa_agent_protocol::Envelope::new(body, xa_agent_protocol::now_ms());
        let msg_id = env.msg_id.clone();
        let json = serde_json::to_string(&env)
            .map_err(|e| BackendError::Transport(format!("serialize stream command: {e}")))?;
        let (ack_tx, ack_rx) = oneshot::channel();
        self.pending_acks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(msg_id.clone(), ack_tx);
        let _guard = StreamAckGuard {
            pending_acks: self.pending_acks.clone(),
            msg_id,
        };
        self.out_tx
            .send(OutboundFrame::Text(json))
            .await
            .map_err(|_| BackendError::Transport("stream session closed".into()))?;
        match tokio::time::timeout(timeout, ack_rx).await {
            Ok(Ok(result)) => result.map(|_| ()),
            Ok(Err(_)) => Err(BackendError::Transport(
                "stream command waiter dropped".into(),
            )),
            Err(_) => Err(BackendError::Timeout(timeout.as_millis() as u64)),
        }
    }

    /// Ends the stream and waits for the agent to confirm that playback drained.
    /// A failed drain is followed by a confirmed cancel attempt; either way the
    /// caller never observes a clean release unless the agent acknowledged it.
    pub async fn finish(&mut self) -> BackendResult<()> {
        let result = self
            .request_ack(
                ServerMessage::StreamEnd {
                    stream_id: self.stream_id,
                },
                PCM_STREAM_FINISH_TIMEOUT,
            )
            .await;
        if result.is_ok() {
            self.closed = true;
            return Ok(());
        }
        let cancel = self
            .request_ack(
                ServerMessage::StreamCancel {
                    stream_id: self.stream_id,
                },
                PCM_STREAM_CANCEL_TIMEOUT,
            )
            .await;
        self.closed = true;
        match cancel {
            Ok(()) => result,
            Err(cancel_err) => Err(BackendError::Transport(format!(
                "stream finish failed ({}) and cancel failed: {cancel_err}",
                result.err().map(|e| e.to_string()).unwrap_or_default()
            ))),
        }
    }

    pub async fn cancel(&mut self) -> BackendResult<()> {
        let result = self
            .request_ack(
                ServerMessage::StreamCancel {
                    stream_id: self.stream_id,
                },
                PCM_STREAM_CANCEL_TIMEOUT,
            )
            .await;
        // The cancel command was sent (unless serialization failed); avoid a
        // duplicate best-effort cancel from Drop after an attempted release.
        self.closed = true;
        result
    }
}

impl Drop for PcmStreamHandle {
    fn drop(&mut self) {
        if !self.closed {
            send_stream_cancel(&self.out_tx, self.stream_id);
        }
    }
}

/// Best-effort StreamCancel used by stream handles and pending stream-start
/// guards when the start command was already sent to the agent.
pub(crate) fn send_stream_cancel(out_tx: &mpsc::Sender<OutboundFrame>, stream_id: u32) {
    let env = xa_agent_protocol::Envelope::new(
        ServerMessage::StreamCancel { stream_id },
        xa_agent_protocol::now_ms(),
    );
    if let Ok(json) = serde_json::to_string(&env) {
        if let Err(mpsc::error::TrySendError::Full(frame)) =
            out_tx.try_send(OutboundFrame::Text(json))
        {
            let tx = out_tx.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = tx.send(frame).await;
                });
            }
        }
    }
}

/// Connection-bound realtime audio capability. A handle returned by
/// [`SpeakerBackend::acquire_realtime_endpoint`] is permanently bound to one
/// transport connection and one Hello-completed capability snapshot. Realtime
/// session tasks only depend on this handle, never on the dynamic device
/// backend object, so reconnect races cannot redirect session commands to a
/// replacement connection.
#[async_trait]
pub trait RealtimeAudioEndpoint: Send + Sync {
    fn connection_id(&self) -> ConnectionId;
    fn device_id(&self) -> &str;
    fn capabilities(&self) -> AudioSessionCapability;
    fn is_connected(&self) -> bool;
    /// Becomes `true` once the bound connection is closed or replaced.
    fn closed(&self) -> tokio::sync::watch::Receiver<bool>;

    async fn audio_capture_start(
        &self,
        session_id: &str,
        duplex: Option<AudioDuplex>,
    ) -> BackendResult<AudioCaptureStarted>;
    async fn audio_capture_stop(&self, session_id: &str) -> BackendResult<()>;
    async fn open_pcm_stream(&self, params: PcmStreamParams) -> BackendResult<PcmStreamHandle>;
    async fn set_indicator(&self, state: IndicatorState) -> BackendResult<()>;
    async fn playback_ctrl(&self, action: PlaybackAction) -> BackendResult<()>;
    /// Proactively tears down ONLY this endpoint's bound connection when
    /// hardware cleanup outcome is uncertain or requires recovery, forcing the
    /// agent through disconnect cleanup + reconnect reconciliation.
    fn force_reconnect(&self, _reason: &str) {}
}

#[async_trait]
pub trait SpeakerBackend: Send + Sync {
    fn device_id(&self) -> &str;
    fn mode(&self) -> BackendKind;
    /// Static behavioral capabilities of this backend implementation. Upper
    /// layers must branch on these flags instead of matching `mode()`.
    fn backend_capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::NONE
    }
    async fn activate(&self) -> BackendResult<()> {
        Err(BackendError::Unsupported("activate".into()))
    }
    fn is_online(&self) -> bool;
    /// Current underlying transport connection, or `ConnectionId::NONE` for
    /// backends without persistent sessions.
    fn connection_id(&self) -> ConnectionId {
        ConnectionId::NONE
    }
    /// Atomsically acquires the connection-bound realtime audio capability.
    /// Implementations must fail when the device is offline or the current
    /// connection has not finished its Hello handshake. Returning `Ok(None)`
    /// means the backend does not support realtime audio sessions.
    fn acquire_realtime_endpoint(&self) -> BackendResult<Option<Arc<dyn RealtimeAudioEndpoint>>> {
        Ok(None)
    }
    /// Authoritative snapshot of the currently active audio uplink stream for
    /// this backend's current connection, if any.
    fn current_uplink(&self) -> Option<UplinkStreamState> {
        None
    }
    /// Atomically reads connection identity, online state and active uplink.
    /// Transport-backed implementations override this; the default derives a
    /// snapshot for simple backends without a persistent session.
    fn binding_snapshot(&self) -> BackendBindingSnapshot {
        let connection = self.connection_id();
        let active = self.current_uplink();
        let revision = u64::from(active.is_some());
        BackendBindingSnapshot {
            connection,
            online: self.is_online(),
            uplink: UplinkSnapshot {
                connection_generation: connection,
                revision,
                active,
            },
        }
    }
    fn device_info(&self) -> Option<DeviceInfo>;
    fn playback_status(&self) -> PlaybackStatus;
    fn volume(&self) -> Option<u8> {
        None
    }

    async fn speak(&self, cmd: SpeakCmd) -> BackendResult<()>;
    async fn play_url(&self, cmd: PlayUrlCmd) -> BackendResult<()>;
    async fn interrupt(&self, dialog_id: Option<String>, mode: InterruptMode) -> BackendResult<()>;
    async fn playback_ctrl(&self, action: PlaybackAction) -> BackendResult<()>;
    async fn send_udp(&self, _packet: xa_speaker_types::UdpDatagram) -> BackendResult<()> {
        Err(BackendError::Unsupported("send_udp".into()))
    }
    async fn open_pcm_stream(&self, params: PcmStreamParams) -> BackendResult<PcmStreamHandle>;

    /// Ask the speaker to start microphone capture for a bidirectional audio session.
    async fn audio_capture_start(
        &self,
        _session_id: &str,
        _duplex: Option<xa_agent_protocol::AudioDuplex>,
    ) -> BackendResult<AudioCaptureStarted> {
        Err(BackendError::Unsupported("audio_capture".into()))
    }

    /// Ask the speaker to stop audio-session microphone capture.
    async fn audio_capture_stop(&self, _session_id: &str) -> BackendResult<()> {
        Ok(())
    }
    async fn sync_voice_triggers(
        &self,
        _keywords: Vec<String>,
        _regex: Vec<String>,
    ) -> BackendResult<()> {
        Ok(())
    }
    async fn set_voice_capture(&self, _active: bool) -> BackendResult<()> {
        Ok(())
    }
    async fn reopen_mic(&self) -> BackendResult<()> {
        Err(BackendError::Unsupported("reopen_mic".into()))
    }
    async fn dialog_claimed(&self, _dialog_id: String) -> BackendResult<()> {
        Ok(())
    }
    async fn dialog_finished(&self, _dialog_id: String, _handled: bool) -> BackendResult<()> {
        Ok(())
    }
    async fn set_input_mode(&self, _mode: xa_speaker_types::VoiceInputMode) -> BackendResult<()> {
        Ok(())
    }
    async fn set_indicator(&self, _state: xa_agent_protocol::IndicatorState) -> BackendResult<()> {
        Ok(())
    }
    async fn self_update(
        &self,
        _url: String,
        _sha256: Option<String>,
        _version: Option<String>,
    ) -> BackendResult<()> {
        Err(BackendError::Unsupported(
            "self_update is only supported by agent backends".into(),
        ))
    }
    async fn enter_standby(&self) -> BackendResult<()> {
        Ok(())
    }
    fn shutdown(&self);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_capability_presets_describe_driver_semantics() {
        let agent = BackendCapabilities::agent();
        assert!(agent.persistent_session);
        assert!(agent.managed_activation);
        assert!(agent.voice_triggers);
        assert!(agent.input_mode_control);
        assert!(!agent.async_speak_completion);
        assert!(!agent.explicit_reply_interrupt);
        assert!(!agent.factory_dialog_window);

        let cloud = BackendCapabilities::cloud();
        assert!(!cloud.persistent_session);
        assert!(!cloud.managed_activation);
        assert!(cloud.async_speak_completion);
        assert!(cloud.explicit_reply_interrupt);
        assert!(cloud.factory_dialog_window);

        assert_eq!(BackendCapabilities::default(), BackendCapabilities::NONE);
    }

    #[tokio::test]
    async fn pcm_stream_finish_waits_for_agent_ack() {
        let (out_tx, mut out_rx) = mpsc::channel(4);
        let pending_acks: PendingAcks = Arc::new(Mutex::new(HashMap::new()));
        let mut handle = PcmStreamHandle::new(7, out_tx, pending_acks.clone());
        let finish = tokio::spawn(async move { handle.finish().await });

        let frame = out_rx.recv().await.expect("stream_end frame");
        let OutboundFrame::Text(json) = frame else {
            panic!("expected text stream_end frame");
        };
        let env: xa_agent_protocol::Envelope<ServerMessage> = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            env.body,
            ServerMessage::StreamEnd { stream_id: 7 }
        ));
        tokio::task::yield_now().await;
        assert!(!finish.is_finished(), "finish returned before ack");

        let ack = pending_acks
            .lock()
            .unwrap()
            .remove(&env.msg_id)
            .expect("pending ack waiter");
        ack.send(Ok(None)).unwrap();
        finish.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn pcm_stream_cancel_waits_for_agent_ack() {
        let (out_tx, mut out_rx) = mpsc::channel(4);
        let pending_acks: PendingAcks = Arc::new(Mutex::new(HashMap::new()));
        let mut handle = PcmStreamHandle::new(11, out_tx, pending_acks.clone());
        let cancel = tokio::spawn(async move { handle.cancel().await });

        let frame = out_rx.recv().await.expect("stream_cancel frame");
        let OutboundFrame::Text(json) = frame else {
            panic!("expected text stream_cancel frame");
        };
        let env: xa_agent_protocol::Envelope<ServerMessage> = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            env.body,
            ServerMessage::StreamCancel { stream_id: 11 }
        ));
        tokio::task::yield_now().await;
        assert!(!cancel.is_finished(), "cancel returned before ack");

        let ack = pending_acks
            .lock()
            .unwrap()
            .remove(&env.msg_id)
            .expect("pending ack waiter");
        ack.send(Ok(None)).unwrap();
        cancel.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn dropping_unfinished_pcm_stream_sends_cancel() {
        let (out_tx, mut out_rx) = mpsc::channel(4);
        let pending_acks: PendingAcks = Arc::new(Mutex::new(HashMap::new()));
        let handle = PcmStreamHandle::new(9, out_tx, pending_acks);
        drop(handle);
        let frame = out_rx.recv().await.expect("stream_cancel frame");
        let OutboundFrame::Text(json) = frame else {
            panic!("expected text stream_cancel frame");
        };
        let env: xa_agent_protocol::Envelope<ServerMessage> = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            env.body,
            ServerMessage::StreamCancel { stream_id: 9 }
        ));
    }
}
