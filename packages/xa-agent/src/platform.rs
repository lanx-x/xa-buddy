use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use tokio::sync::{Mutex, broadcast};
use tracing::{info, warn};
use xa_protocol::{
    AgentMessage, DeviceInfo, InputProviderDesc, InterruptMode, OutputCapability, PlaybackStatus,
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
    async fn device_info(&self, ws_port: u16, id_override: Option<&str>) -> DeviceInfo;
    fn voice_inputs(&self) -> Vec<Arc<dyn VoiceInput>>;
    fn default_input_id(&self) -> &'static str;
    fn audio_output(&self) -> Arc<dyn AudioOutput>;
    fn media_control(&self) -> Arc<dyn MediaControl>;
    /// Optional hardware indicator / media-ducking hook for dialog states (LED ring, etc.).
    async fn set_indicator(&self, _state: xa_protocol::IndicatorState) -> Result<()> {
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
}

/// Lightweight hot-switch router managing the currently active `VoiceInput`
/// selected from `SpeakerPlatform::voice_inputs()`.
#[derive(Clone)]
pub struct InputRouter {
    platform: Arc<dyn SpeakerPlatform>,
    sink: InputSink,
    state: Arc<Mutex<RouterState>>,
}

impl InputRouter {
    pub fn new(platform: Arc<dyn SpeakerPlatform>, sink: InputSink) -> Self {
        Self {
            platform,
            sink,
            state: Arc::new(Mutex::new(RouterState::default())),
        }
    }

    fn find_provider(&self, id: &str) -> Option<Arc<dyn VoiceInput>> {
        self.platform
            .voice_inputs()
            .into_iter()
            .find(|p| p.descriptor().id == id)
    }

    /// Hot-switches to `provider_id` (stopping any previous input first).
    /// If the requested provider fails to start and a fallback input exists,
    /// gracefully falls back so the speaker never becomes deaf.
    pub async fn switch_to(
        &self,
        provider_id: &str,
        params: serde_json::Value,
    ) -> Result<(String, String)> {
        let target = self
            .find_provider(provider_id)
            .ok_or_else(|| anyhow::anyhow!("unsupported input provider `{provider_id}`"))?;

        let (prev, cached_kw, cached_re) = {
            let mut st = self.state.lock().await;
            st.requested_id = provider_id.to_string();
            (
                st.active.take(),
                st.cached_keywords.clone(),
                st.cached_regex.clone(),
            )
        };

        if let Some(old) = prev {
            if let Err(err) = old.stop().await {
                warn!(
                    prev = %old.descriptor().id,
                    error = %err,
                    "error stopping previous voice input provider"
                );
            }
        }

        let (chosen, active_id, detail) = match target.start(self.sink.clone(), params.clone()).await
        {
            Ok(detail) => (Some(target), provider_id.to_string(), detail),
            Err(primary_err) => {
                warn!(
                    requested = %provider_id,
                    error = %primary_err,
                    "failed to start requested input provider; attempting fallback"
                );
                let fallback = self
                    .platform
                    .voice_inputs()
                    .into_iter()
                    .find(|p| p.descriptor().id != provider_id);
                if let Some(fb) = fallback {
                    let fb_id = fb.descriptor().id;
                    match fb.start(self.sink.clone(), serde_json::Value::Null).await {
                        Ok(fb_detail) => (
                            Some(fb),
                            fb_id,
                            format!("fallback ({primary_err}); {fb_detail}"),
                        ),
                        Err(fb_err) => {
                            return Err(anyhow::anyhow!(
                                "primary `{provider_id}` failed ({primary_err}); fallback failed ({fb_err})"
                            ));
                        }
                    }
                } else {
                    return Err(primary_err);
                }
            }
        };

        if let Some(ref active_input) = chosen {
            if !cached_kw.is_empty() || !cached_re.is_empty() {
                active_input
                    .on_dialog_signal(DialogSignal::TriggersUpdated {
                        keywords: &cached_kw,
                        regex: &cached_re,
                    })
                    .await;
            }
        }

        {
            let mut st = self.state.lock().await;
            st.active = chosen;
            st.active_id = active_id.clone();
            st.detail = detail.clone();
        }

        info!(
            requested = %provider_id,
            active = %active_id,
            %detail,
            "voice input provider switched"
        );
        let _ = self.sink.event_tx.send(AgentMessage::InputProviderStatus {
            requested: provider_id.to_string(),
            active: active_id.clone(),
            detail: detail.clone(),
        });
        Ok((active_id, detail))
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

    pub async fn shutdown(&self) {
        let prev = {
            let mut st = self.state.lock().await;
            st.active.take()
        };
        if let Some(input) = prev {
            let _ = input.stop().await;
        }
    }
}
