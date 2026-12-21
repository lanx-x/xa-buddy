use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use async_trait::async_trait;
use tokio::sync::{broadcast, watch, Mutex};
use tracing::{info, warn};
use xa_agent_protocol::{
    AgentMessage, AudioCaptureStarted, DeviceInfo, InterruptMode, OutputCapability, PlaybackStatus,
    VoiceInputMode,
};

use crate::executor::PcmStreamManager;
use crate::hook_bridge::SharedDialogDedup;

/// Vendor-agnostic dialog lifecycle signals pushed from `xa-server` / `AgentRuntime`
/// into the currently active `VoiceInput`.
pub enum DialogSignal<'a> {
    TriggersUpdated {
        keywords: &'a [String],
        regex: &'a [String],
    },
    Claimed {
        dialog_id: &'a str,
    },
    BeforePlayback {
        dialog_id: Option<&'a str>,
    },
    Finished {
        dialog_id: &'a str,
        handled: bool,
    },
    VoiceCapture {
        active: bool,
    },
}

/// Internal hardware/provider descriptor used by agent routing and diagnostics only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    AudioStream,
    Transcript,
}

#[derive(Debug, Clone)]
pub struct InputProviderDesc {
    pub id: String,
    pub kind: InputKind,
}

/// Event sink handed to `VoiceInput::start` so any input provider can emit
/// `VoiceCommand`, `PreemptEvent`, `AudioUplinkStart/Stop`, or raw encoded `PcmFrame` bytes.
#[derive(Clone)]
pub struct InputSink {
    pub event_tx: broadcast::Sender<AgentMessage>,
    pub audio_uplink_tx: broadcast::Sender<Vec<u8>>,
    pub dedup: SharedDialogDedup,
}

/// 1. 「听」: Unified voice input abstraction (Transcript or AudioStream).
#[async_trait]
pub trait VoiceInput: Send + Sync {
    fn descriptor(&self) -> InputProviderDesc;

    /// Start capturing/listening; returns a human-readable live status detail.
    async fn start(&self, sink: InputSink, params: serde_json::Value) -> Result<String>;

    /// Stop capturing/listening cleanly (must be idempotent).
    async fn stop(&self) -> Result<()>;

    /// Optional dialog lifecycle hook (default no-op for pure audio streams).
    async fn on_dialog_signal(&self, _signal: DialogSignal<'_>) {}

    /// Runtime health probe. Providers that can silently die (for example an
    /// LD_PRELOAD hook after a firmware service restart) use this to trigger
    /// automatic fallback to the next provider.
    async fn health_check(&self) -> Result<()> {
        Ok(())
    }

    /// Returns `(stream_id, echo_reference)` when this provider is actively
    /// streaming uplink PCM frames to `xa-server`.
    fn active_uplink_stream(&self) -> Option<(u32, bool)> {
        None
    }
}

/// 2. 「说/放」: Unified audio output abstraction.
#[async_trait]
pub trait AudioOutput: Send + Sync {
    fn capabilities(&self) -> Vec<OutputCapability>;
    fn pcm_streams(&self) -> &PcmStreamManager;
    async fn stop_all(&self, dialog_id: Option<&str>, mode: InterruptMode) -> Result<()>;

    async fn speak_native(&self, _text: &str) -> Result<()> {
        bail!("native TTS is unsupported on this speaker platform")
    }

    /// Speak using the native TTS engine, optionally selecting a per-utterance voice.
    /// Implementations without per-request voice support fall back to `speak_native`.
    async fn speak_native_with_voice(&self, text: &str, _voice: Option<&str>) -> Result<()> {
        self.speak_native(text).await
    }

    async fn play_url(&self, _url: &str) -> Result<()> {
        bail!("media URL playback is unsupported on this speaker platform")
    }
}

/// Snapshot of current media playback state and optional position/duration metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackSnapshot {
    pub status: PlaybackStatus,
    pub position_ms: Option<u64>,
    pub duration_ms: Option<u64>,
}

/// 3. 「控」: Unified media control & playback status abstraction.
#[async_trait]
pub trait MediaControl: Send + Sync {
    async fn play(&self) -> Result<()>;
    async fn pause(&self) -> Result<()>;
    async fn playback_status(&self) -> Result<PlaybackStatus>;

    async fn playback_snapshot(&self) -> Result<PlaybackSnapshot> {
        Ok(PlaybackSnapshot {
            status: self.playback_status().await?,
            position_ms: None,
            duration_ms: None,
        })
    }

    /// Best-effort seek to `position_ms` (used to restore playback offset if the
    /// speaker's media player restarted an HTTP stream from 0:00 after a wake-up/TTS).
    async fn seek_position(&self, _position_ms: u64) -> Result<()> {
        Ok(())
    }

    /// Sets speaker volume percentage (0..=100).
    async fn set_volume_pct(&self, _volume: u8) -> Result<()> {
        Ok(())
    }

    /// Monotonically incremented whenever a new track is started or playback is explicitly
    /// stopped, so the playback monitor never carries a stale resume position across tracks.
    fn playback_generation(&self) -> u64 {
        0
    }
}

/// 4. Platform assembler: every hardware/vendor implements this single entry point.
#[async_trait]
pub trait SpeakerPlatform: Send + Sync {
    fn vendor(&self) -> &'static str;
    /// One-time non-intrusive initialization before standby/connection:
    /// resolves device identity and audio profiles without playing audio or
    /// mutating active hardware state.
    async fn initialize(&self, _id_override: Option<&str>) -> Result<()> {
        Ok(())
    }
    /// Pure read-only snapshot of device identity, capabilities and diagnostics.
    async fn device_info(&self, id_override: Option<&str>) -> DeviceInfo;
    /// Lightweight read-only query of the hardware microphone mute switch, if
    /// supported by the platform. Polled periodically by the active session so
    /// physical mute toggles are synced to the server in real time.
    async fn mic_muted(&self) -> Option<bool> {
        None
    }
    /// Probes hardware audio capabilities (for example echo-reference loopback)
    /// when activated or retrying after transient contention. Returns `Ok(true)`
    /// if capabilities or probe diagnostics changed, `Ok(false)` if unchanged,
    /// or `Err` only when hardware restoration failed and requires standby recovery.
    async fn probe_audio_capability(&self) -> Result<bool> {
        Ok(false)
    }
    /// Releases any residual platform-level hardware state (for example a saved
    /// ALSA loopback override left by a crash or failed probe). Invoked during
    /// standby cleanup so failures enter the unified recovery state.
    async fn cleanup_hardware(&self) -> Result<()> {
        Ok(())
    }
    /// Returns `Some(reason)` when platform-level hardware state (such as a
    /// mixer loopback override) is unresolved and blocks new audio capture or
    /// activation until standby cleanup succeeds.
    fn hardware_recovery_required(&self) -> Option<String> {
        None
    }
    fn voice_inputs(&self) -> Vec<Arc<dyn VoiceInput>>;
    fn default_input_id(&self) -> &'static str;
    /// Ordered provider IDs used when the server requests automatic input selection.
    fn auto_input_ids(&self) -> Vec<&'static str> {
        vec![self.default_input_id()]
    }
    /// Ordered provider IDs to try when `provider_id` fails to start or misbehaves.
    fn fallback_input_ids(&self, _provider_id: &str) -> Vec<&'static str> {
        Vec::new()
    }
    /// Behavior-level bidirectional audio capability reported to the server.
    fn audio_session_capability(&self) -> xa_agent_protocol::AudioSessionCapability {
        xa_agent_protocol::AudioSessionCapability {
            duplex: xa_agent_protocol::AudioDuplex::Half,
            echo_reference: false,
        }
    }
    /// Ordered capture backend IDs for a bidirectional audio session.
    /// Full duplex must only return providers that perform echo cancellation.
    fn audio_capture_ids(&self, duplex: xa_agent_protocol::AudioDuplex) -> Vec<&'static str> {
        match duplex {
            xa_agent_protocol::AudioDuplex::Half => vec!["pcm_uplink"],
            xa_agent_protocol::AudioDuplex::Full => Vec::new(),
        }
    }
    /// Ordered capture backend IDs for continuous audio streaming (xa-voice etc.).
    fn continuous_audio_input_ids(&self) -> Vec<&'static str> {
        vec!["pcm_uplink"]
    }
    fn audio_output(&self) -> Arc<dyn AudioOutput>;
    fn media_control(&self) -> Arc<dyn MediaControl>;
    /// Optional hardware indicator / media-ducking hook for dialog states (LED ring, etc.).
    async fn set_indicator(&self, _state: xa_agent_protocol::IndicatorState) -> Result<()> {
        Ok(())
    }
    /// Optional programmatic mic-reopen hook for hands-free multi-turn conversation.
    async fn reopen_mic(&self) -> Result<()> {
        Ok(())
    }
    async fn self_update(
        &self,
        url: &str,
        expected_sha256: Option<&str>,
    ) -> Result<(PathBuf, PathBuf)>;
}

#[derive(Default)]
struct RouterState {
    requested_id: String,
    active_id: String,
    detail: String,
    active: Option<Arc<dyn VoiceInput>>,
    /// Set when a failed provider could not be rolled back. While present the
    /// provider must never be reused as if it were healthy; a later stop/shutdown
    /// or switch attempt retries the release and clears this only on success.
    recovery_required: Option<String>,
    cached_keywords: Vec<String>,
    cached_regex: Vec<String>,
    generation: u64,
    monitor_stop: Option<watch::Sender<bool>>,
}

#[derive(Clone)]
struct SuspendedAudioStream {
    requested_id: String,
    provider_id: String,
}

#[derive(Clone)]
enum CaptureOwnership {
    /// The active continuous audio-stream provider is reused by this session;
    /// releasing the capture lease must not stop that provider.
    Reused,
    Dedicated {
        provider: Arc<dyn VoiceInput>,
        /// Continuous `AudioStream` input suspended before starting this
        /// dedicated capture so the speaker never runs two concurrent PCM
        /// uplinks. Restored when the capture lease stops (except during full
        /// `shutdown`).
        suspended: Option<SuspendedAudioStream>,
    },
}

#[derive(Clone)]
struct CaptureLease {
    session_id: String,
    duplex: xa_agent_protocol::AudioDuplex,
    ownership: CaptureOwnership,
}

/// Single source of truth for microphone ownership on the agent. Hardware is
/// released only through this state machine; every failure path preserves the
/// lease in `RecoveryRequired` until the provider confirms release.
enum CaptureState {
    Idle,
    Starting(CaptureLease),
    Running(CaptureLease),
    RecoveryRequired { lease: CaptureLease, reason: String },
}

/// Lightweight hot-switch router managing the currently active `VoiceInput`
/// selected from `SpeakerPlatform::voice_inputs()`. It also owns any
/// bidirectional audio-session capture lease so mode switches and session
/// capture cannot race over the same microphone provider.
#[derive(Clone)]
pub struct InputRouter {
    platform: Arc<dyn SpeakerPlatform>,
    sink: InputSink,
    state: Arc<Mutex<RouterState>>,
    switch_lock: Arc<Mutex<()>>,
    capture: Arc<Mutex<CaptureState>>,
}

impl InputRouter {
    pub fn new(platform: Arc<dyn SpeakerPlatform>, sink: InputSink) -> Self {
        Self {
            platform,
            sink,
            state: Arc::new(Mutex::new(RouterState::default())),
            switch_lock: Arc::new(Mutex::new(())),
            capture: Arc::new(Mutex::new(CaptureState::Idle)),
        }
    }

    fn find_provider(&self, id: &str) -> Option<Arc<dyn VoiceInput>> {
        self.platform
            .voice_inputs()
            .into_iter()
            .find(|p| p.descriptor().id == id)
    }

    /// Switches to a behavior-level voice input mode, stopping any previous input first.
    /// The platform resolves concrete backend candidates and automatically falls back
    /// (for example hook -> instruction.log polling, or AEC -> raw PCM -> local).
    pub async fn switch_mode(&self, mode: VoiceInputMode) -> Result<(String, String)> {
        let _guard = self.switch_lock.lock().await;
        let (requested_id, mut candidates) = match mode {
            VoiceInputMode::Local => {
                let ids: Vec<String> = self
                    .platform
                    .auto_input_ids()
                    .into_iter()
                    .map(str::to_string)
                    .collect();
                ("local".to_string(), ids)
            }
            VoiceInputMode::AudioStream => {
                let mut ids: Vec<String> = self
                    .platform
                    .continuous_audio_input_ids()
                    .into_iter()
                    .map(str::to_string)
                    .collect();
                for fallback in self.platform.auto_input_ids() {
                    if !ids.iter().any(|existing| existing == fallback) {
                        ids.push(fallback.to_string());
                    }
                }
                ("audio_stream".to_string(), ids)
            }
        };
        if candidates.is_empty() {
            bail!("no voice input providers available for mode `{mode:?}`");
        }
        // Keep deterministic order and drop duplicates.
        let mut seen = std::collections::HashSet::new();
        candidates.retain(|id| seen.insert(id.clone()));
        self.activate_candidates(requested_id, candidates, serde_json::Value::Null, None)
            .await
    }

    /// Acquires the microphone for a bidirectional audio session. Reuses an
    /// already-active audio-stream input when compatible; otherwise suspends
    /// any incompatible continuous audio-stream input first so the speaker
    /// never runs two concurrent PCM uplinks, then starts a dedicated capture
    /// provider. Hardware is registered with the lease before startup so a
    /// failed rollback can never lose track of residual resources.
    pub async fn start_audio_capture(
        &self,
        session_id: &str,
        requested_duplex: Option<xa_agent_protocol::AudioDuplex>,
    ) -> Result<AudioCaptureStarted> {
        use xa_agent_protocol::AudioDuplex;

        let _guard = self.switch_lock.lock().await;
        let desired = requested_duplex
            .unwrap_or_else(|| self.platform.audio_session_capability().duplex);
        // A Starting lease observed while we hold switch_lock belongs to a
        // cancelled/aborted start future (active starts serialize on the same
        // lock), so compensate its hardware before deciding anything else.
        let stale_suspended = {
            let mut capture = self.capture.lock().await;
            if matches!(&*capture, CaptureState::Starting(_)) {
                self.stop_capture_locked(&mut capture, None).await?
            } else {
                None
            }
        };
        if let Some(suspended) = stale_suspended {
            self.resume_suspended_stream(suspended).await?;
        }
        {
            let capture = self.capture.lock().await;
            match &*capture {
                CaptureState::Idle => {}
                CaptureState::Starting(lease) => {
                    bail!("麦克风采集正在启动（会话 {}）", lease.session_id)
                }
                CaptureState::RecoveryRequired { lease, reason } => {
                    bail!(
                        "麦克风资源尚未恢复（会话 {}）：{reason}",
                        lease.session_id
                    )
                }
                CaptureState::Running(lease) => {
                    if lease.session_id == session_id {
                        if lease.duplex == desired {
                            let stream_info = match &lease.ownership {
                                CaptureOwnership::Dedicated { provider, .. } => {
                                    provider.active_uplink_stream()
                                }
                                CaptureOwnership::Reused => {
                                    let st = self.state.lock().await;
                                    st.active
                                        .as_ref()
                                        .and_then(|active| active.active_uplink_stream())
                                }
                            };
                            let (stream_id, echo_reference) = stream_info.ok_or_else(|| {
                                anyhow::anyhow!(
                                    "会话 {session_id} 活动音频采集流缺少 stream_id 元数据"
                                )
                            })?;
                            return Ok(AudioCaptureStarted {
                                session_id: session_id.to_string(),
                                stream_id,
                                effective_duplex: desired,
                                echo_reference,
                            });
                        }
                        bail!(
                            "会话 {session_id} 已使用 {:?} 模式占用麦克风，不能切换为 {:?}",
                            lease.duplex,
                            desired
                        );
                    }
                    bail!("另一个双向音频会话正在使用麦克风");
                }
            }
        }

        let preferred = self.platform.audio_capture_ids(desired);
        let (active_id, requested_id, active_provider, normal_recovery) = {
            let st = self.state.lock().await;
            (
                st.active_id.clone(),
                st.requested_id.clone(),
                st.active.clone(),
                st.recovery_required.clone(),
            )
        };
        if let Some(reason) = normal_recovery {
            bail!("语音输入资源尚未恢复，不能复用于实时音频会话：{reason}");
        }
        let active_is_audio_stream = active_provider
            .as_ref()
            .is_some_and(|active| active.descriptor().kind == InputKind::AudioStream);
        if active_is_audio_stream {
            let can_reuse = match desired {
                AudioDuplex::Half => true,
                AudioDuplex::Full => preferred.iter().any(|preferred_id| *preferred_id == active_id),
            };
            if can_reuse {
                if let Some((stream_id, echo_reference)) = active_provider
                    .as_ref()
                    .and_then(|active| active.active_uplink_stream())
                {
                    let mut capture = self.capture.lock().await;
                    *capture = CaptureState::Running(CaptureLease {
                        session_id: session_id.to_string(),
                        duplex: desired,
                        ownership: CaptureOwnership::Reused,
                    });
                    info!(
                        session_id,
                        provider = %active_id,
                        duplex = ?desired,
                        stream_id,
                        "audio session reusing active audio-stream uplink"
                    );
                    return Ok(AudioCaptureStarted {
                        session_id: session_id.to_string(),
                        stream_id,
                        effective_duplex: desired,
                        echo_reference,
                    });
                }
            }
        }

        let dedicated_candidates: Vec<(&'static str, Arc<dyn VoiceInput>)> = preferred
            .into_iter()
            .filter_map(|id| self.find_provider(id).map(|provider| (id, provider)))
            .collect();
        if dedicated_candidates.is_empty() {
            bail!("当前音箱不支持双向音频采集");
        }

        // Enforce single active PCM uplink per speaker: suspend any incompatible
        // continuous audio-stream input before starting a dedicated provider so
        // the server AudioBus is never overwritten and xa-voice resumes cleanly.
        let suspended = if active_is_audio_stream {
            Some(self.suspend_active_audio_stream(requested_id).await?)
        } else {
            None
        };

        let mut last_error = None;
        for (provider_id, provider) in dedicated_candidates {
            let lease = CaptureLease {
                session_id: session_id.to_string(),
                duplex: desired,
                ownership: CaptureOwnership::Dedicated {
                    provider: provider.clone(),
                    suspended: suspended.clone(),
                },
            };
            // Register ownership before touching hardware so startup failure
            // still has a lease that can be retried/reported as unresolved.
            {
                let mut capture = self.capture.lock().await;
                *capture = CaptureState::Starting(lease.clone());
            }
            let start_res = provider
                .start(self.sink.clone(), serde_json::Value::Null)
                .await
                .and_then(|detail| {
                    let (stream_id, echo_reference) =
                        provider.active_uplink_stream().ok_or_else(|| {
                            anyhow::anyhow!(
                                "provider `{provider_id}` started without reporting an active uplink stream_id"
                            )
                        })?;
                    Ok((detail, stream_id, echo_reference))
                });
            match start_res {
                Ok((detail, stream_id, echo_reference)) => {
                    let mut capture = self.capture.lock().await;
                    *capture = CaptureState::Running(lease);
                    info!(
                        session_id,
                        provider = %provider_id,
                        duplex = ?desired,
                        stream_id,
                        %detail,
                        "audio session dedicated capture started"
                    );
                    return Ok(AudioCaptureStarted {
                        session_id: session_id.to_string(),
                        stream_id,
                        effective_duplex: desired,
                        echo_reference,
                    });
                }
                Err(err) => {
                    warn!(
                        session_id,
                        provider = %provider_id,
                        duplex = ?desired,
                        error = %err,
                        "audio session capture provider failed"
                    );
                    match provider.stop().await {
                        Ok(()) => {
                            let mut capture = self.capture.lock().await;
                            *capture = CaptureState::Idle;
                            last_error = Some(format!("{provider_id}: {err}"));
                        }
                        Err(stop_err) => {
                            let reason = format!(
                                "采集启动失败且回滚失败（{provider_id}: {err}; 停止失败: {stop_err}）"
                            );
                            warn!(session_id, %reason, "audio capture rollback failed; keeping recovery lease");
                            let mut capture = self.capture.lock().await;
                            *capture = CaptureState::RecoveryRequired {
                                lease,
                                reason: reason.clone(),
                            };
                            bail!(reason);
                        }
                    }
                }
            }
        }
        {
            let mut capture = self.capture.lock().await;
            *capture = CaptureState::Idle;
        }
        let mut resume_note = String::new();
        if let Some(suspended) = suspended {
            if let Err(resume_err) = self.resume_suspended_stream(suspended).await {
                warn!(
                    session_id,
                    error = %resume_err,
                    "failed to resume suspended continuous audio stream after dedicated capture failure"
                );
                resume_note = format!("；恢复原语音输入失败: {resume_err}");
            }
        }
        let suffix = last_error
            .map(|err| format!(" ({err})"))
            .unwrap_or_default();
        bail!("当前音箱不支持双向音频采集{suffix}{resume_note}")
    }

    async fn suspend_active_audio_stream(
        &self,
        requested_id: String,
    ) -> Result<SuspendedAudioStream> {
        let (prev, old_id, old_monitor, generation) = {
            let mut st = self.state.lock().await;
            st.generation = st.generation.wrapping_add(1);
            let prev = st.active.clone();
            let old_id = st.active_id.clone();
            let old_monitor = st.monitor_stop.take();
            if prev.is_some() {
                st.recovery_required = Some(format!("正在挂起语音输入 `{old_id}`"));
            }
            (prev, old_id, old_monitor, st.generation)
        };
        if let Some(stop) = old_monitor {
            let _ = stop.send(true);
        }
        let Some(old) = prev else {
            bail!("当前音频流输入状态异常，无法挂起");
        };
        if let Err(err) = old.stop().await {
            warn!(
                prev = %old_id,
                error = %err,
                "error suspending active continuous audio stream before dedicated capture"
            );
            let mut st = self.state.lock().await;
            st.monitor_stop = Some(self.spawn_health_monitor(
                generation,
                old.clone(),
                old_id.clone(),
            ));
            st.active = Some(old);
            st.active_id = old_id;
            st.recovery_required = Some(format!("挂起当前语音输入失败: {err}"));
            bail!("挂起当前语音输入失败: {err}");
        }
        {
            let mut st = self.state.lock().await;
            st.active = None;
            st.active_id.clear();
            st.detail.clear();
            st.recovery_required = None;
        }
        info!(
            provider = %old_id,
            "suspended active continuous audio stream for dedicated session capture"
        );
        Ok(SuspendedAudioStream {
            requested_id,
            provider_id: old_id,
        })
    }

    async fn resume_suspended_stream(&self, suspended: SuspendedAudioStream) -> Result<()> {
        let mut candidates = vec![suspended.provider_id.clone()];
        for fallback in self.platform.fallback_input_ids(&suspended.provider_id) {
            if !candidates.iter().any(|existing| existing == fallback) {
                candidates.push(fallback.to_string());
            }
        }
        let requested_id = if suspended.requested_id.is_empty() {
            "audio_stream".to_string()
        } else {
            suspended.requested_id
        };
        let (active_id, detail) = self
            .activate_candidates(requested_id, candidates, serde_json::Value::Null, None)
            .await?;
        info!(
            original = %suspended.provider_id,
            resumed = %active_id,
            %detail,
            "resumed continuous audio stream after dedicated capture ended"
        );
        Ok(())
    }

    async fn stop_capture_locked(
        &self,
        capture: &mut CaptureState,
        session_id: Option<&str>,
    ) -> Result<Option<SuspendedAudioStream>> {
        // Starting is also releasable here: callers hold switch_lock, so an
        // observed Starting lease means the original start future was dropped
        // (for example on disconnect) without finishing its rollback.
        let lease = match capture {
            CaptureState::Idle => return Ok(None),
            CaptureState::Starting(lease) => lease.clone(),
            CaptureState::Running(lease) => lease.clone(),
            CaptureState::RecoveryRequired { lease, .. } => lease.clone(),
        };
        if !session_id.is_none_or(|id| lease.session_id == id) {
            return Ok(None);
        }
        let suspended = match &lease.ownership {
            CaptureOwnership::Reused => None,
            CaptureOwnership::Dedicated {
                provider,
                suspended,
            } => {
                if let Err(err) = provider.stop().await {
                    let reason = format!("停止音频采集失败: {err}");
                    warn!(
                        session_id = %lease.session_id,
                        error = %err,
                        "failed to stop audio session capture"
                    );
                    // Keep the capture lease in place: the hardware may still be
                    // holding the microphone, so the caller must see a failure and
                    // retry/recover instead of assuming resources were released.
                    *capture = CaptureState::RecoveryRequired {
                        lease,
                        reason: reason.clone(),
                    };
                    bail!(reason);
                }
                suspended.clone()
            }
        };
        *capture = CaptureState::Idle;
        info!(session_id = %lease.session_id, "audio session capture stopped");
        Ok(suspended)
    }

    pub async fn stop_audio_capture(&self, session_id: Option<&str>) -> Result<()> {
        let _guard = self.switch_lock.lock().await;
        let suspended = {
            let mut capture = self.capture.lock().await;
            self.stop_capture_locked(&mut capture, session_id).await?
        };
        if let Some(suspended) = suspended {
            self.resume_suspended_stream(suspended).await?;
        }
        Ok(())
    }

    async fn capture_in_use(&self) -> bool {
        !matches!(*self.capture.lock().await, CaptureState::Idle)
    }

    async fn activate_candidates(
        &self,
        requested_id: String,
        candidates: Vec<String>,
        params: serde_json::Value,
        previous_error: Option<String>,
    ) -> Result<(String, String)> {
        if self.capture_in_use().await {
            bail!("microphone is in use by an active audio session");
        }
        let (prev, cached_kw, cached_re, old_monitor, generation) = {
            let mut st = self.state.lock().await;
            st.requested_id = requested_id.clone();
            st.generation = st.generation.wrapping_add(1);
            let prev = st.active.clone();
            (
                prev,
                st.cached_keywords.clone(),
                st.cached_regex.clone(),
                st.monitor_stop.take(),
                st.generation,
            )
        };
        if let Some(stop) = old_monitor {
            let _ = stop.send(true);
        }
        if let Some(old) = prev {
            let old_id = old.descriptor().id;
            {
                let mut st = self.state.lock().await;
                // Keep ownership registered across the stop await so a
                // cancelled switch future still leaves a recoverable active
                // provider instead of losing the hardware handle.
                st.active = Some(old.clone());
                st.active_id = old_id.clone();
                st.recovery_required = Some(format!("正在停止语音输入 `{old_id}`"));
            }
            if let Err(err) = old.stop().await {
                warn!(
                    prev = %old_id,
                    error = %err,
                    "error stopping previous voice input provider"
                );
                let mut st = self.state.lock().await;
                st.monitor_stop = Some(self.spawn_health_monitor(
                    generation,
                    old.clone(),
                    old_id.clone(),
                ));
                st.active = Some(old);
                st.active_id = old_id;
                st.recovery_required = Some(format!("停止当前语音输入失败: {err}"));
                bail!("停止当前语音输入失败: {err}");
            }
            let mut st = self.state.lock().await;
            st.active = None;
            st.active_id.clear();
            st.detail.clear();
            st.recovery_required = None;
        } else {
            let mut st = self.state.lock().await;
            // A retry with no registered provider still clears a stale
            // recovery marker left by an already-released provider.
            if st.recovery_required.is_some() && st.active.is_none() {
                st.recovery_required = None;
            }
        }

        let primary_id = candidates.first().cloned().unwrap_or_default();
        let mut errors = Vec::new();
        let mut chosen: Option<(Arc<dyn VoiceInput>, String, String)> = None;
        for (index, id) in candidates.iter().enumerate() {
            let Some(target) = self.find_provider(id) else {
                errors.push(format!("`{id}`: unsupported provider"));
                continue;
            };
            let start_params = if index == 0 {
                params.clone()
            } else {
                serde_json::Value::Null
            };
            {
                let mut st = self.state.lock().await;
                // Register the candidate before awaiting start so cancellation
                // cannot leak a partially started provider.
                st.active = Some(target.clone());
                st.active_id = id.clone();
                st.detail = format!("starting voice input `{id}`");
                st.recovery_required = Some(format!("语音输入 `{id}` 启动尚未完成"));
            }
            match target.start(self.sink.clone(), start_params).await {
                Ok(detail) => {
                    let final_detail = if index == 0 && previous_error.is_none() {
                        detail
                    } else {
                        let reason = previous_error
                            .clone()
                            .or_else(|| errors.first().cloned())
                            .unwrap_or_else(|| "primary provider failed".to_string());
                        if previous_error.is_some() {
                            format!("fallback ({reason}); {detail}")
                        } else {
                            format!("fallback from `{primary_id}` ({reason}); {detail}")
                        }
                    };
                    {
                        let mut st = self.state.lock().await;
                        st.detail = final_detail.clone();
                        st.recovery_required = None;
                    }
                    chosen = Some((target, id.clone(), final_detail));
                    break;
                }
                Err(err) => {
                    warn!(
                        requested = %requested_id,
                        provider = %id,
                        error = %err,
                        "voice input provider failed; trying fallback"
                    );
                    if let Err(stop_err) = target.stop().await {
                        let message = format!(
                            "provider `{id}` failed to start ({err}) and failed to roll back ({stop_err})"
                        );
                        warn!(requested = %requested_id, %message, "voice input rollback failed");
                        let mut st = self.state.lock().await;
                        st.active_id = id.clone();
                        st.detail = format!("recovery required: {message}");
                        st.active = Some(target);
                        st.recovery_required = Some(message.clone());
                        bail!("{message}");
                    }
                    {
                        let mut st = self.state.lock().await;
                        if st
                            .active
                            .as_ref()
                            .is_some_and(|active| Arc::ptr_eq(active, &target))
                        {
                            st.active = None;
                        }
                        st.active_id.clear();
                        st.detail.clear();
                        st.recovery_required = None;
                    }
                    errors.push(format!("`{id}`: {err}"));
                }
            }
        }

        let Some((active_input, active_id, detail)) = chosen else {
            {
                let mut st = self.state.lock().await;
                if st.active.is_none() {
                    st.active_id.clear();
                    st.detail.clear();
                    st.recovery_required = None;
                }
            }
            let message = if errors.is_empty() {
                "no voice input providers available".to_string()
            } else {
                format!("all voice input providers failed: {}", errors.join("; "))
            };
            bail!("{message}");
        };

        if !cached_kw.is_empty() || !cached_re.is_empty() {
            active_input
                .on_dialog_signal(DialogSignal::TriggersUpdated {
                    keywords: &cached_kw,
                    regex: &cached_re,
                })
                .await;
        }
        let active_mode = match active_input.descriptor().kind {
            InputKind::AudioStream => VoiceInputMode::AudioStream,
            InputKind::Transcript => VoiceInputMode::Local,
        };
        let stop_tx = self.spawn_health_monitor(generation, active_input.clone(), active_id.clone());
        {
            let mut st = self.state.lock().await;
            st.active = Some(active_input);
            st.active_id = active_id.clone();
            st.detail = detail.clone();
            st.recovery_required = None;
            st.monitor_stop = Some(stop_tx);
        }

        info!(
            requested = %requested_id,
            active = %active_id,
            mode = ?active_mode,
            %detail,
            "voice input mode switched"
        );
        let _ = self.sink.event_tx.send(AgentMessage::InputModeStatus {
            mode: active_mode,
            detail: detail.clone(),
        });
        Ok((active_id, detail))
    }

    fn spawn_health_monitor(
        &self,
        generation: u64,
        input: Arc<dyn VoiceInput>,
        provider_id: String,
    ) -> watch::Sender<bool> {
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let router = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = interval.tick() => {
                        let still_current = {
                            let st = router.state.lock().await;
                            st.generation == generation
                        };
                        if !still_current {
                            break;
                        }
                        if let Err(err) = input.health_check().await {
                            warn!(
                                provider = %provider_id,
                                error = %err,
                                "voice input provider health check failed; falling back automatically"
                            );
                            if let Err(switch_err) = router
                                .fallback_from_unhealthy(generation, &provider_id, err.to_string())
                                .await
                            {
                                warn!(
                                    provider = %provider_id,
                                    error = %switch_err,
                                    "voice input automatic fallback failed"
                                );
                            }
                            break;
                        }
                    }
                }
            }
        });
        stop_tx
    }

    async fn fallback_from_unhealthy(
        &self,
        generation: u64,
        provider_id: &str,
        reason: String,
    ) -> Result<(String, String)> {
        let _guard = self.switch_lock.lock().await;
        let (still_current, requested_id) = {
            let st = self.state.lock().await;
            (
                st.generation == generation && st.active_id == provider_id,
                st.requested_id.clone(),
            )
        };
        if !still_current {
            bail!("active voice input changed before fallback");
        }
        let fallbacks: Vec<String> = self
            .platform
            .fallback_input_ids(provider_id)
            .into_iter()
            .map(str::to_string)
            .collect();
        if fallbacks.is_empty() {
            bail!("no fallback provider configured for `{provider_id}`");
        }
        self.activate_candidates(
            requested_id,
            fallbacks,
            serde_json::Value::Null,
            Some(format!("`{provider_id}` became unhealthy: {reason}")),
        )
        .await
    }

    pub async fn notify(&self, signal: DialogSignal<'_>) {
        let active = {
            let mut st = self.state.lock().await;
            if let DialogSignal::TriggersUpdated { keywords, regex } = &signal {
                st.cached_keywords = keywords.to_vec();
                st.cached_regex = regex.to_vec();
            }
            st.active.clone()
        };
        if let Some(input) = active {
            input.on_dialog_signal(signal).await;
        }
    }

    pub async fn current_mode_status(&self) -> (VoiceInputMode, String) {
        let (active_id, detail) = {
            let st = self.state.lock().await;
            (st.active_id.clone(), st.detail.clone())
        };
        let mode = self
            .platform
            .voice_inputs()
            .into_iter()
            .find(|input| input.descriptor().id == active_id)
            .map(|input| match input.descriptor().kind {
                InputKind::AudioStream => VoiceInputMode::AudioStream,
                InputKind::Transcript => VoiceInputMode::Local,
            })
            .unwrap_or(VoiceInputMode::Local);
        (mode, detail)
    }

    pub async fn shutdown(&self) -> Result<()> {
        let _guard = self.switch_lock.lock().await;
        let mut errors = Vec::new();
        {
            let mut capture = self.capture.lock().await;
            if let Err(err) = self.stop_capture_locked(&mut capture, None).await {
                errors.push(format!("capture: {err}"));
            }
        }
        let (prev, prev_id, monitor) = {
            let mut st = self.state.lock().await;
            st.generation = st.generation.wrapping_add(1);
            let prev = st.active.clone();
            let prev_id = st.active_id.clone();
            if prev.is_some() {
                // Keep the provider registered across the stop await so a
                // cancelled shutdown/standby call can still retry release.
                st.recovery_required = Some(format!("正在停止语音输入 `{prev_id}`"));
            }
            (prev, prev_id, st.monitor_stop.take())
        };
        if let Some(stop) = monitor {
            let _ = stop.send(true);
        }
        if let Some(input) = prev {
            match input.stop().await {
                Err(err) => {
                    let message = format!("input `{}`: {err}", input.descriptor().id);
                    errors.push(message.clone());
                    let mut st = self.state.lock().await;
                    st.active = Some(input);
                    st.active_id = prev_id;
                    st.recovery_required = Some(message);
                }
                Ok(()) => {
                    let mut st = self.state.lock().await;
                    st.active = None;
                    st.active_id.clear();
                    st.detail.clear();
                    st.recovery_required = None;
                }
            }
        } else {
            let mut st = self.state.lock().await;
            st.active_id.clear();
            st.detail.clear();
            st.recovery_required = None;
        }
        if errors.is_empty() {
            Ok(())
        } else {
            bail!("释放语音输入资源失败: {}", errors.join("; "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct StubOutput(PcmStreamManager);

    #[async_trait]
    impl AudioOutput for StubOutput {
        fn capabilities(&self) -> Vec<OutputCapability> {
            Vec::new()
        }
        fn pcm_streams(&self) -> &PcmStreamManager {
            &self.0
        }
        async fn stop_all(&self, _dialog_id: Option<&str>, _mode: InterruptMode) -> Result<()> {
            Ok(())
        }
    }

    struct StubMedia;

    #[async_trait]
    impl MediaControl for StubMedia {
        async fn play(&self) -> Result<()> {
            Ok(())
        }
        async fn pause(&self) -> Result<()> {
            Ok(())
        }
        async fn playback_status(&self) -> Result<PlaybackStatus> {
            Ok(PlaybackStatus::Idle)
        }
    }

    struct MockInput {
        desc: InputProviderDesc,
        fail_start: AtomicBool,
        fail_stop: AtomicBool,
        block_start: AtomicBool,
        start_entered: tokio::sync::Notify,
        start_release: tokio::sync::Notify,
        block_stop: AtomicBool,
        stop_entered: tokio::sync::Notify,
        stop_release: tokio::sync::Notify,
        unhealthy: AtomicBool,
        running: AtomicBool,
        starts: AtomicUsize,
        stops: AtomicUsize,
    }

    impl MockInput {
        fn new(id: &str, fail_start: bool) -> Arc<Self> {
            Self::with_kind(id, InputKind::Transcript, fail_start)
        }

        fn new_stream(id: &str, fail_start: bool) -> Arc<Self> {
            Self::with_kind(id, InputKind::AudioStream, fail_start)
        }

        fn with_kind(id: &str, kind: InputKind, fail_start: bool) -> Arc<Self> {
            Arc::new(Self {
                desc: InputProviderDesc {
                    id: id.to_string(),
                    kind,
                },
                fail_start: AtomicBool::new(fail_start),
                fail_stop: AtomicBool::new(false),
                block_start: AtomicBool::new(false),
                start_entered: tokio::sync::Notify::new(),
                start_release: tokio::sync::Notify::new(),
                block_stop: AtomicBool::new(false),
                stop_entered: tokio::sync::Notify::new(),
                stop_release: tokio::sync::Notify::new(),
                unhealthy: AtomicBool::new(false),
                running: AtomicBool::new(false),
                starts: AtomicUsize::new(0),
                stops: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl VoiceInput for MockInput {
        fn descriptor(&self) -> InputProviderDesc {
            self.desc.clone()
        }
        async fn start(&self, _sink: InputSink, _params: serde_json::Value) -> Result<String> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            if self.block_start.load(Ordering::SeqCst) {
                self.start_entered.notify_one();
                self.start_release.notified().await;
            }
            if self.fail_start.load(Ordering::SeqCst) {
                bail!("mock start failed");
            }
            self.running.store(true, Ordering::SeqCst);
            Ok(format!("started {}", self.desc.id))
        }
        async fn stop(&self) -> Result<()> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            if self.block_stop.load(Ordering::SeqCst) {
                self.stop_entered.notify_one();
                self.stop_release.notified().await;
            }
            if self.fail_stop.load(Ordering::SeqCst) {
                bail!("mock stop failed");
            }
            self.running.store(false, Ordering::SeqCst);
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            if self.unhealthy.load(Ordering::SeqCst) {
                bail!("mock unhealthy");
            }
            Ok(())
        }
        fn active_uplink_stream(&self) -> Option<(u32, bool)> {
            if self.desc.kind == InputKind::AudioStream && self.running.load(Ordering::SeqCst) {
                let echo_ref = self.desc.id.contains("aec");
                Some((if echo_ref { 2001 } else { 1001 }, echo_ref))
            } else {
                None
            }
        }
    }

    struct MockPlatform {
        inputs: Vec<Arc<MockInput>>,
        auto: Vec<&'static str>,
        fallbacks: Vec<(&'static str, Vec<&'static str>)>,
        output: Arc<StubOutput>,
        media: Arc<StubMedia>,
    }

    #[async_trait]
    impl SpeakerPlatform for MockPlatform {
        fn vendor(&self) -> &'static str {
            "mock"
        }
        async fn device_info(&self, _id_override: Option<&str>) -> DeviceInfo {
            unreachable!()
        }
        fn voice_inputs(&self) -> Vec<Arc<dyn VoiceInput>> {
            self.inputs
                .iter()
                .map(|input| input.clone() as Arc<dyn VoiceInput>)
                .collect()
        }
        fn default_input_id(&self) -> &'static str {
            self.auto.first().copied().unwrap_or("")
        }
        fn auto_input_ids(&self) -> Vec<&'static str> {
            self.auto.clone()
        }
        fn fallback_input_ids(&self, provider_id: &str) -> Vec<&'static str> {
            self.fallbacks
                .iter()
                .find(|(id, _)| *id == provider_id)
                .map(|(_, ids)| ids.clone())
                .unwrap_or_default()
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
        ) -> Result<(PathBuf, PathBuf)> {
            bail!("unsupported")
        }
    }

    #[tokio::test]
    async fn auto_switches_to_fallback_when_primary_fails() {
        let hook = MockInput::new("hook", true);
        let log = MockInput::new("log", false);
        let platform = Arc::new(MockPlatform {
            inputs: vec![hook.clone(), log.clone()],
            auto: vec!["hook", "log"],
            fallbacks: vec![("hook", vec!["log"]), ("log", vec![])],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        let mut events = event_tx.subscribe();
        let router = InputRouter::new(
            platform,
            InputSink {
                event_tx,
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        );
        let (active, detail) = router.switch_mode(VoiceInputMode::Local).await.unwrap();
        assert_eq!(active, "log");
        assert!(detail.contains("fallback from `hook`"));
        assert_eq!(hook.starts.load(Ordering::SeqCst), 1);
        assert_eq!(log.starts.load(Ordering::SeqCst), 1);
        match events.recv().await.unwrap() {
            AgentMessage::InputModeStatus { mode, detail } => {
                assert_eq!(mode, VoiceInputMode::Local);
                assert!(detail.contains("fallback"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn unhealthy_primary_falls_back_and_stops_old_provider() {
        let hook = MockInput::new("hook", false);
        let log = MockInput::new("log", false);
        let platform = Arc::new(MockPlatform {
            inputs: vec![hook.clone(), log.clone()],
            auto: vec!["hook", "log"],
            fallbacks: vec![("hook", vec!["log"]), ("log", vec![])],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        let router = InputRouter::new(
            platform,
            InputSink {
                event_tx,
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        );
        assert_eq!(
            router.switch_mode(VoiceInputMode::Local).await.unwrap().0,
            "hook"
        );
        let generation = router.state.lock().await.generation;
        let (active, detail) = router
            .fallback_from_unhealthy(generation, "hook", "crashed".into())
            .await
            .unwrap();
        assert_eq!(active, "log");
        assert!(detail.contains("crashed"));
        assert!(hook.stops.load(Ordering::SeqCst) >= 1);
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn audio_capture_reuses_active_stream_and_blocks_mode_switch() {
        let pcm = MockInput::new_stream("pcm_uplink", false);
        let platform = Arc::new(MockPlatform {
            inputs: vec![pcm.clone()],
            auto: vec!["pcm_uplink"],
            fallbacks: vec![],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        let router = InputRouter::new(
            platform,
            InputSink {
                event_tx,
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        );
        assert_eq!(
            router
                .switch_mode(VoiceInputMode::AudioStream)
                .await
                .unwrap()
                .0,
            "pcm_uplink"
        );
        router
            .start_audio_capture("session-1", Some(xa_agent_protocol::AudioDuplex::Half))
            .await
            .unwrap();
        // Reusing the active stream must not start the provider a second time.
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 1);
        let err = router
            .switch_mode(VoiceInputMode::Local)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("audio session"));
        router.stop_audio_capture(Some("session-1")).await.unwrap();
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 0);
        router.stop_audio_capture(None).await.unwrap();
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn dedicated_audio_capture_is_stopped_by_session() {
        let pcm = MockInput::new_stream("pcm_uplink", false);
        let platform = Arc::new(MockPlatform {
            inputs: vec![pcm.clone()],
            auto: vec!["pcm_uplink"],
            fallbacks: vec![],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        let router = InputRouter::new(
            platform,
            InputSink {
                event_tx,
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        );
        router
            .start_audio_capture("session-2", Some(xa_agent_protocol::AudioDuplex::Half))
            .await
            .unwrap();
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 1);
        let err = router
            .switch_mode(VoiceInputMode::AudioStream)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("audio session"));
        router.stop_audio_capture(Some("session-2")).await.unwrap();
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 1);
        router.stop_audio_capture(Some("session-2")).await.unwrap();
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_capture_stop_keeps_lease_and_returns_error() {
        let pcm = MockInput::new_stream("pcm_uplink", false);
        let platform = Arc::new(MockPlatform {
            inputs: vec![pcm.clone()],
            auto: vec!["pcm_uplink"],
            fallbacks: vec![],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        let router = InputRouter::new(
            platform,
            InputSink {
                event_tx,
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        );
        router
            .start_audio_capture("session-fail", Some(xa_agent_protocol::AudioDuplex::Half))
            .await
            .unwrap();
        pcm.fail_stop.store(true, Ordering::SeqCst);

        let err = router
            .stop_audio_capture(Some("session-fail"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("mock stop failed"));
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 1);
        // The failed stop must not drop the lease: mode switches stay blocked
        // and a later retry can still release the same provider.
        let mode_err = router
            .switch_mode(VoiceInputMode::Local)
            .await
            .unwrap_err();
        assert!(mode_err.to_string().contains("audio session"));

        pcm.fail_stop.store(false, Ordering::SeqCst);
        router
            .stop_audio_capture(Some("session-fail"))
            .await
            .unwrap();
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 2);
        router.stop_audio_capture(Some("session-fail")).await.unwrap();
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 2);
    }
    #[tokio::test]
    async fn failed_capture_start_rollback_failure_keeps_recovery_lease() {
        let pcm = MockInput::new_stream("pcm_uplink", true);
        pcm.fail_stop.store(true, Ordering::SeqCst);
        let platform = Arc::new(MockPlatform {
            inputs: vec![pcm.clone()],
            auto: vec!["pcm_uplink"],
            fallbacks: vec![],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        let router = InputRouter::new(
            platform,
            InputSink {
                event_tx,
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        );
        let err = router
            .start_audio_capture("session-rollback", Some(xa_agent_protocol::AudioDuplex::Half))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("回滚失败"), "{err}");
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 1);
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 1);
        // The residual hardware lease blocks mode switches and cannot be
        // forgotten by a no-op stop.
        assert!(router
            .switch_mode(VoiceInputMode::Local)
            .await
            .unwrap_err()
            .to_string()
            .contains("audio session"));
        pcm.fail_stop.store(false, Ordering::SeqCst);
        router.stop_audio_capture(None).await.unwrap();
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 2);
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_retains_failed_capture_and_reports_error() {
        let pcm = MockInput::new_stream("pcm_uplink", false);
        let platform = Arc::new(MockPlatform {
            inputs: vec![pcm.clone()],
            auto: vec!["pcm_uplink"],
            fallbacks: vec![],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        let router = InputRouter::new(
            platform,
            InputSink {
                event_tx,
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        );
        router
            .start_audio_capture("session-shutdown", Some(xa_agent_protocol::AudioDuplex::Half))
            .await
            .unwrap();
        pcm.fail_stop.store(true, Ordering::SeqCst);
        let err = router.shutdown().await.unwrap_err();
        assert!(err.to_string().contains("mock stop failed"), "{err}");
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 1);
        // Retry can still release the retained lease.
        pcm.fail_stop.store(false, Ordering::SeqCst);
        router.stop_audio_capture(None).await.unwrap();
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 2);
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn same_session_duplex_change_is_rejected() {
        let pcm = MockInput::new_stream("pcm_uplink", false);
        let platform = Arc::new(MockPlatform {
            inputs: vec![pcm.clone()],
            auto: vec!["pcm_uplink"],
            fallbacks: vec![],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        let router = InputRouter::new(
            platform,
            InputSink {
                event_tx,
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        );
        router
            .start_audio_capture("session-duplex", Some(xa_agent_protocol::AudioDuplex::Half))
            .await
            .unwrap();
        let err = router
            .start_audio_capture("session-duplex", Some(xa_agent_protocol::AudioDuplex::Full))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("不能切换"), "{err}");
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 1);
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_capture_start_is_released_by_shutdown() {
        let pcm = MockInput::new_stream("pcm_uplink", false);
        pcm.block_start.store(true, Ordering::SeqCst);
        let platform = Arc::new(MockPlatform {
            inputs: vec![pcm.clone()],
            auto: vec!["pcm_uplink"],
            fallbacks: vec![],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        let router = InputRouter::new(
            platform,
            InputSink {
                event_tx,
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        );
        let entered = pcm.start_entered.notified();
        tokio::pin!(entered);
        let start_router = router.clone();
        let task = tokio::spawn(async move {
            start_router
                .start_audio_capture("session-cancel", Some(xa_agent_protocol::AudioDuplex::Half))
                .await
        });
        tokio::time::timeout(Duration::from_secs(1), entered)
            .await
            .unwrap();
        // Simulate disconnect aborting the command worker while start is awaiting.
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        router.shutdown().await.unwrap();
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 1);
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 1);
        // The lease was released; a fresh start can proceed.
        pcm.block_start.store(false, Ordering::SeqCst);
        router
            .start_audio_capture("session-retry", Some(xa_agent_protocol::AudioDuplex::Half))
            .await
            .unwrap();
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 2);
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn normal_provider_rollback_failure_is_not_reused_as_capture() {
        let hook = MockInput::new("hook", true);
        hook.fail_stop.store(true, Ordering::SeqCst);
        let log = MockInput::new("log", false);
        let platform = Arc::new(MockPlatform {
            inputs: vec![hook.clone(), log.clone()],
            auto: vec!["hook", "log"],
            fallbacks: vec![],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        let router = InputRouter::new(
            platform,
            InputSink {
                event_tx,
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        );
        let err = router.switch_mode(VoiceInputMode::Local).await.unwrap_err();
        assert!(err.to_string().contains("failed to roll back"), "{err}");
        let err = router
            .start_audio_capture("session-recover", Some(xa_agent_protocol::AudioDuplex::Half))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("尚未恢复"), "{err}");
        // Retrying shutdown releases the failed provider and restores normal use.
        hook.fail_stop.store(false, Ordering::SeqCst);
        router.shutdown().await.unwrap();
        assert_eq!(hook.stops.load(Ordering::SeqCst), 2);
        hook.fail_start.store(false, Ordering::SeqCst);
        assert_eq!(
            router.switch_mode(VoiceInputMode::Local).await.unwrap().0,
            "hook"
        );
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_provider_switch_keeps_provider_owned_for_shutdown() {
        let hook = MockInput::new("hook", false);
        let log = MockInput::new("log", false);
        let platform = Arc::new(MockPlatform {
            inputs: vec![hook.clone(), log.clone()],
            auto: vec!["hook", "log"],
            fallbacks: vec![],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        let router = InputRouter::new(
            platform,
            InputSink {
                event_tx,
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        );
        assert_eq!(
            router.switch_mode(VoiceInputMode::Local).await.unwrap().0,
            "hook"
        );
        hook.block_stop.store(true, Ordering::SeqCst);
        let entered = hook.stop_entered.notified();
        tokio::pin!(entered);
        let switch_router = router.clone();
        let task = tokio::spawn(async move { switch_router.switch_mode(VoiceInputMode::Local).await });
        tokio::time::timeout(Duration::from_secs(1), entered)
            .await
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        // Ownership of the previous provider must survive cancellation and
        // keep realtime capture blocked until a confirmed release.
        let err = router
            .start_audio_capture("session-after-cancel", Some(xa_agent_protocol::AudioDuplex::Half))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("尚未恢复"), "{err}");
        hook.block_stop.store(false, Ordering::SeqCst);
        router.shutdown().await.unwrap();
        assert!(hook.stops.load(Ordering::SeqCst) >= 2);
        assert_eq!(
            router.switch_mode(VoiceInputMode::Local).await.unwrap().0,
            "hook"
        );
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn standby_serializes_with_activate_and_blocks_on_failed_cleanup() {
        use crate::transport::StandbyController;
        let hook = MockInput::new("hook", false);
        let platform = Arc::new(MockPlatform {
            inputs: vec![hook.clone()],
            auto: vec!["hook"],
            fallbacks: vec![],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        let router = InputRouter::new(
            platform.clone(),
            InputSink {
                event_tx: event_tx.clone(),
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        );
        let standby = StandbyController::new(
            platform.clone(),
            router,
            event_tx,
            Duration::from_millis(50),
        );
        standby.activate().await.unwrap();
        assert_eq!(hook.starts.load(Ordering::SeqCst), 1);

        // Hold hardware cleanup; Activate must wait instead of racing.
        hook.block_stop.store(true, Ordering::SeqCst);
        let entered = hook.stop_entered.notified();
        tokio::pin!(entered);
        let stdby_task = standby.clone();
        let enter_task =
            tokio::spawn(async move { stdby_task.enter_standby("test").await });
        tokio::time::timeout(Duration::from_secs(1), entered)
            .await
            .unwrap();
        let activate_standby = standby.clone();
        let mut activate_task = tokio::spawn(async move { activate_standby.activate().await });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut activate_task)
                .await
                .is_err(),
            "activate must wait for standby hardware cleanup"
        );
        assert_eq!(
            hook.starts.load(Ordering::SeqCst),
            1,
            "activate must not restart input while old provider cleanup is in flight"
        );
        hook.block_stop.store(false, Ordering::SeqCst);
        hook.stop_release.notify_one();
        enter_task.await.unwrap().unwrap();
        activate_task.await.unwrap().unwrap();
        assert_eq!(hook.starts.load(Ordering::SeqCst), 2);

        // Failed cleanup retains recovery state and blocks activation until a
        // later standby succeeds.
        hook.fail_stop.store(true, Ordering::SeqCst);
        let err = standby.enter_standby("test-fail").await.unwrap_err();
        assert!(err.to_string().contains("mock stop failed"), "{err}");
        let err = standby.activate().await.unwrap_err();
        assert!(err.to_string().contains("尚未恢复"), "{err}");
        hook.fail_stop.store(false, Ordering::SeqCst);
        standby.enter_standby("test-retry").await.unwrap();
        standby.activate().await.unwrap();
        standby.enter_standby("test-done").await.unwrap();
    }

    struct DualStreamMockPlatform {
        inputs: Vec<Arc<MockInput>>,
        output: Arc<StubOutput>,
        media: Arc<StubMedia>,
    }

    #[async_trait]
    impl SpeakerPlatform for DualStreamMockPlatform {
        fn vendor(&self) -> &'static str {
            "mock"
        }
        async fn device_info(&self, _id_override: Option<&str>) -> DeviceInfo {
            unreachable!()
        }
        fn voice_inputs(&self) -> Vec<Arc<dyn VoiceInput>> {
            self.inputs
                .iter()
                .map(|input| input.clone() as Arc<dyn VoiceInput>)
                .collect()
        }
        fn default_input_id(&self) -> &'static str {
            "pcm_uplink"
        }
        fn continuous_audio_input_ids(&self) -> Vec<&'static str> {
            vec!["pcm_uplink"]
        }
        fn audio_capture_ids(&self, duplex: xa_agent_protocol::AudioDuplex) -> Vec<&'static str> {
            match duplex {
                xa_agent_protocol::AudioDuplex::Full => vec!["aec_uplink"],
                xa_agent_protocol::AudioDuplex::Half => vec!["pcm_uplink"],
            }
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
        ) -> Result<(PathBuf, PathBuf)> {
            bail!("unsupported")
        }
    }

    fn make_dual_stream_router(
        pcm: Arc<MockInput>,
        aec: Arc<MockInput>,
    ) -> InputRouter {
        let platform = Arc::new(DualStreamMockPlatform {
            inputs: vec![pcm, aec],
            output: Arc::new(StubOutput(PcmStreamManager::new(None))),
            media: Arc::new(StubMedia),
        });
        let (event_tx, _) = broadcast::channel(16);
        let (audio_uplink_tx, _) = broadcast::channel(4);
        InputRouter::new(
            platform,
            InputSink {
                event_tx,
                audio_uplink_tx,
                dedup: SharedDialogDedup::new(),
            },
        )
    }

    #[tokio::test]
    async fn dedicated_full_duplex_suspends_and_resumes_active_pcm_stream() {
        let pcm = MockInput::new_stream("pcm_uplink", false);
        let aec = MockInput::new_stream("aec_uplink", false);
        let router = make_dual_stream_router(pcm.clone(), aec.clone());

        assert_eq!(
            router.switch_mode(VoiceInputMode::AudioStream).await.unwrap().0,
            "pcm_uplink"
        );
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 1);
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 0);

        // Starting full-duplex capture must suspend pcm_uplink first so only one
        // AudioStream runs at a time.
        router
            .start_audio_capture("s1", Some(xa_agent_protocol::AudioDuplex::Full))
            .await
            .unwrap();
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 1);
        assert_eq!(aec.starts.load(Ordering::SeqCst), 1);
        assert!(router.state.lock().await.active.is_none());

        // Stopping full-duplex capture stops aec_uplink and resumes pcm_uplink.
        router.stop_audio_capture(Some("s1")).await.unwrap();
        assert_eq!(aec.stops.load(Ordering::SeqCst), 1);
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 2);
        assert_eq!(router.state.lock().await.active_id, "pcm_uplink");

        router.shutdown().await.unwrap();
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn failed_dedicated_capture_resumes_suspended_pcm_stream() {
        let pcm = MockInput::new_stream("pcm_uplink", false);
        let aec = MockInput::new_stream("aec_uplink", true);
        let router = make_dual_stream_router(pcm.clone(), aec.clone());

        router.switch_mode(VoiceInputMode::AudioStream).await.unwrap();
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 1);

        let err = router
            .start_audio_capture("s2", Some(xa_agent_protocol::AudioDuplex::Full))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("aec_uplink"), "{err}");
        assert_eq!(aec.starts.load(Ordering::SeqCst), 1);
        assert_eq!(aec.stops.load(Ordering::SeqCst), 1);
        // pcm_uplink must be automatically resumed so half-duplex fallback reuses it.
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 2);
        assert_eq!(router.state.lock().await.active_id, "pcm_uplink");

        router
            .start_audio_capture("s2", Some(xa_agent_protocol::AudioDuplex::Half))
            .await
            .unwrap();
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 2);
        router.stop_audio_capture(Some("s2")).await.unwrap();
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 1);
        router.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_does_not_resume_suspended_pcm_stream() {
        let pcm = MockInput::new_stream("pcm_uplink", false);
        let aec = MockInput::new_stream("aec_uplink", false);
        let router = make_dual_stream_router(pcm.clone(), aec.clone());

        router.switch_mode(VoiceInputMode::AudioStream).await.unwrap();
        router
            .start_audio_capture("s3", Some(xa_agent_protocol::AudioDuplex::Full))
            .await
            .unwrap();
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 1);
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 1);

        router.shutdown().await.unwrap();
        assert_eq!(aec.stops.load(Ordering::SeqCst), 1);
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 1);
        assert_eq!(pcm.stops.load(Ordering::SeqCst), 1);
        assert!(router.state.lock().await.active.is_none());
    }

    #[tokio::test]
    async fn recovery_retry_after_failed_dedicated_stop_resumes_suspended_stream() {
        let pcm = MockInput::new_stream("pcm_uplink", false);
        let aec = MockInput::new_stream("aec_uplink", false);
        let router = make_dual_stream_router(pcm.clone(), aec.clone());

        router.switch_mode(VoiceInputMode::AudioStream).await.unwrap();
        router
            .start_audio_capture("s4", Some(xa_agent_protocol::AudioDuplex::Full))
            .await
            .unwrap();
        aec.fail_stop.store(true, Ordering::SeqCst);

        let err = router.stop_audio_capture(Some("s4")).await.unwrap_err();
        assert!(err.to_string().contains("mock stop failed"), "{err}");
        // Must not resume pcm_uplink while aec_uplink still holds the mic.
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 1);

        aec.fail_stop.store(false, Ordering::SeqCst);
        router.stop_audio_capture(Some("s4")).await.unwrap();
        assert_eq!(aec.stops.load(Ordering::SeqCst), 2);
        assert_eq!(pcm.starts.load(Ordering::SeqCst), 2);
        assert_eq!(router.state.lock().await.active_id, "pcm_uplink");
        router.shutdown().await.unwrap();
    }
}
