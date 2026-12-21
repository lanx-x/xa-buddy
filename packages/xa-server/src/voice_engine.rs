use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tracing::{debug, info, warn};
use uuid::Uuid;
use xa_backend::BackendEvent;

use crate::devices::SpeakerRegistry;
use crate::events::SseEvent;
use crate::store::{PersistentStore, VoiceEngineSettings};

const OUTBOUND_CAP: usize = 128;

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
pub struct VoiceEngineSnapshot {
    pub settings: VoiceEngineSettings,
    pub connected: bool,
    pub last_error: Option<String>,
    pub active_uplinks: Vec<UplinkStreamInfo>,
    pub available_oww_models: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillWakeWords {
    pub skill_id: String,
    pub wake_words: Vec<String>,
}

#[derive(Debug)]
enum VoiceOutbound {
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum VoiceEngineInbound {
    EngineInfo {
        #[serde(default)]
        available_oww_models: Vec<String>,
    },
    WakeDetected {
        device_id: String,
        wake_word: String,
        #[serde(default)]
        target_skill: Option<String>,
    },
    ListenEnded {
        device_id: String,
        #[serde(default)]
        reason: String,
        #[serde(default)]
        wake_word: Option<String>,
    },
    Transcript {
        device_id: String,
        #[serde(default)]
        dialog_id: String,
        text: String,
        #[serde(default)]
        wake_word: Option<String>,
        #[serde(default)]
        target_skill: Option<String>,
    },
}

/// Binary framing for forwarding raw speaker PCM to `xa-voice`:
/// `[u16 BE device_id_len][device_id UTF-8][u32 BE stream_id][PCM payload]`
pub fn encode_uplink_frame(device_id: &str, stream_id: u32, payload: &[u8]) -> Vec<u8> {
    let id_bytes = device_id.as_bytes();
    let id_len = id_bytes.len().min(u16::MAX as usize);
    let mut out = Vec::with_capacity(2 + id_len + 4 + payload.len());
    out.extend_from_slice(&(id_len as u16).to_be_bytes());
    out.extend_from_slice(&id_bytes[..id_len]);
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Manages the WebSocket bridge between `xa-server` and an external `xa-voice` engine
/// (WebRTC AEC + Sherpa-ONNX multi-wake-word KWS + VAD + ASR + multi-voice TTS).
pub struct VoiceEngineBridge {
    store: PersistentStore,
    settings: RwLock<VoiceEngineSettings>,
    skill_wake_words: RwLock<Vec<SkillWakeWords>>,
    skill_hotwords: RwLock<Vec<String>>,
    uplinks: RwLock<HashMap<String, UplinkStreamInfo>>,
    connected: AtomicBool,
    last_error: RwLock<Option<String>>,
    available_oww_models: RwLock<Vec<String>>,
    out_tx: RwLock<Option<mpsc::Sender<VoiceOutbound>>>,
    reload_tx: watch::Sender<u64>,
    devices: Arc<SpeakerRegistry>,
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
        let settings = store.load_voice_engine()?;
        let (reload_tx, _) = watch::channel(0u64);
        Ok(Arc::new(Self {
            store,
            settings: RwLock::new(settings),
            skill_wake_words: RwLock::new(Vec::new()),
            skill_hotwords: RwLock::new(Vec::new()),
            uplinks: RwLock::new(HashMap::new()),
            connected: AtomicBool::new(false),
            last_error: RwLock::new(None),
            available_oww_models: RwLock::new(Vec::new()),
            out_tx: RwLock::new(None),
            reload_tx,
            devices,
            backend_event_tx,
            sse_tx,
        }))
    }

    pub fn snapshot(&self) -> VoiceEngineSnapshot {
        let settings = self
            .settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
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
        VoiceEngineSnapshot {
            settings,
            connected: self.connected.load(Ordering::Relaxed),
            last_error,
            active_uplinks,
            available_oww_models: self
                .available_oww_models
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        }
    }

    /// Applies the xa-voice input mode to one online agent backend.
    /// When xa-voice is enabled, the speaker is asked to use its first audio-stream
    /// input (agent owns fallback details). When disabled and `reset_when_disabled`
    /// is set, the agent is reset to its automatic local-transcript chain.
    pub async fn apply_input_mode(
        &self,
        backend: &dyn xa_backend::SpeakerBackend,
        reset_when_disabled: bool,
    ) {
        if !backend.backend_capabilities().input_mode_control || !backend.is_online() {
            return;
        }
        let enabled = self
            .settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .enabled;
        if enabled {
            let Some(info) = backend.device_info() else {
                return;
            };
            if info.speaker_caps.audio_session.is_none() {
                debug!("speaker does not advertise audio capture for xa-voice");
                return;
            }
            if let Err(err) = backend
                .set_input_mode(xa_agent_protocol::VoiceInputMode::AudioStream)
                .await
            {
                debug!(error = %err, "failed to switch speaker to audio-stream input for xa-voice");
            }
        } else if reset_when_disabled {
            if let Err(err) = backend
                .set_input_mode(xa_agent_protocol::VoiceInputMode::Local)
                .await
            {
                debug!(error = %err, "failed to reset speaker to automatic local input mode");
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

    pub fn update_settings(&self, mut next: VoiceEngineSettings) -> Result<VoiceEngineSnapshot> {
        next.url = next.url.trim().to_string();
        next.global_wake_words = next
            .global_wake_words
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        next.default_tts_speed = next.default_tts_speed.clamp(0.5, 2.0);
        self.store.save_voice_engine(&next)?;
        {
            let mut guard = self.settings.write().unwrap_or_else(|e| e.into_inner());
            *guard = next;
        }
        let next_gen = *self.reload_tx.borrow() + 1;
        let _ = self.reload_tx.send(next_gen);
        Ok(self.snapshot())
    }

    pub fn update_skill_wake_words(&self, routes: Vec<SkillWakeWords>) {
        {
            let mut guard = self
                .skill_wake_words
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = routes;
        }
        self.push_wake_words_if_connected();
    }

    pub fn update_skill_hotwords(&self, hotwords: Vec<String>) {
        {
            let mut guard = self
                .skill_hotwords
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = hotwords;
        }
        self.push_wake_words_if_connected();
    }

    pub fn on_uplink_start(
        &self,
        device_id: String,
        stream: crate::audio_bus::AudioStreamKey,
        sample_rate: u32,
        channels: u8,
        format: String,
        s32_shift: u8,
    ) {
        let stream_id = stream.stream_id;
        let info = UplinkStreamInfo {
            device_id: device_id.clone(),
            connection_generation: stream.connection_generation.get(),
            stream_generation: stream.stream_generation,
            stream_id,
            sample_rate,
            channels,
            format: format.clone(),
            s32_shift,
            frames_forwarded: 0,
        };
        {
            let mut map = self.uplinks.write().unwrap_or_else(|e| e.into_inner());
            map.insert(device_id.clone(), info);
        }
        let msg = serde_json::json!({
            "type": "uplink_start",
            "device_id": device_id,
            "stream_id": stream_id,
            "connection_generation": stream.connection_generation.get(),
            "stream_generation": stream.stream_generation,
            "sample_rate": sample_rate,
            "channels": channels,
            "format": format,
            "s32_shift": s32_shift,
        });
        self.try_send_text(msg.to_string());
    }

    pub fn on_uplink_frame(
        &self,
        device_id: &str,
        stream: crate::audio_bus::AudioStreamKey,
        payload: &[u8],
    ) {
        let stream_id = stream.stream_id;
        {
            let mut map = self.uplinks.write().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = map.get_mut(device_id) else {
                return;
            };
            if entry.connection_generation != stream.connection_generation.get()
                || entry.stream_generation != stream.stream_generation
                || entry.stream_id != stream_id
            {
                return;
            }
            entry.frames_forwarded = entry.frames_forwarded.saturating_add(1);
        }
        if !self.connected.load(Ordering::Relaxed) {
            return;
        }
        let frame = encode_uplink_frame(device_id, stream_id, payload);
        if let Some(tx) = self
            .out_tx
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = tx.try_send(VoiceOutbound::Binary(frame));
        }
    }

    pub fn on_uplink_stop(
        &self,
        device_id: &str,
        stream: crate::audio_bus::AudioStreamKey,
    ) {
        let stream_id = stream.stream_id;
        let removed = {
            let mut map = self.uplinks.write().unwrap_or_else(|e| e.into_inner());
            if map.get(device_id).is_some_and(|u| {
                u.connection_generation == stream.connection_generation.get()
                    && u.stream_generation == stream.stream_generation
                    && u.stream_id == stream_id
            }) {
                map.remove(device_id).is_some()
            } else {
                false
            }
        };
        if !removed {
            return;
        }
        let msg = serde_json::json!({
            "type": "uplink_stop",
            "device_id": device_id,
            "stream_id": stream_id,
        });
        self.try_send_text(msg.to_string());
    }

    pub fn on_device_disconnected(&self, device_id: &str, connection: xa_backend::ConnectionId) {
        let removed = {
            let mut map = self.uplinks.write().unwrap_or_else(|e| e.into_inner());
            if map.get(device_id).is_some_and(|info| {
                info.connection_generation == connection.get()
            }) {
                map.remove(device_id)
            } else {
                None
            }
        };
        if let Some(info) = removed {
            let msg = serde_json::json!({
                "type": "uplink_stop",
                "device_id": device_id,
                "stream_id": info.stream_id,
            });
            self.try_send_text(msg.to_string());
        }
    }

    fn try_send_text(&self, json: String) {
        if let Some(tx) = self
            .out_tx
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = tx.try_send(VoiceOutbound::Text(json));
        }
    }

    fn push_wake_words_if_connected(&self) {
        if !self.connected.load(Ordering::Relaxed) {
            return;
        }
        let cfg = self
            .settings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let skills = self
            .skill_wake_words
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut asr_hotwords = self
            .skill_hotwords
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for extra in &cfg.asr_extra_hotwords {
            if !extra.trim().is_empty() {
                asr_hotwords.push(extra.trim().to_string());
            }
        }
        let msg = serde_json::json!({
            "type": "sync_wake_words",
            "wake_mode": cfg.wake_mode,
            "global": cfg.global_wake_words,
            "skills": skills,
            "oww_models": cfg.oww_models,
            "oww_threshold": cfg.oww_threshold,
            "asr_mode": cfg.asr_mode,
            "asr_hotwords": asr_hotwords,
            "asr_remote_url": cfg.asr_remote_url,
            "asr_remote_api_key": cfg.asr_remote_api_key.clone().unwrap_or_default(),
            "asr_remote_model": cfg.asr_remote_model,
        });
        self.try_send_text(msg.to_string());
    }

    fn replay_active_uplinks(&self) {
        let active: Vec<UplinkStreamInfo> = self
            .uplinks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for u in active {
            let msg = serde_json::json!({
                "type": "uplink_start",
                "device_id": u.device_id,
                "stream_id": u.stream_id,
                "sample_rate": u.sample_rate,
                "channels": u.channels,
                "format": u.format,
                "s32_shift": u.s32_shift,
            });
            self.try_send_text(msg.to_string());
        }
    }

    /// Spawns the background WebSocket client maintaining connectivity to `xa-voice`.
    pub fn spawn_worker(self: &Arc<Self>, mut shutdown_rx: watch::Receiver<bool>) {
        let me = Arc::clone(self);
        let mut reload_rx = self.reload_tx.subscribe();
        tokio::spawn(async move {
            let mut backoff_ms = 1000u64;
            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                let cfg = me
                    .settings
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if !cfg.enabled || cfg.url.is_empty() {
                    me.connected.store(false, Ordering::Relaxed);
                    *me.out_tx.write().unwrap_or_else(|e| e.into_inner()) = None;
                    *me.last_error.write().unwrap_or_else(|e| e.into_inner()) = None;
                    tokio::select! {
                        _ = shutdown_rx.changed() => { if *shutdown_rx.borrow() { break; } }
                        _ = reload_rx.changed() => { backoff_ms = 1000; }
                    }
                    continue;
                }

                let mut req = match cfg.url.as_str().into_client_request() {
                    Ok(r) => r,
                    Err(err) => {
                        *me.last_error.write().unwrap_or_else(|e| e.into_inner()) =
                            Some(format!("invalid url: {err}"));
                        tokio::select! {
                            _ = shutdown_rx.changed() => { if *shutdown_rx.borrow() { break; } }
                            _ = reload_rx.changed() => { backoff_ms = 1000; }
                            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                        }
                        continue;
                    }
                };
                if let Some(tok) = cfg.token.as_deref().filter(|s| !s.is_empty()) {
                    if let Ok(val) = format!("Bearer {tok}").parse() {
                        req.headers_mut().insert("authorization", val);
                    }
                }

                let connect_res = tokio::select! {
                    _ = shutdown_rx.changed() => { if *shutdown_rx.borrow() { break; } continue; }
                    _ = reload_rx.changed() => { backoff_ms = 1000; continue; }
                    r = tokio::time::timeout(
                        Duration::from_secs(10),
                        tokio_tungstenite::connect_async(req),
                    ) => r,
                };

                match connect_res {
                    Ok(Ok((ws_stream, _))) => {
                        info!(url = %cfg.url, "connected to xa-voice engine");
                        backoff_ms = 1000;
                        *me.last_error.write().unwrap_or_else(|e| e.into_inner()) = None;
                        let (mut ws_tx, mut ws_rx) = ws_stream.split();
                        let (tx, mut rx) = mpsc::channel::<VoiceOutbound>(OUTBOUND_CAP);
                        *me.out_tx.write().unwrap_or_else(|e| e.into_inner()) = Some(tx);
                        me.connected.store(true, Ordering::Relaxed);
                        me.push_wake_words_if_connected();
                        me.replay_active_uplinks();

                        let mut writer = tokio::spawn(async move {
                            while let Some(item) = rx.recv().await {
                                let msg = match item {
                                    VoiceOutbound::Text(s) => TungMsg::Text(s.into()),
                                    VoiceOutbound::Binary(b) => TungMsg::Binary(b.into()),
                                };
                                if ws_tx.send(msg).await.is_err() {
                                    break;
                                }
                            }
                        });

                        loop {
                            tokio::select! {
                                _ = shutdown_rx.changed() => { if *shutdown_rx.borrow() { break; } }
                                _ = reload_rx.changed() => { break; }
                                _ = &mut writer => { break; }
                                incoming = ws_rx.next() => {
                                    match incoming {
                                        Some(Ok(TungMsg::Text(txt))) => {
                                            me.handle_inbound_text(&txt);
                                        }
                                        Some(Ok(TungMsg::Close(_))) | None => break,
                                        Some(Err(err)) => {
                                            debug!(error = %err, "xa-voice WS read error");
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        writer.abort();
                        me.connected.store(false, Ordering::Relaxed);
                        *me.out_tx.write().unwrap_or_else(|e| e.into_inner()) = None;
                        info!(url = %cfg.url, "disconnected from xa-voice engine");
                    }
                    Ok(Err(err)) => {
                        *me.last_error.write().unwrap_or_else(|e| e.into_inner()) =
                            Some(err.to_string());
                        debug!(url = %cfg.url, error = %err, "failed to connect to xa-voice");
                    }
                    Err(_) => {
                        *me.last_error.write().unwrap_or_else(|e| e.into_inner()) =
                            Some("connection timed out".to_string());
                    }
                }

                tokio::select! {
                    _ = shutdown_rx.changed() => { if *shutdown_rx.borrow() { break; } }
                    _ = reload_rx.changed() => { backoff_ms = 1000; }
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                        backoff_ms = (backoff_ms * 2).min(30_000);
                    }
                }
            }
        });
    }

    fn handle_inbound_text(&self, raw: &str) {
        match serde_json::from_str::<VoiceEngineInbound>(raw) {
            Ok(VoiceEngineInbound::EngineInfo {
                available_oww_models,
            }) => {
                info!(
                    ?available_oww_models,
                    "xa-voice reported available openWakeWord models"
                );
                *self
                    .available_oww_models
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = available_oww_models;
            }
            Ok(VoiceEngineInbound::WakeDetected {
                device_id,
                wake_word,
                target_skill,
            }) => {
                info!(%device_id, %wake_word, ?target_skill, "xa-voice detected wake word");
                let detail = match target_skill {
                    Some(sk) => format!("wake={wake_word} -> skill:{sk}"),
                    None => format!("wake={wake_word}"),
                };
                let _ = self.sse_tx.send(SseEvent::PreemptEvent {
                    device_id: device_id.clone(),
                    stage: "wake_detected".to_string(),
                    dialog_id: String::new(),
                    namespace: "XaVoice".to_string(),
                    name: "WakeWord".to_string(),
                    detail,
                });
                if let Some(backend) = self.devices.get_backend(&device_id) {
                    tokio::spawn(async move {
                        let _ = backend
                            .set_indicator(xa_agent_protocol::IndicatorState::Listening)
                            .await;
                        play_chime_pcm(backend, synthesize_wake_chime_pcm()).await;
                    });
                }
            }
            Ok(VoiceEngineInbound::ListenEnded {
                device_id,
                reason,
                wake_word,
            }) => {
                info!(%device_id, %reason, ?wake_word, "xa-voice listen window ended");
                if let Some(backend) = self.devices.get_backend(&device_id) {
                    tokio::spawn(async move {
                        if reason == "captured" {
                            let _ = backend
                                .set_indicator(xa_agent_protocol::IndicatorState::Thinking)
                                .await;
                        } else {
                            play_chime_pcm(backend.clone(), synthesize_exit_chime_pcm()).await;
                            let _ = backend
                                .set_indicator(xa_agent_protocol::IndicatorState::Idle)
                                .await;
                        }
                    });
                }
            }
            Ok(VoiceEngineInbound::Transcript {
                device_id,
                dialog_id,
                text,
                wake_word,
                target_skill,
            }) => {
                let dlg = if dialog_id.trim().is_empty() {
                    format!("xv-{}", Uuid::new_v4())
                } else {
                    dialog_id
                };
                info!(%device_id, dialog_id = %dlg, %text, ?wake_word, ?target_skill, "xa-voice transcript received");
                let _ = self.backend_event_tx.send(BackendEvent::VoiceCommand {
                    device_id,
                    dialog_id: dlg,
                    text,
                    voiceprint_name: String::new(),
                    wake_word,
                    target_skill,
                });
            }
            Err(err) => {
                warn!(error = %err, "ignoring malformed xa-voice message");
            }
        }
    }
}

impl crate::audio_bus::AudioConsumer for VoiceEngineBridge {
    fn name(&self) -> &'static str {
        "voice_engine"
    }

    fn on_uplink_start(&self, device_id: &str, stream: crate::audio_bus::AudioStreamKey) {
        VoiceEngineBridge::on_uplink_start(
            self,
            device_id.to_string(),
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
        stream: crate::audio_bus::AudioStreamKey,
        _sequence: u64,
        pcm: &[u8],
    ) {
        VoiceEngineBridge::on_uplink_frame(self, device_id, stream, pcm);
    }

    fn on_uplink_stop(&self, device_id: &str, stream: crate::audio_bus::AudioStreamKey) {
        VoiceEngineBridge::on_uplink_stop(self, device_id, stream);
    }

    fn on_device_disconnected(&self, device_id: &str, connection: xa_backend::ConnectionId) {
        VoiceEngineBridge::on_device_disconnected(self, device_id, connection);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_uplink_binary_frame_compactly() {
        let frame = encode_uplink_frame("lx06-1", 1005, &[1, 2, 3, 4]);
        assert_eq!(&frame[0..2], &(6u16).to_be_bytes());
        assert_eq!(&frame[2..8], b"lx06-1");
        assert_eq!(&frame[8..12], &(1005u32).to_be_bytes());
        assert_eq!(&frame[12..], &[1, 2, 3, 4]);
    }

    #[test]
    fn synthesizes_valid_16khz_wake_chime_pcm() {
        let pcm = synthesize_wake_chime_pcm();
        // 180ms @ 16000Hz * 2 bytes = 5760 bytes
        assert_eq!(pcm.len(), 5760);
    }
}

/// Synthesizes a pleasant 180ms ascending two-tone chime (C5 523Hz -> E5 659Hz, 16kHz S16_LE mono).
fn synthesize_wake_chime_pcm() -> Vec<u8> {
    synthesize_two_tone_pcm(523.25_f32, 659.25_f32, 1440, 11_000.0)
}

/// Synthesizes a gentle 160ms descending two-tone exit chime (E5 659Hz -> C5 523Hz, 16kHz S16_LE mono).
fn synthesize_exit_chime_pcm() -> Vec<u8> {
    synthesize_two_tone_pcm(659.25_f32, 523.25_f32, 1280, 6_500.0)
}

fn synthesize_two_tone_pcm(f1: f32, f2: f32, tone_samples: usize, amp: f32) -> Vec<u8> {
    const SAMPLE_RATE: f32 = 16_000.0;
    let freqs = [f1, f2];
    let mut pcm = Vec::with_capacity(tone_samples * freqs.len() * 2);

    for freq in freqs {
        for i in 0..tone_samples {
            let t = i as f32 / SAMPLE_RATE;
            // Smooth raised-cosine fade-in/out envelope to avoid clicks
            let env = 0.5
                * (1.0 - (2.0 * std::f32::consts::PI * (i as f32) / (tone_samples as f32)).cos());
            let sample = ((2.0 * std::f32::consts::PI * freq * t).sin() * env * amp)
                .clamp(-32767.0, 32767.0) as i16;
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
    }
    pcm
}

async fn play_chime_pcm(backend: Arc<dyn xa_backend::SpeakerBackend>, pcm: Vec<u8>) {
    let params = xa_backend::PcmStreamParams {
        sample_rate: 16_000,
        channels: 1,
        format: "S16_LE".to_string(),
        meta: xa_agent_protocol::RoutingMeta {
            dialog_id: None,
            playback_id: None,
            priority: xa_skill_protocol::priority::VOICE,
        },
        interrupt_first: false,
    };
    match backend.open_pcm_stream(params).await {
        Ok(mut stream) => {
            if let Err(err) = stream.write_chunk(pcm).await {
                debug!(error = %err, "failed to write chime PCM");
            }
            let _ = stream.finish().await;
        }
        Err(err) => {
            debug!(error = %err, "failed to open PCM stream for chime");
        }
    }
}
