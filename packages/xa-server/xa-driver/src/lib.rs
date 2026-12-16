pub mod cloud;
pub mod enhanced;

use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::mpsc;
use xa_protocol::skill::DriverMode;
use xa_protocol::{
    DeviceInfo, DialogPhase, InterruptMode, PcmFrame, PlaybackAction, PlaybackEvent,
    PlaybackStatus, RoutingMeta, ServerMessage,
};

pub use cloud::{
    QrLoginSession, QrPollOutcome, XiaomiCloudClient, XiaomiCloudCredentials, XiaomiCloudDevice,
    XiaomiCloudDriver,
};
pub use enhanced::{EnhancedConfig, EnhancedDriver};

#[derive(Debug, Error)]
pub enum DriverError {
    #[error("device `{0}` is offline")]
    Offline(String),
    #[error("command timed out after {0}ms")]
    Timeout(u64),
    #[error("agent rejected command: {0}")]
    CommandFailed(String),
    #[error("capability unsupported by this driver: {0}")]
    Unsupported(String),
    #[error("transport error: {0}")]
    Transport(String),
}

pub type DriverResult<T> = Result<T, DriverError>;

#[derive(Debug, Clone)]
pub enum DriverEvent {
    Connected {
        device_id: String,
        info: DeviceInfo,
    },
    Disconnected {
        device_id: String,
    },
    VoiceCommand {
        device_id: String,
        dialog_id: String,
        text: String,
        voiceprint_name: String,
        wake_word: Option<String>,
        target_skill: Option<String>,
    },
    PlaybackState {
        device_id: String,
        status: PlaybackStatus,
        event: PlaybackEvent,
        position_ms: Option<u64>,
        duration_ms: Option<u64>,
    },
    DialogEvent {
        device_id: String,
        dialog_id: String,
        phase: DialogPhase,
        is_factory: bool,
        estimated_tts_ms: Option<u64>,
    },
    FactoryMediaStarted {
        device_id: String,
        dialog_id: String,
    },
    PreemptEvent {
        device_id: String,
        stage: String,
        dialog_id: String,
        namespace: String,
        name: String,
        detail: String,
    },
    InputProviderStatus {
        device_id: String,
        requested: String,
        active: String,
        detail: String,
    },
    AudioUplinkStart {
        device_id: String,
        stream_id: u32,
        sample_rate: u32,
        channels: u8,
        format: String,
        s32_shift: u8,
    },
    AudioUplinkFrame {
        device_id: String,
        stream_id: u32,
        payload: Vec<u8>,
    },
    AudioUplinkStop {
        device_id: String,
        stream_id: u32,
    },
}

#[derive(Debug, Clone)]
pub struct SpeakCmd {
    pub text: String,
    pub meta: RoutingMeta,
    pub interrupt_first: bool,
}

#[derive(Debug, Clone)]
pub struct PlayUrlCmd {
    pub url: String,
    pub meta: RoutingMeta,
    pub interrupt_first: bool,
    pub seek_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct PcmStreamParams {
    pub sample_rate: u32,
    pub channels: u8,
    pub format: String,
    pub meta: RoutingMeta,
    pub interrupt_first: bool,
}

#[derive(Debug)]
pub(crate) enum OutboundFrame {
    Text(String),
    Binary(Vec<u8>),
}

/// Active PCM audio stream handle writing raw PCM chunks to a speaker driver.
pub struct PcmStreamHandle {
    stream_id: u32,
    out_tx: mpsc::Sender<OutboundFrame>,
    closed: bool,
}

impl PcmStreamHandle {
    pub(crate) fn new(stream_id: u32, out_tx: mpsc::Sender<OutboundFrame>) -> Self {
        Self {
            stream_id,
            out_tx,
            closed: false,
        }
    }

    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    pub async fn write_chunk(&self, pcm_bytes: Vec<u8>) -> DriverResult<()> {
        let encoded = PcmFrame::new(self.stream_id, pcm_bytes).encode();
        self.out_tx
            .send(OutboundFrame::Binary(encoded))
            .await
            .map_err(|_| DriverError::Transport("stream session closed".into()))
    }

    pub async fn finish(mut self) -> DriverResult<()> {
        let env = xa_protocol::Envelope::new(
            ServerMessage::StreamEnd {
                stream_id: self.stream_id,
            },
            xa_protocol::now_ms(),
        );
        let json = serde_json::to_string(&env)
            .map_err(|e| DriverError::Transport(format!("serialize StreamEnd: {e}")))?;
        self.out_tx
            .send(OutboundFrame::Text(json))
            .await
            .map_err(|_| DriverError::Transport("stream session closed".into()))?;
        self.closed = true;
        Ok(())
    }

    pub async fn cancel(mut self) -> DriverResult<()> {
        let env = xa_protocol::Envelope::new(
            ServerMessage::StreamCancel {
                stream_id: self.stream_id,
            },
            xa_protocol::now_ms(),
        );
        let json = serde_json::to_string(&env)
            .map_err(|e| DriverError::Transport(format!("serialize StreamCancel: {e}")))?;
        self.out_tx
            .send(OutboundFrame::Text(json))
            .await
            .map_err(|_| DriverError::Transport("stream session closed".into()))?;
        self.closed = true;
        Ok(())
    }
}

impl Drop for PcmStreamHandle {
    fn drop(&mut self) {
        if !self.closed {
            let env = xa_protocol::Envelope::new(
                ServerMessage::StreamCancel {
                    stream_id: self.stream_id,
                },
                xa_protocol::now_ms(),
            );
            if let Ok(json) = serde_json::to_string(&env) {
                if let Err(mpsc::error::TrySendError::Full(frame)) =
                    self.out_tx.try_send(OutboundFrame::Text(json))
                {
                    let tx = self.out_tx.clone();
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn(async move {
                            let _ = tx.send(frame).await;
                        });
                    }
                }
            }
        }
    }
}

#[async_trait]
pub trait SpeakerDriver: Send + Sync {
    fn device_id(&self) -> &str;
    fn mode(&self) -> DriverMode;
    fn is_online(&self) -> bool;
    fn device_info(&self) -> Option<DeviceInfo>;
    fn playback_status(&self) -> PlaybackStatus;
    fn volume(&self) -> Option<u8> {
        None
    }

    async fn speak(&self, cmd: SpeakCmd) -> DriverResult<()>;
    async fn play_url(&self, cmd: PlayUrlCmd) -> DriverResult<()>;
    async fn interrupt(
        &self,
        dialog_id: Option<String>,
        mode: InterruptMode,
    ) -> DriverResult<()>;
    async fn playback_ctrl(&self, action: PlaybackAction) -> DriverResult<()>;
    async fn send_wol(&self, mac: &str, broadcast: &str, port: u16) -> DriverResult<()>;
    async fn open_pcm_stream(&self, params: PcmStreamParams) -> DriverResult<PcmStreamHandle>;
    async fn sync_voice_triggers(
        &self,
        _keywords: Vec<String>,
        _regex: Vec<String>,
    ) -> DriverResult<()> {
        Ok(())
    }
    async fn set_voice_capture(&self, _active: bool) -> DriverResult<()> {
        Ok(())
    }
    async fn reopen_mic(&self) -> DriverResult<()> {
        Ok(())
    }
    async fn dialog_claimed(&self, _dialog_id: String) -> DriverResult<()> {
        Ok(())
    }
    async fn dialog_finished(&self, _dialog_id: String, _handled: bool) -> DriverResult<()> {
        Ok(())
    }
    async fn set_input_provider(
        &self,
        _provider_id: String,
        _params: serde_json::Value,
    ) -> DriverResult<()> {
        Ok(())
    }
    async fn set_indicator(&self, _state: xa_protocol::IndicatorState) -> DriverResult<()> {
        Ok(())
    }
    async fn self_update(
        &self,
        _url: String,
        _sha256: Option<String>,
        _version: Option<String>,
    ) -> DriverResult<()> {
        Err(DriverError::Unsupported(
            "self_update is only supported by enhanced drivers".into(),
        ))
    }
    async fn enter_standby(&self) -> DriverResult<()> {
        Ok(())
    }
    fn shutdown(&self);
}
