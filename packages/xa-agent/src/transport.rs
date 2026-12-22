use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{Sink, SinkExt, Stream, StreamExt};
use tokio::sync::{
    broadcast, mpsc, watch, Mutex as AsyncMutex, OwnedRwLockReadGuard, RwLock as AsyncRwLock,
};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tracing::{debug, info, warn};
use xa_agent_protocol::{
    AgentMessage, AudioCaptureStarted, DeviceInfo, Envelope, PcmFrame, PlaybackAction,
    PlaybackEvent, ServerMessage, VoiceInputMode,
};

use crate::config::{AgentConfig, ServerConfig};
use crate::executor::{self, SpeakerExecutor};
use crate::platform::{DialogSignal, InputRouter, SpeakerPlatform};

const PING_INTERVAL: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MIC_POLL_INTERVAL: Duration = Duration::from_secs(2);
const OUTBOUND_QUEUE_CAP: usize = 128;
const COMMAND_QUEUE_CAP: usize = 32;
const INTERRUPT_QUEUE_CAP: usize = 8;
const MAX_WS_MESSAGE_BYTES: usize = 256 * 1024;
const MAX_CONTROL_TEXT_BYTES: usize = 64 * 1024;

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

struct StandbyState {
    active: bool,
    playback_monitor: Option<(watch::Sender<bool>, JoinHandle<()>)>,
    /// Set when standby hardware cleanup failed. Activation stays blocked
    /// until a later standby cleanup confirms that all resources were released.
    recovery_required: Option<String>,
}

/// Manages active vs zero-footprint standby mode for `xa-agent`.
/// In standby, all hooks/bind-mounts are unmounted, voice inputs & playback pollers
/// are stopped, and only the outbound connection remains alive so the speaker behaves 100% stock.
///
/// Uses an explicit execution epoch (`active_epoch`) and reader-writer drain
/// barrier (`in_flight`): entering standby immediately invalidates the active
/// epoch (cancelling in-flight device operations and rejecting stale queued
/// commands) and waits for all in-flight operations to unwind before releasing
/// hardware and acknowledging standby.
pub struct StandbyController {
    platform: Arc<dyn SpeakerPlatform>,
    inputs: InputRouter,
    event_tx: broadcast::Sender<AgentMessage>,
    poll_interval: Duration,
    state: AsyncMutex<StandbyState>,
    playback: watch::Sender<Option<String>>,
    next_epoch: AtomicU64,
    active_epoch: watch::Sender<Option<u64>>,
    in_flight: Arc<AsyncRwLock<()>>,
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
            next_epoch: AtomicU64::new(1),
            active_epoch: watch::channel(None).0,
            in_flight: Arc::new(AsyncRwLock::new(())),
            state: AsyncMutex::new(StandbyState {
                active: false,
                playback_monitor: None,
                recovery_required: None,
            }),
        })
    }

    pub fn current_active_epoch(&self) -> Option<u64> {
        *self.active_epoch.borrow()
    }

    pub fn subscribe_epoch(&self) -> watch::Receiver<Option<u64>> {
        self.active_epoch.subscribe()
    }

    /// Acquires an in-flight execution guard for `expected_epoch`. Returns
    /// `None` if standby/quiescing has already invalidated that epoch.
    pub async fn try_enter_in_flight(&self, expected_epoch: u64) -> Option<OwnedRwLockReadGuard<()>> {
        if self.current_active_epoch() != Some(expected_epoch) {
            return None;
        }
        let guard = self.in_flight.clone().read_owned().await;
        if self.current_active_epoch() != Some(expected_epoch) {
            return None;
        }
        Some(guard)
    }

    pub async fn recovery_required(&self) -> Option<String> {
        let st = self.state.lock().await;
        st.recovery_required
            .clone()
            .or_else(|| self.platform.hardware_recovery_required())
    }

    /// Serialized hardware capability probe gated by the unified standby /
    /// recovery controller. If hardware restoration fails during a probe, the
    /// active epoch is immediately invalidated and `recovery_required` is set so
    /// no subsequent Half-duplex capture, input switch, or activation can bypass
    /// recovery.
    pub async fn probe_audio_capability(&self) -> anyhow::Result<bool> {
        let mut st = self.state.lock().await;
        if let Some(reason) = st
            .recovery_required
            .clone()
            .or_else(|| self.platform.hardware_recovery_required())
        {
            self.active_epoch.send_replace(None);
            st.active = false;
            st.recovery_required = Some(reason.clone());
            anyhow::bail!("音箱硬件资源尚未恢复，禁止探测与采集：{reason}");
        }
        match self.platform.probe_audio_capability().await {
            Ok(changed) => Ok(changed),
            Err(err) => {
                let message = format!("音频能力探测恢复失败: {err}");
                self.active_epoch.send_replace(None);
                st.active = false;
                st.recovery_required = Some(message.clone());
                anyhow::bail!(message);
            }
        }
    }

    pub async fn activate(&self) -> anyhow::Result<bool> {
        let mut st = self.state.lock().await;
        if let Some(reason) = st
            .recovery_required
            .clone()
            .or_else(|| self.platform.hardware_recovery_required())
        {
            self.active_epoch.send_replace(None);
            st.active = false;
            st.recovery_required = Some(reason.clone());
            anyhow::bail!("音箱硬件资源尚未恢复，禁止激活：{reason}");
        }
        if st.active {
            // If a previous activation probe was deferred due to transient
            // playback contention, allow a quiet re-check while already active.
            let caps_changed = match self.platform.probe_audio_capability().await {
                Ok(changed) => changed,
                Err(err) => {
                    let message = format!("音频能力探测恢复失败: {err}");
                    self.active_epoch.send_replace(None);
                    st.active = false;
                    st.recovery_required = Some(message.clone());
                    anyhow::bail!(message);
                }
            };
            return Ok(caps_changed);
        }
        let caps_changed = match self.platform.probe_audio_capability().await {
            Ok(changed) => changed,
            Err(err) => {
                let message = format!("音频能力探测恢复失败: {err}");
                self.active_epoch.send_replace(None);
                st.active = false;
                st.recovery_required = Some(message.clone());
                anyhow::bail!(message);
            }
        };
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
        let epoch = self.next_epoch.fetch_add(1, Ordering::AcqRel);
        self.active_epoch.send_replace(Some(epoch));
        st.active = true;
        Ok(caps_changed)
    }

    pub async fn enter_standby(&self, reason: &str) -> anyhow::Result<()> {
        // Serialize the whole cleanup transaction with `activate` and other
        // standby requests. Releasing the state lock before stopping hardware
        // would let Activate race with cleanup and observe stale `active`.
        let mut st = self.state.lock().await;
        // Phase 1 (Quiescing): immediately invalidate the active epoch so no
        // new business commands are accepted, stale queued commands become
        // no-ops, and all in-flight command/interrupt/seek tasks are cancelled.
        self.active_epoch.send_replace(None);
        // Signal any active PCM player to stop without removing ownership so an
        // in-flight StreamEnd/write unwinds before the drain barrier while
        // confirmed process reap still runs in Phase 3.
        self.platform
            .audio_output()
            .pcm_streams()
            .signal_cancel_all()
            .await;
        // Phase 2 (Drain barrier): wait until every cancelled in-flight task
        // has released its guard so no speaker operation can run after ACK.
        let _drain_guard = self.in_flight.write().await;

        st.active = false;
        let monitor = st.playback_monitor.take();

        if let Some((stop_tx, mut handle)) = monitor {
            let _ = stop_tx.send(true);
            if tokio::time::timeout(Duration::from_secs(2), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }

        self.playback.send_replace(None);
        // InputRouter owns all voice input providers and capture leases. Any
        // hardware release failure is retained there as a recovery lease and
        // returned here so Server never receives a false standby ACK.
        let mut errors = Vec::new();
        if let Err(err) = self.inputs.shutdown().await {
            errors.push(err.to_string());
        } else {
            // Clean up providers that may have been left behind by a previous
            // crashed process (for example stale hook mounts at startup). This
            // path is only reached when the router confirmed its owned lease
            // was released, so it cannot mask a retained capture lease.
            for input in self.platform.voice_inputs() {
                if let Err(err) = input.stop().await {
                    errors.push(format!("input `{}`: {err}", input.descriptor().id));
                }
            }
        }
        if let Err(err) = self.platform.cleanup_hardware().await {
            errors.push(format!("hardware cleanup: {err}"));
        }
        if let Err(err) = self
            .platform
            .audio_output()
            .pcm_streams()
            .cancel_all()
            .await
        {
            errors.push(format!("pcm playback cleanup: {err}"));
        }
        if !errors.is_empty() {
            let message = format!("释放语音输入资源失败: {}", errors.join("; "));
            st.recovery_required = Some(message.clone());
            anyhow::bail!(message);
        }
        st.recovery_required = None;
        info!(%reason, "xa-agent entered standby mode (hooks unmounted, pollers stopped, outbound connection ready)");
        Ok(())
    }

}

async fn wait_epoch_invalidated(rx: &mut watch::Receiver<Option<u64>>, expected_epoch: u64) {
    loop {
        if *rx.borrow_and_update() != Some(expected_epoch) {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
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
    pub shutdown_tx: watch::Sender<bool>,
    pub shutdown: watch::Receiver<bool>,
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
    ) -> anyhow::Result<AudioCaptureStarted> {
        self.inputs
            .start_audio_capture(session_id, requested_duplex)
            .await
    }

    async fn stop_audio_capture(&self, session_id: Option<&str>) -> anyhow::Result<()> {
        self.inputs.stop_audio_capture(session_id).await
    }

    async fn execute_queued_command(
        &self,
        epoch: Option<u64>,
        reply_to: String,
        cmd: ServerMessage,
        out_tx: &mpsc::Sender<String>,
        session_cancel_tx: &watch::Sender<bool>,
    ) {
        if let Some(expected_epoch) = epoch {
            let Some(_in_flight_guard) = self.standby.try_enter_in_flight(expected_epoch).await
            else {
                if !send_ack(
                    out_tx,
                    reply_to,
                    Err(anyhow::anyhow!("agent entered standby")),
                ) {
                    let _ = session_cancel_tx.send(true);
                }
                return;
            };
            let mut epoch_rx = self.standby.subscribe_epoch();
            let exec = self.execute_queued_command_body(
                Some(expected_epoch),
                reply_to.clone(),
                cmd,
                out_tx,
                session_cancel_tx,
            );
            tokio::select! {
                biased;
                _ = wait_epoch_invalidated(&mut epoch_rx, expected_epoch) => {
                    if !send_ack(
                        out_tx,
                        reply_to,
                        Err(anyhow::anyhow!("command cancelled: agent entered standby")),
                    ) {
                        let _ = session_cancel_tx.send(true);
                    }
                }
                _ = exec => {}
            }
        } else {
            self.execute_queued_command_body(None, reply_to, cmd, out_tx, session_cancel_tx)
                .await;
        }
    }

    async fn execute_queued_command_body(
        &self,
        epoch: Option<u64>,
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
                        .platform
                        .audio_output()
                        .pcm_streams()
                        .cancel_all()
                        .await
                    {
                        if !send_ack(
                            out_tx,
                            reply_to,
                            Err(err.context("failed to stop active PCM stream before speak")),
                        ) {
                            let _ = session_cancel_tx.send(true);
                        }
                        return;
                    }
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
                        .platform
                        .audio_output()
                        .pcm_streams()
                        .cancel_all()
                        .await
                    {
                        if !send_ack(
                            out_tx,
                            reply_to,
                            Err(err.context("failed to stop active PCM stream before play_url")),
                        ) {
                            let _ = session_cancel_tx.send(true);
                        }
                        return;
                    }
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
                    if let (Some(target_ms), Some(expected_epoch)) =
                        (seek_ms.filter(|&ms| ms >= 2_000), epoch)
                    {
                        let platform = Arc::clone(&self.platform);
                        let standby = Arc::clone(&self.standby);
                        tokio::spawn(async move {
                            let mut epoch_rx = standby.subscribe_epoch();
                            tokio::select! {
                                biased;
                                _ = wait_epoch_invalidated(&mut epoch_rx, expected_epoch) => return,
                                _ = tokio::time::sleep(Duration::from_millis(1_200)) => {}
                            }
                            let Some(_guard) = standby.try_enter_in_flight(expected_epoch).await
                            else {
                                return;
                            };
                            let media = platform.media_control();
                            tokio::select! {
                                biased;
                                _ = wait_epoch_invalidated(&mut epoch_rx, expected_epoch) => {}
                                res = media.seek_position(target_ms) => {
                                    if let Err(err) = res {
                                        debug!(error = %err, target_ms, "deferred seek_position after play_url failed");
                                    } else {
                                        info!(target_ms, "applied seek_ms resume position after play_url");
                                    }
                                }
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

    let hello_info = runtime
        .platform
        .device_info(runtime.config.device_id.as_deref())
        .await;
    let mut last_mic_muted = hello_info.mic_muted;
    if let Some(hello) = encode_agent_msg(AgentMessage::Hello(hello_info)) {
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
    // caps concurrency, and stops executing queued commands on disconnect or standby.
    let (cmd_tx, mut cmd_rx) =
        mpsc::channel::<(Option<u64>, String, ServerMessage)>(COMMAND_QUEUE_CAP);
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
                        Some((epoch, reply_to, cmd)) => {
                            worker_runtime
                                .execute_queued_command(epoch, reply_to, cmd, &worker_out_tx, &worker_cancel_tx)
                                .await;
                        }
                        None => break,
                    }
                }
            }
        }
    });

    // Dedicated bounded interrupt worker: bypasses long-running Speak/PlayUrl commands
    // while respecting the active standby execution epoch and cancelling cleanly.
    let (int_tx, mut int_rx) =
        mpsc::channel::<(u64, String, Option<String>, xa_agent_protocol::InterruptMode)>(
            INTERRUPT_QUEUE_CAP,
        );
    let mut int_cancel_rx = session_cancel_tx.subscribe();
    let int_output = runtime.platform.audio_output();
    let int_standby = Arc::clone(&runtime.standby);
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
                        Some((expected_epoch, reply_to, dialog_id, mode)) => {
                            let Some(_guard) = int_standby.try_enter_in_flight(expected_epoch).await
                            else {
                                if !send_ack(
                                    &int_out_tx,
                                    reply_to,
                                    Err(anyhow::anyhow!("agent entered standby")),
                                ) {
                                    let _ = int_cancel_tx.send(true);
                                    break;
                                }
                                continue;
                            };
                            let mut epoch_rx = int_standby.subscribe_epoch();
                            let res = tokio::select! {
                                biased;
                                _ = int_cancel_rx.changed() => break,
                                _ = wait_epoch_invalidated(&mut epoch_rx, expected_epoch) => {
                                    Err(anyhow::anyhow!("interrupt cancelled: agent entered standby"))
                                }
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
    let mut mic_poll_ticker = tokio::time::interval(MIC_POLL_INTERVAL);
    mic_poll_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    mic_poll_ticker.tick().await;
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
            _ = mic_poll_ticker.tick(), if runtime.standby.current_active_epoch().is_some() => {
                let current = runtime.platform.mic_muted().await;
                if current != last_mic_muted {
                    last_mic_muted = current;
                    if let Some(muted) = current {
                        if muted {
                            // Physical mic mute has highest priority: clear interaction LED immediately.
                            let _ = runtime
                                .platform
                                .set_indicator(xa_agent_protocol::IndicatorState::Idle)
                                .await;
                        }
                        if let Some(msg) = encode_agent_msg(AgentMessage::MicState { muted }) {
                            if out_tx.try_send(msg).is_err() {
                                break Err(anyhow::anyhow!(
                                    "outbound control queue full or closed on mic_state"
                                ));
                            }
                        }
                    }
                }
            }
            evt = event_rx.recv() => {
                match evt {
                    Ok(msg) => {
                        if let Some(text) = encode_agent_msg(msg) {
                            if out_tx.try_send(text).is_err() {
                                break Err(anyhow::anyhow!(
                                    "outbound control queue full or closed; reconnecting to resync state"
                                ));
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!(
                            session_id,
                            label,
                            skipped = n,
                            "control event broadcast lagged; closing session to resync authoritative state"
                        );
                        break Err(anyhow::anyhow!(
                            "control event channel lagged by {n} messages; reconnecting to resync"
                        ));
                    }
                    Err(broadcast::error::RecvError::Closed) => break Ok(()),
                }
            }
            bin = uplink_rx.recv() => {
                match bin {
                    Ok(bytes) => {
                        // Never upload microphone audio while hardware mic is muted.
                        if last_mic_muted == Some(true) {
                            continue;
                        }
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
                                    &session_cancel_tx,
                                    &mut event_rx,
                                )
                                .await
                                {
                                    break Err(anyhow::anyhow!("control channel backpressure or lag; reconnecting"));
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
    if let Err(err) = runtime
        .platform
        .audio_output()
        .pcm_streams()
        .cancel_by_owner(session_id)
        .await
    {
        warn!(session_id, error = %err, "failed to cancel session PCM stream on disconnect; standby cleanup will retry");
    }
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

    runtime
        .inputs
        .notify(DialogSignal::VoiceCapture { active: false })
        .await;
    if let Err(err) = runtime.standby.enter_standby("disconnected").await {
        warn!(error = %err, "disconnect standby cleanup failed; hardware recovery required");
    }

    session_result
}

async fn handle_incoming_text(
    runtime: &AgentRuntime,
    session_id: u64,
    raw: &str,
    cmd_tx: &mpsc::Sender<(Option<u64>, String, ServerMessage)>,
    int_tx: &mpsc::Sender<(u64, String, Option<String>, xa_agent_protocol::InterruptMode)>,
    out_tx: &mpsc::Sender<String>,
    session_cancel_tx: &watch::Sender<bool>,
    event_rx: &mut broadcast::Receiver<AgentMessage>,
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

    let allow_in_standby = matches!(
        &env.body,
        ServerMessage::Activate
            | ServerMessage::EnterStandby
            | ServerMessage::Ping
            | ServerMessage::Pong
            | ServerMessage::SelfUpdate { .. }
    );
    let active_epoch = runtime.standby.current_active_epoch();
    if !allow_in_standby && active_epoch.is_none() {
        if let Some(reason) = runtime.standby.recovery_required().await {
            return send_recovery_ack(out_tx, reply_to, reason);
        }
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
            if !flush_control_events(event_rx, out_tx) {
                return false;
            }
            send_ack(out_tx, reply_to, res)
        }
        ServerMessage::AudioCaptureStart { session_id, duplex } => {
            if !matches!(duplex, Some(xa_agent_protocol::AudioDuplex::Half)) {
                match runtime.standby.probe_audio_capability().await {
                    Ok(true) => {
                        let info = runtime
                            .platform
                            .device_info(runtime.config.device_id.as_deref())
                            .await;
                        if let Some(msg) = encode_agent_msg(AgentMessage::CapabilitiesUpdated {
                            speaker_caps: info.speaker_caps,
                            echo_probe: info.echo_probe,
                        }) {
                            if out_tx.try_send(msg).is_err() {
                                warn!("failed to enqueue CapabilitiesUpdated: outbound control queue full");
                                return false;
                            }
                        }
                    }
                    Ok(false) => {}
                    Err(err) => return send_recovery_ack(out_tx, reply_to, err.to_string()),
                }
            } else if let Some(reason) = runtime.standby.recovery_required().await {
                return send_recovery_ack(out_tx, reply_to, reason);
            }
            let res = runtime.start_audio_capture(&session_id, duplex).await;
            // Flush AudioUplinkStop / AudioUplinkStart onto the single FIFO
            // control channel BEFORE CommandAck so Server observes stream
            // lifecycle events strictly before capture ACK.
            if !flush_control_events(event_rx, out_tx) {
                return false;
            }
            send_ack_with_capture(out_tx, reply_to, res.map(Some))
        }
        ServerMessage::AudioCaptureStop { session_id } => {
            let res = runtime.stop_audio_capture(Some(&session_id)).await;
            if !flush_control_events(event_rx, out_tx) {
                return false;
            }
            send_ack(out_tx, reply_to, res)
        }
        ServerMessage::SetIndicator { state } => {
            let res = runtime.platform.set_indicator(state).await;
            send_ack(out_tx, reply_to, res)
        }
        ServerMessage::Activate => {
            let res = match runtime.standby.activate().await {
                Ok(caps_changed) => {
                    if caps_changed {
                        let info = runtime
                            .platform
                            .device_info(runtime.config.device_id.as_deref())
                            .await;
                        if let Some(msg) = encode_agent_msg(AgentMessage::CapabilitiesUpdated {
                            speaker_caps: info.speaker_caps,
                            echo_probe: info.echo_probe,
                        }) {
                            if out_tx.try_send(msg).is_err() {
                                warn!("failed to enqueue CapabilitiesUpdated on activate: outbound control queue full");
                                return false;
                            }
                        }
                    }
                    Ok(())
                }
                Err(err) => Err(err),
            };
            if !flush_control_events(event_rx, out_tx) {
                return false;
            }
            if let Err(err) = res {
                if runtime.standby.recovery_required().await.is_some() {
                    return send_recovery_ack(out_tx, reply_to, err.to_string());
                }
                return send_ack(out_tx, reply_to, Err(err));
            }
            send_ack(out_tx, reply_to, Ok(()))
        }
        ServerMessage::EnterStandby => {
            let res = runtime
                .standby
                .enter_standby("requested by server")
                .await;
            if !flush_control_events(event_rx, out_tx) {
                return false;
            }
            if let Err(err) = res {
                return send_recovery_ack(out_tx, reply_to, err.to_string());
            }
            send_ack(out_tx, reply_to, Ok(()))
        }
        ServerMessage::StreamEnd { stream_id } => {
            let Some(expected_epoch) = active_epoch else {
                return send_ack(out_tx, reply_to, Err(anyhow::anyhow!("agent in standby")));
            };
            let pcm_streams = runtime.platform.audio_output().pcm_streams().clone();
            let standby = Arc::clone(&runtime.standby);
            let ack_tx = out_tx.clone();
            let cancel_tx = session_cancel_tx.clone();
            tokio::spawn(async move {
                let Some(_guard) = standby.try_enter_in_flight(expected_epoch).await else {
                    if !send_ack(
                        &ack_tx,
                        reply_to,
                        Err(anyhow::anyhow!("agent entered standby")),
                    ) {
                        let _ = cancel_tx.send(true);
                    }
                    return;
                };
                let mut epoch_rx = standby.subscribe_epoch();
                let res = tokio::select! {
                    biased;
                    _ = wait_epoch_invalidated(&mut epoch_rx, expected_epoch) => {
                        Err(anyhow::anyhow!("stream end cancelled: agent entered standby"))
                    }
                    r = pcm_streams.end(session_id, stream_id) => r,
                };
                if !send_ack(&ack_tx, reply_to, res) {
                    let _ = cancel_tx.send(true);
                }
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
            let Some(expected_epoch) = active_epoch else {
                return send_ack(out_tx, reply_to, Err(anyhow::anyhow!("agent in standby")));
            };
            if let Err(err) = runtime
                .platform
                .audio_output()
                .pcm_streams()
                .cancel_all()
                .await
            {
                return send_ack(out_tx, reply_to, Err(err));
            }
            if int_tx
                .try_send((expected_epoch, reply_to.clone(), meta.dialog_id, mode))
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

        other => {
            let epoch = if matches!(&other, ServerMessage::SelfUpdate { .. }) {
                None
            } else {
                active_epoch
            };
            enqueue_command(cmd_tx, out_tx, epoch, reply_to, other)
        }
    }
}

fn enqueue_command(
    cmd_tx: &mpsc::Sender<(Option<u64>, String, ServerMessage)>,
    out_tx: &mpsc::Sender<String>,
    epoch: Option<u64>,
    reply_to: String,
    cmd: ServerMessage,
) -> bool {
    if cmd_tx.try_send((epoch, reply_to.clone(), cmd)).is_err() {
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

/// Drains all pending control/lifecycle events (such as `AudioUplinkStop` and
/// `AudioUplinkStart`) onto the single FIFO outbound control channel before a
/// `CommandAck` is enqueued. Returns `false` on broadcast lag or queue full so
/// the caller disconnects and resyncs authoritative state instead of silently
/// dropping lifecycle transitions.
fn flush_control_events(
    event_rx: &mut broadcast::Receiver<AgentMessage>,
    out_tx: &mpsc::Sender<String>,
) -> bool {
    loop {
        match event_rx.try_recv() {
            Ok(msg) => {
                if let Some(text) = encode_agent_msg(msg) {
                    if out_tx.try_send(text).is_err() {
                        warn!("failed to flush control event before ACK: outbound queue full or closed");
                        return false;
                    }
                }
            }
            Err(broadcast::error::TryRecvError::Empty) => return true,
            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                warn!(skipped, "control event broadcast lagged while flushing before ACK");
                return false;
            }
            Err(broadcast::error::TryRecvError::Closed) => return false,
        }
    }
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
    send_ack_with_capture(tx, reply_to, res.map(|()| None))
}

fn send_recovery_ack(tx: &mpsc::Sender<String>, reply_to: String, reason: String) -> bool {
    warn!(error = %reason, "command rejected: hardware recovery required");
    let ack = AgentMessage::CommandAck {
        reply_to,
        ok: false,
        error: Some(reason),
        capture_started: None,
        recovery_required: true,
    };
    if let Some(text) = encode_agent_msg(ack) {
        if tx.try_send(text).is_err() {
            warn!("failed to enqueue recovery CommandAck: outbound queue full or closed");
            return false;
        }
    }
    true
}

fn send_ack_with_capture(
    tx: &mpsc::Sender<String>,
    reply_to: String,
    res: anyhow::Result<Option<AudioCaptureStarted>>,
) -> bool {
    let ack = match res {
        Ok(capture_started) => AgentMessage::CommandAck {
            reply_to,
            ok: true,
            error: None,
            capture_started,
            recovery_required: false,
        },
        Err(err) => {
            warn!(error = %err, "command execution failed");
            AgentMessage::CommandAck {
                reply_to,
                ok: false,
                error: Some(err.to_string()),
                capture_started: None,
                recovery_required: false,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use async_trait::async_trait;
    use crate::executor::PcmStreamManager;
    use crate::hook_bridge::SharedDialogDedup;
    use crate::platform::{
        AudioOutput, InputKind, InputProviderDesc, InputSink, MediaControl, VoiceInput,
    };

    struct DummyInput;
    #[async_trait]
    impl VoiceInput for DummyInput {
        fn descriptor(&self) -> InputProviderDesc {
            InputProviderDesc {
                id: "dummy".into(),
                kind: InputKind::Transcript,
            }
        }
        async fn start(&self, _sink: InputSink, _params: serde_json::Value) -> anyhow::Result<String> {
            Ok("ok".into())
        }
        async fn stop(&self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct DummyOutput {
        pcm: PcmStreamManager,
    }
    #[async_trait]
    impl AudioOutput for DummyOutput {
        fn capabilities(&self) -> Vec<xa_agent_protocol::OutputCapability> {
            Vec::new()
        }
        fn pcm_streams(&self) -> &PcmStreamManager {
            &self.pcm
        }
        async fn stop_all(
            &self,
            _dialog_id: Option<&str>,
            _mode: xa_agent_protocol::InterruptMode,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct DummyMedia;
    #[async_trait]
    impl MediaControl for DummyMedia {
        async fn play(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn pause(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn playback_status(&self) -> anyhow::Result<xa_agent_protocol::PlaybackStatus> {
            Ok(xa_agent_protocol::PlaybackStatus::Idle)
        }
    }

    struct ProbeMockPlatform {
        fail_probe: AtomicBool,
        fail_cleanup: AtomicBool,
        probe_calls: AtomicUsize,
        cleanup_calls: AtomicUsize,
        input: Arc<DummyInput>,
        output: Arc<DummyOutput>,
        media: Arc<DummyMedia>,
    }

    impl ProbeMockPlatform {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                fail_probe: AtomicBool::new(true),
                fail_cleanup: AtomicBool::new(true),
                probe_calls: AtomicUsize::new(0),
                cleanup_calls: AtomicUsize::new(0),
                input: Arc::new(DummyInput),
                output: Arc::new(DummyOutput {
                    pcm: PcmStreamManager::new(None),
                }),
                media: Arc::new(DummyMedia),
            })
        }
    }

    #[async_trait]
    impl SpeakerPlatform for ProbeMockPlatform {
        fn vendor(&self) -> &'static str {
            "mock"
        }
        async fn device_info(&self, _id_override: Option<&str>) -> DeviceInfo {
            unreachable!()
        }
        async fn probe_audio_capability(&self) -> anyhow::Result<bool> {
            self.probe_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_probe.load(Ordering::SeqCst) {
                anyhow::bail!("simulated loopback restore failure");
            }
            Ok(true)
        }
        async fn cleanup_hardware(&self) -> anyhow::Result<()> {
            self.cleanup_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_cleanup.load(Ordering::SeqCst) {
                anyhow::bail!("simulated mixer still stuck");
            }
            Ok(())
        }
        fn voice_inputs(&self) -> Vec<Arc<dyn VoiceInput>> {
            vec![self.input.clone()]
        }
        fn default_input_id(&self) -> &'static str {
            "dummy"
        }
        fn audio_output(&self) -> Arc<dyn AudioOutput> {
            self.output.clone()
        }
        fn media_control(&self) -> Arc<dyn MediaControl> {
            self.media.clone()
        }
        async fn self_update(
            &self,
            _url: &str,
            _expected_sha256: Option<&str>,
        ) -> anyhow::Result<(PathBuf, PathBuf)> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn standby_recovery_blocks_activate_until_hardware_cleanup_succeeds() {
        let platform = ProbeMockPlatform::new();
        let (event_tx, _) = broadcast::channel(16);
        let (audio_tx, _) = broadcast::channel(16);
        let sink = InputSink {
            event_tx: event_tx.clone(),
            audio_uplink_tx: audio_tx,
            dedup: SharedDialogDedup::new(),
        };
        let inputs = InputRouter::new(platform.clone(), sink);
        let standby = StandbyController::new(
            platform.clone(),
            inputs,
            event_tx,
            Duration::from_secs(60),
        );

        // Probe restore failure enters recovery state.
        let err = standby.activate().await.unwrap_err().to_string();
        assert!(err.contains("音频能力探测恢复失败"), "{err}");
        assert_eq!(platform.probe_calls.load(Ordering::SeqCst), 1);

        // Second activate is rejected while recovery is pending (does not re-run probe).
        let err = standby.activate().await.unwrap_err().to_string();
        assert!(err.contains("尚未恢复"), "{err}");
        assert_eq!(platform.probe_calls.load(Ordering::SeqCst), 1);

        // Failing standby cleanup keeps recovery required.
        let err = standby.enter_standby("retry").await.unwrap_err().to_string();
        assert!(err.contains("hardware cleanup"), "{err}");
        assert_eq!(platform.cleanup_calls.load(Ordering::SeqCst), 1);
        assert!(standby.activate().await.is_err());

        // Once hardware cleanup succeeds, standby clears recovery and activate runs probe again.
        platform.fail_cleanup.store(false, Ordering::SeqCst);
        platform.fail_probe.store(false, Ordering::SeqCst);
        standby.enter_standby("recovered").await.unwrap();
        let changed = standby.activate().await.unwrap();
        assert!(changed);
        assert_eq!(platform.probe_calls.load(Ordering::SeqCst), 2);
        standby.enter_standby("done").await.unwrap();
    }

    #[tokio::test]
    async fn enter_standby_quiesces_epoch_and_drains_in_flight_operations_before_returning() {
        let platform = ProbeMockPlatform::new();
        platform.fail_probe.store(false, Ordering::SeqCst);
        platform.fail_cleanup.store(false, Ordering::SeqCst);
        let (event_tx, _) = broadcast::channel(16);
        let (audio_tx, _) = broadcast::channel(16);
        let sink = InputSink {
            event_tx: event_tx.clone(),
            audio_uplink_tx: audio_tx,
            dedup: SharedDialogDedup::new(),
        };
        let inputs = InputRouter::new(platform.clone(), sink);
        let standby = StandbyController::new(
            platform.clone(),
            inputs,
            event_tx,
            Duration::from_secs(60),
        );

        standby.activate().await.unwrap();
        let epoch = standby.current_active_epoch().expect("active epoch expected");

        // Simulate an in-flight command holding an execution guard while watching epoch.
        let entered = Arc::new(tokio::sync::Notify::new());
        let unwound = Arc::new(AtomicBool::new(false));
        let standby_worker = standby.clone();
        let entered_worker = entered.clone();
        let unwound_worker = unwound.clone();
        let worker = tokio::spawn(async move {
            let _guard = standby_worker.try_enter_in_flight(epoch).await.unwrap();
            let mut epoch_rx = standby_worker.subscribe_epoch();
            entered_worker.notify_one();
            wait_epoch_invalidated(&mut epoch_rx, epoch).await;
            // Simulate brief unwind work before releasing guard.
            tokio::time::sleep(Duration::from_millis(25)).await;
            unwound_worker.store(true, Ordering::Release);
        });

        entered.notified().await;

        // enter_standby must invalidate epoch, wait for the worker to unwind,
        // and only return after `unwound == true`.
        standby.enter_standby("test barrier").await.unwrap();
        assert!(
            unwound.load(Ordering::Acquire),
            "enter_standby returned before in-flight operation finished unwinding"
        );
        assert!(standby.current_active_epoch().is_none());
        // Stale epoch can no longer enter in-flight after standby.
        assert!(standby.try_enter_in_flight(epoch).await.is_none());
        worker.await.unwrap();
    }

    #[test]
    fn flush_control_events_orders_uplink_before_ack_and_fails_on_backpressure() {
        let (event_tx, mut event_rx) = broadcast::channel::<AgentMessage>(4);
        let (out_tx, mut out_rx) = mpsc::channel::<String>(4);

        event_tx
            .send(AgentMessage::AudioUplinkStart {
                stream_id: 1001,
                sample_rate: 16_000,
                channels: 2,
                format: "S16_LE".into(),
                s32_shift: 0,
                echo_reference: Some(xa_agent_protocol::EchoReferenceSpec::default()),
            })
            .unwrap();
        assert!(flush_control_events(&mut event_rx, &out_tx));
        assert!(send_ack_with_capture(
            &out_tx,
            "cmd-1".into(),
            Ok(Some(AudioCaptureStarted {
                session_id: "s1".into(),
                stream_id: 1001,
                effective_duplex: xa_agent_protocol::AudioDuplex::Full,
                echo_reference: true,
            }))
        ));

        let first = out_rx.try_recv().unwrap();
        let second = out_rx.try_recv().unwrap();
        assert!(first.contains("\"kind\":\"audio_uplink_start\""), "{first}");
        assert!(second.contains("\"kind\":\"command_ack\""), "{second}");

        // Full outbound queue must report failure instead of silently dropping.
        let (tiny_tx, _tiny_rx) = mpsc::channel::<String>(1);
        tiny_tx.try_send("occupied".into()).unwrap();
        event_tx
            .send(AgentMessage::AudioUplinkStop { stream_id: 1001 })
            .unwrap();
        assert!(!flush_control_events(&mut event_rx, &tiny_tx));
    }

    #[tokio::test]
    async fn capture_probe_recovery_failure_blocks_half_capture_and_input_mode_until_standby_recovers() {
        let platform = ProbeMockPlatform::new();
        platform.fail_probe.store(false, Ordering::SeqCst);
        let (event_tx, _) = broadcast::channel::<AgentMessage>(16);
        let (audio_uplink_tx, _) = broadcast::channel::<Vec<u8>>(16);
        let inputs = InputRouter::new(
            platform.clone(),
            InputSink {
                event_tx: event_tx.clone(),
                audio_uplink_tx: audio_uplink_tx.clone(),
                dedup: SharedDialogDedup::new(),
            },
        );
        let standby = StandbyController::new(
            platform.clone(),
            inputs.clone(),
            event_tx.clone(),
            Duration::from_secs(10),
        );
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let runtime = AgentRuntime {
            config: Arc::new(AgentConfig::default()),
            device_info: DeviceInfo {
                device_id: "dev".into(),
                vendor: "mock".into(),
                model: "mock".into(),
                hostname: "mock".into(),
                agent_arch: "test".into(),
                agent_version: "0.0.1".into(),
                speaker_caps: Default::default(),
                sn: None,
                firmware_version: None,
                mic_muted: None,
                volume: None,
                echo_probe: None,
            },
            platform: platform.clone(),
            inputs,
            event_tx: event_tx.clone(),
            audio_uplink_tx,
            shutdown_tx,
            shutdown: shutdown_rx,
            standby: standby.clone(),
        };

        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (int_tx, _int_rx) = mpsc::channel(8);
        let (out_tx, mut out_rx) = mpsc::channel(16);
        let (session_cancel_tx, _session_cancel_rx) = watch::channel(false);
        let mut event_rx = event_tx.subscribe();

        // Activate cleanly first and drain its InputModeStatus event.
        standby.activate().await.expect("initial activate succeeds");
        assert!(standby.current_active_epoch().is_some());
        while event_rx.try_recv().is_ok() {}

        // Inject mixer rollback failure on the next full-duplex capture probe.
        platform.fail_probe.store(true, Ordering::SeqCst);
        platform.fail_cleanup.store(false, Ordering::SeqCst);

        let send_msg = |id: &str, body: ServerMessage| {
            serde_json::to_string(&Envelope {
                msg_id: id.to_string(),
                ts_ms: 0,
                body,
            })
            .unwrap()
        };

        // 1. Full capture probe fails -> invalidates active_epoch & sets recovery_required.
        assert!(
            handle_incoming_text(
                &runtime,
                1,
                &send_msg(
                    "m-full",
                    ServerMessage::AudioCaptureStart {
                        session_id: "s1".into(),
                        duplex: Some(xa_agent_protocol::AudioDuplex::Full),
                    },
                ),
                &cmd_tx,
                &int_tx,
                &out_tx,
                &session_cancel_tx,
                &mut event_rx,
            )
            .await
        );
        let ack_full: Envelope<AgentMessage> =
            serde_json::from_str(&out_rx.try_recv().unwrap()).unwrap();
        assert!(matches!(
            ack_full.body,
            AgentMessage::CommandAck {
                ok: false,
                recovery_required: true,
                ..
            }
        ));
        assert!(standby.current_active_epoch().is_none());

        // 2. Stop, Half-duplex start, SetInputMode, and Activate must all be rejected with recovery_required=true.
        for (id, body) in [
            (
                "m-stop",
                ServerMessage::AudioCaptureStop {
                    session_id: "s1".into(),
                },
            ),
            (
                "m-half",
                ServerMessage::AudioCaptureStart {
                    session_id: "s1".into(),
                    duplex: Some(xa_agent_protocol::AudioDuplex::Half),
                },
            ),
            (
                "m-mode",
                ServerMessage::SetInputMode {
                    mode: VoiceInputMode::AudioStream,
                },
            ),
            ("m-act", ServerMessage::Activate),
        ] {
            assert!(
                handle_incoming_text(
                    &runtime,
                    1,
                    &send_msg(id, body),
                    &cmd_tx,
                    &int_tx,
                    &out_tx,
                    &session_cancel_tx,
                    &mut event_rx,
                )
                .await
            );
            let ack: Envelope<AgentMessage> =
                serde_json::from_str(&out_rx.try_recv().unwrap()).unwrap();
            assert!(
                matches!(
                    ack.body,
                    AgentMessage::CommandAck {
                        ok: false,
                        recovery_required: true,
                        ..
                    }
                ),
                "expected recovery_required=true for {id}, got {:?}",
                ack.body
            );
        }

        // 3. EnterStandby cleans up hardware and clears recovery, allowing Activate again.
        platform.fail_probe.store(false, Ordering::SeqCst);
        standby
            .enter_standby("recover")
            .await
            .expect("standby cleanup must clear recovery");
        standby
            .activate()
            .await
            .expect("activate must succeed after recovery");
        assert!(standby.current_active_epoch().is_some());
    }
}
