use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::ws::{Message as AxumWsMsg, WebSocket as AxumWebSocket};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{debug, warn};
use xa_agent_protocol::{
    now_ms, AgentMessage, AudioCaptureStarted, AudioDuplex, AudioSessionCapability, DeviceInfo,
    Envelope, IndicatorState, InterruptMode, PlaybackAction, PlaybackStatus, RoutingMeta,
    ServerMessage,
};
use crate::{BackendBindingSnapshot, PendingAcks, UplinkSnapshot, UplinkStreamState};
use xa_speaker_types::BackendKind;

use crate::{
    send_stream_cancel, BackendCapabilities, BackendError, BackendEvent, BackendResult,
    ConnectionId, OutboundFrame, PcmStreamHandle, PcmStreamParams, PlayUrlCmd,
    RealtimeAudioEndpoint, SpeakCmd, SpeakerBackend,
};

const PING_INTERVAL: Duration = Duration::from_secs(25);
const IDLE_TIMEOUT: Duration = Duration::from_secs(75);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_ACK_TIMEOUT: Duration = Duration::from_secs(15);
const STANDBY_ACK_TIMEOUT: Duration = Duration::from_secs(15);
const SPEAK_ACK_TIMEOUT: Duration = Duration::from_secs(45);
const OUTBOUND_QUEUE_CAP: usize = 128;

static NEXT_STREAM_ID: AtomicU32 = AtomicU32::new(1000);
static NEXT_SESSION_GEN: AtomicU64 = AtomicU64::new(1);
static NEXT_UPLINK_STREAM_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct ActiveSession {
    gen: u64,
    out_tx: mpsc::Sender<OutboundFrame>,
    cancel_tx: watch::Sender<bool>,
    pending_acks: PendingAcks,
    device_info: Arc<RwLock<Option<DeviceInfo>>>,
    uplink: Arc<RwLock<UplinkSnapshot>>,
}

struct AgentShared {
    device_id: String,

    mode: BackendKind,
    online: AtomicBool,
    shut_down: AtomicBool,
    device_info: RwLock<Option<DeviceInfo>>,
    playback_status: RwLock<PlaybackStatus>,
    volume: RwLock<Option<u8>>,
    session: Mutex<Option<ActiveSession>>,
    event_tx: broadcast::Sender<BackendEvent>,
}

impl AgentShared {
    fn current_session(&self) -> BackendResult<ActiveSession> {
        let guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .clone()
            .ok_or_else(|| BackendError::Offline(self.device_id.clone()))
    }

    fn binding_snapshot(&self) -> BackendBindingSnapshot {
        let guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = guard.as_ref() else {
            return BackendBindingSnapshot::default();
        };
        let connection = ConnectionId(session.gen);
        let online = self.online.load(Ordering::Acquire);
        let uplink = if online {
            let mut snap = session
                .uplink
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            snap.connection_generation = connection;
            snap.active = snap
                .active
                .filter(|state| state.connection_generation == connection);
            snap
        } else {
            UplinkSnapshot {
                connection_generation: connection,
                revision: 0,
                active: None,
            }
        };
        BackendBindingSnapshot {
            connection,
            online,
            uplink,
        }
    }

    fn current_uplink(&self) -> Option<UplinkStreamState> {
        self.binding_snapshot().uplink.active
    }

    fn install_session(
        &self,
        gen: u64,
        out_tx: mpsc::Sender<OutboundFrame>,
        cancel_tx: watch::Sender<bool>,
    ) -> Option<ActiveSession> {
        let new_sess = ActiveSession {
            gen,
            out_tx,
            cancel_tx,
            pending_acks: Arc::new(Mutex::new(HashMap::new())),
            device_info: Arc::new(RwLock::new(None)),
            uplink: Arc::new(RwLock::new(UplinkSnapshot {
                connection_generation: ConnectionId(gen),
                revision: 0,
                active: None,
            })),
        };
        let prev = {
            let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
            if self.shut_down.load(Ordering::Acquire) {
                return None;
            }
            let old = guard.replace(new_sess.clone());
            self.online.store(false, Ordering::Release);
            *self.device_info.write().unwrap_or_else(|e| e.into_inner()) = None;
            old
        };
        if let Some(old) = prev {
            let _ = old.cancel_tx.send(true);
            let mut pending = old.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(BackendError::Offline(self.device_id.clone())));
            }
            // The old socket is replaced before it can run its own offline
            // cleanup. Notify the server so device lifecycle state is reset
            // before the replacement connection becomes usable.
            let _ = self.event_tx.send(BackendEvent::Disconnected {
                source: BackendKind::Agent,
                device_id: self.device_id.clone(),
                connection_generation: ConnectionId(old.gen),
            });
        }
        Some(new_sess)
    }

    fn clear_session_if_current(&self, gen: u64) {
        let cleared = {
            let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_ref().map(|s| s.gen) == Some(gen) {
                let removed = guard.take();
                self.online.store(false, Ordering::Release);
                *self.device_info.write().unwrap_or_else(|e| e.into_inner()) = None;
                removed
            } else {
                None
            }
        };
        if let Some(old) = cleared {
            let _ = old.cancel_tx.send(true);
            let mut pending = old.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(BackendError::Offline(self.device_id.clone())));
            }
            let _ = self.event_tx.send(BackendEvent::Disconnected {
                source: BackendKind::Agent,
                device_id: self.device_id.clone(),
                connection_generation: ConnectionId(old.gen),
            });
        }
    }

    fn resolve_ack(
        sess: &ActiveSession,
        reply_to: &str,
        ok: bool,
        error: Option<String>,
        capture_started: Option<AudioCaptureStarted>,
        recovery_required: bool,
    ) {
        let waiter = {
            let mut pending = sess.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
            pending.remove(reply_to)
        };
        if let Some(tx) = waiter {
            let res = if ok {
                Ok(capture_started)
            } else if recovery_required {
                Err(BackendError::HardwareRecoveryRequired(
                    error.unwrap_or_else(|| "agent hardware recovery required".into()),
                ))
            } else {
                Err(BackendError::CommandFailed(
                    error.unwrap_or_else(|| "unknown agent error".into()),
                ))
            };
            let _ = tx.send(res);
        }
    }

    async fn send_command_on_session_with_ack(
        &self,
        sess: &ActiveSession,
        body: ServerMessage,
        timeout: Duration,
    ) -> BackendResult<Option<AudioCaptureStarted>> {
        let env = Envelope::new(body, now_ms());
        let msg_id = env.msg_id.clone();
        let json = serde_json::to_string(&env)
            .map_err(|e| BackendError::Transport(format!("serialize command: {e}")))?;

        let (ack_tx, ack_rx) = oneshot::channel();
        {
            let mut pending = sess.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
            pending.insert(msg_id.clone(), ack_tx);
        }
        let _ack_guard = PendingAckGuard {
            pending_acks: sess.pending_acks.clone(),
            msg_id: msg_id.clone(),
        };

        if sess.out_tx.send(OutboundFrame::Text(json)).await.is_err() {
            return Err(BackendError::Offline(self.device_id.clone()));
        }

        match tokio::time::timeout(timeout, ack_rx).await {
            Ok(Ok(res)) => {
                if matches!(res, Err(BackendError::HardwareRecoveryRequired(_))) {
                    warn!(
                        device_id = %self.device_id,
                        connection = sess.gen,
                        "agent reported hardware recovery required; closing bound session to trigger disconnect cleanup and reconnect"
                    );
                    let _ = sess.cancel_tx.send(true);
                }
                res
            }
            Ok(Err(_)) => Err(BackendError::Offline(self.device_id.clone())),
            Err(_) => Err(BackendError::Timeout(timeout.as_millis() as u64)),
        }
    }

    async fn send_command_on_session(
        &self,
        sess: &ActiveSession,
        body: ServerMessage,
        timeout: Duration,
    ) -> BackendResult<()> {
        self.send_command_on_session_with_ack(sess, body, timeout)
            .await
            .map(|_| ())
    }

}

struct PendingAckGuard {
    pending_acks: PendingAcks,
    msg_id: String,
}

impl Drop for PendingAckGuard {
    fn drop(&mut self) {
        let mut pending = self.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
        pending.remove(&self.msg_id);
    }
}

struct PendingPcmStart {
    stream_id: u32,
    out_tx: mpsc::Sender<OutboundFrame>,
    armed: bool,
}

impl PendingPcmStart {
    fn new(stream_id: u32, out_tx: mpsc::Sender<OutboundFrame>) -> Self {
        Self {
            stream_id,
            out_tx,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingPcmStart {
    fn drop(&mut self) {
        if self.armed {
            send_stream_cancel(&self.out_tx, self.stream_id);
        }
    }
}

pub struct AgentBackend {
    shared: Arc<AgentShared>,
    shutdown_tx: watch::Sender<bool>,
}

impl AgentBackend {
    pub fn new_reverse(device_id: String, event_tx: broadcast::Sender<BackendEvent>) -> Arc<Self> {
        let (shutdown_tx, _) = watch::channel(false);
        let shared = Arc::new(AgentShared {
            device_id,

            mode: BackendKind::Agent,
            online: AtomicBool::new(false),
            shut_down: AtomicBool::new(false),
            device_info: RwLock::new(None),
            playback_status: RwLock::new(PlaybackStatus::Idle),
            volume: RwLock::new(None),
            session: Mutex::new(None),
            event_tx,
        });

        Arc::new(Self {
            shared,
            shutdown_tx,
        })
    }

    pub async fn activate(&self) -> BackendResult<()> {
        let session = self.target_session()?;
        let result = self
            .shared
            .send_command_on_session(&session, ServerMessage::Activate, DEFAULT_ACK_TIMEOUT)
            .await;
        if result.is_err() {
            let _ = session.cancel_tx.send(true);
        }
        result
    }

    /// Sends `EnterStandby` with an explicit timeout. When the command times out
    /// or fails on transport (leaving hardware/standby state unknown), the
    /// session is actively closed so the agent reconnects cleanly and triggers
    /// authoritative binding reconciliation instead of remaining desynchronized.
    pub(crate) async fn enter_standby_with_timeout(&self, timeout: Duration) -> BackendResult<()> {
        let session = self.target_session()?;
        let result = self
            .shared
            .send_command_on_session(&session, ServerMessage::EnterStandby, timeout)
            .await;
        if matches!(
            result,
            Err(BackendError::Timeout(_)
                | BackendError::Transport(_)
                | BackendError::HardwareRecoveryRequired(_))
        ) {
            warn!(
                device_id = %self.shared.device_id,
                connection = session.gen,
                "EnterStandby failed with uncertain/recovery state; closing session to force disconnect cleanup and resync"
            );
            let _ = session.cancel_tx.send(true);
        }
        result
    }
    fn target_session(&self) -> BackendResult<ActiveSession> {
        self.shared.current_session()
    }

    async fn send_command_wait_ack(
        &self,
        body: ServerMessage,
        timeout: Duration,
    ) -> BackendResult<()> {
        let sess = self.target_session()?;
        self.shared.send_command_on_session(&sess, body, timeout).await
    }

    /// Attaches an upgraded Axum WebSocket from a remote `xa-agent` reverse connection.
    pub async fn run_reverse_socket(&self, socket: AxumWebSocket) {
        let (ws_tx, ws_rx) = socket.split();
        let shutdown_rx = self.shutdown_tx.subscribe();
        run_session(
            self.shared.clone(),
            ws_tx,
            ws_rx,
            shutdown_rx,
            |frame| match frame {
                OutboundFrame::Text(t) => AxumWsMsg::Text(t.into()),
                OutboundFrame::Binary(b) => AxumWsMsg::Binary(b.into()),
            },
            |msg| match msg {
                AxumWsMsg::Text(t) => IncomingFrame::Text(t.to_string()),
                AxumWsMsg::Binary(b) => IncomingFrame::Binary(b.to_vec()),
                AxumWsMsg::Ping(_) | AxumWsMsg::Pong(_) => IncomingFrame::KeepAlive,
                AxumWsMsg::Close(_) => IncomingFrame::Close,
            },
        )
        .await;
    }
}

#[async_trait]
impl SpeakerBackend for AgentBackend {
    async fn activate(&self) -> BackendResult<()> {
        AgentBackend::activate(self).await
    }
    fn device_id(&self) -> &str {
        &self.shared.device_id
    }

    fn mode(&self) -> BackendKind {
        self.shared.mode.clone()
    }

    fn backend_capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::agent()
    }

    fn is_online(&self) -> bool {
        self.shared.online.load(Ordering::Acquire)
    }

    fn connection_id(&self) -> ConnectionId {
        self.shared
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|session| ConnectionId(session.gen))
            .unwrap_or(ConnectionId::NONE)
    }

    fn acquire_realtime_endpoint(&self) -> BackendResult<Option<Arc<dyn RealtimeAudioEndpoint>>> {
        let guard = self.shared.session.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = guard.clone() else {
            return Err(BackendError::Offline(self.shared.device_id.clone()));
        };
        if !self.shared.online.load(Ordering::Acquire) {
            return Err(BackendError::Offline(self.shared.device_id.clone()));
        }
        let Some(caps) = session
            .device_info
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|info| info.speaker_caps.audio_session.clone())
        else {
            return Err(BackendError::Unsupported(
                "bidirectional audio session".into(),
            ));
        };
        Ok(Some(Arc::new(AgentRealtimeEndpoint {
            shared: self.shared.clone(),
            session,
            caps,
        })))
    }

    fn current_uplink(&self) -> Option<UplinkStreamState> {
        self.shared.current_uplink()
    }

    fn binding_snapshot(&self) -> BackendBindingSnapshot {
        self.shared.binding_snapshot()
    }

    fn device_info(&self) -> Option<DeviceInfo> {
        self.shared
            .device_info
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn playback_status(&self) -> PlaybackStatus {
        *self
            .shared
            .playback_status
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn volume(&self) -> Option<u8> {
        *self.shared.volume.read().unwrap_or_else(|e| e.into_inner())
    }

    async fn speak(&self, cmd: SpeakCmd) -> BackendResult<()> {
        self.send_command_wait_ack(
                ServerMessage::Speak {
                    meta: cmd.meta,
                    text: cmd.text,
                    interrupt_first: cmd.interrupt_first,
                    voice: cmd.voice,
                },
                SPEAK_ACK_TIMEOUT,
            )
            .await
    }

    async fn play_url(&self, cmd: PlayUrlCmd) -> BackendResult<()> {
        self.send_command_wait_ack(
                ServerMessage::PlayUrl {
                    meta: cmd.meta,
                    url: cmd.url,
                    interrupt_first: cmd.interrupt_first,
                    seek_ms: cmd.seek_ms,
                },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn interrupt(&self, dialog_id: Option<String>, mode: InterruptMode) -> BackendResult<()> {
        self.send_command_wait_ack(
                ServerMessage::Interrupt {
                    meta: RoutingMeta {
                        dialog_id,
                        playback_id: None,
                        priority: xa_speaker_types::priority::EMERGENCY,
                    },
                    mode,
                },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn playback_ctrl(&self, action: PlaybackAction) -> BackendResult<()> {
        self.send_command_wait_ack(ServerMessage::PlaybackCtrl { action }, DEFAULT_ACK_TIMEOUT)
            .await?;
        if let PlaybackAction::SetVolume { volume } = action {
            *self
                .shared
                .volume
                .write()
                .unwrap_or_else(|e| e.into_inner()) = Some(volume.min(100));
        }
        Ok(())
    }

    async fn send_udp(&self, packet: xa_speaker_types::UdpDatagram) -> BackendResult<()> {
        self.send_command_wait_ack(ServerMessage::SendUdp(packet), DEFAULT_ACK_TIMEOUT)
            .await
    }

    async fn sync_voice_triggers(
        &self,
        keywords: Vec<String>,
        regex: Vec<String>,
    ) -> BackendResult<()> {
        self.send_command_wait_ack(
                ServerMessage::SyncVoiceTriggers { keywords, regex },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn dialog_claimed(&self, dialog_id: String) -> BackendResult<()> {
        self.send_command_wait_ack(
                ServerMessage::DialogClaimed { dialog_id },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn dialog_finished(&self, dialog_id: String, handled: bool) -> BackendResult<()> {
        self.send_command_wait_ack(
                ServerMessage::DialogFinished { dialog_id, handled },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn set_voice_capture(&self, active: bool) -> BackendResult<()> {
        self.send_command_wait_ack(
                ServerMessage::SetVoiceCapture { active },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn reopen_mic(&self) -> BackendResult<()> {
        self.send_command_wait_ack(ServerMessage::ReopenMic, DEFAULT_ACK_TIMEOUT)
            .await
    }

    async fn set_input_mode(&self, mode: xa_speaker_types::VoiceInputMode) -> BackendResult<()> {
        self.send_command_wait_ack(ServerMessage::SetInputMode { mode }, Duration::from_secs(15))
            .await
    }

    async fn set_indicator(&self, state: xa_agent_protocol::IndicatorState) -> BackendResult<()> {
        self.send_command_wait_ack(ServerMessage::SetIndicator { state }, DEFAULT_ACK_TIMEOUT)
            .await
    }

    async fn self_update(
        &self,
        url: String,
        sha256: Option<String>,
        version: Option<String>,
    ) -> BackendResult<()> {
        self.send_command_wait_ack(
                ServerMessage::SelfUpdate {
                    url,
                    sha256,
                    version,
                },
                Duration::from_secs(90),
            )
            .await
    }

    async fn enter_standby(&self) -> BackendResult<()> {
        self.enter_standby_with_timeout(STANDBY_ACK_TIMEOUT).await
    }

    async fn audio_capture_start(
        &self,
        session_id: &str,
        duplex: Option<xa_agent_protocol::AudioDuplex>,
    ) -> BackendResult<AudioCaptureStarted> {
        let sess = self.target_session()?;
        let started = self
            .shared
            .send_command_on_session_with_ack(
                &sess,
                ServerMessage::AudioCaptureStart {
                    session_id: session_id.to_string(),
                    duplex,
                },
                DEFAULT_ACK_TIMEOUT,
            )
            .await?;
        started.ok_or_else(|| {
            BackendError::Transport(
                "agent acknowledged audio_capture_start without stream metadata".into(),
            )
        })
    }

    async fn audio_capture_stop(&self, session_id: &str) -> BackendResult<()> {
        self.send_command_wait_ack(
                ServerMessage::AudioCaptureStop {
                    session_id: session_id.to_string(),
                },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn open_pcm_stream(&self, params: PcmStreamParams) -> BackendResult<PcmStreamHandle> {
        let sess = self.target_session()?;
        let stream_id = NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed);
        // StreamStart may already have created playback resources on the agent
        // before its ACK arrives. If this future is cancelled or the ACK fails,
        // send StreamCancel because no PcmStreamHandle exists yet to own Drop.
        let mut pending = PendingPcmStart::new(stream_id, sess.out_tx.clone());
        self.shared
            .send_command_on_session(
                &sess,
                ServerMessage::StreamStart {
                    meta: params.meta,
                    stream_id,
                    sample_rate: params.sample_rate,
                    channels: params.channels,
                    format: params.format,
                    interrupt_first: params.interrupt_first,
                },
                DEFAULT_ACK_TIMEOUT,
            )
            .await?;
        pending.disarm();

        Ok(PcmStreamHandle::new(
            stream_id,
            sess.out_tx,
            sess.pending_acks.clone(),
        ))
    }

    fn shutdown(&self) {
        let prev = {
            let mut guard = self
                .shared
                .session
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.shared.shut_down.store(true, Ordering::Release);
            let old = guard.take();
            self.shared.online.store(false, Ordering::Release);
            old
        };
        // `send_replace` updates the stored value even when there are currently 0 receivers.
        self.shutdown_tx.send_replace(true);
        if let Some(sess) = prev {
            let _ = sess.cancel_tx.send(true);
            let mut pending = sess.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(BackendError::Offline(self.shared.device_id.clone())));
            }
        }
    }
}

struct AgentRealtimeEndpoint {
    shared: Arc<AgentShared>,
    session: ActiveSession,
    caps: AudioSessionCapability,
}

impl AgentRealtimeEndpoint {
    fn ensure_current(&self) -> BackendResult<()> {
        let guard = self
            .shared
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|s| s.gen == self.session.gen) {
            Ok(())
        } else {
            Err(BackendError::Offline(format!(
                "{} (stale connection)",
                self.shared.device_id
            )))
        }
    }

    async fn send(&self, body: ServerMessage, timeout: Duration) -> BackendResult<()> {
        self.ensure_current()?;
        self.shared
            .send_command_on_session(&self.session, body, timeout)
            .await
    }
}

#[async_trait]
impl RealtimeAudioEndpoint for AgentRealtimeEndpoint {
    fn connection_id(&self) -> ConnectionId {
        ConnectionId(self.session.gen)
    }

    fn device_id(&self) -> &str {
        &self.shared.device_id
    }

    fn capabilities(&self) -> AudioSessionCapability {
        self.caps.clone()
    }

    fn is_connected(&self) -> bool {
        self.ensure_current().is_ok() && self.shared.online.load(Ordering::Acquire)
    }

    fn closed(&self) -> watch::Receiver<bool> {
        self.session.cancel_tx.subscribe()
    }

    async fn audio_capture_start(
        &self,
        session_id: &str,
        duplex: Option<AudioDuplex>,
    ) -> BackendResult<AudioCaptureStarted> {
        self.ensure_current()?;
        let started = self
            .shared
            .send_command_on_session_with_ack(
                &self.session,
                ServerMessage::AudioCaptureStart {
                    session_id: session_id.to_string(),
                    duplex,
                },
                DEFAULT_ACK_TIMEOUT,
            )
            .await?;
        started.ok_or_else(|| {
            BackendError::Transport(
                "agent acknowledged audio_capture_start without stream metadata".into(),
            )
        })
    }

    async fn audio_capture_stop(&self, session_id: &str) -> BackendResult<()> {
        self.send(
            ServerMessage::AudioCaptureStop {
                session_id: session_id.to_string(),
            },
            DEFAULT_ACK_TIMEOUT,
        )
        .await
    }

    async fn open_pcm_stream(&self, params: PcmStreamParams) -> BackendResult<PcmStreamHandle> {
        self.ensure_current()?;
        let stream_id = NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed);
        let mut pending = PendingPcmStart::new(stream_id, self.session.out_tx.clone());
        self.shared
            .send_command_on_session(
                &self.session,
                ServerMessage::StreamStart {
                    meta: params.meta,
                    stream_id,
                    sample_rate: params.sample_rate,
                    channels: params.channels,
                    format: params.format,
                    interrupt_first: params.interrupt_first,
                },
                DEFAULT_ACK_TIMEOUT,
            )
            .await?;
        pending.disarm();
        Ok(PcmStreamHandle::new(
            stream_id,
            self.session.out_tx.clone(),
            self.session.pending_acks.clone(),
        ))
    }

    async fn set_indicator(&self, state: IndicatorState) -> BackendResult<()> {
        self.send(ServerMessage::SetIndicator { state }, DEFAULT_ACK_TIMEOUT)
            .await
    }

    async fn playback_ctrl(&self, action: PlaybackAction) -> BackendResult<()> {
        self.send(ServerMessage::PlaybackCtrl { action }, DEFAULT_ACK_TIMEOUT)
            .await
    }

    fn force_reconnect(&self, reason: &str) {
        if self.is_connected() {
            warn!(
                device_id = %self.shared.device_id,
                connection = self.session.gen,
                reason,
                "forcing reconnect on bound agent session"
            );
            let _ = self.session.cancel_tx.send(true);
        }
    }
}

enum IncomingFrame {
    Text(String),
    Binary(Vec<u8>),
    KeepAlive,
    Close,
}

async fn run_session<S, R, M, E, FEncode, FDecode>(
    shared: Arc<AgentShared>,
    mut ws_tx: S,
    mut ws_rx: R,
    mut shutdown_rx: watch::Receiver<bool>,
    encode: FEncode,
    decode: FDecode,
) where
    S: Sink<M, Error = E> + Unpin + Send + 'static,
    R: Stream<Item = Result<M, E>> + Unpin,
    M: Send + 'static,
    E: std::fmt::Display + Send + 'static,
    FEncode: Fn(OutboundFrame) -> M + Send + 'static,
    FDecode: Fn(M) -> IncomingFrame,
{
    let gen = NEXT_SESSION_GEN.fetch_add(1, Ordering::Relaxed);
    let (out_tx, mut out_rx) = mpsc::channel::<OutboundFrame>(OUTBOUND_QUEUE_CAP);
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let Some(active_session) = shared.install_session(gen, out_tx.clone(), cancel_tx) else {
        debug!(device_id = %shared.device_id, "rejecting session install on shut-down backend");
        return;
    };

    let device_id_for_writer = shared.device_id.clone();
    let mut writer_handle = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            match tokio::time::timeout(SEND_TIMEOUT, ws_tx.send(encode(frame))).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    debug!(device_id = %device_id_for_writer, error = %err, "WS send error");
                    break;
                }
                Err(_) => {
                    warn!(device_id = %device_id_for_writer, "WS send timed out");
                    break;
                }
            }
        }
    });

    let mut ping_interval = tokio::time::interval(PING_INTERVAL);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_activity = Instant::now();

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() { break; }
            }
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() { break; }
            }
            _ = &mut writer_handle => {
                break;
            }
            _ = ping_interval.tick() => {
                if last_activity.elapsed() > IDLE_TIMEOUT {
                    warn!(device_id = %shared.device_id, "agent session idle timeout");
                    break;
                }
                if let Ok(json) = serde_json::to_string(&Envelope::new(ServerMessage::Ping, now_ms())) {
                    if out_tx.try_send(OutboundFrame::Text(json)).is_err() {
                        warn!(device_id = %shared.device_id, "outbound queue full on ping");
                        break;
                    }
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(msg)) => {
                        last_activity = Instant::now();
                        match decode(msg) {
                            IncomingFrame::Text(text) => {
                                handle_agent_text(&shared, &active_session, &text);
                            }
                            IncomingFrame::Binary(bytes) => {
                                if let Ok(frame) = xa_agent_protocol::PcmFrame::decode(&bytes) {
                                    let connection_generation = ConnectionId(active_session.gen);
                                    let stream_generation = active_session
                                        .uplink
                                        .read()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .active
                                        .as_ref()
                                        .filter(|state| {
                                            state.connection_generation == connection_generation
                                                && state.stream_id == frame.stream_id
                                        })
                                        .map(|state| state.stream_generation);
                                    if let Some(stream_generation) = stream_generation {
                                        let _ = shared.event_tx.send(BackendEvent::AudioUplinkFrame {
                                            device_id: shared.device_id.clone(),
                                            connection_generation,
                                            stream_generation,
                                            stream_id: frame.stream_id,
                                            payload: frame.payload,
                                        });
                                    }
                                }
                            }
                            IncomingFrame::KeepAlive => {}
                            IncomingFrame::Close => break,
                        }
                    }
                    Some(Err(err)) => {
                        debug!(device_id = %shared.device_id, error = %err, "WS read error");
                        break;
                    }
                    None => break,
                }
            }
        }
    }

    writer_handle.abort();
    shared.clear_session_if_current(gen);
}

fn handle_agent_text(shared: &AgentShared, sess: &ActiveSession, raw_text: &str) {
    let env: Envelope<AgentMessage> = match serde_json::from_str(raw_text) {
        Ok(e) => e,
        Err(err) => {
            warn!(device_id = %shared.device_id, error = %err, "invalid agent JSON frame");
            return;
        }
    };

    if shared
        .session
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|s| s.gen)
        != Some(sess.gen)
    {
        return;
    }
    if !shared.online.load(Ordering::Acquire)
        && !matches!(&env.body, AgentMessage::Hello(_) | AgentMessage::Pong)
    {
        let _ = sess.cancel_tx.send(true);
        return;
    }
    match env.body {
        AgentMessage::Hello(info) => {
            if info.device_id != shared.device_id {
                let _ = sess.cancel_tx.send(true);
                return;
            }
            {
                let guard = shared
                    .session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !guard.as_ref().is_some_and(|s| s.gen == sess.gen) {
                    return;
                }
                *sess.device_info.write().unwrap_or_else(|e| e.into_inner()) = Some(info.clone());
                *shared
                    .device_info
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = Some(info.clone());
                if let Some(vol) = info.volume {
                    *shared.volume.write().unwrap_or_else(|e| e.into_inner()) = Some(vol);
                }
                if shared.online.swap(true, Ordering::AcqRel) {
                    let _ = sess.cancel_tx.send(true);
                    return;
                }
            }
            let _ = shared.event_tx.send(BackendEvent::Connected {
                source: BackendKind::Agent,
                device_id: shared.device_id.clone(),
                info,
                connection_generation: ConnectionId(sess.gen),
            });
        }
        AgentMessage::CapabilitiesUpdated {
            speaker_caps,
            echo_probe,
        } => {
            {
                let guard = shared
                    .session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !guard.as_ref().is_some_and(|s| s.gen == sess.gen) {
                    return;
                }
                if let Some(info) = sess
                    .device_info
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_mut()
                {
                    info.speaker_caps = speaker_caps.clone();
                    info.echo_probe = echo_probe.clone();
                }
                if let Some(info) = shared
                    .device_info
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_mut()
                {
                    info.speaker_caps = speaker_caps.clone();
                    info.echo_probe = echo_probe.clone();
                }
            }
            let _ = shared.event_tx.send(BackendEvent::CapabilitiesUpdated {
                device_id: shared.device_id.clone(),
                speaker_caps,
                echo_probe,
            });
        }
        AgentMessage::MicState { muted } => {
            {
                let guard = shared
                    .session
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !guard.as_ref().is_some_and(|s| s.gen == sess.gen) {
                    return;
                }
                if let Some(info) = sess
                    .device_info
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_mut()
                {
                    info.mic_muted = Some(muted);
                }
                if let Some(info) = shared
                    .device_info
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_mut()
                {
                    info.mic_muted = Some(muted);
                }
            }
            let _ = shared.event_tx.send(BackendEvent::MicState {
                device_id: shared.device_id.clone(),
                muted,
            });
        }
        AgentMessage::VoiceCommand {
            dialog_id,
            text,
            voiceprint_name,
            wake_word,
            target_skill,
        } => {
            let _ = shared.event_tx.send(BackendEvent::VoiceCommand {
                device_id: shared.device_id.clone(),
                dialog_id,
                text,
                voiceprint_name,
                wake_word,
                target_skill,
            });
        }
        AgentMessage::PlaybackState {
            playback_id,
            status,
            event,
            position_ms,
            duration_ms,
        } => {
            {
                let mut guard = shared
                    .playback_status
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                *guard = status;
            }
            let _ = shared.event_tx.send(BackendEvent::PlaybackState {
                playback_id,
                device_id: shared.device_id.clone(),
                status,
                event,
                position_ms,
                duration_ms,
            });
        }
        AgentMessage::DialogEvent {
            dialog_id,
            phase,
            is_factory,
            estimated_tts_ms,
        } => {
            let _ = shared.event_tx.send(BackendEvent::DialogEvent {
                device_id: shared.device_id.clone(),
                dialog_id,
                phase,
                is_factory,
                estimated_tts_ms,
            });
        }
        AgentMessage::FactoryMediaStarted { dialog_id } => {
            let _ = shared.event_tx.send(BackendEvent::FactoryMediaStarted {
                device_id: shared.device_id.clone(),
                dialog_id,
            });
        }
        AgentMessage::PreemptEvent {
            counts,
            stage,
            dialog_id,
            namespace,
            name,
            detail,
        } => {
            let _ = shared.event_tx.send(BackendEvent::PreemptEvent {
                counts,
                device_id: shared.device_id.clone(),
                stage,
                dialog_id,
                namespace,
                name,
                detail,
            });
        }
        AgentMessage::InputModeStatus { mode, detail } => {
            let _ = shared.event_tx.send(BackendEvent::InputModeStatus {
                device_id: shared.device_id.clone(),
                mode,
                detail,
            });
        }
        AgentMessage::AudioUplinkStart {
            stream_id,
            sample_rate,
            channels,
            format,
            s32_shift,
            echo_reference,
        } => {
            let connection_generation = ConnectionId(sess.gen);
            let stream_generation = NEXT_UPLINK_STREAM_GENERATION.fetch_add(1, Ordering::Relaxed);
            let uplink_revision = {
                let mut snap = sess.uplink.write().unwrap_or_else(|e| e.into_inner());
                snap.connection_generation = connection_generation;
                snap.revision = snap.revision.wrapping_add(1);
                snap.active = Some(UplinkStreamState {
                    connection_generation,
                    stream_generation,
                    stream_id,
                    sample_rate,
                    channels,
                    format: format.clone(),
                    s32_shift,
                    echo_reference,
                });
                snap.revision
            };
            let _ = shared.event_tx.send(BackendEvent::AudioUplinkStart {
                device_id: shared.device_id.clone(),
                connection_generation,
                uplink_revision,
                stream_generation,
                stream_id,
                sample_rate,
                channels,
                format,
                s32_shift,
                echo_reference,
            });
        }
        AgentMessage::AudioUplinkStop { stream_id } => {
            let connection_generation = ConnectionId(sess.gen);
            let (uplink_revision, stream_generation) = {
                let mut snap = sess.uplink.write().unwrap_or_else(|e| e.into_inner());
                if snap.active.as_ref().is_some_and(|state| {
                    state.connection_generation == connection_generation
                        && state.stream_id == stream_id
                }) {
                    snap.revision = snap.revision.wrapping_add(1);
                    let stream_gen = snap
                        .active
                        .take()
                        .map(|state| state.stream_generation)
                        .unwrap_or(0);
                    (snap.revision, stream_gen)
                } else {
                    (snap.revision, 0)
                }
            };
            let _ = shared.event_tx.send(BackendEvent::AudioUplinkStop {
                device_id: shared.device_id.clone(),
                connection_generation,
                uplink_revision,
                stream_generation,
                stream_id,
            });
        }
        AgentMessage::CommandAck {
            reply_to,
            ok,
            error,
            capture_started,
            recovery_required,
        } => {
            AgentShared::resolve_ack(
                sess,
                &reply_to,
                ok,
                error,
                capture_started,
                recovery_required,
            );
        }
        AgentMessage::Ping => {
            if let Ok(json) = serde_json::to_string(&Envelope::new(ServerMessage::Pong, now_ms())) {
                let _ = sess.out_tx.try_send(OutboundFrame::Text(json));
            }
        }
        AgentMessage::Pong => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn dropping_pending_pcm_start_sends_stream_cancel() {
        let (out_tx, mut out_rx) = mpsc::channel(4);
        let pending = PendingPcmStart::new(77, out_tx);
        drop(pending);
        let frame = out_rx.recv().await.expect("cancel frame");
        let OutboundFrame::Text(json) = frame else {
            panic!("expected text frame");
        };
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["kind"], "stream_cancel");
        assert_eq!(value["payload"]["stream_id"], 77);

        let (out_tx, mut out_rx) = mpsc::channel(4);
        let mut pending = PendingPcmStart::new(78, out_tx);
        pending.disarm();
        drop(pending);
        assert!(out_rx.try_recv().is_err());
    }

    fn install_test_session(
        backend: &AgentBackend,
        gen: u64,
    ) -> (ActiveSession, watch::Receiver<bool>) {
        let (out_tx, _out_rx) = mpsc::channel(4);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let session = backend
            .shared
            .install_session(gen, out_tx, cancel_tx)
            .unwrap();
        let info: DeviceInfo = serde_json::from_value(serde_json::json!({
            "device_id": "rev-1",
            "model": "test",
            "hostname": "test",
            "agent_version": "0.0.1",
            "speaker_caps": {
                "audio_session": { "duplex": "half", "echo_reference": false }
            }
        }))
        .unwrap();
        *session.device_info.write().unwrap() = Some(info);
        backend.shared.online.store(true, Ordering::Release);
        (session, cancel_rx)
    }

    #[tokio::test]
    async fn endpoint_refuses_to_target_replacement_session() {
        let (ev_tx, _) = broadcast::channel(8);
        let backend = AgentBackend::new_reverse("rev-1".into(), ev_tx);
        let (_session1, _cancel_rx1) = install_test_session(&backend, 1);
        let endpoint = backend.acquire_realtime_endpoint().unwrap().unwrap();
        let mut closed = endpoint.closed();
        assert_eq!(endpoint.connection_id(), ConnectionId(1));
        assert!(endpoint.is_connected());
        assert!(!*closed.borrow());

        let (out_tx2, mut out_rx2) = mpsc::channel(4);
        let (cancel_tx2, _cancel_rx2) = watch::channel(false);
        backend
            .shared
            .install_session(2, out_tx2, cancel_tx2)
            .unwrap();
        backend.shared.online.store(true, Ordering::Release);

        assert_eq!(endpoint.connection_id(), ConnectionId(1));
        assert!(!endpoint.is_connected());
        closed.changed().await.unwrap();
        assert!(*closed.borrow());
        assert!(endpoint
            .set_indicator(IndicatorState::Idle)
            .await
            .is_err());
        assert!(out_rx2.try_recv().is_err(), "must not target new connection");
    }

    #[test]
    fn endpoint_acquisition_fails_when_device_is_offline() {
        let (ev_tx, _) = broadcast::channel(8);
        let backend = AgentBackend::new_reverse("rev-1".into(), ev_tx);
        assert!(backend.acquire_realtime_endpoint().is_err());
    }

    #[test]
    fn shutdown_prevents_subsequent_session_installation() {
        let (ev_tx, _) = broadcast::channel(8);
        let backend = AgentBackend::new_reverse("rev-1".into(), ev_tx);
        // Shutdown before any reverse socket attaches (0 watch receivers)
        backend.shutdown();
        assert!(*backend.shutdown_tx.subscribe().borrow());

        let (out_tx, _out_rx) = mpsc::channel(4);
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        assert!(backend
            .shared
            .install_session(1, out_tx, cancel_tx)
            .is_none());
        assert!(!backend.is_online());
    }
    #[test]
    fn binding_snapshot_is_isolated_per_session_and_ignores_stale_uplink() {
        let (ev_tx, _) = broadcast::channel(8);
        let backend = AgentBackend::new_reverse("rev-1".into(), ev_tx);
        let (session1, _) = install_test_session(&backend, 1);
        *session1.uplink.write().unwrap() = UplinkSnapshot {
            connection_generation: ConnectionId(1),
            revision: 1,
            active: Some(UplinkStreamState {
                connection_generation: ConnectionId(1),
                stream_generation: 5,
                stream_id: 42,
                sample_rate: 16_000,
                channels: 1,
                format: "S16_LE".into(),
                s32_shift: 0,
                echo_reference: None,
            }),
        };
        let snapshot = backend.binding_snapshot();
        assert_eq!(snapshot.connection, ConnectionId(1));
        assert!(snapshot.online);
        assert_eq!(snapshot.uplink.revision, 1);
        assert_eq!(snapshot.uplink.active.as_ref().unwrap().stream_generation, 5);

        let (out_tx2, _out_rx2) = mpsc::channel(4);
        let (cancel_tx2, _cancel_rx2) = watch::channel(false);
        backend
            .shared
            .install_session(2, out_tx2, cancel_tx2)
            .unwrap();
        backend.shared.online.store(true, Ordering::Release);
        let snapshot = backend.binding_snapshot();
        assert_eq!(snapshot.connection, ConnectionId(2));
        assert!(snapshot.online);
        assert!(
            snapshot.uplink.active.is_none(),
            "uplink state from the previous connection must not leak into the replacement"
        );
    }

    #[tokio::test]
    async fn enter_standby_timeout_cancels_session_to_force_resync() {
        let (ev_tx, _) = broadcast::channel(8);
        let backend = AgentBackend::new_reverse("rev-1".into(), ev_tx);
        let (out_tx, mut out_rx) = mpsc::channel(4);
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        let session = backend
            .shared
            .install_session(1, out_tx, cancel_tx)
            .unwrap();
        backend.shared.online.store(true, Ordering::Release);
        let err = backend
            .enter_standby_with_timeout(Duration::from_millis(30))
            .await
            .unwrap_err();
        assert!(matches!(err, BackendError::Timeout(_)), "{err:?}");
        assert!(
            out_rx.try_recv().is_ok(),
            "EnterStandby frame must have been sent"
        );
        assert!(
            *session.cancel_tx.borrow(),
            "EnterStandby timeout must cancel the agent session so both sides resync"
        );
    }

    #[tokio::test]
    async fn enter_standby_hardware_recovery_cancels_session_to_force_resync() {
        let (ev_tx, _) = broadcast::channel(8);
        let backend = AgentBackend::new_reverse("rev-1".into(), ev_tx);
        let (out_tx, mut out_rx) = mpsc::channel(4);
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        let session = backend
            .shared
            .install_session(1, out_tx, cancel_tx)
            .unwrap();
        backend.shared.online.store(true, Ordering::Release);

        let session_responder = session.clone();
        let responder = tokio::spawn(async move {
            let Some(OutboundFrame::Text(raw)) = out_rx.recv().await else {
                panic!("expected EnterStandby text frame");
            };
            let env: Envelope<ServerMessage> = serde_json::from_str(&raw).unwrap();
            AgentShared::resolve_ack(
                &session_responder,
                &env.msg_id,
                false,
                Some("loopback restore failed".into()),
                None,
                true,
            );
        });

        let err = backend
            .enter_standby_with_timeout(Duration::from_secs(1))
            .await
            .unwrap_err();
        responder.await.unwrap();
        assert!(
            matches!(err, BackendError::HardwareRecoveryRequired(_)),
            "{err:?}"
        );
        assert!(
            *session.cancel_tx.borrow(),
            "EnterStandby HardwareRecoveryRequired must cancel the bound session to force reconnect recovery"
        );
    }

    #[test]
    fn endpoint_force_reconnect_cancels_only_bound_session() {
        let (ev_tx, _) = broadcast::channel(8);
        let backend = AgentBackend::new_reverse("rev-1".into(), ev_tx);
        let (session1, _cancel_rx1) = install_test_session(&backend, 1);
        let endpoint1 = backend.acquire_realtime_endpoint().unwrap().unwrap();
        let (session2, _cancel_rx2) = install_test_session(&backend, 2);

        // Old endpoint is no longer current; calling force_reconnect must NOT cancel session 2.
        endpoint1.force_reconnect("stale cleanup");
        assert!(!*session2.cancel_tx.borrow());
        assert!(*session1.cancel_tx.borrow());

        // Current endpoint force_reconnect cancels session 2.
        let endpoint2 = backend.acquire_realtime_endpoint().unwrap().unwrap();
        endpoint2.force_reconnect("cleanup timeout");
        assert!(*session2.cancel_tx.borrow());
    }

    #[test]
    fn endpoint_acquisition_requires_hello_completed_connection() {
        let (ev_tx, _) = broadcast::channel(8);
        let backend = AgentBackend::new_reverse("rev-1".into(), ev_tx);
        let (out_tx, _out_rx) = mpsc::channel(4);
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        let session = backend
            .shared
            .install_session(1, out_tx, cancel_tx)
            .unwrap();
        let info: DeviceInfo = serde_json::from_value(serde_json::json!({
            "device_id": "rev-1",
            "model": "test",
            "hostname": "test",
            "agent_version": "0.0.1",
            "speaker_caps": {
                "audio_session": { "duplex": "half", "echo_reference": false }
            }
        }))
        .unwrap();
        *session.device_info.write().unwrap() = Some(info);
        // Session installed but Hello has not completed yet.
        assert!(backend.acquire_realtime_endpoint().is_err());
        backend.shared.online.store(true, Ordering::Release);
        assert!(backend.acquire_realtime_endpoint().unwrap().is_some());

        // Installing a replacement session clears online/capability state
        // until that connection completes its own Hello.
        let (out_tx2, _out_rx2) = mpsc::channel(4);
        let (cancel_tx2, _cancel_rx2) = watch::channel(false);
        backend
            .shared
            .install_session(2, out_tx2, cancel_tx2)
            .unwrap();
        assert!(backend.acquire_realtime_endpoint().is_err());
    }

    #[test]
    fn mic_state_updates_current_session_and_ignores_stale_connection() {
        let (ev_tx, mut ev_rx) = broadcast::channel(8);
        let backend = AgentBackend::new_reverse("rev-1".into(), ev_tx);
        let (out_tx, _out_rx) = mpsc::channel(4);
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        let session1 = backend.shared.install_session(1, out_tx, cancel_tx).unwrap();
        let hello = serde_json::to_string(&Envelope::new(
            AgentMessage::Hello(serde_json::from_value(serde_json::json!({
                "device_id": "rev-1",
                "model": "LX06",
                "hostname": "LX06",
                "agent_version": "0.1.16",
                "mic_muted": false,
                "speaker_caps": {}
            })).unwrap()),
            1,
        ))
        .unwrap();
        handle_agent_text(&backend.shared, &session1, &hello);
        assert_eq!(backend.device_info().unwrap().mic_muted, Some(false));
        let _ = ev_rx.try_recv(); // Connected

        let mute_msg = serde_json::to_string(&Envelope::new(
            AgentMessage::MicState { muted: true },
            2,
        ))
        .unwrap();
        handle_agent_text(&backend.shared, &session1, &mute_msg);
        assert_eq!(backend.device_info().unwrap().mic_muted, Some(true));
        assert!(matches!(
            ev_rx.try_recv(),
            Ok(BackendEvent::MicState {
                ref device_id,
                muted: true
            }) if device_id == "rev-1"
        ));

        let unmute_msg = serde_json::to_string(&Envelope::new(
            AgentMessage::MicState { muted: false },
            3,
        ))
        .unwrap();
        handle_agent_text(&backend.shared, &session1, &unmute_msg);
        assert_eq!(backend.device_info().unwrap().mic_muted, Some(false));
        assert!(matches!(ev_rx.try_recv(), Ok(BackendEvent::MicState { muted: false, .. })));

        let (session2, _cancel_rx2) = install_test_session(&backend, 2);
        assert!(matches!(ev_rx.try_recv(), Ok(BackendEvent::Disconnected { .. })));
        handle_agent_text(&backend.shared, &session1, &mute_msg);
        assert!(ev_rx.try_recv().is_err());
        assert_eq!(session2.device_info.read().unwrap().as_ref().unwrap().mic_muted, None);
    }

    #[test]
    fn recording_follows_only_the_current_uplink() {
        let (events, _) = broadcast::channel(8);
        let backend = AgentBackend::new_reverse("rev-1".into(), events);
        let (session, _) = install_test_session(&backend, 1);
        let send = |msg| {
            let raw = serde_json::to_string(&Envelope::new(msg, 1)).unwrap();
            handle_agent_text(&backend.shared, &session, &raw);
        };
        assert!(backend.current_uplink().is_none());
        send(AgentMessage::AudioUplinkStart {
            stream_id: 7,
            sample_rate: 16_000,
            channels: 1,
            format: "S16_LE".into(),
            s32_shift: 0,
            echo_reference: None,
        });
        assert!(backend.current_uplink().is_some());
        send(AgentMessage::AudioUplinkStop { stream_id: 6 });
        assert!(backend.current_uplink().is_some());
        send(AgentMessage::AudioUplinkStop { stream_id: 7 });
        assert!(backend.current_uplink().is_none());
    }

}
