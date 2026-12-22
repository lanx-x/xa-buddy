//! Bidirectional audio sessions between the server, a speaker and a skill.
//!
//! Session lifecycle ownership lives in the per-speaker actor; this module owns
//! only the realtime audio data path and the session task. The task registers a
//! per-device uplink route with [`AudioSessionRouter`] so the global audio bus
//! never needs to carry control state or lifecycle decisions.
//!
//! The speaker/agent owns hardware capture and playback. The server exposes a
//! normalized 16 kHz mono S16_LE uplink to the skill over `/invoke/audio` WebSocket
//! and forwards the skill's PCM downlink to the speaker via the existing PCM stream
//! playback path. Half-duplex gating is handled here so skills only need to obey
//! the session `duplex` flag for interruption semantics.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tracing::{debug, info, warn};
use xa_agent_protocol::{AudioDuplex, IndicatorState, RoutingMeta};
use xa_backend::{ConnectionId, PcmStreamHandle, PcmStreamParams, RealtimeAudioEndpoint, SpeakerBackend};
use xa_skill_protocol::{
    AudioSessionClientMessage, AudioSessionServerMessage, AudioStreamFormat,
};

use crate::audio_bus::{
    AecReadiness, AudioBus, AudioConsumer, AudioFormat, AudioStreamKey, CurrentUplink, SampleFormat,
};
use crate::playback::PlaybackCoordinator;
use crate::skills::{SkillAccess, SkillAudioSocket};

const UPLINK_QUEUE_CAP: usize = 64;
const DEFAULT_OUTPUT_RATE: u32 = 24_000;
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const INDICATOR_TIMEOUT: Duration = Duration::from_secs(3);
const CAPTURE_STOP_TIMEOUT: Duration = Duration::from_secs(7);
const AEC_READY_TIMEOUT: Duration = Duration::from_secs(3);
const PCM_OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const PCM_CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

fn default_output_format() -> AudioStreamFormat {
    AudioStreamFormat {
        sample_rate: DEFAULT_OUTPUT_RATE,
        channels: 1,
        format: "S16_LE".to_string(),
    }
}

#[derive(Clone, Copy)]
struct UplinkSubscription {
    stream: Option<AudioStreamKey>,
    expected_stream_id: Option<u32>,
    require_echo_ref: bool,
    last_stream_generation: u64,
    min_sequence: u64,
    enabled: bool,
}

/// Data-path route registered by an active session task. This contains no
/// lifecycle state; the speaker actor owns start/stop/restart decisions.
struct UplinkRoute {
    session_id: String,
    skill_id: String,
    connection: ConnectionId,
    /// Single source of truth for effective session duplex. Downgrades to
    /// `Half` are monotonic via [`Self::degrade_to_half`].
    duplex_tx: watch::Sender<AudioDuplex>,
    uplink_tx: mpsc::Sender<Vec<u8>>,
    gate_half_duplex: Arc<AtomicBool>,
    subscription: RwLock<UplinkSubscription>,
}

impl UplinkRoute {
    fn current_duplex(&self) -> AudioDuplex {
        *self.duplex_tx.borrow()
    }

    fn degrade_to_half(&self) -> bool {
        self.duplex_tx.send_if_modified(|duplex| {
            if *duplex != AudioDuplex::Half {
                *duplex = AudioDuplex::Half;
                true
            } else {
                false
            }
        })
    }

    fn configure_target(&self, expected_stream_id: Option<u32>, require_echo_ref: bool) {
        let mut sub = self.subscription.write().unwrap_or_else(|e| e.into_inner());
        sub.expected_stream_id = expected_stream_id;
        sub.require_echo_ref = require_echo_ref;
        if let Some(target_id) = expected_stream_id {
            if sub.stream.is_some_and(|s| s.stream_id != target_id) {
                sub.stream = None;
            }
        }
    }

    fn enable(&self, stream: Option<AudioStreamKey>, min_sequence: u64) {
        // A route is permanently owned by the connection that created the
        // session. Reject any attempt to subscribe it to another connection.
        if stream.is_some_and(|stream| stream.connection_generation != self.connection) {
            return;
        }
        let mut sub = self.subscription.write().unwrap_or_else(|e| e.into_inner());
        let matching_stream = stream.filter(|s| {
            sub.expected_stream_id
                .is_none_or(|target_id| s.stream_id == target_id)
        });
        if let Some(s) = matching_stream {
            sub.last_stream_generation = sub.last_stream_generation.max(s.stream_generation);
        }
        sub.stream = matching_stream;
        sub.min_sequence = if matching_stream.is_some() {
            min_sequence
        } else {
            0
        };
        sub.enabled = true;
    }

    fn disable(&self) {
        let mut sub = self.subscription.write().unwrap_or_else(|e| e.into_inner());
        sub.enabled = false;
        sub.stream = None;
    }
}

/// Audio-bus consumer that fans uplink PCM out to the session task currently
/// registered for a device. Registration is strictly data-path bookkeeping.
struct IndicatorSlot {
    serialize: Arc<tokio::sync::Mutex<()>>,
    owner: Option<String>,
}

pub struct AudioSessionRouter {
    routes: RwLock<HashMap<String, Arc<UplinkRoute>>>,
    indicators: std::sync::Mutex<HashMap<String, IndicatorSlot>>,
}

impl Default for AudioSessionRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioSessionRouter {
    pub fn new() -> Self {
        Self {
            routes: RwLock::new(HashMap::new()),
            indicators: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn indicator_serialize(&self, device_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut indicators = self
            .indicators
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        indicators
            .entry(device_id.to_string())
            .or_insert_with(|| IndicatorSlot {
                serialize: Arc::new(tokio::sync::Mutex::new(())),
                owner: None,
            })
            .serialize
            .clone()
    }

    fn claim_indicator(&self, device_id: &str, token: &str) {
        let _serialize = self.indicator_serialize(device_id);
        let mut indicators = self
            .indicators
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = indicators.get_mut(device_id) {
            slot.owner = Some(token.to_string());
        }
    }

    fn release_indicator(&self, device_id: &str, token: &str) {
        let mut indicators = self
            .indicators
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = indicators.get_mut(device_id) {
            if slot.owner.as_deref() == Some(token) {
                slot.owner = None;
            }
        }
    }

    /// Sends an indicator command only if `token` still owns the device's
    /// indicator state. Commands for one device are serialized so a late Idle
    /// from an old session can never be delivered after a new Listening.
    async fn set_indicator_for_owner(
        &self,
        device_id: &str,
        token: &str,
        endpoint: &Arc<dyn RealtimeAudioEndpoint>,
        state: IndicatorState,
    ) {
        let serialize = self.indicator_serialize(device_id);
        let _guard = serialize.lock().await;
        let still_owner = {
            let indicators = self
                .indicators
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            indicators
                .get(device_id)
                .is_some_and(|slot| slot.owner.as_deref() == Some(token))
        };
        if !still_owner || !endpoint.is_connected() {
            return;
        }
        let session = token.split(':').next().unwrap_or(token);
        match timeout(
            INDICATOR_TIMEOUT,
            endpoint.set_indicator(state),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                debug!(%device_id, session_id = %session, ?state, error = %err, "设置音箱指示灯失败")
            }
            Err(_) => {
                debug!(%device_id, session_id = %session, ?state, "设置音箱指示灯超时")
            }
        }
    }

    fn register(&self, device_id: String, route: Arc<UplinkRoute>) {
        let mut routes = self.routes.write().unwrap_or_else(|e| e.into_inner());
        if let Some(previous) = routes.insert(device_id.clone(), route) {
            debug!(
                %device_id,
                previous_session = %previous.session_id,
                "replaced stale audio session uplink route"
            );
        }
    }

    fn unregister(&self, device_id: &str, session_id: &str) {
        let mut routes = self.routes.write().unwrap_or_else(|e| e.into_inner());
        if routes
            .get(device_id)
            .is_some_and(|route| route.session_id == session_id)
        {
            routes.remove(device_id);
        }
    }

    #[cfg(test)]
    pub fn is_active(&self, device_id: &str) -> bool {
        self.routes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(device_id)
    }

    fn route(&self, device_id: &str) -> Option<Arc<UplinkRoute>> {
        self.routes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .cloned()
    }

    fn handle_uplink_start(&self, device_id: &str, stream: AudioStreamKey) {
        let Some(route) = self.route(device_id) else {
            return;
        };
        if stream.connection_generation != route.connection {
            debug!(
                %device_id,
                skill_id = %route.skill_id,
                route_connection = %route.connection,
                stream_connection = %stream.connection_generation,
                "ignoring uplink stream from another connection"
            );
            return;
        }
        let mut sub = route.subscription.write().unwrap_or_else(|e| e.into_inner());
        if stream.stream_generation < sub.last_stream_generation {
            debug!(
                %device_id,
                skill_id = %route.skill_id,
                stream_id = stream.stream_id,
                stream_generation = stream.stream_generation,
                last_stream_generation = sub.last_stream_generation,
                "ignoring out-of-order older uplink stream start"
            );
            return;
        }
        if sub
            .expected_stream_id
            .is_some_and(|target_id| target_id != stream.stream_id)
        {
            debug!(
                %device_id,
                skill_id = %route.skill_id,
                stream_id = stream.stream_id,
                expected_stream_id = ?sub.expected_stream_id,
                "ignoring uplink stream that does not match session capture stream"
            );
            return;
        }
        debug!(
            %device_id,
            skill_id = %route.skill_id,
            stream_id = stream.stream_id,
            stream_generation = stream.stream_generation,
            connection_generation = %stream.connection_generation,
            "audio session uplink stream registered"
        );
        if sub.enabled {
            // A replacement stream restarts sequence numbering at zero.
            sub.min_sequence = 0;
        }
        sub.last_stream_generation = stream.stream_generation;
        sub.stream = Some(stream);
    }

    fn handle_uplink_frame(
        &self,
        device_id: &str,
        stream: AudioStreamKey,
        sequence: u64,
        pcm: &[u8],
    ) {
        let Some(route) = self.route(device_id) else {
            return;
        };
        {
            if stream.connection_generation != route.connection {
                return;
            }
            let sub = route.subscription.read().unwrap_or_else(|e| e.into_inner());
            if !sub.enabled || sub.stream != Some(stream) || sequence < sub.min_sequence {
                return;
            }
        }
        let duplex = route.current_duplex();
        if duplex == AudioDuplex::Half && route.gate_half_duplex.load(Ordering::Relaxed) {
            return;
        }
        if pcm.is_empty() {
            return;
        }
        if route.uplink_tx.try_send(pcm.to_vec()).is_err() {
            debug!(
                device_id,
                skill_id = %route.skill_id,
                "audio session uplink queue full; dropping frame"
            );
        }
    }

    fn handle_uplink_stop(&self, device_id: &str, stream: AudioStreamKey) {
        let Some(route) = self.route(device_id) else {
            return;
        };
        let mut sub = route.subscription.write().unwrap_or_else(|e| e.into_inner());
        if sub.stream == Some(stream) {
            sub.stream = None;
        }
    }

    fn handle_uplink_started_plain(&self, device_id: &str, stream: AudioStreamKey) {
        let Some(route) = self.route(device_id) else {
            return;
        };
        if stream.connection_generation != route.connection {
            return;
        }
        let should_degrade = {
            let sub = route.subscription.read().unwrap_or_else(|e| e.into_inner());
            sub.require_echo_ref
                && sub.expected_stream_id.is_none_or(|id| id == stream.stream_id)
                && sub.stream.is_none_or(|active| active == stream)
        };
        if should_degrade && route.degrade_to_half() {
            warn!(
                %device_id,
                session_id = %route.session_id,
                skill_id = %route.skill_id,
                stream_id = stream.stream_id,
                "degraded active audio session to half-duplex because replacement stream has no echo reference"
            );
        }
    }

    fn handle_uplink_aec_degraded(&self, device_id: &str, stream: AudioStreamKey) {
        let Some(route) = self.route(device_id) else {
            return;
        };
        if stream.connection_generation != route.connection {
            return;
        }
        {
            let sub = route.subscription.read().unwrap_or_else(|e| e.into_inner());
            if sub.stream.is_some_and(|active| active != stream) {
                return;
            }
            if sub
                .expected_stream_id
                .is_some_and(|target| target != stream.stream_id)
            {
                return;
            }
        }
        if route.degrade_to_half() {
            warn!(
                %device_id,
                session_id = %route.session_id,
                skill_id = %route.skill_id,
                stream_id = stream.stream_id,
                "degraded active audio session to half-duplex because server AEC3 is unavailable"
            );
        }
    }
}

impl AudioConsumer for AudioSessionRouter {
    fn name(&self) -> &'static str {
        "audio_sessions"
    }

    fn on_uplink_start(&self, device_id: &str, stream: AudioStreamKey) {
        self.handle_uplink_start(device_id, stream);
    }

    fn on_uplink_started_plain(&self, device_id: &str, stream: AudioStreamKey) {
        self.handle_uplink_started_plain(device_id, stream);
    }

    fn on_uplink_frame(
        &self,
        device_id: &str,
        stream: AudioStreamKey,
        sequence: u64,
        pcm: &[u8],
    ) {
        self.handle_uplink_frame(device_id, stream, sequence, pcm);
    }

    fn on_uplink_stop(&self, device_id: &str, stream: AudioStreamKey) {
        self.handle_uplink_stop(device_id, stream);
    }

    fn on_uplink_aec_degraded(&self, device_id: &str, stream: AudioStreamKey) {
        self.handle_uplink_aec_degraded(device_id, stream);
    }

    fn on_device_disconnected(&self, device_id: &str, connection: ConnectionId) {
        if let Some(route) = self.route(device_id) {
            if route.connection != connection {
                return;
            }
            let mut sub = route.subscription.write().unwrap_or_else(|e| e.into_inner());
            sub.enabled = false;
            sub.stream = None;
        }
    }
}

pub struct RealtimeSessionRequest {
    pub device_id: String,
    pub dialog_id: Option<String>,
    pub session_id: String,
    pub skill: SkillAccess,
    pub backend: Arc<dyn SpeakerBackend>,
}

pub(crate) struct RealtimeSessionControl {
    pub session_id: String,
    pub skill_id: String,
    pub connection_generation: ConnectionId,
    stop_tx: watch::Sender<bool>,
}

impl RealtimeSessionControl {
    pub fn stop(&self) {
        self.stop_tx.send_replace(true);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RealtimeExit {
    Clean,
    CleanupFailed,
}

pub(crate) struct RealtimeSessionStart {
    pub control: RealtimeSessionControl,
    pub ready_rx: oneshot::Receiver<Result<()>>,
    pub done_rx: watch::Receiver<Option<RealtimeExit>>,
}

/// Spawns one session task that owns its full lifecycle from connect through
/// cleanup. The returned control handle signals cancellation; `done_rx` only
/// flips after capture, playback, foreground ownership and uplink routing have
/// all been released.
pub(crate) fn spawn_realtime_session(
    request: RealtimeSessionRequest,
    playback: Arc<PlaybackCoordinator>,
    router: Arc<AudioSessionRouter>,
    audio_bus: Arc<AudioBus>,
    expected_connection: ConnectionId,
) -> Result<RealtimeSessionStart> {
    let Some(endpoint) = request.backend.acquire_realtime_endpoint()? else {
        bail!("当前音箱后端不支持双向音频会话");
    };
    let caps = endpoint.capabilities();
    let requested_duplex = caps.duplex;
    let connection_generation = endpoint.connection_id();
    if expected_connection != connection_generation {
        bail!(
            "音箱连接状态已变化（当前 {}，会话连接 {}），请重试",
            expected_connection,
            connection_generation
        );
    }
    let session_id = request.session_id.clone();
    let skill_id = request.skill.id.clone();
    let (stop_tx, stop_rx) = watch::channel(false);
    let (ready_tx, ready_rx) = oneshot::channel();
    let (done_tx, done_rx) = watch::channel(None);
    let closed_stop_tx = stop_tx.clone();
    let mut endpoint_closed = endpoint.closed();
    tokio::spawn(async move {
        let closed_watcher = tokio::spawn(async move {
            loop {
                if *endpoint_closed.borrow() {
                    let _ = closed_stop_tx.send_replace(true);
                    break;
                }
                if endpoint_closed.changed().await.is_err() {
                    break;
                }
            }
        });
        run_realtime_session(
            request,
            endpoint,
            requested_duplex,
            playback,
            router,
            audio_bus,
            stop_rx,
            ready_tx,
            done_tx,
        )
        .await;
        closed_watcher.abort();
    });
    Ok(RealtimeSessionStart {
        control: RealtimeSessionControl {
            session_id,
            skill_id,
            connection_generation,
            stop_tx,
        },
        ready_rx,
        done_rx,
    })
}

struct CompletionGuard {
    ready_tx: Option<oneshot::Sender<Result<()>>>,
    done_tx: watch::Sender<Option<RealtimeExit>>,
    completed: bool,
}

impl CompletionGuard {
    fn ready(&mut self, result: Result<()>) {
        if let Some(tx) = self.ready_tx.take() {
            let _ = tx.send(result);
        }
    }

    fn complete(mut self, exit: RealtimeExit) {
        if let Some(tx) = self.ready_tx.take() {
            let _ = tx.send(Err(anyhow::anyhow!("实时音频会话在启动完成前异常结束")));
        }
        self.completed = true;
        self.done_tx.send_replace(Some(exit));
    }
}

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        if let Some(tx) = self.ready_tx.take() {
            let _ = tx.send(Err(anyhow::anyhow!("实时音频会话任务异常退出")));
        }
        // A panic or abort must not look like a clean hardware/foreground release.
        self.done_tx.send_replace(Some(RealtimeExit::CleanupFailed));
    }
}

fn wait_stop_error() -> anyhow::Error {
    anyhow::anyhow!("实时音频会话已取消")
}

async fn wait_until_stopped(stop_rx: &mut watch::Receiver<bool>) {
    if *stop_rx.borrow() {
        return;
    }
    loop {
        match stop_rx.changed().await {
            Ok(()) => {
                if *stop_rx.borrow() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

async fn cancellable<T>(
    stop_rx: &mut watch::Receiver<bool>,
    fut: impl std::future::Future<Output = T>,
) -> Result<T> {
    if *stop_rx.borrow() {
        return Err(wait_stop_error());
    }
    tokio::select! {
        biased;
        _ = wait_until_stopped(stop_rx) => Err(wait_stop_error()),
        value = fut => Ok(value),
    }
}

async fn finish_output(
    handle: &mut Option<PcmStreamHandle>,
    gate: &Arc<AtomicBool>,
    normal: bool,
    stop_rx: &mut watch::Receiver<bool>,
) -> bool {
    let mut released = true;
    if let Some(stream) = handle.as_mut() {
        if normal {
            let mut stop_wait = stop_rx.clone();
            tokio::select! {
                biased;
                _ = wait_until_stopped(&mut stop_wait) => {
                    match timeout(PCM_CANCEL_TIMEOUT, stream.cancel()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => {
                            released = false;
                            warn!(error = %err, "audio session PCM cancel after stop failed");
                        }
                        Err(_) => {
                            released = false;
                            warn!("audio session PCM cancel after stop timed out");
                        }
                    }
                }
                result = stream.finish() => {
                    if let Err(err) = result {
                        released = false;
                        warn!(error = %err, "audio session PCM finish failed");
                    }
                }
            }
        } else {
            match timeout(PCM_CANCEL_TIMEOUT, stream.cancel()).await {
                Ok(Err(err)) => {
                    released = false;
                    warn!(error = %err, "audio session PCM cancel failed");
                }
                Err(_) => {
                    released = false;
                    warn!("audio session PCM cancel timed out");
                }
                Ok(Ok(())) => {}
            }
        }
        handle.take();
    }
    gate.store(false, Ordering::Relaxed);
    released
}

#[allow(clippy::too_many_arguments)]
async fn run_realtime_session(
    request: RealtimeSessionRequest,
    endpoint: Arc<dyn RealtimeAudioEndpoint>,
    requested_duplex: AudioDuplex,
    playback: Arc<PlaybackCoordinator>,
    router: Arc<AudioSessionRouter>,
    audio_bus: Arc<AudioBus>,
    mut stop_rx: watch::Receiver<bool>,
    ready_tx: oneshot::Sender<Result<()>>,
    done_tx: watch::Sender<Option<RealtimeExit>>,
) {
    let mut completion = CompletionGuard {
        ready_tx: Some(ready_tx),
        done_tx,
        completed: false,
    };
    let RealtimeSessionRequest {
        device_id,
        dialog_id,
        session_id,
        skill,
        backend: _,
    } = request;
    let connection = endpoint.connection_id();
    let skill_id = skill.id.clone();
    let indicator_token = format!("{session_id}:{}", connection.get());
    let mut ws: Option<SkillAudioSocket> = None;
    let mut out_handle: Option<PcmStreamHandle> = None;
    let gate = Arc::new(AtomicBool::new(false));
    let mut out_cfg = default_output_format();
    let mut normal_end = true;
    let mut capture_attempted = false;
    let mut foreground_acquired = false;
    let mut started = false;
    let mut output_cleanup_ok = true;
    let mut route_handle: Option<Arc<UplinkRoute>> = None;

    let result: Result<()> = async {
        let socket = cancellable(&mut stop_rx, skill.connect_audio_socket()).await??;
        ws = Some(socket);

        let (uplink_tx, mut uplink_rx) = mpsc::channel::<Vec<u8>>(UPLINK_QUEUE_CAP);
        let (duplex_tx, _) = watch::channel(requested_duplex);
        let route = Arc::new(UplinkRoute {
            session_id: session_id.clone(),
            skill_id: skill_id.clone(),
            connection,
            duplex_tx,
            uplink_tx,
            gate_half_duplex: gate.clone(),
            subscription: RwLock::new(UplinkSubscription {
                stream: None,
                expected_stream_id: None,
                require_echo_ref: false,
                last_stream_generation: 0,
                min_sequence: 0,
                enabled: false,
            }),
        });
        route_handle = Some(route.clone());
        router.claim_indicator(&device_id, &indicator_token);
        // Register before starting capture so an AudioUplinkStart emitted while
        // capture starts cannot be missed. PCM stays gated until session.start
        // has been delivered to the skill.
        router.register(device_id.clone(), route.clone());

        // Register cleanup responsibility before the future can mutate playback
        // state, since cancellation may drop it after foreground was claimed but
        // before its asynchronous pause step completes. end_realtime_session is
        // idempotent and matches by session id.
        foreground_acquired = true;
        cancellable(
            &mut stop_rx,
            playback.begin_realtime_session(&device_id, session_id.clone(), Some(endpoint.clone())),
        )
        .await?;

        capture_attempted = true;
        let first = cancellable(
            &mut stop_rx,
            endpoint.audio_capture_start(&session_id, Some(requested_duplex)),
        )
        .await?;
        let capture_info = match first {
            Ok(info) => info,
            Err(xa_backend::BackendError::HardwareRecoveryRequired(msg)) => {
                bail!("音箱硬件资源需要恢复，禁止继续采集：{msg}");
            }
            Err(err) => {
                if requested_duplex == AudioDuplex::Full {
                    warn!(
                        %device_id,
                        %session_id,
                        %skill_id,
                        error = %err,
                        "full-duplex audio capture failed; falling back to half-duplex"
                    );
                    match cancellable(
                        &mut stop_rx,
                        timeout(CAPTURE_STOP_TIMEOUT, endpoint.audio_capture_stop(&session_id)),
                    )
                    .await?
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(stop_err)) => {
                            bail!("全双工采集启动失败，且无法释放残留采集：{stop_err}")
                        }
                        Err(_) => bail!("全双工采集启动失败，且停止残留采集超时"),
                    }
                    route.degrade_to_half();
                    let half = cancellable(
                        &mut stop_rx,
                        endpoint.audio_capture_start(&session_id, Some(AudioDuplex::Half)),
                    )
                    .await?;
                    match half {
                        Ok(info) => info,
                        Err(half_err) => {
                            bail!("启动音箱实时音频采集失败：{err}；半双工回退失败：{half_err}");
                        }
                    }
                } else {
                    bail!("启动音箱实时音频采集失败：{err}");
                }
            }
        };
        if capture_info.session_id != session_id {
            bail!(
                "音箱采集回执会话不匹配：期望 {session_id}，实际 {}",
                capture_info.session_id
            );
        }
        let server_needs_echo_ref = endpoint.capabilities().echo_reference;
        if capture_info.effective_duplex == AudioDuplex::Half
            || (route.current_duplex() == AudioDuplex::Full
                && server_needs_echo_ref
                && !capture_info.echo_reference)
        {
            route.degrade_to_half();
        }
        let expected_stream_id = Some(capture_info.stream_id);
        let require_echo_ref =
            route.current_duplex() == AudioDuplex::Full && server_needs_echo_ref;
        route.configure_target(expected_stream_id, require_echo_ref);

        if route.current_duplex() == AudioDuplex::Full {
            match cancellable(
                &mut stop_rx,
                audio_bus.await_uplink_aec_ready(
                    &device_id,
                    connection,
                    expected_stream_id,
                    require_echo_ref,
                    AEC_READY_TIMEOUT,
                ),
            )
            .await?
            {
                AecReadiness::Ready => {}
                AecReadiness::Degraded => {
                    warn!(
                        %device_id,
                        %session_id,
                        %skill_id,
                        ?expected_stream_id,
                        "server AEC3 unavailable for target uplink; starting session in half-duplex"
                    );
                    route.degrade_to_half();
                }
                AecReadiness::StaleConnection => {
                    bail!(
                        "音箱连接状态已变化（会话连接 {} 已不是当前连接），请重试",
                        connection
                    );
                }
            }
        }
        // Subscribe to the single-source-of-truth duplex watch and capture the
        // initial snapshot atomically: any subsequent monotonic downgrade is
        // guaranteed to wake `duplex_rx.changed()` in `run_session_loop`.
        let mut duplex_rx = route.duplex_tx.subscribe();
        let actual_duplex = *duplex_rx.borrow_and_update();
        let initial = AudioSessionServerMessage::SessionStart {
            session_id: session_id.clone(),
            device_id: device_id.clone(),
            dialog_id,
            duplex: actual_duplex,
            input: AudioStreamFormat {
                sample_rate: 16_000,
                channels: 1,
                format: "S16_LE".to_string(),
            },
            output: default_output_format(),
        };
        let initial = serde_json::to_string(&initial).context("序列化实时音频会话消息失败")?;
        let send = cancellable(
            &mut stop_rx,
            ws.as_mut()
                .expect("websocket connected")
                .send(TungMsg::Text(initial.into())),
        )
        .await?;
        if let Err(err) = send {
            bail!("发送实时音频会话开始消息失败：{err}");
        }

        audio_bus.with_current_uplink(&device_id, connection, |current| -> Result<()> {
            match current {
                CurrentUplink::StaleConnection => bail!(
                    "音箱连接状态已变化（会话连接 {} 已不是当前连接），请重试",
                    connection
                ),
                CurrentUplink::WaitingForStream => route.enable(None, 0),
                CurrentUplink::Active {
                    stream,
                    next_sequence,
                    aec_degraded,
                } => {
                    if aec_degraded
                        && expected_stream_id.is_none_or(|target_id| target_id == stream.stream_id)
                    {
                        route.degrade_to_half();
                    }
                    route.enable(Some(stream), next_sequence);
                }
            }
            Ok(())
        })?;
        started = true;
        router
            .set_indicator_for_owner(
                &device_id,
                &indicator_token,
                &endpoint,
                IndicatorState::Listening,
            )
            .await;
        completion.ready(Ok(()));
        info!(
            category = "conversation",
            event_name = "audio_session.started",
            %device_id,
            %session_id,
            skill_id = %skill_id,
            ?actual_duplex,
            ?requested_duplex,
            "双向音频会话已开启"
        );
        let ws = ws.as_mut().expect("websocket connected");
        run_session_loop(
            ws,
            &session_id,
            &mut duplex_rx,
            &mut uplink_rx,
            &gate,
            &mut stop_rx,
            &endpoint,
            &audio_bus,
            &device_id,
            &skill_id,
            &mut out_handle,
            &mut out_cfg,
            &mut normal_end,
            &mut output_cleanup_ok,
        )
        .await
    }
    .await;
    if result.is_err() {
        normal_end = false;
    }

    // Single cleanup path for startup failure, cancellation, normal end and errors.
    let mut cleanup_ok = true;
    if let Some(route) = route_handle.as_ref() {
        route.disable();
    }
    if !finish_output(&mut out_handle, &gate, normal_end, &mut stop_rx).await {
        cleanup_ok = false;
    }
    if !output_cleanup_ok {
        cleanup_ok = false;
    }
    if let Some(mut socket) = ws.take() {
        // Skill websocket graceful close is non-critical for device hardware
        // handoff; do not keep the next turn waiting on an unresponsive skill.
        tokio::spawn(async move {
            let _ = timeout(WS_CLOSE_TIMEOUT, socket.close(None)).await;
        });
    }
    // Critical hardware handoff: release microphone capture before any
    // non-critical UI cleanup. A dead/replaced connection is skipped because
    // the old agent connection owns its own disconnect cleanup.
    if capture_attempted && endpoint.is_connected() {
        match timeout(CAPTURE_STOP_TIMEOUT, endpoint.audio_capture_stop(&session_id)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                cleanup_ok = false;
                warn!(%device_id, %session_id, error = %err, "停止音箱实时音频采集失败");
            }
            Err(_) => {
                cleanup_ok = false;
                warn!(%device_id, %session_id, "停止音箱实时音频采集超时");
            }
        }
    }
    if capture_attempted {
        // Indicator reset is non-critical; never keep the next turn waiting
        // on an unresponsive speaker LED command. Ownership guards against a
        // delayed old Idle overwriting a newer session's Listening state.
        let indicator_endpoint = endpoint.clone();
        let indicator_device = device_id.clone();
        let indicator_router = router.clone();
        let indicator_token = indicator_token.clone();
        tokio::spawn(async move {
            indicator_router
                .set_indicator_for_owner(
                    &indicator_device,
                    &indicator_token,
                    &indicator_endpoint,
                    IndicatorState::Idle,
                )
                .await;
            indicator_router.release_indicator(&indicator_device, &indicator_token);
        });
    } else {
        router.release_indicator(&device_id, &indicator_token);
    }
    if !cleanup_ok && endpoint.is_connected() {
        warn!(
            %device_id,
            %session_id,
            connection = %connection,
            "realtime audio cleanup unconfirmed; forcing bound connection reconnect so agent cleans hardware"
        );
        endpoint.force_reconnect("realtime audio cleanup failed or timed out");
    }
    if foreground_acquired {
        playback.end_realtime_session(&device_id, &session_id, Some(endpoint.clone()));
    }
    router.unregister(&device_id, &session_id);

    if !started {
        let message = result
            .as_ref()
            .err()
            .map(|err| format!("{err:#}"))
            .unwrap_or_else(|| "实时音频会话启动失败".to_string());
        completion.ready(Err(anyhow::anyhow!(message.clone())));
        warn!(
            category = "conversation",
            event_name = "audio_session.error",
            %device_id,
            %session_id,
            %skill_id,
            error = %message,
            "双向音频会话启动失败"
        );
    } else {
        match result {
            Ok(()) => info!(
                category = "conversation",
                event_name = "audio_session.ended",
                %device_id,
                %session_id,
                %skill_id,
                "双向音频会话已结束"
            ),
            Err(err) => warn!(
                category = "conversation",
                event_name = "audio_session.error",
                %device_id,
                %session_id,
                %skill_id,
                error = %err,
                "双向音频会话异常结束"
            ),
        }
    }
    completion.complete(if cleanup_ok {
        RealtimeExit::Clean
    } else {
        RealtimeExit::CleanupFailed
    });
}

#[allow(clippy::too_many_arguments)]
async fn run_session_loop(
    ws: &mut SkillAudioSocket,
    session_id: &str,
    duplex_rx: &mut watch::Receiver<AudioDuplex>,
    uplink_rx: &mut mpsc::Receiver<Vec<u8>>,
    gate: &Arc<AtomicBool>,
    stop_rx: &mut watch::Receiver<bool>,
    endpoint: &Arc<dyn RealtimeAudioEndpoint>,
    audio_bus: &Arc<AudioBus>,
    device_id: &str,
    skill_id: &str,
    out_handle: &mut Option<PcmStreamHandle>,
    out_cfg: &mut AudioStreamFormat,
    normal_end: &mut bool,
    output_cleanup_ok: &mut bool,
) -> Result<()> {
    loop {
        let mut stop_wait = stop_rx.clone();
        tokio::select! {
            biased;
            _ = wait_until_stopped(&mut stop_wait) => {
                *normal_end = false;
                break Ok(());
            }
            changed = duplex_rx.changed() => {
                if changed.is_ok() {
                    let new_duplex = *duplex_rx.borrow_and_update();
                    let msg = AudioSessionServerMessage::SessionDuplexChanged {
                        session_id: session_id.to_string(),
                        duplex: new_duplex,
                        reason: (new_duplex == AudioDuplex::Half)
                            .then(|| "server_aec_unavailable".to_string()),
                    };
                    if let Ok(text) = serde_json::to_string(&msg) {
                        let mut send_stop = stop_rx.clone();
                        let send = tokio::select! {
                            biased;
                            _ = wait_until_stopped(&mut send_stop) => None,
                            result = ws.send(TungMsg::Text(text.into())) => Some(result),
                        };
                        match send {
                            None => {
                                *normal_end = false;
                                break Ok(());
                            }
                            Some(Err(err)) => {
                                *normal_end = false;
                                break Err(anyhow::anyhow!("发送音频会话双工状态更新失败：{err}"));
                            }
                            Some(Ok(())) => {}
                        }
                    }
                }
            }
            maybe_uplink = uplink_rx.recv() => {
                let Some(bytes) = maybe_uplink else { break Ok(()); };
                let mut send_stop = stop_rx.clone();
                let send = tokio::select! {
                    biased;
                    _ = wait_until_stopped(&mut send_stop) => None,
                    result = ws.send(TungMsg::Binary(bytes.into())) => Some(result),
                };
                match send {
                    None => {
                        *normal_end = false;
                        break Ok(());
                    }
                    Some(Err(err)) => {
                        *normal_end = false;
                        break Err(anyhow::anyhow!("发送音频上行到技能失败：{err}"));
                    }
                    Some(Ok(())) => {}
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(TungMsg::Text(body))) => {
                        let message = match serde_json::from_str::<AudioSessionClientMessage>(&body) {
                            Ok(message) => message,
                            Err(err) => {
                                debug!(
                                    %device_id,
                                    %skill_id,
                                    error = %err,
                                    "ignored invalid audio session message"
                                );
                                continue;
                            }
                        };
                        match message {
                            AudioSessionClientMessage::OutputConfig {
                                sample_rate,
                                channels,
                                format,
                            } => {
                                let format = format.to_ascii_uppercase();
                                let valid = matches!(
                                    sample_rate,
                                    8000 | 12000 | 16000 | 24000 | 48000
                                ) && (1..=2).contains(&channels)
                                    && format == "S16_LE";
                                if !valid {
                                    warn!(
                                        %device_id,
                                        %skill_id,
                                        %sample_rate,
                                        channels,
                                        %format,
                                        "invalid audio.output.config ignored"
                                    );
                                } else if out_handle.is_some() {
                                    warn!(
                                        %device_id,
                                        %skill_id,
                                        "audio.output.config ignored after stream start"
                                    );
                                } else {
                                    *out_cfg = AudioStreamFormat {
                                        sample_rate,
                                        channels,
                                        format,
                                    };
                                }
                            }
                            AudioSessionClientMessage::OutputDone => {
                                let completed = finish_output(out_handle, gate, true, stop_rx).await;
                                if !completed {
                                    *normal_end = false;
                                    *output_cleanup_ok = false;
                                    break Ok(());
                                }
                            }
                            AudioSessionClientMessage::OutputCancel => {
                                info!(
                                    %device_id,
                                    %skill_id,
                                    "音频会话收到取消播放，立即停止当前输出"
                                );
                                if !finish_output(out_handle, gate, false, stop_rx).await {
                                    *output_cleanup_ok = false;
                                }
                            }
                            AudioSessionClientMessage::SessionEnd => {
                                let completed = finish_output(out_handle, gate, true, stop_rx).await;
                                if !completed {
                                    *normal_end = false;
                                    *output_cleanup_ok = false;
                                }
                                break Ok(());
                            }
                            AudioSessionClientMessage::Error { message } => {
                                warn!(%device_id, %skill_id, %message, "技能实时音频会话返回错误");
                            }
                        }
                    }
                    Some(Ok(TungMsg::Binary(bytes))) => {
                        let format = AudioFormat {
                            sample_rate: out_cfg.sample_rate,
                            channels: out_cfg.channels,
                            format: SampleFormat::S16Le,
                        };
                        let mut process_stop = stop_rx.clone();
                        let processed = tokio::select! {
                            biased;
                            _ = wait_until_stopped(&mut process_stop) => None,
                            result = audio_bus.process_downlink(device_id, bytes.to_vec(), format) => Some(result),
                        };
                        let Some(pcm) = processed else {
                            *normal_end = false;
                            break Ok(());
                        };
                        let Some(pcm) = pcm else {
                            continue;
                        };
                        if pcm.is_empty() {
                            continue;
                        }
                        if out_handle.is_none() {
                            // Always track active speaker output so a runtime
                            // AEC degradation to half-duplex engages uplink
                            // gating immediately, even mid-utterance.
                            gate.store(true, Ordering::Relaxed);
                            let params = PcmStreamParams {
                                sample_rate: out_cfg.sample_rate,
                                channels: out_cfg.channels,
                                format: out_cfg.format.clone(),
                                meta: RoutingMeta {
                                    dialog_id: None,
                                    playback_id: None,
                                    priority: 0,
                                },
                                interrupt_first: true,
                            };
                            let mut open_stop = stop_rx.clone();
                            let opened = tokio::select! {
                                biased;
                                _ = wait_until_stopped(&mut open_stop) => None,
                                result = timeout(PCM_OPEN_TIMEOUT, endpoint.open_pcm_stream(params)) => Some(result),
                            };
                            match opened {
                                None => {
                                    *normal_end = false;
                                    break Ok(());
                                }
                                Some(Ok(Ok(handle))) => *out_handle = Some(handle),
                                Some(Ok(Err(err))) => {
                                    *normal_end = false;
                                    break Err(anyhow::anyhow!("打开音箱 PCM 播放流失败：{err}"));
                                }
                                Some(Err(_)) => {
                                    *normal_end = false;
                                    break Err(anyhow::anyhow!("打开音箱 PCM 播放流超时"));
                                }
                            }
                        }
                        if let Some(handle) = out_handle.as_ref() {
                            let mut write_stop = stop_rx.clone();
                            let written = tokio::select! {
                                biased;
                                _ = wait_until_stopped(&mut write_stop) => None,
                                result = handle.write_chunk(pcm) => Some(result),
                            };
                            match written {
                                None => {
                                    *normal_end = false;
                                    break Ok(());
                                }
                                Some(Err(err)) => {
                                    *normal_end = false;
                                    break Err(anyhow::anyhow!("写入音箱 PCM 失败：{err}"));
                                }
                                Some(Ok(())) => {}
                            }
                        }
                    }
                    Some(Ok(TungMsg::Close(_))) | None => {
                        let completed = finish_output(out_handle, gate, true, stop_rx).await;
                        if !completed {
                            *normal_end = false;
                            *output_cleanup_ok = false;
                        }
                        break Ok(());
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        *normal_end = false;
                        break Err(anyhow::anyhow!("技能实时音频 WebSocket 错误：{err}"));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::time::Instant;
    use xa_agent_protocol::{
        AudioCaptureStarted, DeviceInfo, InterruptMode, PlaybackAction, PlaybackStatus,
        SpeakerCapabilities,
    };
    use xa_backend::{BackendError, BackendResult, PlayUrlCmd, SpeakCmd};
    use crate::playback::CoreMediaPlayRequest;
    use xa_skill_protocol::{AudioSessionCapability, BackendKind, MediaEventRequest};

    use crate::speaker::SpeakerHandle;

    struct NoopSink;

    #[async_trait::async_trait]
    impl crate::playback::MediaEventSink for NoopSink {
        async fn send_media_event(&self, _skill_id: &str, _event: MediaEventRequest) {}
    }

    struct FakeBackend {
        connection_id: ConnectionId,
        audio_session_caps: AudioSessionCapability,
        fail_capture: bool,
        fail_capture_recovery: AtomicBool,
        fail_capture_stop: bool,
        block_capture: bool,
        block_open: bool,
        block_pause: bool,
        fail_pcm_release: AtomicBool,
        capture_starts: AtomicUsize,
        capture_stops: AtomicUsize,
        capture_started_reply: std::sync::Mutex<Option<AudioCaptureStarted>>,
        capture_attempted: AtomicBool,
        open_attempted: AtomicBool,
        pause_attempted: AtomicBool,
        indicators: std::sync::Mutex<Vec<xa_agent_protocol::IndicatorState>>,
        closed_tx: watch::Sender<bool>,
        closed_rx: watch::Receiver<bool>,
        self_ref: std::sync::Weak<FakeBackend>,
    }

    impl FakeBackend {
        fn with_flags(
            fail_capture: bool,
            fail_capture_stop: bool,
            block_capture: bool,
            block_open: bool,
            block_pause: bool,
        ) -> Arc<Self> {
            Self::with_flags_and_connection(
                ConnectionId::NONE,
                fail_capture,
                fail_capture_stop,
                block_capture,
                block_open,
                block_pause,
            )
        }

        fn with_flags_and_connection(
            connection_id: ConnectionId,
            fail_capture: bool,
            fail_capture_stop: bool,
            block_capture: bool,
            block_open: bool,
            block_pause: bool,
        ) -> Arc<Self> {
            Self::with_caps_and_connection(
                connection_id,
                AudioSessionCapability {
                    duplex: AudioDuplex::Half,
                    echo_reference: false,
                },
                fail_capture,
                fail_capture_stop,
                block_capture,
                block_open,
                block_pause,
            )
        }

        fn with_caps_and_connection(
            connection_id: ConnectionId,
            audio_session_caps: AudioSessionCapability,
            fail_capture: bool,
            fail_capture_stop: bool,
            block_capture: bool,
            block_open: bool,
            block_pause: bool,
        ) -> Arc<Self> {
            let (closed_tx, closed_rx) = watch::channel(false);
            Arc::new_cyclic(|weak| Self {
                connection_id,
                audio_session_caps,
                fail_capture,
                fail_capture_recovery: AtomicBool::new(false),
                fail_capture_stop,
                block_capture,
                block_open,
                block_pause,
                fail_pcm_release: AtomicBool::new(false),
                capture_starts: AtomicUsize::new(0),
                capture_stops: AtomicUsize::new(0),
                capture_started_reply: std::sync::Mutex::new(None),
                capture_attempted: AtomicBool::new(false),
                open_attempted: AtomicBool::new(false),
                pause_attempted: AtomicBool::new(false),
                indicators: std::sync::Mutex::new(Vec::new()),
                closed_tx,
                closed_rx,
                self_ref: weak.clone(),
            })
        }

        fn new() -> Arc<Self> {
            Self::with_flags(false, false, false, false, false)
        }

        fn new_on(connection_id: ConnectionId) -> Arc<Self> {
            Self::with_flags_and_connection(connection_id, false, false, false, false, false)
        }

        fn failing() -> Arc<Self> {
            Self::with_flags(true, false, false, false, false)
        }

        fn failing_stop() -> Arc<Self> {
            Self::with_flags(false, true, false, false, false)
        }

        fn failing_pcm_release() -> Arc<Self> {
            let backend = Self::new();
            backend.fail_pcm_release.store(true, Ordering::SeqCst);
            backend
        }

        fn blocking_capture() -> Arc<Self> {
            Self::with_flags(false, false, true, false, false)
        }

        fn blocking_open() -> Arc<Self> {
            Self::with_flags(false, false, false, true, false)
        }

        fn blocking_pause() -> Arc<Self> {
            Self::with_flags(false, false, false, false, true)
        }

        fn disconnect(&self) {
            let _ = self.closed_tx.send(true);
        }
    }

    #[async_trait::async_trait]
    impl SpeakerBackend for FakeBackend {
        fn device_id(&self) -> &str {
            "dev"
        }
        fn mode(&self) -> BackendKind {
            BackendKind::Agent
        }
        fn is_online(&self) -> bool {
            true
        }
        fn acquire_realtime_endpoint(
            &self,
        ) -> BackendResult<Option<Arc<dyn xa_backend::RealtimeAudioEndpoint>>> {
            Ok(self
                .self_ref
                .upgrade()
                .map(|backend| backend as Arc<dyn xa_backend::RealtimeAudioEndpoint>))
        }
        fn device_info(&self) -> Option<DeviceInfo> {
            Some(DeviceInfo {
                device_id: "dev".into(),
                vendor: "fake".into(),
                model: "fake".into(),
                hostname: "fake".into(),
                agent_arch: String::new(),
                agent_version: "0.0.1".into(),
                speaker_caps: SpeakerCapabilities {
                    audio_session: Some(self.audio_session_caps.clone()),
                    ..Default::default()
                },
                sn: None,
                firmware_version: None,
                mic_muted: None,
                volume: None,
                echo_probe: None,
            })
        }
        fn playback_status(&self) -> PlaybackStatus {
            PlaybackStatus::Idle
        }
        async fn speak(&self, _cmd: SpeakCmd) -> BackendResult<()> {
            Ok(())
        }
        async fn play_url(&self, _cmd: PlayUrlCmd) -> BackendResult<()> {
            Ok(())
        }
        async fn interrupt(
            &self,
            _dialog_id: Option<String>,
            _mode: InterruptMode,
        ) -> BackendResult<()> {
            Ok(())
        }
        async fn playback_ctrl(&self, action: PlaybackAction) -> BackendResult<()> {
            handle_fake_playback(self, action).await
        }
        async fn open_pcm_stream(
            &self,
            params: PcmStreamParams,
        ) -> BackendResult<PcmStreamHandle> {
            handle_fake_open(self, params).await
        }
        async fn audio_capture_start(
            &self,
            session_id: &str,
            duplex: Option<AudioDuplex>,
        ) -> BackendResult<AudioCaptureStarted> {
            handle_fake_capture_start(self, session_id, duplex).await
        }
        async fn audio_capture_stop(&self, session_id: &str) -> BackendResult<()> {
            handle_fake_capture_stop(self, session_id).await
        }
        fn shutdown(&self) {}
    }

    async fn handle_fake_playback(
        backend: &FakeBackend,
        action: PlaybackAction,
    ) -> BackendResult<()> {
        if matches!(action, PlaybackAction::Pause) {
            backend.pause_attempted.store(true, Ordering::SeqCst);
            if backend.block_pause {
                return std::future::pending::<BackendResult<()>>().await;
            }
        }
        Ok(())
    }

    async fn handle_fake_open(
        backend: &FakeBackend,
        _params: PcmStreamParams,
    ) -> BackendResult<PcmStreamHandle> {
        backend.open_attempted.store(true, Ordering::SeqCst);
        if backend.block_open {
            std::future::pending::<BackendResult<PcmStreamHandle>>().await
        } else if backend.fail_pcm_release.load(Ordering::SeqCst) {
            Ok(PcmStreamHandle::detached_for_test(1))
        } else {
            Err(BackendError::Unsupported("unused".into()))
        }
    }

    async fn handle_fake_capture_start(
        backend: &FakeBackend,
        session_id: &str,
        duplex: Option<AudioDuplex>,
    ) -> BackendResult<AudioCaptureStarted> {
        backend.capture_attempted.store(true, Ordering::SeqCst);
        backend.capture_starts.fetch_add(1, Ordering::SeqCst);
        if backend.block_capture {
            std::future::pending::<BackendResult<AudioCaptureStarted>>().await
        } else if backend.fail_capture_recovery.load(Ordering::SeqCst) {
            Err(BackendError::HardwareRecoveryRequired(
                "mixer loopback rollback failed".into(),
            ))
        } else if backend.fail_capture {
            Err(BackendError::CommandFailed("capture failed".into()))
        } else if let Some(reply) = backend.capture_started_reply.lock().unwrap().clone() {
            Ok(reply)
        } else {
            let effective_duplex = duplex.unwrap_or(backend.audio_session_caps.duplex);
            Ok(AudioCaptureStarted {
                session_id: session_id.to_string(),
                stream_id: 42,
                effective_duplex,
                echo_reference: effective_duplex == AudioDuplex::Full
                    && backend.audio_session_caps.echo_reference,
            })
        }
    }

    async fn handle_fake_capture_stop(
        backend: &FakeBackend,
        _session_id: &str,
    ) -> BackendResult<()> {
        backend.capture_stops.fetch_add(1, Ordering::SeqCst);
        if backend.fail_capture_stop {
            Err(BackendError::CommandFailed(
                "capture stop failed".into(),
            ))
        } else {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl RealtimeAudioEndpoint for FakeBackend {
        fn connection_id(&self) -> ConnectionId {
            self.connection_id
        }
        fn device_id(&self) -> &str {
            "dev"
        }
        fn capabilities(&self) -> AudioSessionCapability {
            self.audio_session_caps.clone()
        }
        fn is_connected(&self) -> bool {
            !*self.closed_rx.borrow()
        }
        fn closed(&self) -> watch::Receiver<bool> {
            self.closed_rx.clone()
        }
        async fn audio_capture_start(
            &self,
            session_id: &str,
            duplex: Option<AudioDuplex>,
        ) -> BackendResult<AudioCaptureStarted> {
            handle_fake_capture_start(self, session_id, duplex).await
        }
        async fn audio_capture_stop(&self, session_id: &str) -> BackendResult<()> {
            handle_fake_capture_stop(self, session_id).await
        }
        async fn open_pcm_stream(&self, params: PcmStreamParams) -> BackendResult<PcmStreamHandle> {
            handle_fake_open(self, params).await
        }
        async fn set_indicator(
            &self,
            state: xa_agent_protocol::IndicatorState,
        ) -> BackendResult<()> {
            self.indicators.lock().unwrap().push(state);
            Ok(())
        }
        async fn playback_ctrl(&self, action: PlaybackAction) -> BackendResult<()> {
            handle_fake_playback(self, action).await
        }
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !condition() {
            assert!(Instant::now() < deadline, "condition timed out");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn request(addr: std::net::SocketAddr, session_id: &str, backend: Arc<FakeBackend>) -> RealtimeSessionRequest {
        RealtimeSessionRequest {
            device_id: "dev".into(),
            dialog_id: Some("dlg".into()),
            session_id: session_id.into(),
            skill: SkillAccess::for_audio_test(
                "skill",
                &addr.to_string(),
                std::env::temp_dir(),
            ),
            backend,
        }
    }

    #[tokio::test]
    async fn reuses_registered_uplink_and_releases_foreground_after_stop() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (frame_tx, frame_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = ws.next().await.unwrap().unwrap();
            let text = first.into_text().unwrap();
            assert!(text.contains("\"type\":\"session.start\""), "{text}");
            let frame = ws.next().await.unwrap().unwrap();
            let _ = frame_tx.send(frame.into_data());
            while let Some(Ok(_)) = ws.next().await {}
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId::NONE);
        bus.on_uplink_start("dev", ConnectionId::NONE, 42, 16_000, 1, "S16_LE".into(), 0);
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback.clone()),
            Some(bus.clone()),
            Some(router.clone()),
        );
        let backend = FakeBackend::new();
        handle
            .realtime_start(request(addr, "session-1", backend.clone()))
            .await
            .unwrap();
        assert!(handle.realtime_active());
        assert!(router.is_active("dev"));
        assert!(playback.foreground_active("dev"));
        assert_eq!(backend.capture_starts.load(Ordering::SeqCst), 1);

        let stream = bus
            .current_uplink_subscription("dev", ConnectionId::NONE)
            .unwrap()
            .0;
        router.handle_uplink_frame("dev", stream, 0, b"pcm");
        let frame = tokio::time::timeout(Duration::from_secs(1), frame_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame.as_ref(), b"pcm");

        handle.realtime_stop_and_wait().await;
        assert!(!handle.realtime_active());
        assert!(!router.is_active("dev"));
        assert!(!playback.foreground_active("dev"));
        assert!(backend.capture_stops.load(Ordering::SeqCst) >= 1);
        server.abort();
    }

    #[tokio::test]
    async fn failed_start_cleans_up_before_retry_succeeds() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    let _ = ws.next().await;
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId::NONE);
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback.clone()),
            Some(bus.clone()),
            Some(router.clone()),
        );
        let failing = FakeBackend::failing();
        assert!(handle
            .realtime_start(request(addr, "session-2", failing.clone()))
            .await
            .is_err());

        // Retry immediately while the failed session's cleanup is still finishing.
        // The actor must serialize the new start after cleanup completes.
        let good = FakeBackend::new();
        handle
            .realtime_start(request(addr, "session-3", good.clone()))
            .await
            .unwrap();
        assert!(failing.capture_stops.load(Ordering::SeqCst) >= 1);
        assert_eq!(good.capture_starts.load(Ordering::SeqCst), 1);
        assert!(handle.realtime_active());
        assert!(playback.foreground_active("dev"));

        handle.realtime_stop_and_wait().await;
        assert!(!handle.realtime_active());
        assert!(!router.is_active("dev"));
        assert!(!playback.foreground_active("dev"));
        server.abort();
    }

    #[tokio::test]
    async fn stop_cancels_blocking_capture_start_promptly() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(_)) = ws.next().await {}
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId::NONE);
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback.clone()),
            Some(bus.clone()),
            Some(router.clone()),
        );
        let backend = FakeBackend::blocking_capture();
        let start_handle = handle.clone();
        let start_req = request(addr, "session-blocked", backend.clone());
        let start_task = tokio::spawn(async move { start_handle.realtime_start(start_req).await });
        wait_until(|| backend.capture_attempted.load(Ordering::SeqCst)).await;

        let began = Instant::now();
        handle.realtime_stop_and_wait().await;
        assert!(began.elapsed() < Duration::from_secs(1));
        assert!(start_task.await.unwrap().is_err());
        assert!(!handle.realtime_active());
        assert!(!router.is_active("dev"));
        assert!(!playback.foreground_active("dev"));
        assert!(backend.capture_stops.load(Ordering::SeqCst) >= 1);
        server.abort();
    }

    #[tokio::test]
    async fn stop_during_pause_ack_releases_realtime_foreground() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(_)) = ws.next().await {}
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId::NONE);
        let playback = PlaybackCoordinator::with_grace(
            Arc::new(NoopSink),
            Duration::from_millis(10),
        );
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback.clone()),
            Some(bus.clone()),
            Some(router.clone()),
        );
        let backend = FakeBackend::blocking_pause();
        playback
            .play_bound(
                "music",
                backend.clone(),
                CoreMediaPlayRequest {
                    session_id: None,
                    url: "http://example.local/track.mp3".into(),
                    title: "Track".into(),
                    duration_sec: Some(120),
                    seek_ms: None,
                    resumable: true,
                    dialog_id: None,
                },
                "reserve".into(),
                None,
                None,
            )
            .await
            .unwrap();

        let start_handle = handle.clone();
        let start_req = request(addr, "session-pause", backend.clone());
        let start_task = tokio::spawn(async move { start_handle.realtime_start(start_req).await });
        wait_until(|| backend.pause_attempted.load(Ordering::SeqCst)).await;

        let began = Instant::now();
        handle.realtime_stop_and_wait().await;
        assert!(began.elapsed() < Duration::from_secs(1));
        assert!(start_task.await.unwrap().is_err());
        assert!(!handle.realtime_active());
        assert!(!router.is_active("dev"));
        assert!(
            !playback.foreground_active("dev"),
            "cancelled foreground claim must not remain stuck in Realtime state"
        );
        server.abort();
    }

    #[tokio::test]
    async fn stop_cancels_blocking_pcm_open_promptly() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = ws.next().await.unwrap().unwrap();
            assert!(first.into_text().unwrap().contains("session.start"));
            ws.send(TungMsg::Binary(vec![1, 0, 2, 0].into())).await.unwrap();
            while let Some(Ok(_)) = ws.next().await {}
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId::NONE);
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback.clone()),
            Some(bus.clone()),
            Some(router.clone()),
        );
        let backend = FakeBackend::blocking_open();
        handle
            .realtime_start(request(addr, "session-open", backend.clone()))
            .await
            .unwrap();
        wait_until(|| backend.open_attempted.load(Ordering::SeqCst)).await;

        let began = Instant::now();
        handle.realtime_stop_and_wait().await;
        assert!(began.elapsed() < Duration::from_secs(1));
        assert!(!handle.realtime_active());
        assert!(!router.is_active("dev"));
        assert!(!playback.foreground_active("dev"));
        server.abort();
    }

    #[tokio::test]
    async fn dropping_last_handle_cancels_active_session_and_exits_actor() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = ws.next().await.unwrap().unwrap();
            assert!(first.into_text().unwrap().contains("session.start"));
            while let Some(Ok(_)) = ws.next().await {}
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId::NONE);
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback.clone()),
            Some(bus.clone()),
            Some(router.clone()),
        );
        let mut snapshot = handle.snapshot.clone();
        handle
            .realtime_start(request(addr, "session-drop", FakeBackend::new()))
            .await
            .unwrap();
        assert!(router.is_active("dev"));

        drop(handle);
        wait_until(|| !router.is_active("dev")).await;
        wait_until(|| !playback.foreground_active("dev")).await;
        let exited = tokio::time::timeout(Duration::from_secs(1), async {
            while snapshot.changed().await.is_ok() {}
        })
        .await;
        assert!(exited.is_ok(), "actor holding active session did not exit after handle drop");
        server.abort();
    }

    #[tokio::test]
    async fn cleanup_failure_blocks_restart_until_connection_reset() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    let _ = ws.next().await;
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId::NONE);
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback.clone()),
            Some(bus.clone()),
            Some(router.clone()),
        );
        let bad = FakeBackend::failing_stop();
        handle
            .realtime_start(request(addr, "session-bad-stop", bad.clone()))
            .await
            .unwrap();
        handle.realtime_stop_and_wait().await;
        assert!(!handle.realtime_active());
        let switch_err = handle.begin_mode_switch().await.unwrap_err();
        assert!(
            switch_err.to_string().contains("未完全释放"),
            "{switch_err}"
        );
        handle.end_mode_switch().await;

        let retry = handle
            .realtime_start(request(addr, "session-retry", FakeBackend::new()))
            .await;
        assert!(
            retry.is_err(),
            "new session must be rejected while hardware recovery is required"
        );

        handle.connection_lost(ConnectionId::NONE).await;
        handle
            .realtime_start(request(addr, "session-after-reset", FakeBackend::new()))
            .await
            .unwrap();
        handle.realtime_stop_and_wait().await;
        server.abort();
    }

    #[tokio::test]
    async fn route_rejects_stream_from_another_connection() {
        let (uplink_tx, mut uplink_rx) = mpsc::channel(4);
        let (duplex_tx, _) = watch::channel(AudioDuplex::Half);
        let route = Arc::new(UplinkRoute {
            session_id: "s1".into(),
            skill_id: "skill".into(),
            connection: ConnectionId(1),
            duplex_tx,
            uplink_tx,
            gate_half_duplex: Arc::new(AtomicBool::new(false)),
            subscription: RwLock::new(UplinkSubscription {
                stream: None,
                expected_stream_id: None,
                require_echo_ref: false,
                last_stream_generation: 0,
                min_sequence: 0,
                enabled: true,
            }),
        });
        let router = AudioSessionRouter::new();
        router.register("dev".into(), route);
        let stream = AudioStreamKey {
            connection_generation: ConnectionId(2),
            stream_generation: 1,
            stream_id: 42,
        };
        router.handle_uplink_start("dev", stream);
        router.handle_uplink_frame("dev", stream, 0, b"pcm");
        assert!(uplink_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn old_connection_cleanup_failure_does_not_block_new_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    let _ = ws.next().await;
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId::NONE);
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback.clone()),
            Some(bus.clone()),
            Some(router.clone()),
        );
        let bad = FakeBackend::failing_stop();
        handle
            .realtime_start(request(addr, "session-old", bad.clone()))
            .await
            .unwrap();
        // A replacement connection is established while the old session is
        // still active. Its eventual cleanup failure belongs to the old
        // connection and must not poison the new one.
        handle.connection_established(ConnectionId(2)).await;
        bus.on_device_connected("dev", ConnectionId(2));
        let good = FakeBackend::new_on(ConnectionId(2));
        handle
            .realtime_start(request(addr, "session-new", good.clone()))
            .await
            .unwrap();
        assert!(handle.realtime_active());
        handle.realtime_stop_and_wait().await;
        assert!(!router.is_active("dev"));
        server.abort();
    }

    #[tokio::test]
    async fn endpoint_close_cancels_active_session() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = ws.next().await.unwrap().unwrap();
            assert!(first.into_text().unwrap().contains("session.start"));
            while let Some(Ok(_)) = ws.next().await {}
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId::NONE);
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback.clone()),
            Some(bus.clone()),
            Some(router.clone()),
        );
        let backend = FakeBackend::new();
        handle
            .realtime_start(request(addr, "session-closed", backend.clone()))
            .await
            .unwrap();
        assert!(router.is_active("dev"));
        backend.disconnect();
        wait_until(|| !router.is_active("dev") && !playback.foreground_active("dev")).await;
        assert!(!handle.realtime_active());
        server.abort();
    }

    #[tokio::test]
    async fn route_restart_accepts_first_frame_of_new_stream() {
        let (uplink_tx, mut uplink_rx) = mpsc::channel(4);
        let old = AudioStreamKey {
            connection_generation: ConnectionId(1),
            stream_generation: 1,
            stream_id: 42,
        };
        let (duplex_tx, _) = watch::channel(AudioDuplex::Half);
        let route = Arc::new(UplinkRoute {
            session_id: "s1".into(),
            skill_id: "skill".into(),
            connection: ConnectionId(1),
            duplex_tx,
            uplink_tx,
            gate_half_duplex: Arc::new(AtomicBool::new(false)),
            subscription: RwLock::new(UplinkSubscription {
                stream: Some(old),
                expected_stream_id: None,
                require_echo_ref: false,
                last_stream_generation: 1,
                min_sequence: 500,
                enabled: true,
            }),
        });
        let router = AudioSessionRouter::new();
        router.register("dev".into(), route);
        let new = AudioStreamKey {
            connection_generation: ConnectionId(1),
            stream_generation: 2,
            stream_id: 42,
        };
        router.handle_uplink_start("dev", new);
        router.handle_uplink_frame("dev", old, 499, b"old");
        router.handle_uplink_frame("dev", new, 0, b"new");
        assert_eq!(uplink_rx.recv().await.unwrap(), b"new");
        assert!(uplink_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn degraded_aec_uplink_downgrades_full_duplex_route_to_half_duplex_gating() {
        let (uplink_tx, mut uplink_rx) = mpsc::channel(4);
        let stream = AudioStreamKey {
            connection_generation: ConnectionId(1),
            stream_generation: 1,
            stream_id: 77,
        };
        let gate = Arc::new(AtomicBool::new(true));
        let (duplex_tx, _) = watch::channel(AudioDuplex::Full);
        let route = Arc::new(UplinkRoute {
            session_id: "s-degrade".into(),
            skill_id: "skill".into(),
            connection: ConnectionId(1),
            duplex_tx,
            uplink_tx,
            gate_half_duplex: gate.clone(),
            subscription: RwLock::new(UplinkSubscription {
                stream: Some(stream),
                expected_stream_id: None,
                require_echo_ref: true,
                last_stream_generation: 1,
                min_sequence: 0,
                enabled: true,
            }),
        });
        let router = AudioSessionRouter::new();
        router.register("dev".into(), route);

        // In Full duplex, frames flow even while output gate is active.
        router.handle_uplink_frame("dev", stream, 0, b"full");
        assert_eq!(uplink_rx.recv().await.unwrap(), b"full");

        // Stale connection degradation must be ignored.
        router.on_uplink_aec_degraded(
            "dev",
            AudioStreamKey {
                connection_generation: ConnectionId(99),
                stream_generation: 1,
                stream_id: 77,
            },
        );
        router.handle_uplink_frame("dev", stream, 1, b"still-full");
        assert_eq!(uplink_rx.recv().await.unwrap(), b"still-full");

        // Active stream AEC degradation immediately engages half-duplex gating.
        router.on_uplink_aec_degraded("dev", stream);
        router.handle_uplink_frame("dev", stream, 2, b"gated-out");
        assert!(uplink_rx.try_recv().is_err());

        // Once speaker output finishes, uplink resumes in half-duplex.
        gate.store(false, Ordering::Relaxed);
        router.handle_uplink_frame("dev", stream, 3, b"after-output");
        assert_eq!(uplink_rx.recv().await.unwrap(), b"after-output");
    }

    #[tokio::test]
    async fn start_rejects_endpoint_connection_not_yet_observed_by_actor() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = ws.next().await.unwrap().unwrap();
            assert!(first.into_text().unwrap().contains("session.start"));
            while let Some(Ok(_)) = ws.next().await {}
        });
        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId::NONE);
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback.clone()),
            Some(bus.clone()),
            Some(router.clone()),
        );
        handle.connection_established(ConnectionId(1)).await;
        // Backend already exposes connection 2, but the actor has not processed
        // Connected(2) yet. Starting must be rejected rather than creating a
        // session that the actor's later reconnect reset would immediately kill.
        let early = FakeBackend::new_on(ConnectionId(2));
        let err = handle
            .realtime_start(request(addr, "session-early", early.clone()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("连接状态已变化"), "{err}");
        assert_eq!(early.capture_starts.load(Ordering::SeqCst), 0);
        assert!(!handle.realtime_active());
        handle.connection_established(ConnectionId(2)).await;
        bus.on_device_connected("dev", ConnectionId(2));
        handle
            .realtime_start(request(addr, "session-aligned", early.clone()))
            .await
            .unwrap();
        assert!(handle.realtime_active());
        handle.realtime_stop_and_wait().await;
        server.abort();
    }

    #[tokio::test]
    async fn mode_switch_blocks_realtime_and_keeps_single_actor() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    let _ = ws.next().await;
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });
        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId::NONE);
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback.clone()),
            Some(bus.clone()),
            Some(router.clone()),
        );
        let backend = FakeBackend::new();
        handle
            .realtime_start(request(addr, "session-before-switch", backend.clone()))
            .await
            .unwrap();
        handle.begin_mode_switch().await.unwrap();
        assert!(!handle.realtime_active());
        assert!(!router.is_active("dev"));
        assert!(!playback.foreground_active("dev"));
        let err = handle
            .realtime_start(request(addr, "session-during-switch", FakeBackend::new()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("切换接入方式"), "{err}");
        handle.end_mode_switch().await;
        handle
            .realtime_start(request(addr, "session-after-switch", FakeBackend::new()))
            .await
            .unwrap();
        assert!(handle.realtime_active());
        handle.realtime_stop_and_wait().await;
        server.abort();
    }

    #[tokio::test]
    async fn stale_session_idle_does_not_overwrite_new_listening_indicator() {
        let router = AudioSessionRouter::new();
        let fake = FakeBackend::new();
        let endpoint: Arc<dyn RealtimeAudioEndpoint> = fake.clone();
        router.claim_indicator("dev", "old:1");
        router.claim_indicator("dev", "new:2");
        router
            .set_indicator_for_owner(
                "dev",
                "old:1",
                &endpoint,
                xa_agent_protocol::IndicatorState::Idle,
            )
            .await;
        assert!(
            fake.indicators.lock().unwrap().is_empty(),
            "old session must not send Idle after a newer session claimed ownership"
        );
        router
            .set_indicator_for_owner(
                "dev",
                "new:2",
                &endpoint,
                xa_agent_protocol::IndicatorState::Listening,
            )
            .await;
        assert_eq!(
            *fake.indicators.lock().unwrap(),
            vec![xa_agent_protocol::IndicatorState::Listening]
        );
    }

    #[tokio::test]
    async fn delayed_aec_init_failure_announces_half_duplex_in_session_start() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (start_tx, start_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let parsed: AudioSessionServerMessage = serde_json::from_str(&first).unwrap();
            let _ = start_tx.send(parsed);
            while let Some(Ok(_)) = ws.next().await {}
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId(1));
        let stream = AudioStreamKey {
            connection_generation: ConnectionId(1),
            stream_generation: 1,
            stream_id: 90,
        };
        bus.install_echo_cancel_worker_for_test(
            "dev",
            stream,
            xa_agent_protocol::EchoReferenceSpec::default(),
            crate::audio_aec::Aec3Worker::spawn_delayed_init_failure_for_test(
                Duration::from_millis(30),
                "simulated async aec init failure".into(),
            ),
            1,
        );

        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        bus.register_consumer(router.clone());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback),
            Some(bus),
            Some(router),
        );
        handle.connection_established(ConnectionId(1)).await;
        let backend = FakeBackend::with_caps_and_connection(
            ConnectionId(1),
            AudioSessionCapability {
                duplex: AudioDuplex::Full,
                echo_reference: true,
            },
            false,
            false,
            false,
            false,
            false,
        );
        handle
            .realtime_start(request(addr, "s-async-aec-fail", backend))
            .await
            .unwrap();

        match start_rx.await.unwrap() {
            AudioSessionServerMessage::SessionStart { duplex, .. } => {
                assert_eq!(
                    duplex,
                    AudioDuplex::Half,
                    "session.start must wait for AEC readiness and report Half on init failure"
                );
            }
            other => panic!("expected SessionStart, got {other:?}"),
        }
        handle.realtime_stop_and_wait().await;
        server.abort();
    }

    #[tokio::test]
    async fn mid_session_aec_degradation_pushes_duplex_changed_to_skill() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (start_tx, start_rx) = oneshot::channel();
        let (changed_tx, changed_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let _ = start_tx.send(serde_json::from_str::<AudioSessionServerMessage>(&first).unwrap());
            while let Some(Ok(msg)) = ws.next().await {
                if let TungMsg::Text(text) = msg {
                    if let Ok(parsed) = serde_json::from_str::<AudioSessionServerMessage>(&text) {
                        let _ = changed_tx.send(parsed);
                        break;
                    }
                }
            }
            while let Some(Ok(_)) = ws.next().await {}
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId(1));
        let stream = AudioStreamKey {
            connection_generation: ConnectionId(1),
            stream_generation: 1,
            stream_id: 91,
        };
        bus.install_echo_cancel_worker_for_test(
            "dev",
            stream,
            xa_agent_protocol::EchoReferenceSpec::default(),
            crate::audio_aec::Aec3Worker::spawn_failing_for_test(
                crate::audio_aec::AecWorkerError::ProcessFailed("runtime dsp failure".into()),
            ),
            0,
        );

        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        bus.register_consumer(router.clone());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback),
            Some(bus.clone()),
            Some(router),
        );
        handle.connection_established(ConnectionId(1)).await;
        let backend = FakeBackend::with_caps_and_connection(
            ConnectionId(1),
            AudioSessionCapability {
                duplex: AudioDuplex::Full,
                echo_reference: true,
            },
            false,
            false,
            false,
            false,
            false,
        );
        *backend.capture_started_reply.lock().unwrap() = Some(AudioCaptureStarted {
            session_id: "s-mid-degrade".into(),
            stream_id: 91,
            effective_duplex: AudioDuplex::Full,
            echo_reference: true,
        });
        handle
            .realtime_start(request(addr, "s-mid-degrade", backend))
            .await
            .unwrap();

        match start_rx.await.unwrap() {
            AudioSessionServerMessage::SessionStart { duplex, .. } => {
                assert_eq!(duplex, AudioDuplex::Full);
            }
            other => panic!("expected SessionStart, got {other:?}"),
        }

        // Feed one frame to trigger the runtime ProcessFailed with 0 restarts left.
        let payload = vec![0u8; 160 * 4];
        bus.submit_uplink_frame("dev", ConnectionId(1), 1, 91, payload);

        let changed = timeout(Duration::from_secs(2), changed_rx)
            .await
            .expect("timed out waiting for session.duplex_changed")
            .unwrap();
        assert_eq!(
            changed,
            AudioSessionServerMessage::SessionDuplexChanged {
                session_id: "s-mid-degrade".into(),
                duplex: AudioDuplex::Half,
                reason: Some("server_aec_unavailable".into()),
            }
        );

        handle.realtime_stop_and_wait().await;
        server.abort();
    }

    #[tokio::test]
    async fn capture_ack_before_echo_ref_start_waits_for_target_stream_and_ignores_old_plain() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (start_tx, start_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let _ = start_tx.send(serde_json::from_str::<AudioSessionServerMessage>(&first).unwrap());
            while let Some(Ok(_)) = ws.next().await {}
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start_with_generation(
            "dev",
            ConnectionId(1),
            1,
            100,
            16_000,
            1,
            "S16_LE".into(),
            0,
            None,
        );

        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        bus.register_consumer(router.clone());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback),
            Some(bus.clone()),
            Some(router),
        );
        handle.connection_established(ConnectionId(1)).await;

        let backend = FakeBackend::with_caps_and_connection(
            ConnectionId(1),
            AudioSessionCapability {
                duplex: AudioDuplex::Full,
                echo_reference: true,
            },
            false,
            false,
            false,
            false,
            false,
        );
        *backend.capture_started_reply.lock().unwrap() = Some(AudioCaptureStarted {
            session_id: "s-target-stream".into(),
            stream_id: 202,
            effective_duplex: AudioDuplex::Full,
            echo_reference: true,
        });

        let bus_bg = bus.clone();
        let stream_arrived = Arc::new(AtomicBool::new(false));
        let arrived_flag = stream_arrived.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            arrived_flag.store(true, Ordering::Release);
            bus_bg.on_uplink_start_with_generation(
                "dev",
                ConnectionId(1),
                2,
                202,
                16_000,
                2,
                "S16_LE".into(),
                0,
                Some(xa_agent_protocol::EchoReferenceSpec::default()),
            );
        });

        handle
            .realtime_start(request(addr, "s-target-stream", backend))
            .await
            .unwrap();
        assert!(
            stream_arrived.load(Ordering::Acquire),
            "session must not announce Full before target echo-ref stream 202 arrives"
        );
        match start_rx.await.unwrap() {
            AudioSessionServerMessage::SessionStart { duplex, .. } => {
                assert_eq!(duplex, AudioDuplex::Full);
            }
            other => panic!("expected SessionStart, got {other:?}"),
        }

        handle.realtime_stop_and_wait().await;
        server.abort();
    }

    #[tokio::test]
    async fn mid_session_output_release_failure_marks_cleanup_failed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = ws.next().await.unwrap().unwrap();
            let text = first.into_text().unwrap();
            assert!(text.contains("\"type\":\"session.start\""), "{text}");
            // Open a downlink PCM stream, then end output. Releasing that
            // stream fails because its transport is closed.
            ws.send(TungMsg::Binary(vec![1, 0, 2, 0].into()))
                .await
                .unwrap();
            ws.send(TungMsg::Text(
                serde_json::json!({ "type": "audio.output.done" })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            while let Some(Ok(_)) = ws.next().await {}
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId::NONE);
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback.clone()),
            Some(bus.clone()),
            Some(router.clone()),
        );
        let backend = FakeBackend::failing_pcm_release();
        handle
            .realtime_start(request(addr, "session-pcm-fail", backend.clone()))
            .await
            .unwrap();
        wait_until(|| !handle.realtime_active()).await;
        let err = handle.begin_mode_switch().await.unwrap_err();
        assert!(err.to_string().contains("未完全释放"), "{err}");
        handle.end_mode_switch().await;
        let retry = handle
            .realtime_start(request(addr, "session-pcm-fail-retry", FakeBackend::new()))
            .await;
        assert!(retry.is_err(), "recovery must block a new session");
        handle.connection_lost(ConnectionId::NONE).await;
        server.abort();
    }

    #[tokio::test]
    async fn hardware_recovery_error_blocks_half_duplex_fallback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(_)) = ws.next().await {}
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId(1));
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback),
            Some(bus),
            Some(router),
        );
        handle.connection_established(ConnectionId(1)).await;
        let backend = FakeBackend::with_caps_and_connection(
            ConnectionId(1),
            AudioSessionCapability {
                duplex: AudioDuplex::Full,
                echo_reference: true,
            },
            false,
            false,
            false,
            false,
            false,
        );
        backend.fail_capture_recovery.store(true, Ordering::SeqCst);

        let err = handle
            .realtime_start(request(addr, "session-recovery-block", backend.clone()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("硬件资源需要恢复"), "{err}");
        // Must NOT attempt half-duplex fallback after HardwareRecoveryRequired.
        assert_eq!(backend.capture_starts.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn capture_started_without_echo_ref_degrades_full_duplex_to_half() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (duplex_tx, duplex_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            if let Some(Ok(TungMsg::Text(text))) = ws.next().await {
                let parsed: AudioSessionServerMessage = serde_json::from_str(&text).unwrap();
                if let AudioSessionServerMessage::SessionStart { duplex, .. } = parsed {
                    let _ = duplex_tx.send(duplex);
                }
            }
            while let Some(Ok(_)) = ws.next().await {}
        });

        let bus = Arc::new(AudioBus::new());
        bus.on_device_connected("dev", ConnectionId(1));
        bus.on_uplink_start("dev", ConnectionId(1), 55, 16_000, 1, "S16_LE".into(), 0);
        let playback = PlaybackCoordinator::new(Arc::new(NoopSink));
        let router = Arc::new(AudioSessionRouter::new());
        let handle = SpeakerHandle::start(
            "dev".into(),
            Some(playback),
            Some(bus),
            Some(router),
        );
        handle.connection_established(ConnectionId(1)).await;
        let backend = FakeBackend::with_caps_and_connection(
            ConnectionId(1),
            AudioSessionCapability {
                duplex: AudioDuplex::Full,
                echo_reference: true,
            },
            false,
            false,
            false,
            false,
            false,
        );
        // Agent claims Full duplex but echo_reference=false even though speaker
        // capability requires server-side AEC on an echo-reference stream.
        *backend.capture_started_reply.lock().unwrap() = Some(AudioCaptureStarted {
            session_id: "session-no-echoref".into(),
            stream_id: 55,
            effective_duplex: AudioDuplex::Full,
            echo_reference: false,
        });

        handle
            .realtime_start(request(addr, "session-no-echoref", backend.clone()))
            .await
            .unwrap();
        let announced = tokio::time::timeout(Duration::from_secs(1), duplex_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(announced, AudioDuplex::Half);
        handle.realtime_stop_and_wait().await;
        server.abort();
    }

}
