use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use async_trait::async_trait;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use xa_agent_protocol::{
    AgentMessage, DeviceInfo, InterruptMode, OutputCapability, PcmFrame, PlaybackStatus,
    SpeakerCapabilities,
};

use crate::config::AgentConfig;
use crate::executor::{PcmStreamManager, SpeakerExecutor};
use crate::platform::{
    AudioOutput, InputKind, InputProviderDesc, InputSink, MediaControl, SpeakerPlatform, VoiceInput,
};

static NEXT_UPLINK_STREAM_ID: AtomicU32 = AtomicU32::new(1000);

struct UplinkTask {
    stream_id: u32,
    stop_tx: watch::Sender<bool>,
    handle: Option<JoinHandle<Result<()>>>,
    failure: Option<String>,
    sink: InputSink,
}

/// Universal ALSA PCM microphone uplink (`arecord` -> WS Binary -> `xa-server` -> `xa-voice`).
/// Reusable by BOTH `GenericLinuxPlatform` and `XiaomiPlatform` (composition!).
pub struct AlsaUplinkInput {
    default_capture_device: String,
    default_sample_rate: u32,
    default_channels: u8,
    default_format: String,
    default_s32_shift: u8,
    task: Mutex<Option<UplinkTask>>,
}

impl AlsaUplinkInput {
    pub fn new(default_capture_device: impl Into<String>) -> Self {
        Self::with_defaults(default_capture_device, 16_000, 1, "S16_LE", 0)
    }

    pub fn with_defaults(
        capture_device: impl Into<String>,
        sample_rate: u32,
        channels: u8,
        format: impl Into<String>,
        s32_shift: u8,
    ) -> Self {
        Self {
            default_capture_device: capture_device.into(),
            default_sample_rate: sample_rate,
            default_channels: channels,
            default_format: format.into(),
            default_s32_shift: s32_shift,
            task: Mutex::new(None),
        }
    }
}

pub fn uplink_chunk_bytes(sample_rate: u32, channels: u8, format: &str, frame_ms: u32) -> usize {
    let bytes_per_sample: usize = match format {
        "U8" => 1,
        "S16_LE" | "S16_BE" => 2,
        "S24_3LE" => 3,
        "S24_LE" | "S32_LE" | "FLOAT_LE" => 4,
        _ => 2,
    };
    let samples = ((sample_rate as u64) * (frame_ms as u64) / 1000).max(160) as usize;
    samples * (channels.max(1) as usize) * bytes_per_sample
}

#[async_trait]
impl VoiceInput for AlsaUplinkInput {
    fn descriptor(&self) -> InputProviderDesc {
        InputProviderDesc {
            id: "pcm_uplink".to_string(),
            kind: InputKind::AudioStream,
        }
    }

    async fn start(&self, sink: InputSink, params: serde_json::Value) -> Result<String> {
        self.stop().await?;

        let capture_device = params
            .get("capture_device")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.default_capture_device)
            .to_string();
        let sample_rate = params
            .get("sample_rate")
            .and_then(|v| v.as_u64())
            .map(|v| (v as u32).clamp(8_000, 48_000))
            .unwrap_or(self.default_sample_rate);
        let channels = params
            .get("channels")
            .and_then(|v| v.as_u64())
            .map(|v| (v as u8).clamp(1, 8))
            .unwrap_or(self.default_channels);
        let format = params
            .get("format")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.default_format)
            .to_string();
        let s32_shift = params
            .get("s32_shift")
            .and_then(|v| v.as_u64())
            .map(|v| (v as u8).min(24))
            .unwrap_or(self.default_s32_shift);

        let stream_id = NEXT_UPLINK_STREAM_ID.fetch_add(1, Ordering::Relaxed);
        let chunk_bytes = uplink_chunk_bytes(sample_rate, channels, &format, 20);

        let _ = sink.event_tx.send(AgentMessage::AudioUplinkStart {
            stream_id,
            sample_rate,
            channels,
            format: format.clone(),
            s32_shift,
        });

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let dev_clone = capture_device.clone();
        let fmt_clone = format.clone();
        let sink_clone = sink.clone();

        let handle = tokio::spawn(async move {
            let rate_str = sample_rate.to_string();
            let ch_str = channels.to_string();
            loop {
                if *stop_rx.borrow() {
                    return Ok(());
                }
                let mut cmd = Command::new("arecord");
                cmd.args([
                    "-q", "-t", "raw", "-D", &dev_clone, "-f", &fmt_clone, "-r", &rate_str, "-c",
                    &ch_str, "-",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);

                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(err) => {
                        warn!(
                            device = %dev_clone,
                            error = %err,
                            "failed to spawn arecord for PCM uplink; retrying in 3s"
                        );
                        tokio::select! {
                            _ = stop_rx.changed() => {
                                if *stop_rx.borrow() { return Ok(()); }
                            }
                            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                        }
                        continue;
                    }
                };

                let Some(mut stdout) = child.stdout.take() else {
                    child
                        .kill()
                        .await
                        .map_err(|err| anyhow::anyhow!("failed to kill arecord without stdout: {err}"))?;
                    return Ok(());
                };

                info!(
                    stream_id,
                    device = %dev_clone,
                    sample_rate,
                    channels,
                    format = %fmt_clone,
                    chunk_bytes,
                    "arecord PCM uplink streaming started"
                );

                let mut buf = vec![0u8; chunk_bytes];
                let mut filled = 0usize;
                loop {
                    tokio::select! {
                        biased;
                        _ = stop_rx.changed() => {
                            if *stop_rx.borrow() {
                                child
                                    .kill()
                                    .await
                                    .map_err(|err| anyhow::anyhow!("failed to stop arecord: {err}"))?;
                                return Ok(());
                            }
                        }
                        read_res = stdout.read(&mut buf[filled..]) => {
                            match read_res {
                                Ok(0) => {
                                    debug!(stream_id, "arecord stdout EOF; restarting");
                                    break;
                                }
                                Ok(n) => {
                                    filled += n;
                                    if filled >= chunk_bytes {
                                        let encoded = PcmFrame::new(stream_id, buf[..filled].to_vec()).encode();
                                        let _ = sink_clone.audio_uplink_tx.send(encoded);
                                        filled = 0;
                                    }
                                }
                                Err(err) => {
                                    warn!(stream_id, error = %err, "arecord read error; restarting");
                                    break;
                                }
                            }
                        }
                    }
                }

                child
                    .kill()
                    .await
                    .map_err(|err| anyhow::anyhow!("failed to stop arecord after EOF: {err}"))?;
                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() { return Ok(()); }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        });

        *self.task.lock().await = Some(UplinkTask {
            stream_id,
            stop_tx,
            handle: Some(handle),
            failure: None,
            sink,
        });

        Ok(format!(
            "arecord streaming ({capture_device} {sample_rate}Hz {channels}ch {format})"
        ))
    }

    async fn stop(&self) -> Result<()> {
        let mut task = self.task.lock().await;
        let Some(current) = task.as_mut() else {
            return Ok(());
        };
        if let Some(err) = current.failure.clone() {
            bail!("arecord stream previously failed to stop: {err}");
        }
        let Some(handle) = current.handle.take() else {
            bail!("arecord stream has no running task handle");
        };
        let _ = current.stop_tx.send(true);
        let result = handle.await;
        let outcome = match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(format!("arecord stream stop failed: {err:#}")),
            Err(err) => Err(format!("arecord task stopped abnormally: {err}")),
        };
        match outcome {
            Ok(()) => {
                let finished = task
                    .take()
                    .expect("task entry checked above and still present");
                let _ = finished.sink.event_tx.send(AgentMessage::AudioUplinkStop {
                    stream_id: finished.stream_id,
                });
                info!(stream_id = finished.stream_id, "arecord PCM uplink stopped");
                Ok(())
            }
            Err(message) => {
                // Retain the resource record in a failed state: a later retry
                // must not report success while the capture child may survive.
                if let Some(current) = task.as_mut() {
                    current.failure = Some(message.clone());
                }
                bail!(message)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_20ms_uplink_chunk_bytes() {
        // LX06 16kHz 4ch S32_LE @ 20ms = 320 * 4 * 4 = 5120 bytes
        assert_eq!(uplink_chunk_bytes(16_000, 4, "S32_LE", 20), 5120);
        // Generic 16kHz 1ch S16_LE @ 20ms = 320 * 1 * 2 = 640 bytes
        assert_eq!(uplink_chunk_bytes(16_000, 1, "S16_LE", 20), 640);
    }
}

pub struct GenericAlsaOutput {
    pcm_streams: PcmStreamManager,
}

impl GenericAlsaOutput {
    pub fn new(alsa_device: Option<String>) -> Self {
        Self {
            pcm_streams: PcmStreamManager::new(alsa_device),
        }
    }
}

#[async_trait]
impl AudioOutput for GenericAlsaOutput {
    fn capabilities(&self) -> Vec<OutputCapability> {
        vec![OutputCapability::PcmStream]
    }

    fn pcm_streams(&self) -> &PcmStreamManager {
        &self.pcm_streams
    }

    async fn stop_all(&self, _dialog_id: Option<&str>, _mode: InterruptMode) -> Result<()> {
        self.pcm_streams.cancel_all().await;
        Ok(())
    }
}

pub struct GenericMediaControl;

#[async_trait]
impl MediaControl for GenericMediaControl {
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

pub struct GenericLinuxPlatform {
    uplink: Arc<AlsaUplinkInput>,
    output: Arc<GenericAlsaOutput>,
    media: Arc<GenericMediaControl>,
    executor: SpeakerExecutor,
}

impl GenericLinuxPlatform {
    pub fn new(config: &AgentConfig) -> Self {
        Self {
            uplink: Arc::new(AlsaUplinkInput::new("default")),
            output: Arc::new(GenericAlsaOutput::new(config.playback.alsa_device.clone())),
            media: Arc::new(GenericMediaControl),
            executor: SpeakerExecutor::new(),
        }
    }
}

#[async_trait]
impl SpeakerPlatform for GenericLinuxPlatform {
    fn vendor(&self) -> &'static str {
        "generic"
    }

    async fn device_info(&self, id_override: Option<&str>) -> DeviceInfo {
        let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "linux-speaker".to_string());
        let device_id = id_override
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("generic-{}", hostname.to_lowercase()));

        let speaker_caps = SpeakerCapabilities {
            reopen_mic: false,
            capture_all: false,
            send_udp: true,
            outputs: self.output.capabilities(),
            native_tts: None,
            audio_session: Some(xa_agent_protocol::AudioSessionCapability {
                duplex: xa_agent_protocol::AudioDuplex::Half,
                echo_reference: false,
            }),
        };

        DeviceInfo {
            device_id,
            vendor: self.vendor().to_string(),
            model: "Generic-Linux".to_string(),
            hostname,

            agent_arch: std::env::consts::ARCH.into(),
            agent_version: env!("XA_AGENT_VERSION").to_string(),
            speaker_caps,
            sn: None,
            firmware_version: None,
            mic_muted: None,
        }
    }

    fn voice_inputs(&self) -> Vec<Arc<dyn VoiceInput>> {
        vec![self.uplink.clone()]
    }

    fn default_input_id(&self) -> &'static str {
        "pcm_uplink"
    }

    fn audio_output(&self) -> Arc<dyn AudioOutput> {
        self.output.clone()
    }

    fn media_control(&self) -> Arc<dyn MediaControl> {
        self.media.clone()
    }

    async fn self_update(
        &self,
        url: &str,
        expected_sha256: Option<&str>,
    ) -> Result<(PathBuf, PathBuf)> {
        self.executor.self_update(url, expected_sha256).await
    }
}
