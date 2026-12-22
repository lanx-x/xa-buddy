use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{oneshot, watch, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use xa_agent_protocol::{
    AgentMessage, DeviceInfo, EchoReferenceSpec, InterruptMode, OutputCapability, PcmFrame,
    PlaybackStatus, SpeakerCapabilities, ECHO_REF_CHANNELS, ECHO_REF_FORMAT, ECHO_REF_SAMPLE_RATE,
};

#[cfg(any(target_os = "linux", test))]
use crate::audio_profile::EchoRefProfile;
use crate::audio_profile::{AlsaCaptureProfile, AlsaEchoRefConfig, AudioProfile};
use crate::config::AgentConfig;
use crate::executor::{PcmStreamManager, SpeakerExecutor};
use crate::platform::{
    AudioOutput, InputKind, InputProviderDesc, InputSink, MediaControl, SpeakerPlatform, VoiceInput,
};

static NEXT_UPLINK_STREAM_ID: AtomicU32 = AtomicU32::new(1000);
const ALSA_STOP_TIMEOUT: Duration = Duration::from_secs(3);

fn encode_active_stream(stream_id: u32, echo_ref: bool) -> u64 {
    ((u64::from(stream_id)) << 1) | u64::from(echo_ref)
}

fn decode_active_stream(raw: u64) -> Option<(u32, bool)> {
    if raw == 0 {
        None
    } else {
        Some(((raw >> 1) as u32, (raw & 1) != 0))
    }
}

struct StoppedSignalGuard {
    tx: watch::Sender<bool>,
}

impl Drop for StoppedSignalGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(true);
    }
}

struct UplinkTask {
    stream_id: u32,
    stop_tx: watch::Sender<bool>,
    stopped_rx: watch::Receiver<bool>,
    child_pid: Arc<AtomicU32>,
    handle: JoinHandle<()>,
    started: Arc<AtomicBool>,
    sink: InputSink,
}

pub(crate) async fn kill_and_reap(child: &mut tokio::process::Child, child_pid: &AtomicU32) -> bool {
    let _ = child.kill().await;
    match tokio::time::timeout(Duration::from_secs(1), child.wait()).await {
        Ok(Ok(_)) => {
            child_pid.store(0, Ordering::Release);
            true
        }
        _ => false,
    }
}

#[cfg(unix)]
pub(crate) async fn force_kill_and_verify_dead(pid: u32) -> bool {
    let pid_str = pid.to_string();
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        Command::new("kill")
            .args(["-9", &pid_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    #[cfg(target_os = "linux")]
    if std::path::Path::new("/proc").is_dir() {
        match std::fs::symlink_metadata(format!("/proc/{pid}")) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
            _ => {}
        }
    }
    match tokio::time::timeout(
        Duration::from_secs(1),
        Command::new("kill")
            .args(["-0", &pid_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    {
        Ok(Ok(out)) if !out.status.success() => {
            let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
            // Only confirm exit on ESRCH ("no such process"); permission errors
            // or missing `kill` must not release hardware ownership.
            stderr.contains("no such process") || stderr.contains("esrch")
        }
        _ => false,
    }
}

#[cfg(not(unix))]
pub(crate) async fn force_kill_and_verify_dead(_pid: u32) -> bool {
    true
}

async fn wait_watch_true(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

/// 23-tap symmetric windowed-sinc low-pass FIR (cutoff ~7.2 kHz @ 48 kHz) used
/// for 3:1 decimation to 16 kHz. Identical linear phase on mic and reference
/// preserves acoustic delay alignment for server-side AEC3.
const FIR_48K_TO_16K_TAPS: [f32; 23] = [
    -0.0018747, 0.0, 0.0043827, 0.0090439, 0.0049076, -0.0148117, -0.0385822, -0.0342293,
    0.0276088, 0.1404473, 0.2529632, 0.3002890, 0.2529632, 0.1404473, 0.0276088, -0.0342293,
    -0.0385822, -0.0148117, 0.0049076, 0.0090439, 0.0043827, 0.0, -0.0018747,
];

struct StereoDecimator3x {
    mic_ring: [f32; 23],
    ref_ring: [f32; 23],
    pos: usize,
    phase: u8,
}

impl StereoDecimator3x {
    fn new() -> Self {
        Self {
            mic_ring: [0.0; 23],
            ref_ring: [0.0; 23],
            pos: 0,
            phase: 0,
        }
    }

    fn reset(&mut self) {
        self.mic_ring = [0.0; 23];
        self.ref_ring = [0.0; 23];
        self.pos = 0;
        self.phase = 0;
    }

    #[inline]
    fn push(&mut self, mic: i16, reference: i16, out: &mut Vec<u8>) {
        self.mic_ring[self.pos] = f32::from(mic);
        self.ref_ring[self.pos] = f32::from(reference);
        let emit = self.phase == 0;
        self.phase = (self.phase + 1) % 3;
        if emit {
            let mut acc_m = 0.0f32;
            let mut acc_r = 0.0f32;
            let mut idx = self.pos;
            for &tap in &FIR_48K_TO_16K_TAPS {
                acc_m += tap * self.mic_ring[idx];
                acc_r += tap * self.ref_ring[idx];
                idx = if idx == 0 { 22 } else { idx - 1 };
            }
            let m_i16 = acc_m.round().clamp(-32768.0, 32767.0) as i16;
            let r_i16 = acc_r.round().clamp(-32768.0, 32767.0) as i16;
            out.extend_from_slice(&m_i16.to_le_bytes());
            out.extend_from_slice(&r_i16.to_le_bytes());
        }
        self.pos = (self.pos + 1) % 23;
    }
}

pub(crate) struct EchoRefPacker {
    channels: usize,
    bytes_per_sample: usize,
    is_s32: bool,
    s32_shift: u32,
    mic_channel: usize,
    ref_channel: usize,
    decimator: Option<StereoDecimator3x>,
}

impl EchoRefPacker {
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn from_profile(profile: &EchoRefProfile) -> Result<Self> {
        Self::new(
            profile.capture.sample_rate,
            profile.capture.channels,
            &profile.capture.format.to_ascii_uppercase(),
            profile.capture.s32_shift,
            profile.config,
        )
    }

    pub(crate) fn new(
        sample_rate: u32,
        channels: u8,
        format: &str,
        s32_shift: u8,
        cfg: AlsaEchoRefConfig,
    ) -> Result<Self> {
        if cfg.output_sample_rate != ECHO_REF_SAMPLE_RATE {
            bail!(
                "echo reference wire contract requires output_sample_rate={ECHO_REF_SAMPLE_RATE}Hz, got {}Hz",
                cfg.output_sample_rate
            );
        }
        if cfg.mic_channel >= channels
            || cfg.reference_channel >= channels
            || cfg.mic_channel == cfg.reference_channel
        {
            bail!(
                "invalid echo reference channels ({}, {}) for {channels}ch ALSA capture",
                cfg.mic_channel,
                cfg.reference_channel
            );
        }
        let (bytes_per_sample, is_s32) = match format {
            "S16_LE" => (2usize, false),
            "S32_LE" => (4usize, true),
            other => bail!("echo reference ALSA capture requires S16_LE or S32_LE, got {other}"),
        };
        let decimator = if sample_rate == ECHO_REF_SAMPLE_RATE {
            None
        } else if sample_rate == 48_000 {
            Some(StereoDecimator3x::new())
        } else {
            bail!(
                "unsupported echo reference decimation {sample_rate}Hz -> {ECHO_REF_SAMPLE_RATE}Hz"
            );
        };
        Ok(Self {
            channels: channels as usize,
            bytes_per_sample,
            is_s32,
            s32_shift: s32_shift.min(24) as u32,
            mic_channel: cfg.mic_channel as usize,
            ref_channel: cfg.reference_channel as usize,
            decimator,
        })
    }

    pub(crate) fn reset(&mut self) {
        if let Some(dec) = &mut self.decimator {
            dec.reset();
        }
    }

    pub(crate) fn pack_chunk(&mut self, raw: &[u8]) -> Vec<u8> {
        let frame_bytes = self.channels * self.bytes_per_sample;
        let frames = raw.len() / frame_bytes;
        let out_frames = if self.decimator.is_some() {
            frames / 3 + 1
        } else {
            frames
        };
        let mut out = Vec::with_capacity(out_frames * 4);
        let mic_off = self.mic_channel * self.bytes_per_sample;
        let ref_off = self.ref_channel * self.bytes_per_sample;
        for frame in raw.chunks_exact(frame_bytes) {
            let mic = self.read_sample(&frame[mic_off..mic_off + self.bytes_per_sample]);
            let reference = self.read_sample(&frame[ref_off..ref_off + self.bytes_per_sample]);
            if let Some(dec) = &mut self.decimator {
                dec.push(mic, reference, &mut out);
            } else {
                out.extend_from_slice(&mic.to_le_bytes());
                out.extend_from_slice(&reference.to_le_bytes());
            }
        }
        out
    }

    #[inline]
    fn read_sample(&self, bytes: &[u8]) -> i16 {
        if self.is_s32 {
            let raw = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            let shifted = if self.s32_shift > 0 {
                raw >> self.s32_shift
            } else {
                raw >> 16
            };
            shifted.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
        } else {
            i16::from_le_bytes([bytes[0], bytes[1]])
        }
    }
}

/// Capture role for a profile-backed `AlsaUplinkInput`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlsaCaptureRole {
    HalfDuplex,
    FullDuplexEchoReference,
}

/// Optional hardware lifecycle observer for a microphone uplink (for example
/// lighting the speaker's microphone-in-use LED while ALSA capture is active).
#[async_trait]
pub trait AlsaCaptureObserver: Send + Sync {
    async fn on_capture_started(&self) {}
    async fn on_capture_stopped(&self) {}
}

/// Universal ALSA PCM microphone uplink (`arecord` -> WS Binary -> `xa-server`).
/// Reusable by BOTH `GenericLinuxPlatform` and `XiaomiPlatform` (composition!).
pub struct AlsaUplinkInput {
    id: &'static str,
    profile: Arc<RwLock<AudioProfile>>,
    role: AlsaCaptureRole,
    observer: Option<Arc<dyn AlsaCaptureObserver>>,
    active_stream: Arc<AtomicU64>,
    task: Mutex<Option<UplinkTask>>,
    #[cfg(test)]
    kill_verifier: Option<Arc<dyn Fn(u32) -> bool + Send + Sync>>,
}

impl AlsaUplinkInput {
    pub fn with_profile(
        id: &'static str,
        profile: Arc<RwLock<AudioProfile>>,
        role: AlsaCaptureRole,
    ) -> Self {
        Self {
            id,
            profile,
            role,
            observer: None,
            active_stream: Arc::new(AtomicU64::new(0)),
            task: Mutex::new(None),
            #[cfg(test)]
            kill_verifier: None,
        }
    }

    #[allow(dead_code)]
    pub fn with_observer(mut self, observer: Arc<dyn AlsaCaptureObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    async fn verify_child_dead(&self, pid: u32) -> bool {
        #[cfg(test)]
        if let Some(verifier) = &self.kill_verifier {
            return verifier(pid);
        }
        force_kill_and_verify_dead(pid).await
    }

    fn resolve_defaults(&self) -> Result<(AlsaCaptureProfile, Option<AlsaEchoRefConfig>)> {
        let guard = self.profile.read().unwrap_or_else(|e| e.into_inner());
        match self.role {
            AlsaCaptureRole::HalfDuplex => Ok((guard.half_duplex.clone(), None)),
            AlsaCaptureRole::FullDuplexEchoReference => match &guard.full_duplex {
                Some(full) => Ok((full.capture.clone(), Some(full.config))),
                None => bail!("当前机型音频配置未启用全双工回声参考采集"),
            },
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
            id: self.id.to_string(),
            kind: InputKind::AudioStream,
        }
    }

    async fn start(&self, sink: InputSink, params: serde_json::Value) -> Result<String> {
        self.stop().await?;

        let (default_capture, echo_ref) = self.resolve_defaults()?;
        let capture_device = params
            .get("capture_device")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or(default_capture.device);
        let sample_rate = params
            .get("sample_rate")
            .and_then(|v| v.as_u64())
            .map(|v| (v as u32).clamp(8_000, 48_000))
            .unwrap_or(default_capture.sample_rate);
        let channels = params
            .get("channels")
            .and_then(|v| v.as_u64())
            .map(|v| (v as u8).clamp(1, 8))
            .unwrap_or(default_capture.channels);
        let format = params
            .get("format")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_ascii_uppercase)
            .unwrap_or(default_capture.format);
        let s32_shift = params
            .get("s32_shift")
            .and_then(|v| v.as_u64())
            .map(|v| (v as u8).min(24))
            .unwrap_or(default_capture.s32_shift);

        let mut packer = match echo_ref {
            Some(cfg) => Some(EchoRefPacker::new(
                sample_rate,
                channels,
                &format,
                s32_shift,
                cfg,
            )?),
            None => None,
        };

        let stream_id = NEXT_UPLINK_STREAM_ID.fetch_add(1, Ordering::Relaxed);
        let chunk_bytes = uplink_chunk_bytes(sample_rate, channels, &format, 20);
        let started = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let (stopped_tx, stopped_rx) = watch::channel(false);
        let child_pid = Arc::new(AtomicU32::new(0));
        let child_pid_worker = child_pid.clone();
        let active_stream_worker = self.active_stream.clone();
        let dev_clone = capture_device.clone();
        let fmt_clone = format.clone();
        let sink_clone = sink.clone();
        let started_clone = started.clone();

        let handle = tokio::spawn(async move {
            let _stopped_guard = StoppedSignalGuard { tx: stopped_tx };
            let rate_str = sample_rate.to_string();
            let ch_str = channels.to_string();
            let mut ready_tx = Some(ready_tx);
            loop {
                if *stop_rx.borrow() {
                    return;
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
                    Ok(c) => {
                        child_pid_worker.store(c.id().unwrap_or(0), Ordering::Release);
                        c
                    }
                    Err(err) => {
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Err(anyhow::anyhow!(
                                "failed to spawn arecord on {dev_clone}: {err}"
                            )));
                            return;
                        }
                        warn!(
                            device = %dev_clone,
                            error = %err,
                            "failed to spawn arecord for PCM uplink; retrying in 3s"
                        );
                        tokio::select! {
                            _ = stop_rx.changed() => {
                                if *stop_rx.borrow() { return; }
                            }
                            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                        }
                        continue;
                    }
                };

                let Some(mut stdout) = child.stdout.take() else {
                    kill_and_reap(&mut child, &child_pid_worker).await;
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Err(anyhow::anyhow!("arecord stdout unavailable")));
                    }
                    return;
                };

                info!(
                    stream_id,
                    device = %dev_clone,
                    sample_rate,
                    channels,
                    format = %fmt_clone,
                    chunk_bytes,
                    echo_ref = echo_ref.is_some(),
                    "arecord PCM uplink streaming started"
                );

                if let Some(p) = &mut packer {
                    p.reset();
                }

                let mut buf = vec![0u8; chunk_bytes];
                let mut filled = 0usize;
                loop {
                    tokio::select! {
                        biased;
                        _ = stop_rx.changed() => {
                            if *stop_rx.borrow() {
                                kill_and_reap(&mut child, &child_pid_worker).await;
                                return;
                            }
                        }
                        read_res = stdout.read(&mut buf[filled..]) => {
                            match read_res {
                                Ok(0) => {
                                    let reaped = kill_and_reap(&mut child, &child_pid_worker).await;
                                    if let Some(tx) = ready_tx.take() {
                                        let _ = tx.send(Err(anyhow::anyhow!(
                                            "arecord exited before producing audio on {dev_clone}"
                                        )));
                                        return;
                                    }
                                    if !reaped {
                                        warn!(
                                            stream_id,
                                            "arecord stdout EOF but process could not be reaped; stopping worker"
                                        );
                                        return;
                                    }
                                    debug!(stream_id, "arecord stdout EOF; restarting");
                                    break;
                                }
                                Ok(n) => {
                                    filled += n;
                                    if filled >= chunk_bytes {
                                        let payload = match (&mut packer, echo_ref) {
                                            (Some(p), Some(cfg)) => {
                                                let packed = p.pack_chunk(&buf[..filled]);
                                                if let Some(tx) = ready_tx.take() {
                                                    started_clone.store(true, Ordering::Release);
                                                    active_stream_worker.store(
                                                        encode_active_stream(stream_id, true),
                                                        Ordering::Release,
                                                    );
                                                    let _ = sink_clone.event_tx.send(
                                                        AgentMessage::AudioUplinkStart {
                                                            stream_id,
                                                            sample_rate: ECHO_REF_SAMPLE_RATE,
                                                            channels: ECHO_REF_CHANNELS,
                                                            format: ECHO_REF_FORMAT.to_string(),
                                                            s32_shift: 0,
                                                            echo_reference: Some(
                                                                EchoReferenceSpec {
                                                                    mic_gain_db: cfg.mic_gain_db,
                                                                    render_gain_db: cfg
                                                                        .render_gain_db,
                                                                },
                                                            ),
                                                        },
                                                    );
                                                    let _ = tx.send(Ok(()));
                                                }
                                                packed
                                            }
                                            _ => {
                                                if let Some(tx) = ready_tx.take() {
                                                    started_clone.store(true, Ordering::Release);
                                                    active_stream_worker.store(
                                                        encode_active_stream(stream_id, false),
                                                        Ordering::Release,
                                                    );
                                                    let _ = sink_clone.event_tx.send(
                                                        AgentMessage::AudioUplinkStart {
                                                            stream_id,
                                                            sample_rate,
                                                            channels,
                                                            format: fmt_clone.clone(),
                                                            s32_shift,
                                                            echo_reference: None,
                                                        },
                                                    );
                                                    let _ = tx.send(Ok(()));
                                                }
                                                buf[..filled].to_vec()
                                            }
                                        };
                                        if !payload.is_empty() {
                                            let encoded = PcmFrame::new(stream_id, payload).encode();
                                            let _ = sink_clone.audio_uplink_tx.send(encoded);
                                        }
                                        filled = 0;
                                    }
                                }
                                Err(err) => {
                                    let reaped = kill_and_reap(&mut child, &child_pid_worker).await;
                                    if let Some(tx) = ready_tx.take() {
                                        let _ = tx.send(Err(anyhow::anyhow!(
                                            "arecord read error on {dev_clone}: {err}"
                                        )));
                                        return;
                                    }
                                    if !reaped {
                                        warn!(
                                            stream_id,
                                            error = %err,
                                            "arecord read error and process could not be reaped; stopping worker"
                                        );
                                        return;
                                    }
                                    warn!(stream_id, error = %err, "arecord read error; restarting");
                                    break;
                                }
                            }
                        }
                    }
                }

                tokio::select! {
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() { return; }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        });

        *self.task.lock().await = Some(UplinkTask {
            stream_id,
            stop_tx,
            stopped_rx,
            child_pid,
            handle,
            started,
            sink,
        });

        let ready = tokio::time::timeout(Duration::from_secs(2), ready_rx)
            .await
            .with_context(|| format!("no ALSA frames from {capture_device} within 2s"))
            .and_then(|res| res.context("ALSA capture task terminated during startup"))
            .and_then(|inner| inner);
        if let Err(err) = ready {
            self.stop()
                .await
                .context(format!("ALSA capture setup failed: {err}"))?;
            return Err(err);
        }
        if let Some(observer) = &self.observer {
            observer.on_capture_started().await;
        }

        if let Some(cfg) = echo_ref {
            Ok(format!(
                "arecord streaming ({capture_device} {sample_rate}Hz {channels}ch {format} -> {}Hz 2ch S16_LE mic={} ref={})",
                cfg.output_sample_rate, cfg.mic_channel, cfg.reference_channel
            ))
        } else {
            Ok(format!(
                "arecord streaming ({capture_device} {sample_rate}Hz {channels}ch {format})"
            ))
        }
    }

    async fn stop(&self) -> Result<()> {
        let mut task = self.task.lock().await;
        let Some(current) = task.as_mut() else {
            self.active_stream.store(0, Ordering::Release);
            return Ok(());
        };
        let _ = current.stop_tx.send(true);
        let mut stopped_rx = current.stopped_rx.clone();

        // Cancellation-safe wait: `UplinkTask` stays registered until BOTH the
        // worker task has exited AND any spawned `arecord` child process is
        // confirmed dead, so dropping this future or failing SIGKILL
        // verification leaves a valid handle for the next retry.
        let exited = tokio::time::timeout(ALSA_STOP_TIMEOUT, wait_watch_true(&mut stopped_rx))
            .await
            .is_ok();
        if !exited {
            current.handle.abort();
            if tokio::time::timeout(Duration::from_millis(500), wait_watch_true(&mut stopped_rx))
                .await
                .is_err()
            {
                bail!("arecord worker task did not terminate after abort; retry stop to recover");
            }
        }

        // Always verify child exit regardless of whether the worker exited on
        // this call or a previous aborted attempt.
        let pid = current.child_pid.load(Ordering::Acquire);
        if pid != 0 {
            if !self.verify_child_dead(pid).await {
                bail!(
                    "arecord process (pid {pid}) failed to exit after SIGKILL; retry stop to recover"
                );
            }
            current.child_pid.store(0, Ordering::Release);
        }

        let finished = task
            .take()
            .expect("task entry checked above and still present");
        self.active_stream.store(0, Ordering::Release);
        let observer = self.observer.clone();
        drop(task);
        let was_started = finished.started.load(Ordering::Acquire);
        if was_started {
            let _ = finished.sink.event_tx.send(AgentMessage::AudioUplinkStop {
                stream_id: finished.stream_id,
            });
        }
        info!(stream_id = finished.stream_id, "arecord PCM uplink stopped");
        if was_started {
            if let Some(observer) = observer {
                observer.on_capture_stopped().await;
            }
        }
        Ok(())
    }

    fn active_uplink_stream(&self) -> Option<(u32, bool)> {
        decode_active_stream(self.active_stream.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_20ms_uplink_chunk_bytes() {
        // LX06 16kHz 4ch S32_LE @ 20ms = 320 * 4 * 4 = 5120 bytes
        assert_eq!(uplink_chunk_bytes(16_000, 4, "S32_LE", 20), 5120);
        // LX06 48kHz 8ch S32_LE @ 20ms = 960 * 8 * 4 = 30720 bytes
        assert_eq!(uplink_chunk_bytes(48_000, 8, "S32_LE", 20), 30720);
        // Generic 16kHz 1ch S16_LE @ 20ms = 320 * 1 * 2 = 640 bytes
        assert_eq!(uplink_chunk_bytes(16_000, 1, "S16_LE", 20), 640);
    }

    #[test]
    fn echo_ref_packer_extracts_and_decimates_48k_8ch_s32_to_16k_stereo_s16() {
        let cfg = AlsaEchoRefConfig {
            mic_channel: 5,
            reference_channel: 6,
            output_sample_rate: 16_000,
            mic_gain_db: 24,
            render_gain_db: 10,
        };
        let mut packer = EchoRefPacker::new(48_000, 8, "S32_LE", 16, cfg).unwrap();

        // 960 frames @ 48 kHz = 20 ms -> 320 frames @ 16 kHz = 1280 bytes.
        // Put DC +1000 on ch5 (mic) and -2000 on ch6 (ref); noise on other channels.
        let mut raw = Vec::with_capacity(960 * 8 * 4);
        for i in 0..960usize {
            for ch in 0..8usize {
                let val: i16 = match ch {
                    5 => 1000,
                    6 => -2000,
                    _ => ((i as i16).wrapping_mul(37)) % 5000,
                };
                raw.extend_from_slice(&(i32::from(val) << 16).to_le_bytes());
            }
        }
        let packed = packer.pack_chunk(&raw);
        assert_eq!(packed.len(), 320 * 4);
        // After filter settles (>8 output frames), mic == 1000 and ref == -2000.
        let tail = &packed[packed.len() - 4..];
        let mic = i16::from_le_bytes([tail[0], tail[1]]);
        let reference = i16::from_le_bytes([tail[2], tail[3]]);
        assert!((mic - 1000).abs() <= 1, "mic={mic}");
        assert!((reference + 2000).abs() <= 1, "ref={reference}");
    }

    #[test]
    fn decimator_attenuates_high_frequency_aliasing_tone() {
        let cfg = AlsaEchoRefConfig {
            mic_channel: 0,
            reference_channel: 1,
            output_sample_rate: 16_000,
            mic_gain_db: 0,
            render_gain_db: 0,
        };
        let mut packer = EchoRefPacker::new(48_000, 2, "S16_LE", 0, cfg).unwrap();
        // 18 kHz tone (above 8 kHz Nyquist of 16 kHz) at full scale 10_000.
        let mut raw = Vec::with_capacity(960 * 4);
        for i in 0..960usize {
            let phase = 2.0 * std::f32::consts::PI * 18_000.0 * (i as f32) / 48_000.0;
            let s = (phase.sin() * 10_000.0) as i16;
            raw.extend_from_slice(&s.to_le_bytes());
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let packed = packer.pack_chunk(&raw);
        // Skip first 10 output samples for FIR startup transient.
        let peak = packed[40..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
            .max()
            .unwrap();
        assert!(peak < 150, "expected >36 dB stopband attenuation, peak={peak}");
    }

    #[test]
    fn echo_ref_packer_enforces_canonical_16k_wire_contract() {
        let mut cfg = AlsaEchoRefConfig {
            mic_channel: 0,
            reference_channel: 1,
            output_sample_rate: 48_000,
            mic_gain_db: 0,
            render_gain_db: 0,
        };
        let err = EchoRefPacker::new(48_000, 2, "S16_LE", 0, cfg)
            .err()
            .expect("non-16kHz output must be rejected")
            .to_string();
        assert!(err.contains("output_sample_rate=16000Hz"), "{err}");

        cfg.output_sample_rate = 16_000;
        let err = EchoRefPacker::new(44_100, 2, "S16_LE", 0, cfg)
            .err()
            .expect("unsupported 44.1kHz -> 16kHz decimation must be rejected")
            .to_string();
        assert!(err.contains("unsupported echo reference decimation"), "{err}");
    }

    #[tokio::test]
    async fn cancelled_alsa_stop_keeps_handle_recoverable_for_retry() {
        let profile = Arc::new(RwLock::new(AudioProfile::portable_default()));
        let input = AlsaUplinkInput::with_profile("pcm_uplink", profile, AlsaCaptureRole::HalfDuplex);
        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel(8);
        let (audio_uplink_tx, _) = tokio::sync::broadcast::channel(8);
        let sink = InputSink {
            event_tx,
            audio_uplink_tx,
            dedup: crate::hook_bridge::SharedDialogDedup::new(),
        };

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let (stopped_tx, stopped_rx) = watch::channel(false);
        let release = Arc::new(tokio::sync::Notify::new());
        let release_worker = release.clone();
        let handle = tokio::spawn(async move {
            let _guard = StoppedSignalGuard { tx: stopped_tx };
            let _ = stop_rx.changed().await;
            release_worker.notified().await;
        });

        input
            .active_stream
            .store(encode_active_stream(1234, true), Ordering::Release);
        *input.task.lock().await = Some(UplinkTask {
            stream_id: 1234,
            stop_tx,
            stopped_rx,
            child_pid: Arc::new(AtomicU32::new(0)),
            handle,
            started: Arc::new(AtomicBool::new(true)),
            sink,
        });
        assert_eq!(input.active_uplink_stream(), Some((1234, true)));

        // Cancel the first stop() future while the worker is still releasing.
        let cancelled = tokio::time::timeout(Duration::from_millis(30), input.stop()).await;
        assert!(cancelled.is_err(), "first stop should be cancelled mid-await");

        // Now allow the worker to finish and retry stop(): must succeed cleanly!
        release.notify_one();
        input.stop().await.expect("retry stop after cancel must succeed");
        assert_eq!(input.active_uplink_stream(), None);
        assert!(matches!(
            event_rx.try_recv(),
            Ok(AgentMessage::AudioUplinkStop { stream_id: 1234 })
        ));
    }

    #[tokio::test]
    async fn stop_retries_keep_failing_while_child_pid_remains_alive_after_worker_exit() {
        let profile = Arc::new(RwLock::new(AudioProfile::portable_default()));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_hook = attempts.clone();
        let mut input =
            AlsaUplinkInput::with_profile("pcm_uplink", profile, AlsaCaptureRole::HalfDuplex);
        // Simulate child surviving the first 2 SIGKILL checks, then exiting on the 3rd.
        input.kill_verifier = Some(Arc::new(move |pid| {
            assert_eq!(pid, 42_424);
            attempts_hook.fetch_add(1, Ordering::SeqCst) >= 2
        }));

        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel(8);
        let (audio_uplink_tx, _) = tokio::sync::broadcast::channel(8);
        let sink = InputSink {
            event_tx,
            audio_uplink_tx,
            dedup: crate::hook_bridge::SharedDialogDedup::new(),
        };

        let (stop_tx, _) = watch::channel(true);
        // Worker has already exited (`stopped_rx == true`), but `child_pid` is still non-zero.
        let (_stopped_tx, stopped_rx) = watch::channel(true);
        let handle = tokio::spawn(async {});
        let _ = tokio::time::sleep(Duration::from_millis(5)).await;

        input
            .active_stream
            .store(encode_active_stream(2345, false), Ordering::Release);
        *input.task.lock().await = Some(UplinkTask {
            stream_id: 2345,
            stop_tx,
            stopped_rx,
            child_pid: Arc::new(AtomicU32::new(42_424)),
            handle,
            started: Arc::new(AtomicBool::new(true)),
            sink,
        });

        // First two stop attempts must fail and must NOT release UplinkTask or emit AudioUplinkStop.
        assert!(input.stop().await.is_err());
        assert!(input.stop().await.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(input.active_uplink_stream(), Some((2345, false)));
        assert!(event_rx.try_recv().is_err());

        // Third attempt observes process exit and cleanly releases ownership.
        input.stop().await.expect("third stop must succeed once child is dead");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(input.active_uplink_stream(), None);
        assert!(matches!(
            event_rx.try_recv(),
            Ok(AgentMessage::AudioUplinkStop { stream_id: 2345 })
        ));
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
        self.pcm_streams.cancel_all().await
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
        let profile = Arc::new(RwLock::new(AudioProfile::resolve(
            "Generic-Linux",
            &config.audio,
        )));
        Self {
            uplink: Arc::new(AlsaUplinkInput::with_profile(
                "pcm_uplink",
                profile,
                AlsaCaptureRole::HalfDuplex,
            )),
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
            volume: None,
            echo_probe: None,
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
