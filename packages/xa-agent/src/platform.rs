use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use async_trait::async_trait;
use tokio::sync::{broadcast, watch, Mutex};
use tracing::{info, warn};
use xa_agent_protocol::{
    AgentMessage, DeviceInfo, InterruptMode, OutputCapability, PlaybackStatus, VoiceInputMode,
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
    async fn device_info(&self, id_override: Option<&str>) -> DeviceInfo;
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
    cached_keywords: Vec<String>,
    cached_regex: Vec<String>,
    generation: u64,
    monitor_stop: Option<watch::Sender<bool>>,
}

/// Lightweight hot-switch router managing the currently active `VoiceInput`
/// selected from `SpeakerPlatform::voice_inputs()`.
#[derive(Clone)]
pub struct InputRouter {
    platform: Arc<dyn SpeakerPlatform>,
    sink: InputSink,
    state: Arc<Mutex<RouterState>>,
    switch_lock: Arc<Mutex<()>>,
}

impl InputRouter {
    pub fn new(platform: Arc<dyn SpeakerPlatform>, sink: InputSink) -> Self {
        Self {
            platform,
            sink,
            state: Arc::new(Mutex::new(RouterState::default())),
            switch_lock: Arc::new(Mutex::new(())),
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

    async fn activate_candidates(
        &self,
        requested_id: String,
        candidates: Vec<String>,
        params: serde_json::Value,
        previous_error: Option<String>,
    ) -> Result<(String, String)> {
        let (prev, cached_kw, cached_re, old_monitor, generation) = {
            let mut st = self.state.lock().await;
            st.requested_id = requested_id.clone();
            st.generation = st.generation.wrapping_add(1);
            (
                st.active.take(),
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
            if let Err(err) = old.stop().await {
                warn!(
                    prev = %old.descriptor().id,
                    error = %err,
                    "error stopping previous voice input provider"
                );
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
                    errors.push(format!("`{id}`: {err}"));
                }
            }
        }

        let Some((active_input, active_id, detail)) = chosen else {
            {
                let mut st = self.state.lock().await;
                st.active = None;
                st.active_id.clear();
                st.detail.clear();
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

    pub async fn current_status(&self) -> (String, String, String) {
        let st = self.state.lock().await;
        (
            st.requested_id.clone(),
            st.active_id.clone(),
            st.detail.clone(),
        )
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

    /// Whether the currently active voice input is already an audio-stream provider.
    pub async fn active_is_audio_stream(&self) -> bool {
        let active_id = {
            let st = self.state.lock().await;
            st.active_id.clone()
        };
        if active_id.is_empty() {
            return false;
        }
        self.platform.voice_inputs().iter().any(|input| {
            let desc = input.descriptor();
            desc.id == active_id && desc.kind == InputKind::AudioStream
        })
    }

    pub async fn shutdown(&self) {
        let _guard = self.switch_lock.lock().await;
        let (prev, monitor) = {
            let mut st = self.state.lock().await;
            st.generation = st.generation.wrapping_add(1);
            (st.active.take(), st.monitor_stop.take())
        };
        if let Some(stop) = monitor {
            let _ = stop.send(true);
        }
        if let Some(input) = prev {
            let _ = input.stop().await;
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
        unhealthy: AtomicBool,
        starts: AtomicUsize,
        stops: AtomicUsize,
    }

    impl MockInput {
        fn new(id: &str, fail_start: bool) -> Arc<Self> {
            Arc::new(Self {
                desc: InputProviderDesc {
                    id: id.to_string(),
                    kind: InputKind::Transcript,
                },
                fail_start: AtomicBool::new(fail_start),
                unhealthy: AtomicBool::new(false),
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
            if self.fail_start.load(Ordering::SeqCst) {
                bail!("mock start failed");
            }
            Ok(format!("started {}", self.desc.id))
        }
        async fn stop(&self) -> Result<()> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            if self.unhealthy.load(Ordering::SeqCst) {
                bail!("mock unhealthy");
            }
            Ok(())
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
        router.shutdown().await;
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
        router.shutdown().await;
    }
}
