//! Calibration probe for ALSA echo-reference capture profiles.
//!
//! Full-duplex capability is not inferred from the model name alone: on
//! activation we validate the full packing pipeline (`EchoRefPacker`), capture
//! a short target-format window while playing a brief quiet calibration chirp,
//! pack it into the canonical 16 kHz 2-channel `S16_LE` wire format, and verify
//! that the packed reference channel carries real playback energy and correlates
//! with the packed microphone channel. Failures distinguish transient device
//! contention (retryable) from unsupported hardware/profiles (half-duplex).

use std::sync::{Arc, Mutex as StdMutex};

use anyhow::{bail, Context, Result};
#[cfg(target_os = "linux")]
use std::process::Stdio;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicU32;
#[cfg(target_os = "linux")]
use std::time::Duration;

#[cfg(target_os = "linux")]
use anyhow::anyhow;
#[cfg(target_os = "linux")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(target_os = "linux")]
use tokio::process::Command;
#[cfg(target_os = "linux")]
use tokio::sync::oneshot;

use xa_agent_protocol::{EchoProbeSummary, ECHO_REF_SAMPLE_RATE};

use crate::audio_profile::EchoRefProfile;
#[cfg(target_os = "linux")]
use crate::platforms::generic_linux::kill_and_reap;
use crate::platforms::generic_linux::{force_kill_and_verify_dead, EchoRefPacker};

/// Minimum RMS (in converted i16 units) required on the playback reference
/// channel while the calibration tone is playing.
pub const MIN_REFERENCE_RMS: f32 = 20.0;
/// Minimum RMS (in converted i16 units) required on the microphone channel.
pub const MIN_MIC_RMS: f32 = 1.5;
/// Minimum normalized mic/reference correlation across the probe window.
pub const MIN_CORRELATION: f32 = 0.06;

const PROBE_CAPTURE_MS: u64 = 450;
const PROBE_TONE_MS: u64 = 160;
#[cfg(target_os = "linux")]
const PROBE_STARTUP_DELAY_MS: u64 = 40;
#[cfg(target_os = "linux")]
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_ACOUSTIC_LAG_MS: usize = 8;
const TONE_SAMPLE_RATE: u32 = 16_000;
const TONE_AMPLITUDE: f32 = 3000.0;

#[derive(Debug, Clone, PartialEq)]
pub struct EchoProbeReport {
    pub frames: usize,
    pub mic_rms: f32,
    pub reference_rms: f32,
    pub max_correlation: f32,
    pub best_lag_samples: i32,
}

impl EchoProbeReport {
    pub fn to_summary(&self) -> EchoProbeSummary {
        EchoProbeSummary::Passed {
            frames: self.frames,
            mic_rms_x10: (self.mic_rms.max(0.0) * 10.0).round() as u32,
            reference_rms_x10: (self.reference_rms.max(0.0) * 10.0).round() as u32,
            max_correlation_x1000: (self.max_correlation.clamp(0.0, 1.0) * 1000.0).round() as u32,
            best_lag_samples: self.best_lag_samples,
        }
    }
}

/// Categorized failure from running [`probe_echo_reference`].
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug)]
pub enum ProbeError {
    /// Profile, packing pipeline, ALSA format, or acoustic correlation mismatch.
    Unsupported(anyhow::Error),
    /// Transient contention or timeout (e.g. ALSA busy) — safe to retry later
    /// ONLY once all probe subprocesses are confirmed dead.
    Busy(anyhow::Error),
    /// One or more probe subprocesses (`arecord`/`aplay`) could not be confirmed
    /// dead after termination; standby/hardware recovery must retry reaping them.
    RecoveryRequired(anyhow::Error),
}

/// Tracks probe-owned `arecord` and `aplay` subprocess PIDs so timeout or
/// cancellation can never drop ownership without confirming process exit. Any
/// unconfirmed PID remains registered for `cleanup_hardware()` retry.
#[derive(Clone, Default)]
pub struct ProbeProcessTracker {
    pids: Arc<StdMutex<Vec<(&'static str, u32)>>>,
    #[cfg(test)]
    kill_verifier: Option<Arc<dyn Fn(u32) -> bool + Send + Sync>>,
}

impl ProbeProcessTracker {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(any(target_os = "linux", test))]
    pub fn register(&self, name: &'static str, pid: u32) {
        if pid == 0 {
            return;
        }
        let mut guard = self.pids.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.iter().any(|(_, existing)| *existing == pid) {
            guard.push((name, pid));
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub fn mark_reaped(&self, pid: u32) {
        if pid == 0 {
            return;
        }
        let mut guard = self.pids.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(_, existing)| *existing != pid);
    }

    pub fn has_unconfirmed(&self) -> bool {
        !self.pids.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    async fn verify_dead(&self, pid: u32) -> bool {
        #[cfg(test)]
        if let Some(verifier) = &self.kill_verifier {
            return verifier(pid);
        }
        force_kill_and_verify_dead(pid).await
    }

    /// Force-kills and confirms exit for every tracked probe subprocess.
    /// Processes confirmed dead are removed; surviving processes stay tracked
    /// and cause an error so hardware recovery remains active.
    pub async fn reap_all(&self) -> Result<()> {
        let snapshot: Vec<(&'static str, u32)> = {
            let guard = self.pids.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        if snapshot.is_empty() {
            return Ok(());
        }
        let mut survivors = Vec::new();
        for (name, pid) in snapshot {
            if self.verify_dead(pid).await {
                let mut guard = self.pids.lock().unwrap_or_else(|e| e.into_inner());
                guard.retain(|(_, existing)| *existing != pid);
            } else {
                survivors.push(format!("{name}(pid {pid})"));
            }
        }
        if !survivors.is_empty() {
            bail!(
                "probe subprocesses still alive after SIGKILL: {}",
                survivors.join(", ")
            );
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", test))]
fn is_busy_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("device or resource busy")
        || lower.contains("resource temporarily unavailable")
        || lower.contains("busy")
}

/// Synthesizes a short quiet linear chirp (250 Hz → 3.5 kHz) as 16 kHz mono
/// S16_LE PCM for echo-reference correlation probing.
pub fn synthesize_probe_tone() -> Vec<u8> {
    let sample_count = (u64::from(TONE_SAMPLE_RATE) * PROBE_TONE_MS / 1000) as usize;
    let duration = sample_count as f32 / TONE_SAMPLE_RATE as f32;
    let f0 = 250.0f32;
    let f1 = 3500.0f32;
    let fade_samples = (TONE_SAMPLE_RATE as usize * 5 / 1000).max(1);
    let mut out = Vec::with_capacity(sample_count * 2);
    for i in 0..sample_count {
        let t = i as f32 / TONE_SAMPLE_RATE as f32;
        let phase = 2.0 * std::f32::consts::PI * (f0 * t + (f1 - f0) * t * t / (2.0 * duration));
        let mut gain = 1.0f32;
        if i < fade_samples {
            gain = i as f32 / fade_samples as f32;
        } else if i + fade_samples >= sample_count {
            gain = (sample_count - i) as f32 / fade_samples as f32;
        }
        let sample = (phase.sin() * TONE_AMPLITUDE * gain).round() as i16;
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

#[cfg(target_os = "linux")]
fn sample_bytes(format: &str) -> Option<usize> {
    match format.to_ascii_uppercase().as_str() {
        "S16_LE" => Some(2),
        "S32_LE" => Some(4),
        _ => None,
    }
}

fn decode_packed_echo_ref_pair(packed: &[u8]) -> (Vec<f32>, Vec<f32>) {
    const FRAME_BYTES: usize = 4; // canonical 2ch S16_LE
    let frames = packed.len() / FRAME_BYTES;
    let mut mic = Vec::with_capacity(frames);
    let mut reference = Vec::with_capacity(frames);
    for frame in packed.chunks_exact(FRAME_BYTES) {
        mic.push(f32::from(i16::from_le_bytes([frame[0], frame[1]])));
        reference.push(f32::from(i16::from_le_bytes([frame[2], frame[3]])));
    }
    (mic, reference)
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
    (sum / samples.len() as f64).sqrt() as f32
}

/// Computes the maximum normalized cross-correlation between `mic` and
/// `reference` over signed lags up to `max_lag` samples. Positive lag means the
/// microphone signal is delayed relative to the reference.
pub fn normalized_xcorr(mic: &[f32], reference: &[f32], max_lag: usize) -> (f32, i32) {
    let n = mic.len().min(reference.len());
    if n < 2 {
        return (0.0, 0);
    }
    let max_lag = max_lag.min(n - 1);
    let mut best_corr = -1.0f32;
    let mut best_lag = 0i32;
    for lag in -(max_lag as isize)..=(max_lag as isize) {
        let (start_mic, start_ref) = if lag >= 0 {
            (lag as usize, 0usize)
        } else {
            (0usize, (-lag) as usize)
        };
        let len = n - start_mic.max(start_ref);
        let mut dot = 0.0f64;
        let mut energy_mic = 0.0f64;
        let mut energy_ref = 0.0f64;
        for i in 0..len {
            let m = f64::from(mic[start_mic + i]);
            let r = f64::from(reference[start_ref + i]);
            dot += m * r;
            energy_mic += m * m;
            energy_ref += r * r;
        }
        if energy_mic <= 1e-6 || energy_ref <= 1e-6 {
            continue;
        }
        let corr = (dot / (energy_mic.sqrt() * energy_ref.sqrt())) as f32;
        if corr > best_corr {
            best_corr = corr;
            best_lag = lag as i32;
        }
    }
    (best_corr.max(0.0), best_lag)
}

/// Runs the raw capture through the real [`EchoRefPacker`] pipeline (validating
/// channels, sample format, decimation, and canonical 16 kHz output contract)
/// and verifies echo-reference energy and mic/reference correlation on the
/// packed 16 kHz stream.
pub fn analyze_probe_raw(raw: &[u8], profile: &EchoRefProfile) -> Result<EchoProbeReport> {
    let mut packer = EchoRefPacker::from_profile(profile)
        .context("echo reference packing pipeline validation failed")?;
    let packed = packer.pack_chunk(raw);
    let (mic, reference) = decode_packed_echo_ref_pair(&packed);
    let frames = mic.len();
    let min_frames = (u64::from(ECHO_REF_SAMPLE_RATE) * PROBE_CAPTURE_MS / 2000) as usize;
    if frames < min_frames {
        bail!(
            "captured only {frames} packed 16kHz frames (need at least {min_frames}) from ALSA device '{}' format {} {}ch {}Hz",
            profile.capture.device,
            profile.capture.format,
            profile.capture.channels,
            profile.capture.sample_rate
        );
    }
    let mic_rms = rms(&mic);
    let reference_rms = rms(&reference);
    let signed_max_lag = ECHO_REF_SAMPLE_RATE as usize * MAX_ACOUSTIC_LAG_MS / 1000;
    let (max_correlation, best_lag_samples) =
        normalized_xcorr(&mic, &reference, signed_max_lag.max(1));
    let report = EchoProbeReport {
        frames,
        mic_rms,
        reference_rms,
        max_correlation,
        best_lag_samples,
    };
    if reference_rms < MIN_REFERENCE_RMS {
        bail!(
            "reference channel {} has too little energy (rms={reference_rms:.1} < {MIN_REFERENCE_RMS:.1}); loopback/format layout mismatch?",
            profile.config.reference_channel
        );
    }
    if mic_rms < MIN_MIC_RMS {
        bail!(
            "microphone channel {} is silent or muted (rms={mic_rms:.1} < {MIN_MIC_RMS:.1})",
            profile.config.mic_channel
        );
    }
    if max_correlation < MIN_CORRELATION {
        bail!(
            "microphone channel {} does not correlate with reference channel {} (max_corr={max_correlation:.3} < {MIN_CORRELATION:.3}, lag={best_lag_samples})",
            profile.config.mic_channel,
            profile.config.reference_channel
        );
    }
    Ok(report)
}

#[cfg(target_os = "linux")]
async fn play_probe_tone(
    tone: &[u8],
    playback_device: Option<&str>,
    tracker: &ProbeProcessTracker,
) -> std::result::Result<(), ProbeError> {
    let mut cmd = Command::new("aplay");
    cmd.args(["-q", "-t", "raw", "-f", "S16_LE", "-r", "16000", "-c", "1"]);
    if let Some(device) = playback_device.map(str::trim).filter(|d| !d.is_empty()) {
        cmd.args(["-D", device]);
    }
    cmd.arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn probe aplay{:?}", playback_device))
        .map_err(ProbeError::Unsupported)?;
    let raw_pid = child.id().unwrap_or(0);
    let child_pid = AtomicU32::new(raw_pid);
    tracker.register("probe_aplay", raw_pid);
    let mut stderr_pipe = child.stderr.take();
    let Some(mut stdin) = child.stdin.take() else {
        if kill_and_reap(&mut child, &child_pid).await {
            tracker.mark_reaped(raw_pid);
        }
        return Err(ProbeError::Unsupported(anyhow!(
            "probe aplay stdin unavailable"
        )));
    };
    if let Err(err) = stdin.write_all(tone).await {
        drop(stdin);
        if kill_and_reap(&mut child, &child_pid).await {
            tracker.mark_reaped(raw_pid);
        }
        return Err(ProbeError::Busy(
            anyhow!(err).context("failed to write probe tone to aplay"),
        ));
    }
    drop(stdin);
    let status = match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
        Ok(Ok(status)) => {
            tracker.mark_reaped(raw_pid);
            status
        }
        Ok(Err(err)) => {
            if kill_and_reap(&mut child, &child_pid).await {
                tracker.mark_reaped(raw_pid);
            }
            return Err(ProbeError::Unsupported(
                anyhow!(err).context("failed to wait for probe aplay"),
            ));
        }
        Err(_) => {
            if kill_and_reap(&mut child, &child_pid).await {
                tracker.mark_reaped(raw_pid);
            }
            return Err(ProbeError::Busy(anyhow!("probe aplay timed out")));
        }
    };
    let mut stderr_buf = Vec::new();
    if let Some(ref mut pipe) = stderr_pipe {
        let _ = tokio::time::timeout(Duration::from_millis(200), pipe.read_to_end(&mut stderr_buf))
            .await;
    }
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_buf).trim().to_string();
        let err = if stderr.is_empty() {
            anyhow!("probe aplay exited with {status}")
        } else {
            anyhow!("probe aplay exited with {status}: {stderr}")
        };
        return Err(if is_busy_stderr(&stderr) {
            ProbeError::Busy(err)
        } else {
            ProbeError::Unsupported(err)
        });
    }
    Ok(())
}

/// Runs the full calibration probe: validates `EchoRefPacker` up front,
/// captures the configured ALSA device for a short window while playing a brief
/// quiet chirp, packs the captured stream into the canonical 16 kHz 2-channel
/// `S16_LE` wire format, and verifies reference energy plus mic-reference
/// correlation. Every spawned `arecord` and `aplay` process is tracked and
/// confirmed dead before returning `Ok`, `Busy`, or `Unsupported`; if any
/// process fails to exit, returns `ProbeError::RecoveryRequired` with ownership
/// retained in `tracker` for standby cleanup.
#[cfg(target_os = "linux")]
pub async fn probe_echo_reference(
    profile: &EchoRefProfile,
    playback_device: Option<&str>,
    tracker: &ProbeProcessTracker,
) -> std::result::Result<EchoProbeReport, ProbeError> {
    // Refuse to start a new probe while a previous probe subprocess is still
    // unconfirmed dead; try reaping first.
    if let Err(err) = tracker.reap_all().await {
        return Err(ProbeError::RecoveryRequired(err));
    }

    // Validate the full packing pipeline (channels, sample format, 16 kHz wire
    // contract, supported decimation) before spawning any subprocesses.
    EchoRefPacker::from_profile(profile)
        .context("echo reference packing pipeline validation failed")
        .map_err(ProbeError::Unsupported)?;

    let capture = &profile.capture;
    let bytes = sample_bytes(&capture.format)
        .with_context(|| format!("unsupported probe sample format '{}'", capture.format))
        .map_err(ProbeError::Unsupported)?;
    if capture.channels == 0 || capture.sample_rate < 8_000 || capture.sample_rate > 48_000 {
        return Err(ProbeError::Unsupported(anyhow!(
            "invalid probe capture profile: {}Hz {}ch",
            capture.sample_rate,
            capture.channels
        )));
    }
    let frame_bytes = bytes * usize::from(capture.channels);
    let target_frames = ((u64::from(capture.sample_rate) * PROBE_CAPTURE_MS + 999) / 1000) as usize;
    let target_bytes = target_frames.max(1) * frame_bytes;

    let mut cmd = Command::new("arecord");
    cmd.args([
        "-q",
        "-t",
        "raw",
        "-D",
        &capture.device,
        "-f",
        &capture.format,
        "-r",
        &capture.sample_rate.to_string(),
        "-c",
        &capture.channels.to_string(),
        "-",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn arecord probe on '{}'", capture.device))
        .map_err(ProbeError::Unsupported)?;
    let arecord_pid_raw = child.id().unwrap_or(0);
    let arecord_pid = AtomicU32::new(arecord_pid_raw);
    tracker.register("probe_arecord", arecord_pid_raw);
    let mut stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            if kill_and_reap(&mut child, &arecord_pid).await {
                tracker.mark_reaped(arecord_pid_raw);
            }
            if let Err(err) = tracker.reap_all().await {
                return Err(ProbeError::RecoveryRequired(err));
            }
            return Err(ProbeError::Unsupported(anyhow!(
                "arecord probe stdout unavailable"
            )));
        }
    };
    let mut stderr_pipe = child.stderr.take();

    let (started_tx, started_rx) = oneshot::channel::<()>();
    let tone = synthesize_probe_tone();
    let playback_device = playback_device.map(str::to_string);
    let playback_fut = async move {
        if started_rx.await.is_err() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(PROBE_STARTUP_DELAY_MS)).await;
        play_probe_tone(&tone, playback_device.as_deref(), tracker).await
    };
    let capture_fut = async {
        let mut raw = Vec::with_capacity(target_bytes);
        let mut buf = [0u8; 8192];
        let mut started_tx = Some(started_tx);
        let mut read_error: Option<anyhow::Error> = None;
        while raw.len() < target_bytes {
            match stdout.read(&mut buf).await {
                Ok(0) => {
                    read_error = Some(anyhow!(
                        "arecord exited after {} bytes on device '{}' (expected {} bytes for {} {}ch {}Hz)",
                        raw.len(),
                        capture.device,
                        target_bytes,
                        capture.format,
                        capture.channels,
                        capture.sample_rate
                    ));
                    break;
                }
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(tx) = started_tx.take() {
                        let _ = tx.send(());
                    }
                }
                Err(err) => {
                    read_error = Some(anyhow!("arecord probe read error: {err}"));
                    break;
                }
            }
        }
        drop(started_tx);
        if kill_and_reap(&mut child, &arecord_pid).await {
            tracker.mark_reaped(arecord_pid_raw);
        }
        let mut stderr_buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = tokio::time::timeout(
                Duration::from_millis(200),
                pipe.read_to_end(&mut stderr_buf),
            )
            .await;
        }
        let stderr = String::from_utf8_lossy(&stderr_buf).trim().to_string();
        match read_error {
            Some(err) => {
                let err = if stderr.is_empty() {
                    err
                } else {
                    anyhow!("{err}: {stderr}")
                };
                if is_busy_stderr(&stderr) {
                    Err(ProbeError::Busy(err))
                } else {
                    Err(ProbeError::Unsupported(err))
                }
            }
            None => Ok(raw),
        }
    };

    let joined = tokio::time::timeout(PROBE_TIMEOUT, async {
        tokio::join!(capture_fut, playback_fut)
    })
    .await;

    // Regardless of normal completion, inner error, or outer timeout dropping
    // `capture_fut`/`playback_fut`, confirm every tracked probe subprocess is
    // dead before classifying the result as Ok/Busy/Unsupported.
    if let Err(reap_err) = tracker.reap_all().await {
        return Err(ProbeError::RecoveryRequired(reap_err));
    }

    let (capture_result, playback_result) = match joined {
        Ok(results) => results,
        Err(_) => {
            return Err(ProbeError::Busy(anyhow!("echo reference probe timed out")));
        }
    };
    let raw = capture_result?;
    playback_result?;
    analyze_probe_raw(&raw, profile).map_err(ProbeError::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_profile::{AlsaCaptureProfile, AlsaEchoRefConfig};

    fn test_profile() -> EchoRefProfile {
        EchoRefProfile {
            capture: AlsaCaptureProfile {
                device: "noop".into(),
                sample_rate: 48_000,
                channels: 8,
                format: "S32_LE".into(),
                s32_shift: 16,
            },
            config: AlsaEchoRefConfig {
                mic_channel: 5,
                reference_channel: 6,
                output_sample_rate: 16_000,
                mic_gain_db: 24,
                render_gain_db: 10,
            },
            loopback_control: Some("Loopback Enable".into()),
        }
    }

    fn build_raw(
        frames: usize,
        channels: usize,
        profile: &EchoRefProfile,
        mic: impl Fn(usize) -> i16,
        reference: impl Fn(usize) -> i16,
    ) -> Vec<u8> {
        let mut raw = Vec::with_capacity(frames * channels * 4);
        for i in 0..frames {
            for ch in 0..channels {
                let value = if ch == usize::from(profile.config.mic_channel) {
                    mic(i)
                } else if ch == usize::from(profile.config.reference_channel) {
                    reference(i)
                } else {
                    0
                };
                raw.extend_from_slice(&(i32::from(value) << 16).to_le_bytes());
            }
        }
        raw
    }

    #[test]
    fn tone_is_expected_length_and_nonzero() {
        let tone = synthesize_probe_tone();
        let expected_ms = PROBE_TONE_MS;
        assert_eq!(
            tone.len(),
            (u64::from(TONE_SAMPLE_RATE) * expected_ms / 1000) as usize * 2
        );
        let peak = tone
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
            .max()
            .unwrap();
        assert!(peak > 2000 && peak <= 3050, "peak={peak}");
    }

    #[test]
    fn analyzer_accepts_delayed_correlated_echo_with_gain() {
        let profile = test_profile();
        let frames = (48_000 * PROBE_CAPTURE_MS / 1000) as usize;
        let delay = 120usize; // ~2.5 ms acoustic delay at 48 kHz
        let raw = build_raw(
            frames,
            8,
            &profile,
            |i| {
                let reference = if i >= delay {
                    (2000.0 * (2.0 * std::f32::consts::PI * 800.0 * i as f32 / 48_000.0).sin())
                        as i16
                } else {
                    0
                };
                reference / 4
            },
            |i| {
                (2000.0 * (2.0 * std::f32::consts::PI * 800.0 * i as f32 / 48_000.0).sin()) as i16
            },
        );
        let report = analyze_probe_raw(&raw, &profile).unwrap();
        assert!(report.reference_rms > 500.0, "{report:?}");
        assert!(report.mic_rms > 100.0, "{report:?}");
        assert!(report.max_correlation > 0.8, "{report:?}");
        // 120 samples @ 48 kHz = 40 samples @ canonical 16 kHz.
        assert!(
            (report.best_lag_samples - (delay as i32 / 3)).abs() <= 2,
            "{report:?}"
        );
        match report.to_summary() {
            EchoProbeSummary::Passed {
                frames,
                mic_rms_x10,
                reference_rms_x10,
                max_correlation_x1000,
                best_lag_samples,
            } => {
                assert_eq!(frames, report.frames);
                assert!(mic_rms_x10 > 1000);
                assert!(reference_rms_x10 > 5000);
                assert!(max_correlation_x1000 > 800);
                assert!((best_lag_samples - 40).abs() <= 2);
            }
            other => panic!("expected Passed summary, got {other:?}"),
        }
    }

    #[test]
    fn analyzer_rejects_silent_reference_wrong_channels_and_silent_mic() {
        let profile = test_profile();
        let frames = (48_000 * PROBE_CAPTURE_MS / 1000) as usize;
        let wave = |i: usize, amp: f32| {
            (amp * (2.0 * std::f32::consts::PI * 700.0 * i as f32 / 48_000.0).sin()) as i16
        };

        // Silent reference channel.
        let raw = build_raw(frames, 8, &profile, |i| wave(i, 500.0), |_| 0);
        let err = analyze_probe_raw(&raw, &profile).unwrap_err().to_string();
        assert!(err.contains("reference channel"), "{err}");

        // Silent microphone channel.
        let raw = build_raw(frames, 8, &profile, |_| 0, |i| wave(i, 2000.0));
        let err = analyze_probe_raw(&raw, &profile).unwrap_err().to_string();
        assert!(err.contains("microphone channel"), "{err}");

        // Uncorrelated microphone noise (e.g. wrong channel layout).
        let raw = build_raw(
            frames,
            8,
            &profile,
            |i| {
                let n = (i.wrapping_mul(1103515245).wrapping_add(12345) >> 16) as i16 % 1500;
                n
            },
            |i| wave(i, 2000.0),
        );
        let err = analyze_probe_raw(&raw, &profile).unwrap_err().to_string();
        assert!(err.contains("does not correlate"), "{err}");

        // Too few frames (invalid format/device closed early).
        let raw = build_raw(100, 8, &profile, |i| wave(i, 500.0), |i| wave(i, 2000.0));
        let err = analyze_probe_raw(&raw, &profile).unwrap_err().to_string();
        assert!(err.contains("captured only"), "{err}");
    }

    #[test]
    fn rejects_invalid_packing_pipeline_configurations() {
        let frames = (48_000 * PROBE_CAPTURE_MS / 1000) as usize;
        let base = test_profile();
        let raw = build_raw(frames, 8, &base, |i| (i % 100) as i16, |_| 1000);

        // Identical mic and reference channels.
        let mut same_ch = test_profile();
        same_ch.config.reference_channel = same_ch.config.mic_channel;
        let err = analyze_probe_raw(&raw, &same_ch).unwrap_err();
        assert!(format!("{err:#}").contains("invalid echo reference channels"), "{err:#}");

        // Non-canonical output_sample_rate (48 kHz instead of 16 kHz).
        let mut non_16k = test_profile();
        non_16k.config.output_sample_rate = 48_000;
        let err = analyze_probe_raw(&raw, &non_16k).unwrap_err();
        assert!(format!("{err:#}").contains("output_sample_rate=16000Hz"), "{err:#}");

        // Unsupported capture sample_rate -> 16 kHz decimation (e.g. 44.1 kHz).
        let mut bad_rate = test_profile();
        bad_rate.capture.sample_rate = 44_100;
        let err = analyze_probe_raw(&raw, &bad_rate).unwrap_err();
        assert!(format!("{err:#}").contains("unsupported echo reference decimation"), "{err:#}");

        // Busy stderr classification helper.
        assert!(is_busy_stderr("aplay: main:831: audio open error: Device or resource busy"));
        assert!(!is_busy_stderr("arecord: set_params:1349: Channels count non available"));
    }

    #[tokio::test]
    async fn probe_process_tracker_retains_surviving_pids_until_confirmed_dead() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_hook = attempts.clone();
        let mut tracker = ProbeProcessTracker::new();
        tracker.kill_verifier = Some(Arc::new(move |pid| {
            assert_eq!(pid, 61_616);
            attempts_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 2
        }));

        tracker.register("probe_aplay", 61_617);
        tracker.mark_reaped(61_617);
        tracker.register("probe_arecord", 61_616);
        assert!(tracker.has_unconfirmed());

        // First two reaps must fail and keep the surviving PID tracked.
        assert!(tracker.reap_all().await.is_err());
        assert!(tracker.has_unconfirmed());
        assert!(tracker.reap_all().await.is_err());
        assert!(tracker.has_unconfirmed());

        // Third reap confirms exit and clears tracking.
        tracker
            .reap_all()
            .await
            .expect("third reap must succeed once child exits");
        assert!(!tracker.has_unconfirmed());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }
}
