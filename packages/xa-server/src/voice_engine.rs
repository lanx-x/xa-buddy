//! Wyoming-based voice service orchestrator for `xa-server`.
//!
//! Responsibilities:
//! - Manages global v2 `VoiceEngineSettings` (KWS / VAD / ASR / TTS / optional `xa-voice` admin)
//! - Consumes canonical 16kHz mono S16_LE frames from `AudioBus` with strict per-device isolation
//! - Runs per-device KWS Wyoming streaming with rate-limited reconnect and a 2000ms circular
//!   `PcmPreBuffer` (zero-overlap / zero-gap cutover on wake hit)
//! - Coordinates `xa-voice` Wyoming VAD (10700) + Wyoming/OpenAI ASR (or self-endpointing Wyoming ASR)
//! - Resolves wake-word -> skill routing (skill-specific precedence + conflict detection)
//! - Supports timed Wake-Word Test sessions emitting `SseEvent::WakeTestHit` without skill dispatch

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{bail, ensure, Result};
use reqwest::Client;
use serde::Serialize;
use serde_json::json;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::Instant;
use tracing::{debug, info, warn};
use uuid::Uuid;
use xa_backend::{BackendEvent, PcmStreamParams, SpeakCmd};

use crate::audio_bus::AudioStreamKey;
use crate::audio_proxy::AudioProxy;
use crate::devices::SpeakerRegistry;
use crate::events::SseEvent;
use crate::store::{
    AsrProviderConfig, PersistentStore, VadProviderConfig, VoiceEngineSettings,
};
use crate::tts;
use crate::wyoming::{self, WyomingConn, WyomingEvent};

const BYTES_PER_MS_16K_MONO: usize = 32; // 16000 Hz * 2 bytes / 1000 ms
const PREBUFFER_CAPACITY_MS: usize = 2000;
const PREBUFFER_PREROLL_MS: usize = 300;
const PREBUFFER_FALLBACK_MS: usize = 800;
const DEVICE_FRAME_QUEUE_CAP: usize = 64;

#[derive(Debug, Clone, Serialize)]
pub struct UplinkStreamInfo {
    pub device_id: String,
    pub connection_generation: u64,
    pub stream_generation: u64,
    pub stream_id: u32,
    pub sample_rate: u32,
    pub channels: u8,
    pub format: String,
    pub s32_shift: u8,
    pub frames_forwarded: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct WakeConflict {
    pub wake_word: String,
    pub skills: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveWakeTestSnapshot {
    pub device_id: String,
    pub wake_words: Vec<String>,
    pub remaining_sec: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceEngineSnapshot {
    pub settings: VoiceEngineSettings,
    pub connected: bool,
    pub last_error: Option<String>,
    pub legacy_config_reset: bool,
    pub active_uplinks: Vec<UplinkStreamInfo>,
    pub wake_conflicts: Vec<WakeConflict>,
    pub wake_test: Option<ActiveWakeTestSnapshot>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillWakeWords {
    pub skill_id: String,
    pub wake_words: Vec<String>,
}

/// Exact P0 2000ms circular PCM pre-buffer (16kHz mono S16_LE = 32 bytes/ms)
/// guaranteeing zero-overlap and zero-gap cutover from replayed ring bytes to live audio.
#[derive(Debug, Clone)]
pub struct PcmPreBuffer {
    capacity_bytes: usize,
    buf: VecDeque<u8>,
    end_ms: i64,
}

impl PcmPreBuffer {
    pub fn new(capacity_ms: usize, origin_ms: i64) -> Self {
        Self {
            capacity_bytes: capacity_ms * BYTES_PER_MS_16K_MONO,
            buf: VecDeque::with_capacity(capacity_ms * BYTES_PER_MS_16K_MONO),
            end_ms: origin_ms,
        }
    }

    pub fn reset(&mut self, origin_ms: i64) {
        self.buf.clear();
        self.end_ms = origin_ms;
    }

    pub fn buf_end_ms(&self) -> i64 {
        self.end_ms
    }

    pub fn buf_start_ms(&self) -> i64 {
        self.end_ms - ((self.buf.len() / BYTES_PER_MS_16K_MONO) as i64)
    }

    pub fn push(&mut self, pcm: &[u8]) {
        if pcm.is_empty() {
            return;
        }
        let usable = pcm.len() - (pcm.len() % BYTES_PER_MS_16K_MONO);
        if usable == 0 {
            return;
        }
        self.buf.extend(&pcm[..usable]);
        self.end_ms += (usable / BYTES_PER_MS_16K_MONO) as i64;
        if self.buf.len() > self.capacity_bytes {
            let overflow = self.buf.len() - self.capacity_bytes;
            self.buf.drain(..overflow);
        }
    }

    /// Returns `(replay_pcm, replay_start_ms, cutover_end_ms)`.
    /// Live audio resumes strictly at `cutover_end_ms == buf_end_ms()`.
    pub fn slice_for_replay(&self, detection_timestamp_ms: Option<i64>) -> (Vec<u8>, i64, i64) {
        if self.buf.is_empty() {
            return (Vec::new(), self.end_ms, self.end_ms);
        }
        let b_start = self.buf_start_ms();
        let b_end = self.buf_end_ms();
        let replay_start_ms = match detection_timestamp_ms {
            Some(hit) if hit >= b_start && hit <= b_end => {
                (hit - PREBUFFER_PREROLL_MS as i64).max(b_start)
            }
            _ => (b_end - PREBUFFER_FALLBACK_MS as i64).max(b_start),
        };
        let byte_offset = ((replay_start_ms - b_start) as usize) * BYTES_PER_MS_16K_MONO;
        let slice: Vec<u8> = self.buf.iter().skip(byte_offset).copied().collect();
        (slice, replay_start_ms, b_end)
    }
}

/// Resolves `Detection.name` against requested wake word IDs per P0 frozen contract:
/// - Present & in requested (or requested empty) -> accept
/// - Present & NOT in requested -> reject (`unknown_wake_name`)
/// - Missing (`None`) -> infer ONLY when `requested.len() == 1`; reject in multi-word mode.
pub fn resolve_wake_detection_name<'a>(
    requested_names: &'a [String],
    detected_name: Option<&'a str>,
) -> std::result::Result<String, &'static str> {
    if let Some(name) = detected_name.map(str::trim).filter(|s| !s.is_empty()) {
        if !requested_names.is_empty() && !requested_names.iter().any(|r| r == name) {
            return Err("unknown_wake_name");
        }
        return Ok(name.to_string());
    }
    if requested_names.len() == 1 {
        return Ok(requested_names[0].clone());
    }
    Err("missing_name_in_multi_word_mode")
}

#[derive(Debug, Clone)]
struct ActiveWakeTest {
    device_id: String,
    wake_words: Vec<String>,
    deadline: Instant,
}

enum DeviceMsg {
    Pcm(Vec<u8>),
    Stop,
}

struct DeviceTaskEntry {
    stream: AudioStreamKey,
    tx: mpsc::Sender<DeviceMsg>,
}

/// Orchestrates Wyoming KWS / VAD / ASR and optional `xa-voice` admin syncing.
pub struct VoiceEngineBridge {
    store: PersistentStore,
    http: Client,
    settings: RwLock<VoiceEngineSettings>,
    legacy_config_reset: AtomicBool,
    skill_wake_words: RwLock<Vec<SkillWakeWords>>,
    skill_hotwords: RwLock<Vec<String>>,
    uplinks: RwLock<HashMap<String, UplinkStreamInfo>>,
    device_tasks: RwLock<HashMap<String, DeviceTaskEntry>>,
    device_states: RwLock<HashMap<String, xa_skill_protocol::VoiceInteractionState>>,
    wake_test: RwLock<Option<ActiveWakeTest>>,
    connected: AtomicBool,
    last_error: RwLock<Option<String>>,
    reload_tx: watch::Sender<u64>,
    devices: Arc<SpeakerRegistry>,
    audio_proxy: RwLock<Option<AudioProxy>>,
    backend_event_tx: broadcast::Sender<BackendEvent>,
    sse_tx: broadcast::Sender<SseEvent>,
}

impl VoiceEngineBridge {
    pub fn new(
        store: PersistentStore,
        devices: Arc<SpeakerRegistry>,
        backend_event_tx: broadcast::Sender<BackendEvent>,
        sse_tx: broadcast::Sender<SseEvent>,
    ) -> Result<Arc<Self>> {
        let (settings, legacy_reset) = store.load_voice_engine()?;
        let (reload_tx, _) = watch::channel(0u64);
        let http = Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .build()?;

        Ok(Arc::new(Self {
            store,
            http,
            settings: RwLock::new(settings),
            legacy_config_reset: AtomicBool::new(legacy_reset),
            skill_wake_words: RwLock::new(Vec::new()),
            skill_hotwords: RwLock::new(Vec::new()),
            uplinks: RwLock::new(HashMap::new()),
            device_tasks: RwLock::new(HashMap::new()),
            device_states: RwLock::new(HashMap::new()),
            wake_test: RwLock::new(None),
            connected: AtomicBool::new(false),
            last_error: RwLock::new(None),
            reload_tx,
            devices,
            audio_proxy: RwLock::new(None),
            backend_event_tx,
            sse_tx,
        }))
    }

    pub fn http_client(&self) -> &Client {
        &self.http
    }

    pub fn device_interaction_state(
        &self,
        device_id: &str,
    ) -> Option<xa_skill_protocol::VoiceInteractionState> {
        self.device_states
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .copied()
    }

    fn set_device_state(
        &self,
        device_id: &str,
        state: Option<xa_skill_protocol::VoiceInteractionState>,
    ) {
        let mut guard = self
            .device_states
            .write()
            .unwrap_or_else(|e| e.into_inner());
        match state {
            Some(s) => {
                guard.insert(device_id.to_string(), s);
            }
            None => {
                guard.remove(device_id);
            }
        }
    }

    fn send_wake_led(&self, device_id: &str, indicator: xa_agent_protocol::IndicatorState) {
        if indicator != xa_agent_protocol::IndicatorState::Idle
            && !self.raw_settings().interaction.wake_led
        {
            return;
        }
        let Some(backend) = self.devices.get_backend(device_id) else {
            return;
        };
        let dev_id = device_id.to_string();
        tokio::spawn(async move {
            if let Err(err) = backend.set_indicator(indicator).await {
                debug!(device_id = %dev_id, ?indicator, error = %err, "failed to update wake LED indicator");
            }
        });
    }

    fn clear_all_wake_leds(&self) {
        let device_ids: Vec<String> = self
            .device_states
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        for did in device_ids {
            self.send_wake_led(&did, xa_agent_protocol::IndicatorState::Idle);
        }
    }

    /// Returns unmasked internal settings (for backend TTS / admin proxy / orchestrator).
    pub fn raw_settings(&self) -> VoiceEngineSettings {
        self.settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn snapshot(&self) -> VoiceEngineSnapshot {
        let settings = self.raw_settings().masked();
        let last_error = self
            .last_error
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut active_uplinks: Vec<UplinkStreamInfo> = self
            .uplinks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        active_uplinks.sort_by(|a, b| a.device_id.cmp(&b.device_id));

        let wake_test = self
            .wake_test
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|wt| {
                let rem = wt.deadline.checked_duration_since(Instant::now())?;
                Some(ActiveWakeTestSnapshot {
                    device_id: wt.device_id.clone(),
                    wake_words: wt.wake_words.clone(),
                    remaining_sec: rem.as_secs(),
                })
            });

        VoiceEngineSnapshot {
            settings,
            connected: self.connected.load(Ordering::Relaxed),
            last_error,
            legacy_config_reset: self.legacy_config_reset.load(Ordering::Relaxed),
            active_uplinks,
            wake_conflicts: self.compute_wake_conflicts(),
            wake_test,
        }
    }

    pub fn compute_wake_conflicts(&self) -> Vec<WakeConflict> {
        let routes = self
            .skill_wake_words
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let mut by_word: HashMap<String, Vec<String>> = HashMap::new();
        for item in routes.iter() {
            for w in &item.wake_words {
                let key = w.trim().to_string();
                if !key.is_empty() {
                    let entry = by_word.entry(key).or_default();
                    if !entry.contains(&item.skill_id) {
                        entry.push(item.skill_id.clone());
                    }
                }
            }
        }
        let mut conflicts: Vec<WakeConflict> = by_word
            .into_iter()
            .filter(|(_, skills)| skills.len() > 1)
            .map(|(wake_word, mut skills)| {
                skills.sort();
                WakeConflict { wake_word, skills }
            })
            .collect();
        conflicts.sort_by(|a, b| a.wake_word.cmp(&b.wake_word));
        conflicts
    }

    /// Resolves target skill for a detected wake word (`wake_word_skills` explicit map >
    /// skill trigger wake words > global `None`).
    fn resolve_target_skill(&self, wake_word: &str) -> Option<String> {
        let settings = self.raw_settings();
        if let Some(sid) = settings.kws.wake_word_skills.get(wake_word) {
            let trimmed = sid.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        let routes = self
            .skill_wake_words
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let mut matched: Vec<&str> = Vec::new();
        for item in routes.iter() {
            if item.wake_words.iter().any(|w| w.trim() == wake_word) {
                matched.push(item.skill_id.as_str());
            }
        }
        if matched.len() == 1 {
            Some(matched[0].to_string())
        } else {
            if matched.len() > 1 {
                warn!(
                    wake_word,
                    skills = ?matched,
                    "multiple skills claim the same wake word; falling back to global skill dispatch"
                );
            }
            None
        }
    }

    /// Applies custom vs factory voice input mode to one online agent speaker.
    pub async fn apply_input_mode(
        &self,
        backend: &dyn xa_backend::SpeakerBackend,
        reset_when_disabled: bool,
    ) {
        if !backend.backend_capabilities().input_mode_control || !backend.is_online() {
            return;
        }
        let custom_on = self.raw_settings().custom_input_enabled()
            || self.is_wake_test_active_for(backend.device_id());
        if custom_on {
            let Some(info) = backend.device_info() else {
                return;
            };
            if info.speaker_caps.audio_session.is_none() {
                debug!("speaker does not advertise audio capture for custom voice input");
                return;
            }
            if let Err(err) = backend
                .set_input_mode(xa_agent_protocol::VoiceInputMode::AudioStream)
                .await
            {
                debug!(error = %err, "failed to switch speaker to audio-stream input");
            }
        } else if reset_when_disabled {
            if let Err(err) = backend
                .set_input_mode(xa_agent_protocol::VoiceInputMode::Local)
                .await
            {
                debug!(error = %err, "failed to reset speaker to local input mode");
            }
        }
    }

    pub async fn sync_input_modes(&self) {
        let device_ids: Vec<String> = self
            .devices
            .list_devices()
            .into_iter()
            .map(|device| device.device_id)
            .collect();
        for device_id in device_ids {
            let lock = self.devices.binding_lock(&device_id);
            let _guard = lock.lock().await;
            let Some(backend) = self.devices.get_backend(&device_id) else {
                continue;
            };
            if backend.is_online() {
                self.apply_input_mode(backend.as_ref(), true).await;
            }
        }
    }

    /// Validates and persists new v2 voice services settings, reloading active device sessions.
    pub fn update_settings(&self, mut next: VoiceEngineSettings) -> Result<VoiceEngineSnapshot> {
        let prev = self.raw_settings();
        next.merge_secrets_from(&prev);
        next.normalize_and_validate()?;
        self.store.save_voice_engine(&next)?;
        {
            let mut guard = self.settings.write().unwrap_or_else(|e| e.into_inner());
            *guard = next.clone();
        }
        self.legacy_config_reset.store(false, Ordering::Relaxed);
        if !next.custom_input_enabled() {
            self.connected.store(false, Ordering::Relaxed);
            *self.last_error.write().unwrap_or_else(|e| e.into_inner()) = None;
            self.stop_all_device_tasks();
        }
        let next_gen = *self.reload_tx.borrow() + 1;
        let _ = self.reload_tx.send(next_gen);
        Ok(self.snapshot())
    }

    pub fn update_skill_wake_words(&self, routes: Vec<SkillWakeWords>) {
        let mut guard = self
            .skill_wake_words
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = routes;
    }

    pub fn update_skill_hotwords(&self, hotwords: Vec<String>) {
        {
            let mut guard = self.skill_hotwords.write().unwrap_or_else(|e| e.into_inner());
            *guard = hotwords.clone();
        }
        // Best-effort async push to optional `xa-voice` HTTP admin API
        let admin = self.raw_settings().xa_voice_admin;
        if admin.url.starts_with("http://") || admin.url.starts_with("https://") {
            let client = self.http.clone();
            tokio::spawn(async move {
                let url = format!("{}/api/asr-hotwords", admin.url.trim_end_matches('/'));
                let mut req = client
                    .put(&url)
                    .timeout(Duration::from_secs(5))
                    .json(&json!({ "skill_hotwords": hotwords }));
                if let Some(tok) = admin.token.as_deref().filter(|s| !s.is_empty()) {
                    req = req.bearer_auth(tok);
                }
                if let Err(err) = req.send().await {
                    debug!(error = %err, "skipped syncing skill hotwords to xa-voice admin");
                }
            });
        }
    }

    pub fn start_wake_test(
        &self,
        device_id: String,
        wake_words: Vec<String>,
        duration_sec: u64,
    ) -> Result<ActiveWakeTestSnapshot> {
        ensure!(!device_id.trim().is_empty(), "请选择测试音箱");
        let words: Vec<String> = wake_words
            .into_iter()
            .map(|w| w.trim().to_string())
            .filter(|w| !w.is_empty())
            .collect();
        ensure!(!words.is_empty(), "请选择至少一个测试唤醒词");
        let dur = duration_sec.clamp(10, 120);
        let active = ActiveWakeTest {
            device_id: device_id.clone(),
            wake_words: words.clone(),
            deadline: Instant::now() + Duration::from_secs(dur),
        };
        *self.wake_test.write().unwrap_or_else(|e| e.into_inner()) = Some(active);
        let next_gen = *self.reload_tx.borrow() + 1;
        let _ = self.reload_tx.send(next_gen);
        Ok(ActiveWakeTestSnapshot {
            device_id,
            wake_words: words,
            remaining_sec: dur,
        })
    }

    pub fn stop_wake_test(&self) {
        *self.wake_test.write().unwrap_or_else(|e| e.into_inner()) = None;
        let next_gen = *self.reload_tx.borrow() + 1;
        let _ = self.reload_tx.send(next_gen);
    }

    fn is_wake_test_active_for(&self, device_id: &str) -> bool {
        let mut guard = self.wake_test.write().unwrap_or_else(|e| e.into_inner());
        if let Some(wt) = guard.as_ref() {
            if Instant::now() >= wt.deadline {
                *guard = None;
                return false;
            }
            return wt.device_id == device_id;
        }
        false
    }

    fn active_wake_test_for(&self, device_id: &str) -> Option<ActiveWakeTest> {
        let mut guard = self.wake_test.write().unwrap_or_else(|e| e.into_inner());
        if let Some(wt) = guard.as_ref() {
            if Instant::now() >= wt.deadline {
                *guard = None;
                return None;
            }
            if wt.device_id == device_id {
                return Some(wt.clone());
            }
        }
        None
    }

    pub fn spawn_worker(self: &Arc<Self>, mut shutdown_rx: watch::Receiver<bool>) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut reload_rx = this.reload_tx.subscribe();
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            this.stop_all_device_tasks();
                            break;
                        }
                    }
                    _ = reload_rx.changed() => {
                        // Restart per-device sessions cleanly when settings or wake-test change
                        this.restart_active_uplinks();
                    }
                }
            }
        });
    }

    fn stop_all_device_tasks(&self) {
        self.clear_all_wake_leds();
        self.device_states
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut tasks = self.device_tasks.write().unwrap_or_else(|e| e.into_inner());
        for (_, entry) in tasks.drain() {
            let _ = entry.tx.try_send(DeviceMsg::Stop);
        }
    }

    fn restart_active_uplinks(self: &Arc<Self>) {
        self.stop_all_device_tasks();
        let active: Vec<(String, AudioStreamKey)> = self
            .uplinks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(did, info)| {
                (
                    did.clone(),
                    AudioStreamKey {
                        connection_generation: xa_backend::ConnectionId(
                            info.connection_generation,
                        ),
                        stream_generation: info.stream_generation,
                        stream_id: info.stream_id,
                    },
                )
            })
            .collect();
        for (did, stream) in active {
            self.ensure_device_task(&did, stream);
        }
    }

    fn ensure_device_task(self: &Arc<Self>, device_id: &str, stream: AudioStreamKey) {
        let cfg = self.raw_settings();
        if !cfg.custom_input_enabled() && !self.is_wake_test_active_for(device_id) {
            return;
        }
        let mut tasks = self.device_tasks.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = tasks.get(device_id) {
            if existing.stream == stream {
                return;
            }
            let _ = existing.tx.try_send(DeviceMsg::Stop);
        }
        let (tx, rx) = mpsc::channel(DEVICE_FRAME_QUEUE_CAP);
        tasks.insert(device_id.to_string(), DeviceTaskEntry { stream, tx });
        let bridge = Arc::clone(self);
        let did = device_id.to_string();
        tokio::spawn(async move {
            Arc::clone(&bridge)
                .run_device_voice_loop(did.clone(), rx)
                .await;
            bridge.set_device_state(&did, None);
            bridge.send_wake_led(&did, xa_agent_protocol::IndicatorState::Idle);
        });
    }

    pub fn on_uplink_start(
        self: &Arc<Self>,
        device_id: &str,
        stream: AudioStreamKey,
        sample_rate: u32,
        channels: u8,
        format: String,
        s32_shift: u8,
    ) {
        {
            let mut uplinks = self.uplinks.write().unwrap_or_else(|e| e.into_inner());
            uplinks.insert(
                device_id.to_string(),
                UplinkStreamInfo {
                    device_id: device_id.to_string(),
                    connection_generation: stream.connection_generation.0,
                    stream_generation: stream.stream_generation,
                    stream_id: stream.stream_id,
                    sample_rate,
                    channels,
                    format,
                    s32_shift,
                    frames_forwarded: 0,
                },
            );
        }
        self.ensure_device_task(device_id, stream);
    }

    pub fn on_uplink_frame(&self, device_id: &str, stream: AudioStreamKey, pcm: &[u8]) {
        if self
            .devices
            .get_backend(device_id)
            .and_then(|b| b.device_info())
            .and_then(|i| i.mic_muted)
            == Some(true)
        {
            return;
        }
        if let Some(info) = self
            .uplinks
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(device_id)
        {
            if info.stream_generation == stream.stream_generation
                && info.connection_generation == stream.connection_generation.0
            {
                info.frames_forwarded += 1;
            }
        }
        let tx = self
            .device_tasks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .filter(|e| e.stream == stream)
            .map(|e| e.tx.clone());
        if let Some(tx) = tx {
            let _ = tx.try_send(DeviceMsg::Pcm(pcm.to_vec()));
        }
    }

    pub fn on_uplink_stop(&self, device_id: &str, stream: AudioStreamKey) {
        {
            let mut uplinks = self.uplinks.write().unwrap_or_else(|e| e.into_inner());
            if uplinks.get(device_id).is_some_and(|u| {
                u.stream_generation == stream.stream_generation
                    && u.connection_generation == stream.connection_generation.0
            }) {
                uplinks.remove(device_id);
            }
        }
        let removed = {
            let mut tasks = self.device_tasks.write().unwrap_or_else(|e| e.into_inner());
            if tasks.get(device_id).is_some_and(|e| e.stream == stream) {
                tasks.remove(device_id)
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            let _ = entry.tx.try_send(DeviceMsg::Stop);
        }
    }

    pub fn on_device_disconnected(&self, device_id: &str, connection: xa_backend::ConnectionId) {
        {
            let mut uplinks = self.uplinks.write().unwrap_or_else(|e| e.into_inner());
            if uplinks
                .get(device_id)
                .is_some_and(|u| u.connection_generation == connection.0)
            {
                uplinks.remove(device_id);
            }
        }
        let removed = {
            let mut tasks = self.device_tasks.write().unwrap_or_else(|e| e.into_inner());
            if tasks
                .get(device_id)
                .is_some_and(|e| e.stream.connection_generation == connection)
            {
                tasks.remove(device_id)
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            let _ = entry.tx.try_send(DeviceMsg::Stop);
        }
        if self.is_wake_test_active_for(device_id) {
            self.stop_wake_test();
        }
    }

    fn set_kws_status(&self, connected: bool, error: Option<String>) {
        let prev = self.connected.swap(connected, Ordering::Relaxed);
        *self.last_error.write().unwrap_or_else(|e| e.into_inner()) = error.clone();
        if prev != connected || error.is_some() {
            let mode = if self.raw_settings().custom_input_enabled() {
                "custom"
            } else {
                "factory"
            };
            let _ = self.sse_tx.send(SseEvent::VoiceStatus {
                input_mode: mode.to_string(),
                kws_connected: connected,
                last_error: error,
            });
        }
    }

    /// Isolated per-device voice loop: KWS stream -> PreBuffer slice -> VAD -> ASR -> Event dispatch.
    async fn run_device_voice_loop(
        self: Arc<Self>,
        device_id: String,
        mut pcm_rx: mpsc::Receiver<DeviceMsg>,
    ) {
        let mut prebuf = PcmPreBuffer::new(PREBUFFER_CAPACITY_MS, 0);
        let mut backoff_sec = 1u64;

        loop {
            let cfg = self.raw_settings();
            let active_test = self.active_wake_test_for(&device_id);
            if !cfg.custom_input_enabled() && active_test.is_none() {
                break;
            }
            let requested_words = active_test
                .as_ref()
                .map(|wt| wt.wake_words.clone())
                .unwrap_or_else(|| cfg.kws.enabled_wake_words.clone());

            if requested_words.is_empty() {
                self.set_kws_status(false, Some("未勾选任何启用唤醒词".to_string()));
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }

            let conn = match WyomingConn::connect(&cfg.kws.endpoint, Duration::from_secs(5)).await {
                Ok(c) => {
                    backoff_sec = 1;
                    self.set_kws_status(true, None);
                    self.set_device_state(
                        &device_id,
                        Some(xa_skill_protocol::VoiceInteractionState::Monitoring),
                    );
                    self.send_wake_led(&device_id, xa_agent_protocol::IndicatorState::Idle);
                    c
                }
                Err(err) => {
                    warn!(%device_id, error = %err, backoff_sec, "连接 Wyoming KWS 失败，限速重试");
                    self.set_kws_status(false, Some(err.to_string()));
                    self.set_device_state(
                        &device_id,
                        Some(xa_skill_protocol::VoiceInteractionState::Unavailable),
                    );
                    self.send_wake_led(&device_id, xa_agent_protocol::IndicatorState::Idle);
                    tokio::select! {
                        msg = pcm_rx.recv() => {
                            if matches!(msg, None | Some(DeviceMsg::Stop)) {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(backoff_sec)) => {}
                    }
                    backoff_sec = (backoff_sec * 2).min(15);
                    continue;
                }
            };

            let (mut reader, mut writer) = conn.split();
            prebuf.reset(0);
            if writer
                .write_event(&WyomingEvent::new(
                    "detect",
                    json!({ "names": requested_words }),
                ))
                .await
                .is_err()
                || writer
                    .write_event(&WyomingEvent::new(
                        "audio-start",
                        json!({ "rate": 16000, "width": 2, "channels": 1, "timestamp": 0 }),
                    ))
                    .await
                    .is_err()
            {
                self.set_kws_status(false, Some("KWS 初始化写入失败".to_string()));
                continue;
            }

            // Inner KWS streaming loop for this device
            let mut hit_detection: Option<(String, String, Option<i64>, Option<f32>)> = None;
            let mut stream_stopped = false;
            loop {
                tokio::select! {
                    msg = pcm_rx.recv() => {
                        match msg {
                            Some(DeviceMsg::Pcm(pcm)) => {
                                prebuf.push(&pcm);
                                let chunk = WyomingEvent::new(
                                    "audio-chunk",
                                    json!({ "rate": 16000, "width": 2, "channels": 1 }),
                                ).with_payload(pcm);
                                if writer.write_event(&chunk).await.is_err() {
                                    self.set_kws_status(false, Some("KWS 连接写入断开".to_string()));
                                    break;
                                }
                            }
                            Some(DeviceMsg::Stop) | None => {
                                let _ = writer.write_event(&WyomingEvent::new("audio-stop", json!({}))).await;
                                stream_stopped = true;
                                break;
                            }
                        }
                    }
                    evt_res = reader.read_event() => {
                        match evt_res {
                            Ok(Some(evt)) if evt.event_type == "detection" => {
                                let det_name = evt.data_str("name");
                                let det_ts = evt.data_i64("timestamp");
                                let score = evt
                                    .data
                                    .get("context")
                                    .and_then(|c| c.get("score"))
                                    .and_then(|v| v.as_f64())
                                    .map(|f| f as f32);
                                let det_phrase = evt
                                    .data
                                    .get("context")
                                    .and_then(|c| c.get("phrase"))
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty());
                                match resolve_wake_detection_name(&requested_words, det_name) {
                                    Ok(resolved) => {
                                        let wake_label = det_phrase.unwrap_or_else(|| resolved.clone());
                                        if active_test.is_some() {
                                            // Timed Wake-Word Test: emit SSE only, NO skill dispatch, continue listening
                                            let _ = self.sse_tx.send(SseEvent::WakeTestHit {
                                                device_id: device_id.clone(),
                                                wake_word: wake_label,
                                                timestamp_ms: det_ts,
                                                score,
                                            });
                                            if self.active_wake_test_for(&device_id).is_none() {
                                                break;
                                            }
                                        } else {
                                            hit_detection = Some((resolved, wake_label, det_ts, score));
                                            break;
                                        }
                                    }
                                    Err(reason) => {
                                        warn!(%device_id, reason, "ignoring ambiguous wake detection");
                                    }
                                }
                            }
                            Ok(Some(evt)) if evt.event_type == "error" => {
                                let err_text = evt.data_str("text").unwrap_or("KWS error").to_string();
                                warn!(%device_id, error = %err_text, "Wyoming KWS 返回错误");
                                self.set_kws_status(false, Some(err_text));
                                break;
                            }
                            Ok(Some(_)) => continue,
                            Ok(None) | Err(_) => {
                                self.set_kws_status(false, Some("KWS 服务连接中断".to_string()));
                                break;
                            }
                        }
                    }
                }
            }

            if stream_stopped {
                break;
            }

            if let Some((wake_word, wake_label, det_ts, _score)) = hit_detection {
                // Close KWS stream cleanly before entering VAD + ASR listening phase
                let _ = writer
                    .write_event(&WyomingEvent::new("audio-stop", json!({})))
                    .await;
                drop(writer);
                drop(reader);

                let (replay_pcm, _, _) = prebuf.slice_for_replay(det_ts);
                let cont = self
                    .handle_listening_session(
                        &device_id,
                        &wake_word,
                        &wake_label,
                        replay_pcm,
                        &mut pcm_rx,
                    )
                    .await;
                if !cont {
                    break;
                }
            }
        }
    }

    pub fn set_audio_proxy(&self, proxy: AudioProxy) {
        if let Ok(mut guard) = self.audio_proxy.write() {
            *guard = Some(proxy);
        }
    }

    /// Plays configured wake feedback (chime sound, spoken wake reply, or both) non-blockingly.
    fn play_wake_feedback(&self, device_id: &str, cfg: &VoiceEngineSettings) {
        let wake_sound = cfg.interaction.wake_sound;
        let wake_reply = cfg.interaction.wake_reply;
        if !wake_sound && !wake_reply {
            return;
        }
        let Some(backend) = self.devices.get_backend(device_id) else {
            return;
        };
        let dev_id = device_id.to_string();
        let wake_reply_text = cfg.interaction.wake_reply_text.clone();
        let tts_cfg = cfg.tts.clone();
        let http = self.http.clone();
        let proxy = self.audio_proxy.read().ok().and_then(|g| g.clone());
        let voice_override = self.devices.resolve_tts_voice(device_id, None);
        tokio::spawn(async move {
            if wake_sound {
                let pcm = generate_wake_chime_pcm16();
                match backend
                    .open_pcm_stream(PcmStreamParams {
                        meta: Default::default(),
                        sample_rate: 16_000,
                        channels: 1,
                        format: "S16_LE".to_string(),
                        interrupt_first: false,
                    })
                    .await
                {
                    Ok(mut handle) => {
                        if let Err(err) = handle.write_chunk(pcm).await {
                            debug!(device_id = %dev_id, error = %err, "failed to write wake chime PCM");
                        } else if let Err(err) = handle.finish().await {
                            debug!(device_id = %dev_id, error = %err, "failed to finish wake chime PCM");
                        }
                    }
                    Err(err) => {
                        debug!(device_id = %dev_id, error = %err, "failed to open PCM stream for wake chime");
                    }
                }
            }
            if wake_reply {
                let text = wake_reply_text.trim();
                let reply = if text.is_empty() { "我在" } else { text }.to_string();
                if let Some(proxy) = proxy {
                    if let Err(err) = tts::speak_with_provider(
                        &http,
                        &proxy,
                        backend.as_ref(),
                        &tts_cfg,
                        &reply,
                        voice_override,
                        Default::default(),
                        false,
                    )
                    .await
                    {
                        debug!(device_id = %dev_id, error = %err, "failed to speak wake reply via TTS provider");
                    }
                } else if let Err(err) = backend
                    .speak(SpeakCmd {
                        text: reply,
                        voice: voice_override,
                        meta: Default::default(),
                        interrupt_first: false,
                    })
                    .await
                {
                    debug!(device_id = %dev_id, error = %err, "failed to speak wake reply");
                }
            }
        });
    }

    /// Runs one isolated VAD + ASR listening session after a wake hit.
    /// Returns `false` if the device uplink stopped during listening.
    async fn handle_listening_session(
        &self,
        device_id: &str,
        wake_word: &str,
        wake_label: &str,
        replay_pcm: Vec<u8>,
        pcm_rx: &mut mpsc::Receiver<DeviceMsg>,
    ) -> bool {
        let cfg = self.raw_settings();
        let target_skill = self.resolve_target_skill(wake_word);
        let dialog_id = format!("wy-{}", Uuid::new_v4().simple());

        info!(%device_id, %wake_word, %wake_label, ?target_skill, %dialog_id, "custom wake detected -> listening");
        self.set_device_state(
            device_id,
            Some(xa_skill_protocol::VoiceInteractionState::Listening),
        );
        self.send_wake_led(device_id, xa_agent_protocol::IndicatorState::Listening);
        let _ = self.sse_tx.send(SseEvent::MicOpened {
            session_id: dialog_id.clone(),
            device_id: device_id.to_string(),
            dialog_id: dialog_id.clone(),
        });
        if cfg.interaction.wake_sound || cfg.interaction.wake_reply {
            self.play_wake_feedback(device_id, &cfg);
        }

        let wait_timeout = Duration::from_secs(u64::from(cfg.vad.wait_speech_timeout_sec.clamp(2, 30)));
        let max_record = Duration::from_secs(u64::from(cfg.vad.max_record_sec.clamp(5, 60)));
        let hotwords = self
            .skill_hotwords
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let (utterance_pcm, stopped) = match cfg.vad.provider {
            VadProviderConfig::XaVoice => {
                match self
                    .capture_with_xa_voice_vad(
                        &cfg.vad.endpoint,
                        replay_pcm,
                        pcm_rx,
                        wait_timeout,
                        max_record,
                    )
                    .await
                {
                    Ok(pair) => pair,
                    Err(err) => {
                        warn!(%device_id, error = %err, "xa-voice VAD 会话失败，结束本次监听");
                        self.set_device_state(
                            device_id,
                            Some(xa_skill_protocol::VoiceInteractionState::Monitoring),
                        );
                        self.send_wake_led(device_id, xa_agent_protocol::IndicatorState::Idle);
                        return true;
                    }
                }
            }
            VadProviderConfig::AsrBuiltin => {
                // Only allowed when Wyoming ASR advertises `requires_external_vad == false`
                if cfg.asr.provider != AsrProviderConfig::Wyoming || cfg.asr.requires_external_vad {
                    warn!(%device_id, "refusing file-based ASR without xa-voice VAD");
                    self.set_device_state(
                        device_id,
                        Some(xa_skill_protocol::VoiceInteractionState::Monitoring),
                    );
                    self.send_wake_led(device_id, xa_agent_protocol::IndicatorState::Idle);
                    return true;
                }
                match self
                    .stream_to_self_endpointing_asr(
                        &cfg.asr.endpoint,
                        (!cfg.asr.model.is_empty()).then_some(cfg.asr.model.as_str()),
                        (!cfg.asr.language.is_empty()).then_some(cfg.asr.language.as_str()),
                        &hotwords,
                        replay_pcm,
                        pcm_rx,
                        max_record,
                    )
                    .await
                {
                    Ok((text, stopped)) => {
                        if !text.is_empty() {
                            self.set_device_state(
                                device_id,
                                Some(xa_skill_protocol::VoiceInteractionState::Processing),
                            );
                            self.send_wake_led(
                                device_id,
                                xa_agent_protocol::IndicatorState::Thinking,
                            );
                            self.dispatch_transcript_once(
                                device_id,
                                &dialog_id,
                                text,
                                wake_label,
                                target_skill,
                            );
                        } else {
                            self.set_device_state(
                                device_id,
                                Some(xa_skill_protocol::VoiceInteractionState::Monitoring),
                            );
                            self.send_wake_led(device_id, xa_agent_protocol::IndicatorState::Idle);
                        }
                        return !stopped;
                    }
                    Err(err) => {
                        warn!(%device_id, error = %err, "自断句 Wyoming ASR 会话失败");
                        self.set_device_state(
                            device_id,
                            Some(xa_skill_protocol::VoiceInteractionState::Monitoring),
                        );
                        self.send_wake_led(device_id, xa_agent_protocol::IndicatorState::Idle);
                        return true;
                    }
                }
            }
        };

        if utterance_pcm.is_empty() {
            debug!(%device_id, "listening ended without speech");
            self.set_device_state(
                device_id,
                Some(xa_skill_protocol::VoiceInteractionState::Monitoring),
            );
            self.send_wake_led(device_id, xa_agent_protocol::IndicatorState::Idle);
            return !stopped;
        }

        self.set_device_state(
            device_id,
            Some(xa_skill_protocol::VoiceInteractionState::Processing),
        );
        self.send_wake_led(device_id, xa_agent_protocol::IndicatorState::Thinking);

        // Run configured ASR (strictly NO fallback to another service on error)
        let text_res = match cfg.asr.provider {
            AsrProviderConfig::Wyoming => {
                wyoming::transcribe_pcm16(
                    &cfg.asr.endpoint,
                    (!cfg.asr.model.is_empty()).then_some(cfg.asr.model.as_str()),
                    (!cfg.asr.language.is_empty()).then_some(cfg.asr.language.as_str()),
                    &[],
                    &hotwords,
                    &utterance_pcm,
                    Duration::from_secs(20),
                )
                .await
            }
            AsrProviderConfig::OpenAi => {
                tts::transcribe_openai_pcm16(
                    &self.http,
                    &cfg.asr,
                    &hotwords,
                    &utterance_pcm,
                    Duration::from_secs(20),
                )
                .await
            }
        };

        match text_res {
            Ok(text) if !text.trim().is_empty() => {
                self.dispatch_transcript_once(
                    device_id,
                    &dialog_id,
                    text.trim().to_string(),
                    wake_label,
                    target_skill,
                );
            }
            Ok(_) => {
                debug!(%device_id, "ASR returned empty transcript");
                self.set_device_state(
                    device_id,
                    Some(xa_skill_protocol::VoiceInteractionState::Monitoring),
                );
                self.send_wake_led(device_id, xa_agent_protocol::IndicatorState::Idle);
            }
            Err(err) => {
                warn!(%device_id, error = %err, "ASR 识别失败，本次对话已终止（不自动转发其他服务）");
                self.set_device_state(
                    device_id,
                    Some(xa_skill_protocol::VoiceInteractionState::Monitoring),
                );
                self.send_wake_led(device_id, xa_agent_protocol::IndicatorState::Idle);
            }
        }

        !stopped
    }

    async fn capture_with_xa_voice_vad(
        &self,
        vad_endpoint: &str,
        replay_pcm: Vec<u8>,
        pcm_rx: &mut mpsc::Receiver<DeviceMsg>,
        wait_timeout: Duration,
        max_record: Duration,
    ) -> Result<(Vec<u8>, bool)> {
        let conn = WyomingConn::connect(vad_endpoint, Duration::from_secs(5)).await?;
        let (mut reader, mut writer) = conn.split();
        writer
            .write_event(&WyomingEvent::new(
                "audio-start",
                json!({ "rate": 16000, "width": 2, "channels": 1, "timestamp": 0 }),
            ))
            .await?;

        let mut captured = Vec::new();
        let mut speech_started = false;
        let started_at = Instant::now();

        // Replay pre-buffer first in 100ms chunks so zero bytes are lost
        for slice in replay_pcm.chunks(3200) {
            captured.extend_from_slice(slice);
            writer
                .write_event(
                    &WyomingEvent::new(
                        "audio-chunk",
                        json!({ "rate": 16000, "width": 2, "channels": 1 }),
                    )
                    .with_payload(slice.to_vec()),
                )
                .await?;
        }

        let stopped;
        loop {
            let elapsed = started_at.elapsed();
            if !speech_started && elapsed >= wait_timeout {
                let _ = writer
                    .write_event(&WyomingEvent::new("audio-stop", json!({})))
                    .await;
                return Ok((Vec::new(), false));
            }
            if elapsed >= max_record {
                let _ = writer
                    .write_event(&WyomingEvent::new("audio-stop", json!({})))
                    .await;
                return Ok((if speech_started { captured } else { Vec::new() }, false));
            }

            let step_budget = if speech_started {
                max_record.saturating_sub(elapsed)
            } else {
                wait_timeout.saturating_sub(elapsed)
            };

            tokio::select! {
                _ = tokio::time::sleep(step_budget.min(Duration::from_millis(250))) => {}
                msg = pcm_rx.recv() => {
                    match msg {
                        Some(DeviceMsg::Pcm(pcm)) => {
                            captured.extend_from_slice(&pcm);
                            let chunk = WyomingEvent::new(
                                "audio-chunk",
                                json!({ "rate": 16000, "width": 2, "channels": 1 }),
                            ).with_payload(pcm);
                            if writer.write_event(&chunk).await.is_err() {
                                bail!("VAD 写入失败");
                            }
                        }
                        Some(DeviceMsg::Stop) | None => {
                            stopped = true;
                            let _ = writer.write_event(&WyomingEvent::new("audio-stop", json!({}))).await;
                            break;
                        }
                    }
                }
                evt_res = reader.read_event() => {
                    match evt_res {
                        Ok(Some(evt)) if evt.event_type == "voice-started" => {
                            speech_started = true;
                        }
                        Ok(Some(evt)) if evt.event_type == "voice-stopped" => {
                            let _ = writer.write_event(&WyomingEvent::new("audio-stop", json!({}))).await;
                            return Ok((captured, false));
                        }
                        Ok(Some(evt)) if evt.event_type == "error" => {
                            let msg = evt.data_str("text").unwrap_or("VAD error");
                            bail!("VAD 返回错误: {msg}");
                        }
                        Ok(Some(_)) => continue,
                        Ok(None) => {
                            if speech_started {
                                return Ok((captured, false));
                            }
                            bail!("VAD 连接提前关闭");
                        }
                        Err(err) => {
                            if speech_started {
                                return Ok((captured, false));
                            }
                            bail!("VAD 连接中断: {err}");
                        }
                    }
                }
            }
        }

        Ok((if speech_started { captured } else { Vec::new() }, stopped))
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_to_self_endpointing_asr(
        &self,
        asr_endpoint: &str,
        model: Option<&str>,
        language: Option<&str>,
        hotwords: &[String],
        replay_pcm: Vec<u8>,
        pcm_rx: &mut mpsc::Receiver<DeviceMsg>,
        max_record: Duration,
    ) -> Result<(String, bool)> {
        let conn = WyomingConn::connect(asr_endpoint, Duration::from_secs(5)).await?;
        let (mut reader, mut writer) = conn.split();
        let mut req = serde_json::Map::new();
        if let Some(m) = model {
            req.insert("name".into(), json!(m));
        }
        if let Some(l) = language.filter(|l| !l.eq_ignore_ascii_case("auto")) {
            req.insert("language".into(), json!(l));
        }
        if !hotwords.is_empty() {
            req.insert("transcript_terms".into(), json!(hotwords));
        }
        writer
            .write_event(&WyomingEvent::new("transcribe", serde_json::Value::Object(req)))
            .await?;
        writer
            .write_event(&WyomingEvent::new(
                "audio-start",
                json!({ "rate": 16000, "width": 2, "channels": 1 }),
            ))
            .await?;
        for slice in replay_pcm.chunks(3200) {
            writer
                .write_event(
                    &WyomingEvent::new(
                        "audio-chunk",
                        json!({ "rate": 16000, "width": 2, "channels": 1 }),
                    )
                    .with_payload(slice.to_vec()),
                )
                .await?;
        }

        let deadline = Instant::now() + max_record;
        let mut stopped = false;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                let _ = writer
                    .write_event(&WyomingEvent::new("audio-stop", json!({})))
                    .await;
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(rem.min(Duration::from_millis(250))) => {}
                msg = pcm_rx.recv() => {
                    match msg {
                        Some(DeviceMsg::Pcm(pcm)) => {
                            let chunk = WyomingEvent::new(
                                "audio-chunk",
                                json!({ "rate": 16000, "width": 2, "channels": 1 }),
                            ).with_payload(pcm);
                            if writer.write_event(&chunk).await.is_err() {
                                break;
                            }
                        }
                        Some(DeviceMsg::Stop) | None => {
                            stopped = true;
                            let _ = writer.write_event(&WyomingEvent::new("audio-stop", json!({}))).await;
                            break;
                        }
                    }
                }
                evt_res = reader.read_event() => {
                    match evt_res {
                        Ok(Some(evt)) if evt.event_type == "transcript" => {
                            return Ok((evt.data_str("text").unwrap_or("").trim().to_string(), false));
                        }
                        Ok(Some(evt)) if evt.event_type == "error" => {
                            bail!("ASR 错误: {}", evt.data_str("text").unwrap_or("unknown"));
                        }
                        Ok(Some(_)) => continue,
                        Ok(None) | Err(_) => break,
                    }
                }
            }
        }
        // Final drain for transcript after AudioStop
        if let Ok(Ok(Some(evt))) =
            tokio::time::timeout(Duration::from_secs(5), reader.read_event()).await
        {
            if evt.event_type == "transcript" {
                return Ok((evt.data_str("text").unwrap_or("").trim().to_string(), stopped));
            }
        }
        Ok((String::new(), stopped))
    }

    fn dispatch_transcript_once(
        &self,
        device_id: &str,
        dialog_id: &str,
        text: String,
        wake_word: &str,
        target_skill: Option<String>,
    ) {
        info!(%device_id, %dialog_id, %text, %wake_word, ?target_skill, "dispatching voice command from Wyoming pipeline");
        let _ = self.backend_event_tx.send(BackendEvent::VoiceCommand {
            device_id: device_id.to_string(),
            dialog_id: dialog_id.to_string(),
            text,
            voiceprint_name: String::new(),
            wake_word: Some(wake_word.to_string()),
            target_skill,
        });
    }
}

impl crate::audio_bus::AudioConsumer for VoiceEngineBridge {
    fn name(&self) -> &'static str {
        "voice_engine"
    }

    fn on_uplink_start(&self, _device_id: &str, _stream: AudioStreamKey) {
        // NOTE: VoiceEngineBridge needs `Arc<Self>` to spawn per-device async tasks;
        // see `AudioConsumer` impl on `Arc<VoiceEngineBridge>` below.
    }

    fn on_uplink_frame(
        &self,
        device_id: &str,
        stream: AudioStreamKey,
        _sequence: u64,
        pcm: &[u8],
    ) {
        VoiceEngineBridge::on_uplink_frame(self, device_id, stream, pcm);
    }

    fn on_uplink_stop(&self, device_id: &str, stream: AudioStreamKey) {
        VoiceEngineBridge::on_uplink_stop(self, device_id, stream);
    }

    fn on_device_disconnected(&self, device_id: &str, connection: xa_backend::ConnectionId) {
        VoiceEngineBridge::on_device_disconnected(self, device_id, connection);
    }
}

/// Wrapper registered on `AudioBus` so `on_uplink_start` holds `Arc<VoiceEngineBridge>` to spawn device tasks.
pub struct VoiceEngineBusConsumer(pub Arc<VoiceEngineBridge>);

impl crate::audio_bus::AudioConsumer for VoiceEngineBusConsumer {
    fn name(&self) -> &'static str {
        "voice_engine"
    }

    fn on_uplink_start(&self, device_id: &str, stream: AudioStreamKey) {
        self.0.on_uplink_start(
            device_id,
            stream,
            16_000,
            1,
            "S16_LE".to_string(),
            0,
        );
    }

    fn on_uplink_frame(
        &self,
        device_id: &str,
        stream: AudioStreamKey,
        _sequence: u64,
        pcm: &[u8],
    ) {
        self.0.on_uplink_frame(device_id, stream, pcm);
    }

    fn on_uplink_stop(&self, device_id: &str, stream: AudioStreamKey) {
        self.0.on_uplink_stop(device_id, stream);
    }

    fn on_device_disconnected(&self, device_id: &str, connection: xa_backend::ConnectionId) {
        self.0.on_device_disconnected(device_id, connection);
    }
}

/// Generates a crisp 160ms rising two-tone chime (D5 -> A5) as 16kHz mono S16_LE PCM.
fn generate_wake_chime_pcm16() -> Vec<u8> {
    const SAMPLE_RATE: f32 = 16_000.0;
    const PEAK: f32 = 0.35 * i16::MAX as f32;
    let notes: &[(f32, usize)] = &[(587.33, 1_120), (880.0, 1_440)]; // 70ms + 90ms
    let total_samples: usize = notes.iter().map(|(_, n)| *n).sum();
    let mut pcm = Vec::with_capacity(total_samples * 2);
    for &(freq, len) in notes {
        for i in 0..len {
            let t = i as f32 / SAMPLE_RATE;
            let progress = i as f32 / len as f32;
            // Smooth Hann-like fade-in (15%) and exponential-like decay
            let env = if progress < 0.15 {
                0.5 - 0.5 * (std::f32::consts::PI * (progress / 0.15)).cos()
            } else {
                0.5 * (1.0 + (std::f32::consts::PI * ((progress - 0.15) / 0.85)).cos())
            };
            let sample = (2.0 * std::f32::consts::PI * freq * t).sin() * PEAK * env;
            pcm.extend_from_slice(&(sample.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16).to_le_bytes());
        }
    }
    pcm
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        AsrProviderConfig, TtsProviderConfig, VadProviderConfig, VoiceInputModeConfig,
    };
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    fn make_tagged_pcm(start_ms: i64, dur_ms: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(dur_ms * BYTES_PER_MS_16K_MONO);
        for ms in start_ms..(start_ms + dur_ms as i64) {
            let tag = (ms & 0xFFFF) as u16;
            for _ in 0..16 {
                out.extend_from_slice(&tag.to_le_bytes());
            }
        }
        out
    }

    #[test]
    fn prebuffer_replay_guarantees_zero_overlap_and_zero_gap_cutover() {
        let mut ring = PcmPreBuffer::new(2000, 1000);
        assert_eq!(ring.slice_for_replay(Some(1100)), (Vec::new(), 1000, 1000));

        // Push 2500ms -> ring holds [1500, 3500)
        ring.push(&make_tagged_pcm(1000, 2500));
        assert_eq!((ring.buf_start_ms(), ring.buf_end_ms()), (1500, 3500));

        // Normal hit at 3000ms -> replay [2700, 3500) + next live [3500, 3700) == contiguous [2700, 3700)
        let (replayed, r_start, cutover) = ring.slice_for_replay(Some(3000));
        assert_eq!((r_start, cutover), (2700, 3500));
        let mut combined = replayed;
        combined.extend_from_slice(&make_tagged_pcm(3500, 200));
        assert_eq!(combined, make_tagged_pcm(2700, 1000));

        // Missing or out-of-range timestamp falls back to last 800ms
        for bad in [None, Some(500), Some(9999)] {
            let (rep, rs, ce) = ring.slice_for_replay(bad);
            assert_eq!((rs, ce), (2700, 3500));
            assert_eq!(rep.len(), 800 * BYTES_PER_MS_16K_MONO);
        }
    }

    #[test]
    fn wake_detection_name_policy_enforces_single_vs_multi_word() {
        let one = vec!["text:a".to_string()];
        let two = vec!["text:a".to_string(), "text:b".to_string()];
        assert_eq!(resolve_wake_detection_name(&one, None).unwrap(), "text:a");
        assert_eq!(
            resolve_wake_detection_name(&two, None).unwrap_err(),
            "missing_name_in_multi_word_mode"
        );
        assert_eq!(
            resolve_wake_detection_name(&one, Some("text:other")).unwrap_err(),
            "unknown_wake_name"
        );
        assert_eq!(
            resolve_wake_detection_name(&two, Some("text:b")).unwrap(),
            "text:b"
        );
    }

    #[test]
    fn legacy_voice_config_falls_back_safely_and_hard_vad_rule_enforced() {
        let dir = std::env::temp_dir().join(format!("xa-p3-store-{}", Uuid::new_v4().simple()));
        let store = PersistentStore::new(dir.clone()).unwrap();
        // Write legacy v1 config containing old WebSocket URL
        std::fs::write(
            dir.join("voice_engine.json"),
            r#"{"enabled":true,"url":"ws://xa-voice:37900/ws","wake_mode":"custom"}"#,
        )
        .unwrap();
        let (loaded, legacy_reset) = store.load_voice_engine().unwrap();
        assert!(legacy_reset);
        assert_eq!(loaded.input_mode, VoiceInputModeConfig::Factory);
        assert_eq!(loaded.tts.provider, TtsProviderConfig::Factory);

        // Hard VAD+ASR rule: OpenAI ASR without xa-voice VAD must be rejected
        let mut bad = VoiceEngineSettings::default();
        bad.input_mode = VoiceInputModeConfig::Custom;
        bad.kws.enabled_wake_words = vec!["text:a".into()];
        bad.asr.provider = AsrProviderConfig::OpenAi;
        bad.asr.endpoint = "https://api.example.com/v1".into();
        bad.asr.model = "whisper-1".into();
        bad.vad.provider = VadProviderConfig::AsrBuiltin;
        assert!(bad.normalize_and_validate().is_err());

        // Enabling xa-voice VAD passes validation
        bad.vad.provider = VadProviderConfig::XaVoice;
        bad.vad.endpoint = "tcp://xa-voice:10700".into();
        assert!(bad.normalize_and_validate().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn two_concurrent_devices_run_isolated_wyoming_kws_vad_asr_sessions() {
        // Spawn minimal loopback mock KWS, VAD, and ASR Wyoming TCP servers
        let kws_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kws_port = kws_l.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = kws_l.accept().await else { break };
                tokio::spawn(async move {
                    let (r, mut w) = sock.into_split();
                    let mut reader = wyoming::WyomingReader::new(r);
                    let mut word = "text:w1".to_string();
                    while let Ok(Some(ev)) = reader.read_event().await {
                        if ev.event_type == "detect" {
                            if let Some(first) = ev
                                .data
                                .get("names")
                                .and_then(|v| v.as_array())
                                .and_then(|a| a.first())
                                .and_then(|v| v.as_str())
                            {
                                word = first.to_string();
                            }
                        } else if ev.event_type == "audio-chunk" && !ev.payload.is_empty() {
                            // Emit Detection on first non-zero chunk
                            if ev.payload.iter().any(|&b| b != 0) {
                                let det = WyomingEvent::new(
                                    "detection",
                                    json!({ "name": word, "timestamp": 100 }),
                                );
                                let _ = w.write_all(&det.encode_wire().unwrap()).await;
                                let _ = w.flush().await;
                                break;
                            }
                        }
                    }
                });
            }
        });

        let vad_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let vad_port = vad_l.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = vad_l.accept().await else { break };
                tokio::spawn(async move {
                    let (r, mut w) = sock.into_split();
                    let mut reader = wyoming::WyomingReader::new(r);
                    let mut chunks = 0usize;
                    while let Ok(Some(ev)) = reader.read_event().await {
                        if ev.event_type == "audio-chunk" {
                            chunks += 1;
                            if chunks == 1 {
                                let s = WyomingEvent::new("voice-started", json!({ "timestamp": 0 }));
                                let _ = w.write_all(&s.encode_wire().unwrap()).await;
                            } else if chunks == 2 {
                                let e = WyomingEvent::new("voice-stopped", json!({ "timestamp": 200 }));
                                let _ = w.write_all(&e.encode_wire().unwrap()).await;
                                let _ = w.flush().await;
                                break;
                            }
                        }
                    }
                });
            }
        });

        let asr_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let asr_port = asr_l.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = asr_l.accept().await else { break };
                tokio::spawn(async move {
                    let (r, mut w) = sock.into_split();
                    let mut reader = wyoming::WyomingReader::new(r);
                    let mut marker = 0u8;
                    while let Ok(Some(ev)) = reader.read_event().await {
                        if ev.event_type == "audio-chunk" && !ev.payload.is_empty() {
                            marker = ev.payload[0];
                        } else if ev.event_type == "audio-stop" {
                            let text = if marker == 1 { "客厅开灯" } else { "卧室开灯" };
                            let tr = WyomingEvent::new(
                                "transcript",
                                json!({ "text": text, "language": "zh" }),
                            );
                            let _ = w.write_all(&tr.encode_wire().unwrap()).await;
                            let _ = w.flush().await;
                            break;
                        }
                    }
                });
            }
        });

        let dir = std::env::temp_dir().join(format!("xa-p3-conc-{}", Uuid::new_v4().simple()));
        let store = PersistentStore::new(dir.clone()).unwrap();
        let (be_tx, mut be_rx) = broadcast::channel(32);
        let (sse_tx, _) = broadcast::channel(32);
        let devices = Arc::new(SpeakerRegistry::new(store.clone(), be_tx.clone()).unwrap());
        let bridge = VoiceEngineBridge::new(store, devices, be_tx, sse_tx).unwrap();

        let mut cfg = VoiceEngineSettings::default();
        cfg.input_mode = VoiceInputModeConfig::Custom;
        cfg.kws.endpoint = format!("tcp://127.0.0.1:{kws_port}");
        cfg.kws.enabled_wake_words = vec!["text:w1".into()];
        cfg.vad.provider = VadProviderConfig::XaVoice;
        cfg.vad.endpoint = format!("tcp://127.0.0.1:{vad_port}");
        cfg.asr.provider = AsrProviderConfig::Wyoming;
        cfg.asr.endpoint = format!("tcp://127.0.0.1:{asr_port}");
        bridge.update_settings(cfg).unwrap();

        let s1 = AudioStreamKey {
            connection_generation: xa_backend::ConnectionId(1),
            stream_generation: 1,
            stream_id: 1,
        };
        let s2 = AudioStreamKey {
            connection_generation: xa_backend::ConnectionId(2),
            stream_generation: 1,
            stream_id: 2,
        };
        bridge.on_uplink_start("dev-living", s1, 16_000, 1, "S16_LE".into(), 0);
        bridge.on_uplink_start("dev-bedroom", s2, 16_000, 1, "S16_LE".into(), 0);
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Feed distinct PCM markers to each device concurrently
        let pcm1 = vec![1u8; 3200];
        let pcm2 = vec![2u8; 3200];
        for _ in 0..4 {
            bridge.on_uplink_frame("dev-living", s1, &pcm1);
            bridge.on_uplink_frame("dev-bedroom", s2, &pcm2);
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        let mut got = HashMap::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while got.len() < 2 && Instant::now() < deadline {
            if let Ok(Ok(BackendEvent::VoiceCommand {
                device_id, text, ..
            })) = tokio::time::timeout(Duration::from_millis(300), be_rx.recv()).await
            {
                got.insert(device_id, text);
            }
        }
        bridge.on_uplink_stop("dev-living", s1);
        bridge.on_uplink_stop("dev-bedroom", s2);
        assert_eq!(got.get("dev-living").map(String::as_str), Some("客厅开灯"));
        assert_eq!(got.get("dev-bedroom").map(String::as_str), Some("卧室开灯"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
