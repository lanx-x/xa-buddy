use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::ws::{Message as AxumWsMsg, WebSocket as AxumWebSocket};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};
use xa_protocol::skill::DriverMode;
use xa_protocol::{
    AgentMessage, DeviceInfo, Envelope, InterruptMode, PlaybackAction, PlaybackStatus, RoutingMeta,
    ServerMessage, now_ms,
};

use crate::{
    DriverError, DriverEvent, DriverResult, OutboundFrame, PcmStreamHandle, PcmStreamParams,
    PlayUrlCmd, SpeakCmd, SpeakerDriver,
};

const PING_INTERVAL: Duration = Duration::from_secs(25);
const IDLE_TIMEOUT: Duration = Duration::from_secs(75);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_ACK_TIMEOUT: Duration = Duration::from_secs(15);
const SPEAK_ACK_TIMEOUT: Duration = Duration::from_secs(45);
const OUTBOUND_QUEUE_CAP: usize = 128;

static NEXT_STREAM_ID: AtomicU32 = AtomicU32::new(1000);
static NEXT_SESSION_GEN: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct EnhancedConfig {
    pub device_id: String,
    pub server_id: String,
    pub host: Option<String>,
    pub ws_port: u16,
    pub secret: Option<String>,
    pub mode: DriverMode,
    pub reconnect_initial_ms: u64,
    pub reconnect_max_ms: u64,
}

#[derive(Clone)]
struct ActiveSession {
    gen: u64,
    out_tx: mpsc::Sender<OutboundFrame>,
    cancel_tx: watch::Sender<bool>,
    pending_acks: Arc<Mutex<HashMap<String, oneshot::Sender<DriverResult<()>>>>>,
}

struct DriverShared {
    device_id: String,
    server_id: String,
    mode: DriverMode,
    online: AtomicBool,
    shut_down: AtomicBool,
    device_info: RwLock<Option<DeviceInfo>>,
    playback_status: RwLock<PlaybackStatus>,
    volume: RwLock<Option<u8>>,
    session: Mutex<Option<ActiveSession>>,
    event_tx: broadcast::Sender<DriverEvent>,
}

impl DriverShared {
    fn current_session(&self) -> DriverResult<ActiveSession> {
        let guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .clone()
            .ok_or_else(|| DriverError::Offline(self.device_id.clone()))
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
            self.online.store(true, Ordering::Release);
            old
        };
        if let Some(old) = prev {
            let _ = old.cancel_tx.send(true);
            let mut pending = old.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(DriverError::Offline(self.device_id.clone())));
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
                let _ = tx.send(Err(DriverError::Offline(self.device_id.clone())));
            }
            let _ = self.event_tx.send(DriverEvent::Disconnected {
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
                Err(DriverError::CommandFailed(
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
    ) -> DriverResult<()> {
        let env = Envelope::new(body, now_ms());
        let msg_id = env.msg_id.clone();
        let json = serde_json::to_string(&env)
            .map_err(|e| DriverError::Transport(format!("serialize command: {e}")))?;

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
            return Err(DriverError::Offline(self.device_id.clone()));
        }

        match tokio::time::timeout(timeout, ack_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(DriverError::Offline(self.device_id.clone())),
            Err(_) => Err(DriverError::Timeout(timeout.as_millis() as u64)),
        }
    }

    async fn send_command_wait_ack(
        &self,
        body: ServerMessage,
        timeout: Duration,
    ) -> DriverResult<()> {
        let sess = self.current_session()?;
        self.send_command_on_session(&sess, body, timeout).await
    }
}

struct PendingAckGuard {
    pending_acks: Arc<Mutex<HashMap<String, oneshot::Sender<DriverResult<()>>>>>,
    msg_id: String,
}

impl Drop for PendingAckGuard {
    fn drop(&mut self) {
        let mut pending = self.pending_acks.lock().unwrap_or_else(|e| e.into_inner());
        pending.remove(&self.msg_id);
    }
}

pub struct EnhancedDriver {
    shared: Arc<DriverShared>,
    shutdown_tx: watch::Sender<bool>,
}

impl EnhancedDriver {
    /// Creates an enhanced driver in LAN outbound mode and spawns the auto-reconnecting worker.
    pub fn spawn_lan(
        config: EnhancedConfig,
        event_tx: broadcast::Sender<DriverEvent>,
    ) -> Arc<Self> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let shared = Arc::new(DriverShared {
            device_id: config.device_id.clone(),
            server_id: config.server_id.clone(),
            mode: DriverMode::EnhancedLan,
            online: AtomicBool::new(false),
            shut_down: AtomicBool::new(false),
            device_info: RwLock::new(None),
            playback_status: RwLock::new(PlaybackStatus::Idle),
            volume: RwLock::new(None),
            session: Mutex::new(None),
            event_tx,
        });

        let worker_shared = shared.clone();
        tokio::spawn(async move {
            run_lan_reconnect_loop(config, worker_shared, shutdown_rx).await;
        });

        Arc::new(Self {
            shared,
            shutdown_tx,
        })
    }

    /// Creates an enhanced driver in Reverse inbound mode (waits for `attach_reverse_socket`).
    pub fn new_reverse(
        device_id: String,
        server_id: String,
        event_tx: broadcast::Sender<DriverEvent>,
    ) -> Arc<Self> {
        let (shutdown_tx, _) = watch::channel(false);
        let shared = Arc::new(DriverShared {
            device_id,
            server_id,
            mode: DriverMode::EnhancedReverse,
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
impl SpeakerDriver for EnhancedDriver {
    fn device_id(&self) -> &str {
        &self.shared.device_id
    }

    fn mode(&self) -> DriverMode {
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

    async fn speak(&self, mut cmd: SpeakCmd) -> DriverResult<()> {
        if cmd.meta.server_id.is_none() {
            cmd.meta.server_id = Some(self.shared.server_id.clone());
        }
        self.shared
            .send_command_wait_ack(
                ServerMessage::Speak {
                    meta: cmd.meta,
                    text: cmd.text,
                    interrupt_first: cmd.interrupt_first,
                },
                SPEAK_ACK_TIMEOUT,
            )
            .await
    }

    async fn play_url(&self, mut cmd: PlayUrlCmd) -> DriverResult<()> {
        if cmd.meta.server_id.is_none() {
            cmd.meta.server_id = Some(self.shared.server_id.clone());
        }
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

    async fn interrupt(
        &self,
        dialog_id: Option<String>,
        mode: InterruptMode,
    ) -> DriverResult<()> {
        self.shared
            .send_command_wait_ack(
                ServerMessage::Interrupt {
                    meta: RoutingMeta {
                        dialog_id,
                        server_id: Some(self.shared.server_id.clone()),
                        priority: xa_protocol::skill::priority::EMERGENCY,
                    },
                    mode,
                },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn playback_ctrl(&self, action: PlaybackAction) -> DriverResult<()> {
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

    async fn send_wol(&self, mac: &str, broadcast: &str, port: u16) -> DriverResult<()> {
        self.shared
            .send_command_wait_ack(
                ServerMessage::SendWol {
                    mac: mac.to_string(),
                    broadcast: broadcast.to_string(),
                    port,
                },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn sync_voice_triggers(
        &self,
        keywords: Vec<String>,
        regex: Vec<String>,
    ) -> DriverResult<()> {
        self.shared
            .send_command_wait_ack(
                ServerMessage::SyncVoiceTriggers { keywords, regex },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn dialog_claimed(&self, dialog_id: String) -> DriverResult<()> {
        self.shared
            .send_command_wait_ack(
                ServerMessage::DialogClaimed { dialog_id },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn dialog_finished(&self, dialog_id: String, handled: bool) -> DriverResult<()> {
        self.shared
            .send_command_wait_ack(
                ServerMessage::DialogFinished { dialog_id, handled },
                DEFAULT_ACK_TIMEOUT,
            )
            .await
    }

    async fn set_voice_capture(&self, active: bool) -> DriverResult<()> {
        self.shared
            .send_command_wait_ack(ServerMessage::SetVoiceCapture { active }, DEFAULT_ACK_TIMEOUT)
            .await
    }

    async fn reopen_mic(&self) -> DriverResult<()> {
        self.shared
            .send_command_wait_ack(ServerMessage::ReopenMic, DEFAULT_ACK_TIMEOUT)
            .await
    }

    async fn set_input_provider(
        &self,
        provider_id: String,
        params: serde_json::Value,
    ) -> DriverResult<()> {
        self.shared
            .send_command_wait_ack(
                ServerMessage::SetInputProvider {
                    provider_id,
                    params,
                },
                Duration::from_secs(15),
            )
            .await
    }

    async fn set_indicator(&self, state: xa_protocol::IndicatorState) -> DriverResult<()> {
        self.shared
            .send_command_wait_ack(ServerMessage::SetIndicator { state }, DEFAULT_ACK_TIMEOUT)
            .await
    }

    async fn self_update(
        &self,
        url: String,
        sha256: Option<String>,
        version: Option<String>,
    ) -> DriverResult<()> {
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

    async fn enter_standby(&self) -> DriverResult<()> {
        self.shared
            .send_command_wait_ack(ServerMessage::EnterStandby, Duration::from_secs(5))
            .await
    }

    async fn open_pcm_stream(&self, mut params: PcmStreamParams) -> DriverResult<PcmStreamHandle> {
        let sess = self.shared.current_session()?;
        let stream_id = NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed);
        if params.meta.server_id.is_none() {
            params.meta.server_id = Some(self.shared.server_id.clone());
        }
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

        Ok(PcmStreamHandle::new(stream_id, sess.out_tx))
    }

    fn shutdown(&self) {
        let prev = {
            let mut guard = self.shared.session.lock().unwrap_or_else(|e| e.into_inner());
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
                let _ = tx.send(Err(DriverError::Offline(self.shared.device_id.clone())));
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

async fn run_lan_reconnect_loop(
    config: EnhancedConfig,
    shared: Arc<DriverShared>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let host = match config.host.as_deref().filter(|h| !h.is_empty()) {
        Some(h) => h.to_string(),
        None => {
            warn!(device_id = %config.device_id, "LAN enhanced driver missing host; stopping worker");
            return;
        }
    };

    let initial_ms = config.reconnect_initial_ms.max(200);
    let max_ms = config.reconnect_max_ms.max(initial_ms);
    let mut backoff_ms = initial_ms;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let ws_url = format!("ws://{}:{}/ws", host, config.ws_port);
        debug!(device_id = %config.device_id, %ws_url, "dialing xa-agent");

        let req_res = build_ws_request(&ws_url, config.secret.as_deref());
        let req = match req_res {
            Ok(r) => r,
            Err(err) => {
                warn!(device_id = %config.device_id, error = %err, "invalid ws request");
                break;
            }
        };

        let connect_fut = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async(req),
        );

        let connected = tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() { break; }
                continue;
            }
            res = connect_fut => res,
        };

        match connected {
            Ok(Ok((ws_stream, _))) => {
                info!(device_id = %config.device_id, %ws_url, "connected to xa-agent");
                backoff_ms = initial_ms;
                let (ws_tx, ws_rx) = ws_stream.split();
                run_session(
                    shared.clone(),
                    ws_tx,
                    ws_rx,
                    shutdown_rx.clone(),
                    |frame| match frame {
                        OutboundFrame::Text(t) => TungMsg::Text(t.into()),
                        OutboundFrame::Binary(b) => TungMsg::Binary(b.into()),
                    },
                    |msg| match msg {
                        TungMsg::Text(t) => IncomingFrame::Text(t.to_string()),
                        TungMsg::Binary(b) => IncomingFrame::Binary(b.to_vec()),
                        TungMsg::Ping(_) | TungMsg::Pong(_) => IncomingFrame::KeepAlive,
                        TungMsg::Close(_) => IncomingFrame::Close,
                        _ => IncomingFrame::KeepAlive,
                    },
                )
                .await;
                info!(device_id = %config.device_id, "xa-agent session ended; will reconnect");
            }
            Ok(Err(err)) => {
                debug!(device_id = %config.device_id, %ws_url, error = %err, "failed to connect to xa-agent");
            }
            Err(_) => {
                debug!(device_id = %config.device_id, %ws_url, "timed out connecting to xa-agent");
            }
        }

        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() { break; }
            }
            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
        }
        backoff_ms = (backoff_ms * 2).min(max_ms);
    }
}

fn build_ws_request(
    ws_url: &str,
    secret: Option<&str>,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, String> {
    let mut req = ws_url
        .into_client_request()
        .map_err(|e| format!("into_client_request: {e}"))?;
    if let Some(secret) = secret.filter(|s| !s.is_empty()) {
        let header_val = format!("Bearer {secret}")
            .parse()
            .map_err(|e| format!("invalid auth header: {e}"))?;
        req.headers_mut().insert("authorization", header_val);
    }
    Ok(req)
}

async fn run_session<S, R, M, E, FEncode, FDecode>(
    shared: Arc<DriverShared>,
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
        debug!(device_id = %shared.device_id, "rejecting session install on shut-down driver");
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
                                if let Ok(frame) = xa_protocol::PcmFrame::decode(&bytes) {
                                    let _ = shared.event_tx.send(DriverEvent::AudioUplinkFrame {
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

fn handle_agent_text(
    shared: &DriverShared,
    sess: &ActiveSession,
    raw_text: &str,
) {
    let env: Envelope<AgentMessage> = match serde_json::from_str(raw_text) {
        Ok(e) => e,
        Err(err) => {
            warn!(device_id = %shared.device_id, error = %err, "invalid agent JSON frame");
            return;
        }
    };

    match env.body {
        AgentMessage::Hello(info) => {
            {
                let mut guard = shared
                    .device_info
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                *guard = Some(info.clone());
            }
            let _ = shared.event_tx.send(DriverEvent::Connected {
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
            let _ = shared.event_tx.send(DriverEvent::VoiceCommand {
                device_id: shared.device_id.clone(),
                dialog_id,
                text,
                voiceprint_name,
                wake_word,
                target_skill,
            });
        }
        AgentMessage::PlaybackState {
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
            let _ = shared.event_tx.send(DriverEvent::PlaybackState {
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
            let _ = shared.event_tx.send(DriverEvent::DialogEvent {
                device_id: shared.device_id.clone(),
                dialog_id,
                phase,
                is_factory,
                estimated_tts_ms,
            });
        }
        AgentMessage::FactoryMediaStarted { dialog_id } => {
            let _ = shared.event_tx.send(DriverEvent::FactoryMediaStarted {
                device_id: shared.device_id.clone(),
                dialog_id,
            });
        }
        AgentMessage::PreemptEvent {
            stage,
            dialog_id,
            namespace,
            name,
            detail,
        } => {
            let _ = shared.event_tx.send(DriverEvent::PreemptEvent {
                device_id: shared.device_id.clone(),
                stage,
                dialog_id,
                namespace,
                name,
                detail,
            });
        }
        AgentMessage::InputProviderStatus {
            requested,
            active,
            detail,
        } => {
            let _ = shared.event_tx.send(DriverEvent::InputProviderStatus {
                device_id: shared.device_id.clone(),
                requested,
                active,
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
            let _ = shared.event_tx.send(DriverEvent::AudioUplinkStart {
                device_id: shared.device_id.clone(),
                stream_id,
                sample_rate,
                channels,
                format,
                s32_shift,
            });
        }
        AgentMessage::AudioUplinkStop { stream_id } => {
            let _ = shared.event_tx.send(DriverEvent::AudioUplinkStop {
                device_id: shared.device_id.clone(),
                stream_id,
            });
        }
        AgentMessage::CommandAck {
            reply_to,
            ok,
            error,
        } => {
            DriverShared::resolve_ack(sess, &reply_to, ok, error);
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
    use axum::Router;
    use axum::extract::ws::WebSocketUpgrade;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn enhanced_lan_driver_connects_speaks_and_receives_voice() {
        // Spin up a minimal mock xa-agent WS server
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let app = Router::new().route(
            "/ws",
            get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    let hello = Envelope::new(
                        AgentMessage::Hello(DeviceInfo {
                            device_id: "mock-lx06".into(),
                            vendor: "xiaomi".into(),
                            model: "LX06".into(),
                            hostname: "mock".into(),
                            ws_port: 9090,
                            agent_version: "0.1.0".into(),
                            capabilities: vec!["tts".into(), "wol".into()],
                            speaker_caps: Default::default(),
                            sn: None,
                            firmware_version: None,
                            mic_muted: None,
                        }),
                        now_ms(),
                    );
                    let _ = socket
                        .send(AxumWsMsg::Text(serde_json::to_string(&hello).unwrap().into()))
                        .await;

                    let vc = Envelope::new(
                        AgentMessage::VoiceCommand {
                            dialog_id: "dlg-1".into(),
                            text: "唤醒台式机".into(),
                            voiceprint_name: "".into(),
                            wake_word: None,
                            target_skill: None,
                        },
                        now_ms(),
                    );
                    let _ = socket
                        .send(AxumWsMsg::Text(serde_json::to_string(&vc).unwrap().into()))
                        .await;

                    while let Some(Ok(AxumWsMsg::Text(text))) = socket.recv().await {
                        if let Ok(env) = serde_json::from_str::<Envelope<ServerMessage>>(&text) {
                            let ack = Envelope::new(
                                AgentMessage::CommandAck {
                                    reply_to: env.msg_id,
                                    ok: true,
                                    error: None,
                                },
                                now_ms(),
                            );
                            let _ = socket
                                .send(AxumWsMsg::Text(
                                    serde_json::to_string(&ack).unwrap().into(),
                                ))
                                .await;
                        }
                    }
                })
                .into_response()
            }),
        );

        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (ev_tx, mut ev_rx) = broadcast::channel(32);
        let driver = EnhancedDriver::spawn_lan(
            EnhancedConfig {
                device_id: "mock-lx06".into(),
                server_id: "srv-test".into(),
                host: Some(addr.ip().to_string()),
                ws_port: addr.port(),
                secret: None,
                mode: DriverMode::EnhancedLan,
                reconnect_initial_ms: 200,
                reconnect_max_ms: 1000,
            },
            ev_tx,
        );

        let mut got_connected = false;
        let mut got_voice = false;
        for _ in 0..4 {
            if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv()).await {
                match ev {
                    DriverEvent::Connected { device_id, .. } if device_id == "mock-lx06" => {
                        got_connected = true;
                    }
                    DriverEvent::VoiceCommand { text, .. } if text == "唤醒台式机" => {
                        got_voice = true;
                    }
                    _ => {}
                }
            }
            if got_connected && got_voice {
                break;
            }
        }

        assert!(got_connected);
        assert!(got_voice);
        assert!(driver.is_online());

        driver
            .speak(SpeakCmd {
                text: "测试播报".into(),
                meta: RoutingMeta::default(),
                interrupt_first: false,
            })
            .await
            .unwrap();

        driver.shutdown();
        server_task.abort();
    }

    #[test]
    fn shutdown_prevents_subsequent_session_installation() {
        let (ev_tx, _) = broadcast::channel(8);
        let driver = EnhancedDriver::new_reverse("rev-1".into(), "srv-test".into(), ev_tx);
        // Shutdown before any reverse socket attaches (0 watch receivers)
        driver.shutdown();
        assert!(*driver.shutdown_tx.subscribe().borrow());

        let (out_tx, _out_rx) = mpsc::channel(4);
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        assert!(driver.shared.install_session(1, out_tx, cancel_tx).is_none());
        assert!(!driver.is_online());
    }
}
