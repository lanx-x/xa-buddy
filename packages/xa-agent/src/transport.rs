use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::sync::{broadcast, mpsc, watch, Mutex as AsyncMutex};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tracing::{debug, info, warn};
use xa_agent_protocol::{
    AgentMessage, DeviceInfo, Envelope, PcmFrame, PlaybackAction, PlaybackEvent, ServerMessage,
    VoiceInputMode,
};

use crate::config::{AgentConfig, ServerConfig};
use crate::executor::{self, SpeakerExecutor};
use crate::platform::{DialogSignal, InputRouter, SpeakerPlatform};

const PING_INTERVAL: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const OUTBOUND_QUEUE_CAP: usize = 128;
const COMMAND_QUEUE_CAP: usize = 32;
const INTERRUPT_QUEUE_CAP: usize = 8;
const MAX_WS_MESSAGE_BYTES: usize = 256 * 1024;
const MAX_CONTROL_TEXT_BYTES: usize = 64 * 1024;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

struct StandbyState {
    active: bool,
    playback_monitor: Option<(watch::Sender<bool>, JoinHandle<()>)>,
}

/// Manages active vs zero-footprint standby mode for `xa-agent`.
/// In standby, all hooks/bind-mounts are unmounted, voice inputs & playback pollers
/// are stopped, and only the outbound connection remains alive so the speaker behaves 100% stock.
pub struct StandbyController {
    platform: Arc<dyn SpeakerPlatform>,
    inputs: InputRouter,
    event_tx: broadcast::Sender<AgentMessage>,
    poll_interval: Duration,
    state: AsyncMutex<StandbyState>,
    playback: watch::Sender<Option<String>>,
}

impl StandbyController {
    pub fn new(
        platform: Arc<dyn SpeakerPlatform>,
        inputs: InputRouter,
        event_tx: broadcast::Sender<AgentMessage>,
        poll_interval: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            platform,
            inputs,
            event_tx,
            poll_interval,
            playback: watch::channel(None).0,
            state: AsyncMutex::new(StandbyState {
                active: false,
                playback_monitor: None,
            }),
        })
    }

    pub async fn activate(&self) -> anyhow::Result<()> {
        let mut st = self.state.lock().await;
        if st.active {
            return Ok(());
        }
        self.inputs.switch_mode(VoiceInputMode::Local).await?;
        let (tx, rx) = watch::channel(false);
        let handle = executor::spawn_playback_monitor(
            self.platform.media_control(),
            self.poll_interval,
            self.event_tx.clone(),
            self.playback.subscribe(),
            rx,
        );
        st.playback_monitor = Some((tx, handle));
        st.active = true;
        Ok(())
    }

    pub async fn enter_standby(&self, reason: &str) {
        let monitor = {
            let mut st = self.state.lock().await;
            if !st.active {
                None
            } else {
                st.active = false;
                st.playback_monitor.take()
            }
        };

        if let Some((stop_tx, handle)) = monitor {
            let _ = stop_tx.send(true);
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }

        self.playback.send_replace(None);
        self.inputs.shutdown().await;
        for input in self.platform.voice_inputs() {
            let _ = input.stop().await;
        }
        self.platform
            .audio_output()
            .pcm_streams()
            .cancel_all()
            .await;
        info!(%reason, "xa-agent entered standby mode (hooks unmounted, pollers stopped, outbound connection ready)");
    }
}

#[derive(Clone)]
pub struct AgentRuntime {
    pub config: Arc<AgentConfig>,
    pub device_info: DeviceInfo,
    pub platform: Arc<dyn SpeakerPlatform>,
    pub inputs: InputRouter,
    pub standby: Arc<StandbyController>,
    pub event_tx: broadcast::Sender<AgentMessage>,
    pub audio_uplink_tx: broadcast::Sender<Vec<u8>>,
    pub input_sink: crate::platform::InputSink,
    pub audio_capture: Arc<AsyncMutex<Option<AudioCaptureEntry>>>,
    pub shutdown_tx: watch::Sender<bool>,
    pub shutdown: watch::Receiver<bool>,
}

pub struct AudioCaptureEntry {
    session_id: String,
    dedicated: Option<Arc<dyn crate::platform::VoiceInput>>,
}

impl AgentRuntime {
    /// Unified device-level interrupt via `SpeakerPlatform::audio_output()`.
    async fn interrupt_all(
        &self,
        dialog_id: Option<&str>,
        mode: xa_agent_protocol::InterruptMode,
    ) -> anyhow::Result<()> {
        self.standby.playback.send_replace(None);
        self.platform.audio_output().stop_all(dialog_id, mode).await
    }

    async fn start_audio_capture(
        &self,
        session_id: &str,
        requested_duplex: Option<xa_agent_protocol::AudioDuplex>,
    ) -> anyhow::Result<()> {
        use xa_agent_protocol::AudioDuplex;

        let mut state = self.audio_capture.lock().await;
        if let Some(entry) = state.as_ref() {
            if entry.session_id == session_id {
                return Ok(());
            }
            anyhow::bail!("另一个双向音频会话正在使用麦克风");
        }
        let desired = requested_duplex.unwrap_or_else(|| self.platform.audio_session_capability().duplex);
        let preferred = self.platform.audio_capture_ids(desired);
        if self.inputs.active_is_audio_stream().await {
            let (_, active_id, _) = self.inputs.current_status().await;
            let can_reuse = match desired {
                AudioDuplex::Half => true,
                AudioDuplex::Full => preferred
                    .first()
                    .is_some_and(|preferred_id| *preferred_id == active_id),
            };
            if can_reuse {
                *state = Some(AudioCaptureEntry {
                    session_id: session_id.to_string(),
                    dedicated: None,
                });
                info!(
                    session_id,
                    provider = %active_id,
                    duplex = ?desired,
                    "audio session reusing active audio-stream uplink"
                );
                return Ok(());
            }
        }

        let mut last_error = None;
        for provider_id in preferred {
            let Some(provider) = self
                .platform
                .voice_inputs()
                .into_iter()
                .find(|input| input.descriptor().id == provider_id)
            else {
                continue;
            };
            match provider
                .start(self.input_sink.clone(), serde_json::Value::Null)
                .await
            {
                Ok(detail) => {
                    *state = Some(AudioCaptureEntry {
                        session_id: session_id.to_string(),
                        dedicated: Some(provider),
                    });
                    info!(
                        session_id,
                        provider = %provider_id,
                        duplex = ?desired,
                        %detail,
                        "audio session dedicated capture started"
                    );
                    return Ok(());
                }
                Err(err) => {
                    warn!(
                        session_id,
                        provider = %provider_id,
                        duplex = ?desired,
                        error = %err,
                        "audio session capture provider failed"
                    );
                    let _ = provider.stop().await;
                    last_error = Some(format!("{provider_id}: {err}"));
                }
            }
        }
        let suffix = last_error
            .map(|err| format!(" ({err})"))
            .unwrap_or_default();
        anyhow::bail!("当前音箱不支持双向音频采集{suffix}")
    }

    async fn stop_audio_capture(&self, session_id: Option<&str>) {
        let mut state = self.audio_capture.lock().await;
        let matches = state
            .as_ref()
            .is_some_and(|entry| session_id.is_none_or(|id| entry.session_id == id));
        if !matches {
            return;
        }
        if let Some(entry) = state.take() {
            if let Some(provider) = entry.dedicated {
                if let Err(err) = provider.stop().await {
                    warn!(session_id = %entry.session_id, error = %err, "failed to stop audio session capture");
                }
            }
            info!(session_id = %entry.session_id, "audio session capture stopped");
        }
    }

    async fn execute_queued_command(
        &self,
        reply_to: String,
        cmd: ServerMessage,
        out_tx: &mpsc::Sender<String>,
        session_cancel_tx: &watch::Sender<bool>,
    ) {
        let default_mode = self.config.playback.default_interrupt_mode;
        match cmd {
            ServerMessage::Speak {
                meta,
                text,
                interrupt_first,
                voice,
            } => {
                if interrupt_first {
                    if let Err(err) = self
                        .interrupt_all(meta.dialog_id.as_deref(), default_mode)
                        .await
                    {
                        warn!(error = %err, "interrupt_first before speak failed");
                    }
                }
                self.inputs
                    .notify(DialogSignal::BeforePlayback {
                        dialog_id: meta.dialog_id.as_deref(),
                    })
                    .await;
                let res = self
                    .platform
                    .audio_output()
                    .speak_native_with_voice(&text, voice.as_deref())
                    .await;
                if !send_ack(out_tx, reply_to, res) {
                    let _ = session_cancel_tx.send(true);
                }
            }
            ServerMessage::PlayUrl {
                meta,
                url,
                interrupt_first,
                seek_ms,
            } => {
                if interrupt_first {
                    if let Err(err) = self
                        .interrupt_all(meta.dialog_id.as_deref(), default_mode)
                        .await
                    {
                        warn!(error = %err, "interrupt_first before play_url failed");
                    }
                }
                self.inputs
                    .notify(DialogSignal::BeforePlayback {
                        dialog_id: meta.dialog_id.as_deref(),
                    })
                    .await;
                self.standby.playback.send_replace(None);
                let res = self.platform.audio_output().play_url(&url).await;
                if res.is_ok() {
                    self.standby.playback.send_replace(meta.playback_id.clone());
                }
                if res.is_ok() {
                    if let Some(target_ms) = seek_ms.filter(|&ms| ms >= 2_000) {
                        let platform = Arc::clone(&self.platform);
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(1_200)).await;
                            if let Err(err) =
                                platform.media_control().seek_position(target_ms).await
                            {
                                debug!(error = %err, target_ms, "deferred seek_position after play_url failed");
                            } else {
                                info!(target_ms, "applied seek_ms resume position after play_url");
                            }
                        });
                    }
                }
                if !send_ack(out_tx, reply_to, res) {
                    let _ = session_cancel_tx.send(true);
                }
            }
            ServerMessage::PlaybackCtrl { action } => match action {
                PlaybackAction::Play => {
                    let res = self.platform.media_control().play().await;
                    if !send_ack(out_tx, reply_to, res) {
                        let _ = session_cancel_tx.send(true);
                    }
                }
                PlaybackAction::Pause => {
                    let res = self.platform.media_control().pause().await;
                    if !send_ack(out_tx, reply_to, res) {
                        let _ = session_cancel_tx.send(true);
                    }
                }
                PlaybackAction::SetVolume { volume } => {
                    let res = self.platform.media_control().set_volume_pct(volume).await;
                    if !send_ack(out_tx, reply_to, res) {
                        let _ = session_cancel_tx.send(true);
                    }
                }
                PlaybackAction::GetStatus => {
                    match self.platform.media_control().playback_snapshot().await {
                        Ok(snap) => {
                            if let Some(state_msg) = encode_agent_msg(AgentMessage::PlaybackState {
                                playback_id: self.standby.playback.borrow().clone(),
                                status: snap.status,
                                event: PlaybackEvent::StateChanged,
                                position_ms: snap.position_ms,
                                duration_ms: snap.duration_ms,
                            }) {
                                let _ = out_tx.try_send(state_msg);
                            }
                            if !send_ack(out_tx, reply_to, Ok(())) {
                                let _ = session_cancel_tx.send(true);
                            }
                        }
                        Err(err) => {
                            if !send_ack(out_tx, reply_to, Err(err)) {
                                let _ = session_cancel_tx.send(true);
                            }
                        }
                    }
                }
            },
            ServerMessage::SendUdp(packet) => {
                let res = crate::udp::send(&packet).await;
                if !send_ack(out_tx, reply_to, res) {
                    let _ = session_cancel_tx.send(true);
                }
            }
            ServerMessage::SelfUpdate {
                url,
                sha256,
                version,
            } => {
                info!(version = ?version, "starting remote xa-agent self-update");
                match self.platform.self_update(&url, sha256.as_deref()).await {
                    Ok((staged_tmp, exe_path)) => {
                        let restart_res =
                            SpeakerExecutor::schedule_detached_restart(&staged_tmp, &exe_path);
                        let ack_ok = send_ack(
                            out_tx,
                            reply_to,
                            restart_res
                                .as_ref()
                                .map(|_| ())
                                .map_err(|e| anyhow::anyhow!("{e}")),
                        );
                        if restart_res.is_ok() {
                            // Brief delay so the ACK frame flushes over WebSocket before exit
                            let shutdown_tx = self.shutdown_tx.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                                let _ = shutdown_tx.send(true);
                            });
                        } else if !ack_ok {
                            let _ = session_cancel_tx.send(true);
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "xa-agent self-update failed");
                        if !send_ack(out_tx, reply_to, Err(err)) {
                            let _ = session_cancel_tx.send(true);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub async fn handle_binary_frame(&self, session_id: u64, data: &[u8]) {
        match PcmFrame::decode(data) {
            Ok(frame) => {
                if let Err(err) = self
                    .platform
                    .audio_output()
                    .pcm_streams()
                    .write_chunk(session_id, frame.stream_id, frame.payload)
                    .await
                {
                    warn!(
                        session_id,
                        stream_id = frame.stream_id,
                        error = %err,
                        "failed to write PCM frame"
                    );
                }
            }
            Err(err) => {
                warn!(session_id, error = %err, "invalid binary frame received");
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

async fn run_session<S, R, M, E, FEncodeText, FEncodeBin, FDecode>(
    session_id: u64,
    label: &str,
    mut ws_tx: S,
    mut ws_rx: R,
    runtime: &AgentRuntime,
    encode_text: FEncodeText,
    encode_bin: FEncodeBin,
    decode_msg: FDecode,
) -> anyhow::Result<()>
where
    S: Sink<M, Error = E> + Unpin + Send + 'static,
    R: Stream<Item = Result<M, E>> + Unpin,
    M: Send + 'static,
    E: std::fmt::Display + Send + 'static,
    FEncodeText: Fn(String) -> M + Send + 'static,
    FEncodeBin: Fn(Vec<u8>) -> M + Send + 'static,
    FDecode: Fn(M) -> IncomingFrame,
{
    let (out_tx, mut out_rx) = mpsc::channel::<String>(OUTBOUND_QUEUE_CAP);
    let (bin_tx, mut bin_rx) = mpsc::channel::<Vec<u8>>(32);

    // Dedicated writer task with strict priority for control text frames over
    // best-effort audio uplink binary frames so uplink never stalls commands.
    let label_owned = label.to_string();
    let mut writer_handle = tokio::spawn(async move {
        loop {
            let msg = tokio::select! {
                biased;
                maybe_text = out_rx.recv() => {
                    match maybe_text {
                        Some(text) => encode_text(text),
                        None => break,
                    }
                }
                maybe_bin = bin_rx.recv() => {
                    match maybe_bin {
                        Some(bytes) => encode_bin(bytes),
                        None => continue,
                    }
                }
            };
            match tokio::time::timeout(WS_SEND_TIMEOUT, ws_tx.send(msg)).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    debug!(session_id, label = %label_owned, error = %err, "WS write error");
                    break;
                }
                Err(_) => {
                    warn!(session_id, label = %label_owned, "WS write timed out, closing session");
                    break;
                }
            }
        }
    });

    if let Some(hello) = encode_agent_msg(AgentMessage::Hello(runtime.device_info.clone())) {
        if out_tx.send(hello).await.is_err() {
            anyhow::bail!("writer closed before sending hello on {label}");
        }
    }
    let (mode, detail) = runtime.inputs.current_mode_status().await;
    if !detail.is_empty() {
        if let Some(status_msg) =
            encode_agent_msg(AgentMessage::InputModeStatus { mode, detail })
        {
            let _ = out_tx.try_send(status_msg);
        }
    }

    // Per-session bounded command worker: preserves ordering (e.g., speak -> play_url),
    // caps concurrency, and stops executing queued commands on disconnect.
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<(String, ServerMessage)>(COMMAND_QUEUE_CAP);
    let (session_cancel_tx, mut session_cancel_rx) = watch::channel(false);
    let worker_runtime = runtime.clone();
    let worker_out_tx = out_tx.clone();
    let worker_cancel_tx = session_cancel_tx.clone();
    let worker_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = session_cancel_rx.changed() => {
                    if *session_cancel_rx.borrow() {
                        break;
                    }
                }
                maybe_cmd = cmd_rx.recv() => {
                    match maybe_cmd {
                        Some((reply_to, cmd)) => {
                            worker_runtime
                                .execute_queued_command(reply_to, cmd, &worker_out_tx, &worker_cancel_tx)
                                .await;
                        }
                        None => break,
                    }
                }
            }
        }
    });

    // Dedicated bounded interrupt worker: bypasses long-running Speak/PlayUrl commands
    // while bounding concurrency and cancelling cleanly on session disconnect.
    let (int_tx, mut int_rx) =
        mpsc::channel::<(String, Option<String>, xa_agent_protocol::InterruptMode)>(
            INTERRUPT_QUEUE_CAP,
        );
    let mut int_cancel_rx = session_cancel_tx.subscribe();
    let int_output = runtime.platform.audio_output();
    let int_out_tx = out_tx.clone();
    let int_cancel_tx = session_cancel_tx.clone();
    let interrupt_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = int_cancel_rx.changed() => {
                    if *int_cancel_rx.borrow() {
                        break;
                    }
                }
                maybe_int = int_rx.recv() => {
                    match maybe_int {
                        Some((reply_to, dialog_id, mode)) => {
                            let res = tokio::select! {
                                biased;
                                _ = int_cancel_rx.changed() => break,
                                r = int_output.stop_all(dialog_id.as_deref(), mode) => r,
                            };
                            if !send_ack(&int_out_tx, reply_to, res) {
                                let _ = int_cancel_tx.send(true);
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        }
    });

    let mut event_rx = runtime.event_tx.subscribe();
    let mut uplink_rx = runtime.audio_uplink_tx.subscribe();
    let mut shutdown_rx = runtime.shutdown.clone();
    let mut loop_cancel_rx = session_cancel_tx.subscribe();
    let mut ping_ticker = tokio::time::interval(PING_INTERVAL);
    ping_ticker.tick().await;
    let mut last_rx = Instant::now();

    let session_result: anyhow::Result<()> = loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break Ok(());
                }
            }
            _ = loop_cancel_rx.changed() => {
                if *loop_cancel_rx.borrow() {
                    break Err(anyhow::anyhow!("session aborted due to outbound backpressure"));
                }
            }
            _ = ping_ticker.tick() => {
                if last_rx.elapsed() > IDLE_TIMEOUT {
                    warn!(session_id, label, "WebSocket session timed out (no peer activity)");
                    break Err(anyhow::anyhow!("peer idle timeout"));
                }
                if let Some(ping) = encode_agent_msg(AgentMessage::Ping) {
                    if out_tx.try_send(ping).is_err() {
                        break Err(anyhow::anyhow!("outbound queue full or closed on ping"));
                    }
                }
            }
            evt = event_rx.recv() => {
                match evt {
                    Ok(msg) => {
                        if let Some(text) = encode_agent_msg(msg) {
                            if out_tx.try_send(text).is_err() {
                                warn!(session_id, label, "outbound queue full or closed, dropping event");
                                if out_tx.is_closed() {
                                    break Err(anyhow::anyhow!("writer task stopped"));
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!(session_id, label, skipped = n, "broadcast receiver lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break Ok(()),
                }
            }
            bin = uplink_rx.recv() => {
                match bin {
                    Ok(bytes) => {
                        // Best-effort drop on backpressure so audio never blocks control frames
                        let _ = bin_tx.try_send(bytes);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {}
                }
            }
            incoming = ws_rx.next() => {
                if out_tx.is_closed() {
                    break Err(anyhow::anyhow!("writer task stopped"));
                }
                match incoming {
                    Some(Ok(msg)) => {
                        last_rx = Instant::now();
                        match decode_msg(msg) {
                            IncomingFrame::Text(text) => {
                                if !handle_incoming_text(
                                    runtime,
                                    session_id,
                                    &text,
                                    &cmd_tx,
                                    &int_tx,
                                    &out_tx,
                                )
                                .await
                                {
                                    break Err(anyhow::anyhow!("failed to enqueue command ack"));
                                }
                            }
                            IncomingFrame::Binary(bytes) => {
                                runtime.handle_binary_frame(session_id, &bytes).await;
                            }
                            IncomingFrame::KeepAlive => {}
                            IncomingFrame::Close => break Ok(()),
                        }
                    }
                    Some(Err(err)) => {
                        debug!(session_id, label, error = %err, "WebSocket receive error");
                        break Err(anyhow::anyhow!("{err}"));
                    }
                    None => break Ok(()),
                }
            }
        }
    };

    // Tear down session workers, writer, and any PCM stream owned by this session.
    let _ = session_cancel_tx.send(true);
    drop(cmd_tx);
    drop(int_tx);
    drop(bin_tx);
    drop(out_tx);
    runtime
        .platform
        .audio_output()
        .pcm_streams()
        .cancel_by_owner(session_id)
        .await;
    worker_handle.abort();
    interrupt_handle.abort();
    let _ = worker_handle.await;
    let _ = interrupt_handle.await;
    if tokio::time::timeout(Duration::from_secs(2), &mut writer_handle)
        .await
        .is_err()
    {
        writer_handle.abort();
        let _ = writer_handle.await;
    }

    runtime.stop_audio_capture(None).await;
    runtime
        .inputs
        .notify(DialogSignal::VoiceCapture { active: false })
        .await;
    runtime.standby.enter_standby("disconnected").await;

    session_result
}

async fn handle_incoming_text(
    runtime: &AgentRuntime,
    session_id: u64,
    raw: &str,
    cmd_tx: &mpsc::Sender<(String, ServerMessage)>,
    int_tx: &mpsc::Sender<(String, Option<String>, xa_agent_protocol::InterruptMode)>,
    out_tx: &mpsc::Sender<String>,
) -> bool {
    if raw.len() > MAX_CONTROL_TEXT_BYTES {
        warn!(
            session_id,
            len = raw.len(),
            max = MAX_CONTROL_TEXT_BYTES,
            "dropping oversized control text frame"
        );
        return true;
    }

    let env: Envelope<ServerMessage> = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(err) => {
            warn!(session_id, error = %err, "failed to parse ServerMessage JSON");
            return true;
        }
    };

    let reply_to = env.msg_id.clone();
    let default_mode = runtime.config.playback.default_interrupt_mode;

    if !matches!(
        &env.body,
        ServerMessage::Activate
            | ServerMessage::EnterStandby
            | ServerMessage::Ping
            | ServerMessage::Pong
            | ServerMessage::SelfUpdate { .. }
    ) && !runtime.standby.state.lock().await.active
    {
        return send_ack(out_tx, reply_to, Err(anyhow::anyhow!("agent in standby")));
    }
    match env.body {
        ServerMessage::Ping => {
            if let Some(msg) = encode_agent_msg(AgentMessage::Pong) {
                let _ = out_tx.try_send(msg);
            }
            true
        }
        ServerMessage::Pong => true,

        // Stream lifecycle commands execute inline so they stay strictly ordered
        // with subsequent WebSocket Binary PCM frames on the same socket.
        ServerMessage::StreamStart {
            meta,
            stream_id,
            sample_rate,
            channels,
            format,
            interrupt_first,
        } => {
            if interrupt_first {
                if let Err(err) = runtime
                    .interrupt_all(meta.dialog_id.as_deref(), default_mode)
                    .await
                {
                    warn!(session_id, error = %err, "interrupt_first before stream_start failed");
                }
            }
            runtime
                .inputs
                .notify(DialogSignal::BeforePlayback {
                    dialog_id: meta.dialog_id.as_deref(),
                })
                .await;
            let res = runtime
                .platform
                .audio_output()
                .pcm_streams()
                .start(session_id, stream_id, sample_rate, channels, &format)
                .await;
            send_ack(out_tx, reply_to, res)
        }
        ServerMessage::SyncVoiceTriggers { keywords, regex } => {
            runtime
                .inputs
                .notify(DialogSignal::TriggersUpdated {
                    keywords: &keywords,
                    regex: &regex,
                })
                .await;
            send_ack(out_tx, reply_to, Ok(()))
        }
        ServerMessage::SetVoiceCapture { active } => {
            runtime
                .inputs
                .notify(DialogSignal::VoiceCapture { active })
                .await;
            send_ack(out_tx, reply_to, Ok(()))
        }
        ServerMessage::ReopenMic => {
            let res = runtime.platform.reopen_mic().await;
            send_ack(out_tx, reply_to, res)
        }
        ServerMessage::DialogClaimed { dialog_id } => {
            runtime
                .inputs
                .notify(DialogSignal::Claimed {
                    dialog_id: &dialog_id,
                })
                .await;
            send_ack(out_tx, reply_to, Ok(()))
        }
        ServerMessage::DialogFinished { dialog_id, handled } => {
            runtime
                .inputs
                .notify(DialogSignal::Finished {
                    dialog_id: &dialog_id,
                    handled,
                })
                .await;
            send_ack(out_tx, reply_to, Ok(()))
        }
        ServerMessage::SetInputMode { mode } => {
            let res = runtime.inputs.switch_mode(mode).await.map(|_| ());
            send_ack(out_tx, reply_to, res)
        }
        ServerMessage::AudioCaptureStart { session_id, duplex } => {
            let res = runtime.start_audio_capture(&session_id, duplex).await;
            send_ack(out_tx, reply_to, res)
        }
        ServerMessage::AudioCaptureStop { session_id } => {
            runtime.stop_audio_capture(Some(&session_id)).await;
            send_ack(out_tx, reply_to, Ok(()))
        }
        ServerMessage::SetIndicator { state } => {
            let res = runtime.platform.set_indicator(state).await;
            send_ack(out_tx, reply_to, res)
        }
        ServerMessage::Activate => send_ack(out_tx, reply_to, runtime.standby.activate().await),
        ServerMessage::EnterStandby => {
            runtime.stop_audio_capture(None).await;
            runtime.standby.enter_standby("requested by server").await;
            send_ack(out_tx, reply_to, Ok(()))
        }
        ServerMessage::StreamEnd { stream_id } => {
            let pcm_streams = runtime.platform.audio_output().pcm_streams().clone();
            let ack_tx = out_tx.clone();
            tokio::spawn(async move {
                let res = pcm_streams.end(session_id, stream_id).await;
                let _ = send_ack(&ack_tx, reply_to, res);
            });
            true
        }
        ServerMessage::StreamCancel { stream_id } => {
            let res = runtime
                .platform
                .audio_output()
                .pcm_streams()
                .cancel(session_id, stream_id)
                .await;
            send_ack(out_tx, reply_to, res)
        }

        // Interrupt preempts immediately: cancel PCM synchronously and enqueue device stop.
        ServerMessage::Interrupt { meta, mode } => {
            runtime
                .platform
                .audio_output()
                .pcm_streams()
                .cancel_all()
                .await;
            if int_tx
                .try_send((reply_to.clone(), meta.dialog_id, mode))
                .is_err()
            {
                return send_ack(
                    out_tx,
                    reply_to,
                    Err(anyhow::anyhow!(
                        "agent interrupt queue full or session closing"
                    )),
                );
            }
            true
        }

        other => enqueue_command(cmd_tx, out_tx, reply_to, other),
    }
}

fn enqueue_command(
    cmd_tx: &mpsc::Sender<(String, ServerMessage)>,
    out_tx: &mpsc::Sender<String>,
    reply_to: String,
    cmd: ServerMessage,
) -> bool {
    if cmd_tx.try_send((reply_to.clone(), cmd)).is_err() {
        return send_ack(
            out_tx,
            reply_to,
            Err(anyhow::anyhow!(
                "agent command queue full or session closing"
            )),
        );
    }
    true
}

pub fn spawn_connector(target: ServerConfig, runtime: AgentRuntime) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut shutdown_rx = runtime.shutdown.clone();
        let initial_backoff_ms = 1000u64;
        let max_backoff_ms = 30_000u64;
        let mut backoff_ms = initial_backoff_ms;

        loop {
            if *shutdown_rx.borrow() {
                break;
            }

            info!("connecting to remote xa-server");
            let mut connected = false;
            match run_reverse_session(&target, &runtime, &mut connected).await {
                Ok(()) => {
                    info!("remote session closed cleanly");
                    backoff_ms = initial_backoff_ms;
                }
                Err(err) => {
                    if connected {
                        backoff_ms = initial_backoff_ms;
                    }
                    warn!(error = %err, backoff_ms, "remote session failed, will retry");
                }
            }

            if *shutdown_rx.borrow() {
                break;
            }

            let sleep_ms = add_jitter(backoff_ms);
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {}
            }
            backoff_ms = (backoff_ms * 2).min(max_backoff_ms);
        }
    })
}

async fn run_reverse_session(
    target: &ServerConfig,
    runtime: &AgentRuntime,
    connected: &mut bool,
) -> anyhow::Result<()> {
    let mut req = target.url.as_str().into_client_request()?;
    req.headers_mut()
        .insert("x-device-id", runtime.device_info.device_id.parse()?);
    if let Some(secret) = target.secret.as_deref().filter(|s| !s.is_empty()) {
        req.headers_mut()
            .insert("authorization", format!("Bearer {secret}").parse()?);
    }

    let ws_cfg = WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_WS_MESSAGE_BYTES));

    let (ws_stream, _) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::connect_async_with_config(req, Some(ws_cfg), false),
    )
    .await
    .map_err(|_| anyhow::anyhow!("remote WebSocket handshake timed out"))??;

    *connected = true;
    let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    info!(session_id, "connected to remote xa-server");
    let (ws_tx, ws_rx) = ws_stream.split();

    run_session(
        session_id,
        "server",
        ws_tx,
        ws_rx,
        runtime,
        |s| TungMsg::Text(s.into()),
        |b| TungMsg::Binary(b.into()),
        |msg| match msg {
            TungMsg::Text(text) => IncomingFrame::Text(text.to_string()),
            TungMsg::Binary(bytes) => IncomingFrame::Binary(bytes.to_vec()),
            TungMsg::Close(_) => IncomingFrame::Close,
            TungMsg::Ping(_) | TungMsg::Pong(_) | TungMsg::Frame(_) => IncomingFrame::KeepAlive,
        },
    )
    .await
}

fn send_ack(tx: &mpsc::Sender<String>, reply_to: String, res: anyhow::Result<()>) -> bool {
    let ack = match res {
        Ok(()) => AgentMessage::CommandAck {
            reply_to,
            ok: true,
            error: None,
        },
        Err(err) => {
            warn!(error = %err, "command execution failed");
            AgentMessage::CommandAck {
                reply_to,
                ok: false,
                error: Some(err.to_string()),
            }
        }
    };
    if let Some(text) = encode_agent_msg(ack) {
        if tx.try_send(text).is_err() {
            warn!("failed to enqueue CommandAck: outbound queue full or closed");
            return false;
        }
    }
    true
}

fn add_jitter(base_ms: u64) -> u64 {
    let max_jitter = (base_ms / 4).max(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    base_ms.saturating_add(nanos % max_jitter)
}

fn encode_agent_msg(msg: AgentMessage) -> Option<String> {
    let env = Envelope::new(msg, now_ms());
    serde_json::to_string(&env).ok()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
