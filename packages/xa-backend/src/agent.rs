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
    now_ms, AgentMessage, DeviceInfo, Envelope, InterruptMode, PlaybackAction, PlaybackStatus,
    RoutingMeta, ServerMessage,
};
use xa_speaker_types::BackendKind;

use crate::{
    BackendError, BackendEvent, BackendResult, OutboundFrame, PcmStreamHandle, PcmStreamParams,
    PlayUrlCmd, SpeakCmd, SpeakerBackend,
};

const PING_INTERVAL: Duration = Duration::from_secs(25);
const IDLE_TIMEOUT: Duration = Duration::from_secs(75);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_ACK_TIMEOUT: Duration = Duration::from_secs(15);
const SPEAK_ACK_TIMEOUT: Duration = Duration::from_secs(45);
const OUTBOUND_QUEUE_CAP: usize = 128;

static NEXT_STREAM_ID: AtomicU32 = AtomicU32::new(1000);
static NEXT_SESSION_GEN: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct ActiveSession {
    gen: u64,
    out_tx: mpsc::Sender<OutboundFrame>,
    cancel_tx: watch::Sender<bool>,
    pending_acks: Arc<Mutex<HashMap<String, oneshot::Sender<BackendResult<()>>>>>,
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
        };
        let prev = {
            let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
            if self.shut_down.load(Ordering::Acquire) {
                return None;
            }
            let old = guard.replace(new_sess.clone());
            self.online.store(false, Ordering::Release);
            old
        };
        if let Some(old) = prev {
            let _ = old.cancel_tx.send(true);
            let mut pending = old.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(BackendError::Offline(self.device_id.clone())));
            }
        }
        Some(new_sess)
    }

    fn clear_session_if_current(&self, gen: u64) {
        let cleared = {
            let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_ref().map(|s| s.gen) == Some(gen) {
                let removed = guard.take();
                self.online.store(false, Ordering::Release);
                removed
            } else {
                None
            }
        };
        if let Some(old) = cleared {
            let mut pending = old.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(BackendError::Offline(self.device_id.clone())));
            }
            let _ = self.event_tx.send(BackendEvent::Disconnected {
                device_id: self.device_id.clone(),
            });
        }
    }

    fn resolve_ack(sess: &ActiveSession, reply_to: &str, ok: bool, error: Option<String>) {
        let waiter = {
            let mut pending = sess.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
            pending.remove(reply_to)
        };
        if let Some(tx) = waiter {
            let res = if ok {
                Ok(())
            } else {
                Err(BackendError::CommandFailed(
                    error.unwrap_or_else(|| "unknown agent error".into()),
                ))
            };
            let _ = tx.send(res);
        }
    }

    async fn send_command_on_session(
        &self,
        sess: &ActiveSession,
        body: ServerMessage,
        timeout: Duration,
    ) -> BackendResult<()> {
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
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(BackendError::Offline(self.device_id.clone())),
            Err(_) => Err(BackendError::Timeout(timeout.as_millis() as u64)),
        }
    }

    async fn send_command_wait_ack(
        &self,
        body: ServerMessage,
        timeout: Duration,
    ) -> BackendResult<()> {
        let sess = self.current_session()?;
        self.send_command_on_session(&sess, body, timeout).await
    }
}

struct PendingAckGuard {
    pending_acks: Arc<Mutex<HashMap<String, oneshot::Sender<BackendResult<()>>>>>,
    msg_id: String,
}

impl Drop for PendingAckGuard {
    fn drop(&mut self) {
        let mut pending = self.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
        pending.remove(&self.msg_id);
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
        let session = self.shared.current_session()?;
        let result = self
            .shared
            .send_command_on_session(&session, ServerMessage::Activate, DEFAULT_ACK_TIMEOUT)
            .await;
        if result.is_err() {
            let _ = session.cancel_tx.send(true);
        }
        result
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

    fn is_online(&self) -> bool {
        self.shared.online.load(Ordering::Acquire)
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
        self.shared
            .send_command_wait_ack(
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
        self.shared
            .send_command_wait_ack(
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
        self.shared
            .send_command_wait_ack(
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
        self.shared
            .send_command_wait_ack(ServerMessage::PlaybackCtrl { action }, DEFAULT_ACK_TIMEOUT)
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
        self.shared
            .send_command_wait_ack(ServerMessage::SendUdp(packet), DEFAULT_ACK_TIMEOUT)
            .await
    }

    async fn sync_voice_triggers(
        &self,
        keywords: Vec<String>,
        regex: Vec<String>,
    ) -> BackendResult<()> {
        self.shared
            .send_command_wait_ack(
                ServerMessage::SyncVoiceTriggers { keywords, regex },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn dialog_claimed(&self, dialog_id: String) -> BackendResult<()> {
        self.shared
            .send_command_wait_ack(
                ServerMessage::DialogClaimed { dialog_id },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn dialog_finished(&self, dialog_id: String, handled: bool) -> BackendResult<()> {
        self.shared
            .send_command_wait_ack(
                ServerMessage::DialogFinished { dialog_id, handled },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn set_voice_capture(&self, active: bool) -> BackendResult<()> {
        self.shared
            .send_command_wait_ack(
                ServerMessage::SetVoiceCapture { active },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn reopen_mic(&self) -> BackendResult<()> {
        self.shared
            .send_command_wait_ack(ServerMessage::ReopenMic, DEFAULT_ACK_TIMEOUT)
            .await
    }

    async fn set_input_mode(&self, mode: xa_speaker_types::VoiceInputMode) -> BackendResult<()> {
        self.shared
            .send_command_wait_ack(ServerMessage::SetInputMode { mode }, Duration::from_secs(15))
            .await
    }

    async fn set_indicator(&self, state: xa_agent_protocol::IndicatorState) -> BackendResult<()> {
        self.shared
            .send_command_wait_ack(ServerMessage::SetIndicator { state }, DEFAULT_ACK_TIMEOUT)
            .await
    }

    async fn self_update(
        &self,
        url: String,
        sha256: Option<String>,
        version: Option<String>,
    ) -> BackendResult<()> {
        self.shared
            .send_command_wait_ack(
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
        self.shared
            .send_command_wait_ack(ServerMessage::EnterStandby, Duration::from_secs(5))
            .await
    }

    async fn audio_capture_start(
        &self,
        session_id: &str,
        duplex: Option<xa_agent_protocol::AudioDuplex>,
    ) -> BackendResult<()> {
        self.shared
            .send_command_wait_ack(
                ServerMessage::AudioCaptureStart {
                    session_id: session_id.to_string(),
                    duplex,
                },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn audio_capture_stop(&self, session_id: &str) -> BackendResult<()> {
        self.shared
            .send_command_wait_ack(
                ServerMessage::AudioCaptureStop {
                    session_id: session_id.to_string(),
                },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn open_pcm_stream(&self, params: PcmStreamParams) -> BackendResult<PcmStreamHandle> {
        let sess = self.shared.current_session()?;
        let stream_id = NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed);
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
                                    let _ = shared.event_tx.send(BackendEvent::AudioUplinkFrame {
                                        device_id: shared.device_id.clone(),
                                        stream_id: frame.stream_id,
                                        payload: frame.payload,
                                    });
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
            if info.device_id != shared.device_id || shared.online.swap(true, Ordering::AcqRel) {
                let _ = sess.cancel_tx.send(true);
                return;
            }
            {
                let mut guard = shared
                    .device_info
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                *guard = Some(info.clone());
            }
            let _ = shared.event_tx.send(BackendEvent::Connected {
                source: BackendKind::Agent,
                device_id: shared.device_id.clone(),
                info,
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
        } => {
            let _ = shared.event_tx.send(BackendEvent::AudioUplinkStart {
                device_id: shared.device_id.clone(),
                stream_id,
                sample_rate,
                channels,
                format,
                s32_shift,
            });
        }
        AgentMessage::AudioUplinkStop { stream_id } => {
            let _ = shared.event_tx.send(BackendEvent::AudioUplinkStop {
                device_id: shared.device_id.clone(),
                stream_id,
            });
        }
        AgentMessage::CommandAck {
            reply_to,
            ok,
            error,
        } => {
            AgentShared::resolve_ack(sess, &reply_to, ok, error);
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
}
