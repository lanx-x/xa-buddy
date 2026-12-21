#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::{bail, Result};
use async_trait::async_trait;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
#[cfg(target_os = "linux")]
use tracing::info;
#[cfg(target_os = "linux")]
use xa_agent_protocol::{AgentMessage, PcmFrame};
use xa_agent_protocol::{
    DeviceInfo, InterruptMode, OutputCapability, PlaybackStatus,
    SpeakerCapabilities,
};

use crate::config::AgentConfig;
use crate::executor::{PcmStreamManager, SpeakerExecutor};
use crate::hook_bridge::AivsHookBridge;
use crate::platform::{
    AudioOutput, DialogSignal, InputKind, InputProviderDesc, InputSink, MediaControl,
    SpeakerPlatform, VoiceInput,
};
use crate::platforms::generic_linux::AlsaUplinkInput;
use crate::suppress::{DialogSuppressor, LocalTriggerMatcher};
use crate::watcher;

// ============================================================================
// 1. XiaomiLogPollInput: instruction.log polling + ALSA mute & soft interrupt
// ============================================================================

struct RunningTask {
    stop_tx: watch::Sender<bool>,
    handle: JoinHandle<()>,
}

pub struct XiaomiLogPollInput {
    log_path: PathBuf,
    poll_interval: Duration,
    executor: SpeakerExecutor,
    matcher: LocalTriggerMatcher,
    suppressor: DialogSuppressor,
    task: Mutex<Option<RunningTask>>,
}

impl XiaomiLogPollInput {
    pub fn new(config: &AgentConfig, executor: SpeakerExecutor) -> Self {
        Self {
            log_path: PathBuf::from(&config.watcher.instruction_log_path),
            poll_interval: Duration::from_millis(config.watcher.poll_interval_ms.max(25)),
            suppressor: DialogSuppressor::new(
                executor.clone(),
                config.playback.suppress_mute_volume,
                Duration::from_millis(config.playback.suppress_ttl_ms),
            ),
            executor,
            matcher: LocalTriggerMatcher::new(),
            task: Mutex::new(None),
        }
    }
}

#[async_trait]
impl VoiceInput for XiaomiLogPollInput {
    fn descriptor(&self) -> InputProviderDesc {
        InputProviderDesc {
            id: "xiaomi_log_poll".to_string(),
            kind: InputKind::Transcript,
        }
    }

    async fn start(&self, sink: InputSink, _params: serde_json::Value) -> Result<String> {
        self.stop().await?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = watcher::spawn_instruction_watcher(
            self.log_path.clone(),
            self.poll_interval,
            sink.event_tx,
            self.matcher.clone(),
            self.suppressor.clone(),
            sink.dedup,
            Arc::new(AtomicBool::new(true)),
            stop_rx,
        );
        *self.task.lock().await = Some(RunningTask { stop_tx, handle });
        Ok(format!(
            "polling {} ({}ms)",
            self.log_path.display(),
            self.poll_interval.as_millis()
        ))
    }

    async fn stop(&self) -> Result<()> {
        let prev = self.task.lock().await.take();
        if let Some(t) = prev {
            let _ = t.stop_tx.send(true);
            t.handle
                .await
                .map_err(|err| anyhow::anyhow!("instruction watcher stopped abnormally: {err}"))?;
        }
        self.suppressor.release_all().await;
        Ok(())
    }

    async fn on_dialog_signal(&self, signal: DialogSignal<'_>) {
        match signal {
            DialogSignal::TriggersUpdated { keywords, regex } => {
                self.matcher.update(keywords.to_vec(), regex.to_vec());
            }
            DialogSignal::Claimed { dialog_id } => {
                self.suppressor.begin(dialog_id).await;
                self.executor.stop_media_soft().await;
            }
            DialogSignal::BeforePlayback { dialog_id } => {
                self.executor.stop_media_soft().await;
                self.suppressor.release_for_playback(dialog_id).await;
            }
            DialogSignal::Finished { dialog_id, handled } => {
                if handled {
                    // Grace window for silent skill completions (e.g. pause / switch input)
                    let sup = self.suppressor.clone();
                    let dlg = dialog_id.to_string();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(1200)).await;
                        sup.release(&dlg).await;
                    });
                } else {
                    self.suppressor.release(dialog_id).await;
                }
            }
            DialogSignal::VoiceCapture { .. } => {}
        }
    }
}

// ============================================================================
// 2. XiaomiAivsHookInput: embedded 13KB LD_PRELOAD hook + Unix socket push
// ============================================================================

pub struct XiaomiAivsHookInput {
    bridge: AivsHookBridge,
    task: Mutex<Option<RunningTask>>,
}

impl XiaomiAivsHookInput {
    pub fn new(enabled: bool) -> Self {
        Self {
            bridge: AivsHookBridge::new(enabled),
            task: Mutex::new(None),
        }
    }
}

#[async_trait]
impl VoiceInput for XiaomiAivsHookInput {
    fn descriptor(&self) -> InputProviderDesc {
        InputProviderDesc {
            id: "xiaomi_aivs_hook".to_string(),
            kind: InputKind::Transcript,
        }
    }

    async fn start(&self, sink: InputSink, _params: serde_json::Value) -> Result<String> {
        self.stop().await?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = self
            .bridge
            .spawn_event_listener(sink.event_tx.clone(), sink.dedup, stop_rx)
            .await?;
        *self.task.lock().await = Some(RunningTask { stop_tx, handle });

        if self.bridge.activate(&sink.event_tx).await {
            if self.bridge.wait_ready(Duration::from_millis(2000)).await {
                return Ok(
                    "embedded xa-aivs-hook.so active in mico_aivs_lab (handshake ok)"
                        .to_string(),
                );
            }
            warn!("embedded xa-aivs-hook.so loaded but hook_ready handshake timed out; rolling back");
        }
        self.stop().await?;
        bail!("embedded xa-aivs-hook.so unavailable, failed to load, or handshake failed");
    }

    async fn stop(&self) -> Result<()> {
        let prev = self.task.lock().await.take();
        if let Some(t) = prev {
            let _ = t.stop_tx.send(true);
            t.handle
                .await
                .map_err(|err| anyhow::anyhow!("hook listener stopped abnormally: {err}"))?;
        }
        self.bridge.deactivate_and_unmount().await?;
        Ok(())
    }

    async fn on_dialog_signal(&self, signal: DialogSignal<'_>) {
        match signal {
            DialogSignal::TriggersUpdated { keywords, regex } => {
                self.bridge.sync_triggers(keywords, regex);
            }
            DialogSignal::VoiceCapture { active } => {
                self.bridge.set_voice_capture(active);
            }
            _ => {}
        }
    }

    async fn health_check(&self) -> Result<()> {
        self.bridge.health_check()
    }
}

// ============================================================================
// 2b. XiaomiAecUplinkInput: Hook mipns-xiaomi for clean 16kHz 1ch S16_LE AEC PCM
// ============================================================================

#[cfg(all(target_os = "linux", has_embedded_pns_hook))]
const EMBEDDED_PNS_HOOK_SO: Option<&[u8]> =
    Some(include_bytes!(concat!(env!("OUT_DIR"), "/xa-pns-hook.so")));
#[cfg(all(target_os = "linux", not(has_embedded_pns_hook)))]
const EMBEDDED_PNS_HOOK_SO: Option<&[u8]> = None;

#[cfg(target_os = "linux")]
const PNS_HOOK_DIR: &str = "/tmp/xa-agent";
#[cfg(target_os = "linux")]
const PNS_HOOK_SO_PATH: &str = "/tmp/xa-agent/xa-pns-hook.so";
#[cfg(target_os = "linux")]
const PNS_AEC_SOCK_PATH: &str = "/tmp/xa-agent/aec_pcm.sock";
#[cfg(target_os = "linux")]
const PNS_STOCK_INIT_PATH: &str = "/etc/init.d/pns";
#[cfg(target_os = "linux")]
const PNS_HOOK_INIT_PATH: &str = "/tmp/xa-agent/pns.init";

#[cfg(target_os = "linux")]
static NEXT_AEC_STREAM_ID: AtomicU32 = AtomicU32::new(2000);

/// Layout of one `xaudio_wrapper_wakeup` PCM datagram from `mipns-xiaomi`.
///
/// On LX06 each 10 ms `WakeupProcess` buffer has `num_samples = 320` values:
/// two planar 16 kHz channels of 160 samples each. Channel 1 carries a scaled
/// copy of channel 0, so treating all 320 values as one mono 20 ms frame both
/// doubles the byte rate and introduces a 10 ms phase/gain discontinuity every
/// frame. Other firmware builds may pass a plain mono buffer; detect that once
/// and pass it through unchanged.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PnsAecLayout {
    PlanarStereo,
    Mono,
}

const MONO_SWITCH_FRAMES: u8 = 8;

#[cfg(any(target_os = "linux", test))]
#[derive(Debug)]
struct PnsAecDecoder {
    layout: PnsAecLayout,
    mono_votes: u8,
}

#[cfg(any(target_os = "linux", test))]
impl PnsAecDecoder {
    fn new() -> Self {
        Self {
            layout: PnsAecLayout::PlanarStereo,
            mono_votes: 0,
        }
    }

    fn decode(&mut self, pcm: &[u8]) -> Vec<u8> {
        let samples = pcm.len() / 2;
        if self.layout == PnsAecLayout::PlanarStereo && samples >= 32 && samples % 2 == 0 {
            let (first, second) = pcm.split_at(samples * 2 / 2);
            match detect_planar_duplicate(first, second) {
                Some(true) => self.mono_votes = 0,
                Some(false) => {
                    self.mono_votes = self.mono_votes.saturating_add(1);
                    if self.mono_votes >= MONO_SWITCH_FRAMES {
                        warn!(
                            frames = self.mono_votes,
                            "PNS wakeup PCM layout does not look like planar stereo; falling back to mono"
                        );
                        self.layout = PnsAecLayout::Mono;
                    }
                }
                None => {}
            }
        }
        match self.layout {
            PnsAecLayout::PlanarStereo if pcm.len() % 4 == 0 => pcm[..pcm.len() / 2].to_vec(),
            _ => pcm.to_vec(),
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn detect_planar_duplicate(first: &[u8], second: &[u8]) -> Option<bool> {
    if first.len() != second.len() || first.len() < 8 {
        return None;
    }
    let mut energy_a = 0i64;
    let mut energy_b = 0i64;
    let mut dot = 0i64;
    for (a, b) in first
        .chunks_exact(2)
        .zip(second.chunks_exact(2))
    {
        let a = i16::from_le_bytes([a[0], a[1]]) as i64;
        let b = i16::from_le_bytes([b[0], b[1]]) as i64;
        energy_a += a * a;
        energy_b += b * b;
        dot += a * b;
    }
    let samples = (first.len() / 2) as i64;
    if energy_a / samples < 100 || energy_b / samples < 100 || dot <= 0 {
        // Silence or numerically ambiguous frame; keep the current layout.
        return None;
    }
    let denom = ((energy_a as f64) * (energy_b as f64)).sqrt();
    // Planar channels carry the same mic/beam signal at different gains, so they are
    // normally >0.999 correlated. AGC attack transients can briefly dip correlation
    // (~0.94 observed on speech onsets); only unrelated streams should look mono.
    Some((dot as f64) / denom > 0.5)
}

pub struct XiaomiAecUplinkInput {
    task: Mutex<Option<RunningTask>>,
}

impl XiaomiAecUplinkInput {
    pub fn new() -> Self {
        Self {
            task: Mutex::new(None),
        }
    }
}

#[async_trait]
impl VoiceInput for XiaomiAecUplinkInput {
    fn descriptor(&self) -> InputProviderDesc {
        InputProviderDesc {
            id: "xiaomi_aec_uplink".to_string(),
            kind: InputKind::AudioStream,
        }
    }

    async fn start(&self, sink: InputSink, _params: serde_json::Value) -> Result<String> {
        self.stop().await?;

        #[cfg(not(target_os = "linux"))]
        {
            let _ = sink;
            bail!("xiaomi_aec_uplink is only supported on Linux speakers");
        }

        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;

            let so_bytes =
                EMBEDDED_PNS_HOOK_SO.context("xa-pns-hook.so was not embedded at build time")?;
            let pid = ensure_pns_preloaded(so_bytes).await?;

            std::fs::create_dir_all(PNS_HOOK_DIR)?;
            let _ = std::fs::remove_file(PNS_AEC_SOCK_PATH);
            let socket = tokio::net::UnixDatagram::bind(PNS_AEC_SOCK_PATH)
                .with_context(|| format!("failed to bind {PNS_AEC_SOCK_PATH}"))?;
            if let Ok(meta) = std::fs::metadata(PNS_AEC_SOCK_PATH) {
                let mut perms = meta.permissions();
                perms.set_mode(0o666);
                let _ = std::fs::set_permissions(PNS_AEC_SOCK_PATH, perms);
            }

            let stream_id = NEXT_AEC_STREAM_ID.fetch_add(1, Ordering::Relaxed);
            let _ = sink.event_tx.send(AgentMessage::AudioUplinkStart {
                stream_id,
                sample_rate: 16_000,
                channels: 1,
                format: "S16_LE".to_string(),
                s32_shift: 0,
            });

            let (stop_tx, mut stop_rx) = watch::channel(false);
            let handle = tokio::spawn(async move {
                let mut decoder = PnsAecDecoder::new();
                let mut buf = vec![0u8; 8192];
                loop {
                    tokio::select! {
                        biased;
                        _ = stop_rx.changed() => {
                            if *stop_rx.borrow() {
                                break;
                            }
                        }
                        res = socket.recv(&mut buf) => {
                            match res {
                                Ok(n) if n > 0 => {
                                    let pcm = decoder.decode(&buf[..n]);
                                    let frame = PcmFrame::new(stream_id, pcm).encode();
                                    let _ = sink.audio_uplink_tx.send(frame);
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    warn!(error = %err, "aec_pcm.sock recv error");
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                }
                            }
                        }
                    }
                }
                let _ = std::fs::remove_file(PNS_AEC_SOCK_PATH);
                let _ = sink
                    .event_tx
                    .send(AgentMessage::AudioUplinkStop { stream_id });
            });

            *self.task.lock().await = Some(RunningTask { stop_tx, handle });
            let detail = format!("mipns-xiaomi pid={pid} -> 16000Hz mono S16_LE (AEC+BF+AGC)");
            info!(%detail, "xiaomi_aec_uplink started");
            Ok(detail)
        }
    }

    async fn stop(&self) -> Result<()> {
        let mut errors = Vec::new();
        let prev = self.task.lock().await.take();
        if let Some(t) = prev {
            let _ = t.stop_tx.send(true);
            if let Err(err) = t.handle.await {
                errors.push(format!("xiaomi AEC task stopped abnormally: {err}"));
            }
        }
        #[cfg(target_os = "linux")]
        {
            let _ = std::fs::remove_file(PNS_AEC_SOCK_PATH);
            let has_hook = find_mipns_pid_with_hook().is_some();
            let has_init = Path::new(PNS_HOOK_INIT_PATH).exists();
            let mounted = match crate::hook_bridge::is_bind_mounted(PNS_STOCK_INIT_PATH) {
                Ok(mounted) => mounted,
                Err(err) => {
                    errors.push(err.to_string());
                    false
                }
            };
            if has_hook || has_init || mounted {
                info!("unmounting xa-pns-hook.so and restoring stock pns");
                if let Err(err) = crate::hook_bridge::restore_stock_service(
                    PNS_STOCK_INIT_PATH,
                    PNS_HOOK_INIT_PATH,
                    "pns",
                )
                .await
                {
                    errors.push(err.to_string());
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            bail!("无法恢复原厂 pns，麦克风采集可能仍被占用: {}", errors.join("; "))
        }
    }
}

#[cfg(target_os = "linux")]
async fn ensure_pns_preloaded(so_bytes: &[u8]) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt;

    if !Path::new(PNS_STOCK_INIT_PATH).exists() {
        bail!("{PNS_STOCK_INIT_PATH} not found on this device");
    }

    std::fs::create_dir_all(PNS_HOOK_DIR)?;
    let desired_sha = xa_agent_protocol::sha256_hex(so_bytes);
    let existing_matches = std::fs::read(PNS_HOOK_SO_PATH)
        .map(|b| xa_agent_protocol::sha256_hex(&b) == desired_sha)
        .unwrap_or(false);

    if !existing_matches {
        let tmp_so = format!("{PNS_HOOK_SO_PATH}.tmp");
        std::fs::write(&tmp_so, so_bytes)?;
        let mut perms = std::fs::metadata(&tmp_so)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&tmp_so, perms)?;
        std::fs::rename(&tmp_so, PNS_HOOK_SO_PATH)?;
    }

    if existing_matches {
        if let Some(pid) = find_mipns_pid_with_hook() {
            return Ok(pid);
        }
    }

    crate::hook_bridge::unmount_if_mounted(PNS_STOCK_INIT_PATH).await?;

    let stock_init = std::fs::read_to_string(PNS_STOCK_INIT_PATH)
        .with_context(|| format!("failed to read {PNS_STOCK_INIT_PATH}"))?;
    let patched = inject_pns_ld_preload(&stock_init, PNS_HOOK_SO_PATH)
        .context("could not locate _start_mipns_xiaomi in /etc/init.d/pns")?;

    std::fs::write(PNS_HOOK_INIT_PATH, patched)?;
    let mut init_perms = std::fs::metadata(PNS_HOOK_INIT_PATH)?.permissions();
    init_perms.set_mode(0o755);
    std::fs::set_permissions(PNS_HOOK_INIT_PATH, init_perms)?;

    let mount_status = tokio::process::Command::new("mount")
        .args(["--bind", PNS_HOOK_INIT_PATH, PNS_STOCK_INIT_PATH])
        .status()
        .await
        .context("failed to mount --bind for /etc/init.d/pns")?;
    if !mount_status.success() {
        bail!("mount --bind pns exited with {mount_status}");
    }

    let restart_status = tokio::process::Command::new(PNS_STOCK_INIT_PATH)
        .arg("restart")
        .status()
        .await;
    if !matches!(restart_status, Ok(s) if s.success()) {
        crate::hook_bridge::restore_stock_service(
            PNS_STOCK_INIT_PATH,
            PNS_HOOK_INIT_PATH,
            "pns",
        )
        .await?;
        bail!("/etc/init.d/pns restart failed; rolled back bind mount");
    }

    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if let Some(pid) = find_mipns_pid_with_hook() {
            return Ok(pid);
        }
    }

    crate::hook_bridge::restore_stock_service(PNS_STOCK_INIT_PATH, PNS_HOOK_INIT_PATH, "pns")
        .await?;
    bail!("mipns-xiaomi did not load xa-pns-hook.so within 5s; rolled back to stock");
}

#[cfg(target_os = "linux")]
fn find_mipns_pid_with_hook() -> Option<u32> {
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        let cmdline = std::fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        if !cmdline.contains("mipns-xiaomi") {
            continue;
        }
        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap_or_default();
        if maps.contains("xa-pns-hook.so") {
            return Some(pid);
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn inject_pns_ld_preload(stock_init: &str, so_path: &str) -> Option<String> {
    let mut out = String::with_capacity(stock_init.len() + 128);
    let mut in_xiaomi_fn = false;
    let mut injected = false;
    for line in stock_init.lines() {
        out.push_str(line);
        out.push('\n');
        let trimmed = line.trim();
        if trimmed.starts_with("_start_mipns_xiaomi()") {
            in_xiaomi_fn = true;
        } else if in_xiaomi_fn && !injected && trimmed == "procd_open_instance" {
            out.push_str(&format!("    procd_set_param env LD_PRELOAD={so_path}\n"));
            injected = true;
        } else if in_xiaomi_fn && trimmed == "}" {
            in_xiaomi_fn = false;
        }
    }
    if injected {
        Some(out)
    } else {
        None
    }
}

/// Read-only check whether the embedded mipns-xiaomi AEC hook can be installed
/// on this firmware. Actual load/handshake is verified when an audio session
/// starts; if that fails the server automatically falls back to half-duplex.
fn xiaomi_aec_full_duplex_supported() -> bool {
    #[cfg(all(target_os = "linux", has_embedded_pns_hook))]
    {
        if EMBEDDED_PNS_HOOK_SO.is_none() {
            return false;
        }
        let Ok(stock_init) = std::fs::read_to_string(PNS_STOCK_INIT_PATH) else {
            return false;
        };
        return inject_pns_ld_preload(&stock_init, PNS_HOOK_SO_PATH).is_some();
    }
    #[cfg(not(all(target_os = "linux", has_embedded_pns_hook)))]
    {
        false
    }
}

// ============================================================================
// 3. XiaomiAudioOutput & XiaomiMediaControl
// ============================================================================

pub struct XiaomiAudioOutput {
    executor: SpeakerExecutor,
    pcm_streams: PcmStreamManager,
}

#[async_trait]
impl AudioOutput for XiaomiAudioOutput {
    fn capabilities(&self) -> Vec<OutputCapability> {
        vec![
            OutputCapability::PcmStream,
            OutputCapability::MediaUrl,
            OutputCapability::NativeTts,
        ]
    }

    fn pcm_streams(&self) -> &PcmStreamManager {
        &self.pcm_streams
    }

    async fn stop_all(&self, dialog_id: Option<&str>, mode: InterruptMode) -> Result<()> {
        self.pcm_streams.cancel_all().await;
        self.executor.interrupt(dialog_id, mode).await
    }

    async fn speak_native(&self, text: &str) -> Result<()> {
        self.speak_native_retry(text, None).await
    }

    async fn speak_native_with_voice(&self, text: &str, voice: Option<&str>) -> Result<()> {
        let voice = voice.map(str::trim).filter(|voice| !voice.is_empty());
        let Some(voice) = voice else {
            return self.speak_native(text).await;
        };
        match self.speak_native_retry(text, Some(voice)).await {
            Ok(()) => Ok(()),
            Err(err) => {
                tracing::warn!(
                    %voice,
                    error = %err,
                    "native TTS voice request failed; falling back to default voice"
                );
                self.speak_native_retry(text, None).await
            }
        }
    }

    async fn play_url(&self, url: &str) -> Result<()> {
        self.executor.play_url(url).await
    }
}

impl XiaomiAudioOutput {
    async fn speak_native_retry(&self, text: &str, voice: Option<&str>) -> Result<()> {
        let start_generation = self.executor.playback_generation();
        // Retry briefly in case mibrain was just restarted by a hard interrupt,
        // unless a newer playback/interrupt superseded this utterance.
        for attempt in 1..=3 {
            match self.executor.speak_with_voice(text, voice).await {
                Ok(()) => return Ok(()),
                Err(err)
                    if attempt < 3 && self.executor.playback_generation() == start_generation =>
                {
                    debug!(attempt, voice = ?voice, error = %err, "mibrain TTS failed transiently; retrying");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

pub struct XiaomiMediaControl {
    executor: SpeakerExecutor,
}

#[async_trait]
impl MediaControl for XiaomiMediaControl {
    async fn play(&self) -> Result<()> {
        self.executor.play().await
    }

    async fn pause(&self) -> Result<()> {
        self.executor.pause().await
    }

    async fn playback_status(&self) -> Result<PlaybackStatus> {
        self.executor.get_play_status().await
    }

    async fn playback_snapshot(&self) -> Result<crate::platform::PlaybackSnapshot> {
        self.executor.get_play_snapshot().await
    }

    async fn seek_position(&self, position_ms: u64) -> Result<()> {
        self.executor.seek_position(position_ms).await
    }

    async fn set_volume_pct(&self, volume: u8) -> Result<()> {
        self.executor.set_volume_pct(volume).await
    }

    fn playback_generation(&self) -> u64 {
        self.executor.playback_generation()
    }
}

// ============================================================================
// 4. XiaomiPlatform: composes Xiaomi inputs + universal AlsaUplinkInput
// ============================================================================

pub struct XiaomiPlatform {
    default_input: &'static str,
    hook_input: Arc<XiaomiAivsHookInput>,
    log_poll_input: Arc<XiaomiLogPollInput>,
    aec_uplink_input: Arc<XiaomiAecUplinkInput>,
    uplink_input: Arc<AlsaUplinkInput>,
    output: Arc<XiaomiAudioOutput>,
    media: Arc<XiaomiMediaControl>,
    executor: SpeakerExecutor,
    paused_by_wake: AtomicBool,
}

impl XiaomiPlatform {
    pub fn new(config: &AgentConfig) -> Self {
        let executor = SpeakerExecutor::new();
        let pcm_streams = PcmStreamManager::new(config.playback.alsa_device.clone());
        let default_input = if config.watcher.enable_aivs_hook {
            "xiaomi_aivs_hook"
        } else {
            "xiaomi_log_poll"
        };
        Self {
            default_input,
            hook_input: Arc::new(XiaomiAivsHookInput::new(config.watcher.enable_aivs_hook)),
            log_poll_input: Arc::new(XiaomiLogPollInput::new(config, executor.clone())),
            aec_uplink_input: Arc::new(XiaomiAecUplinkInput::new()),
            uplink_input: Arc::new(AlsaUplinkInput::with_defaults(
                "noop", 16_000, 4, "S32_LE", 16,
            )),
            output: Arc::new(XiaomiAudioOutput {
                executor: executor.clone(),
                pcm_streams,
            }),
            media: Arc::new(XiaomiMediaControl {
                executor: executor.clone(),
            }),
            executor,
            paused_by_wake: AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl SpeakerPlatform for XiaomiPlatform {
    fn vendor(&self) -> &'static str {
        "xiaomi"
    }

    async fn device_info(&self, id_override: Option<&str>) -> DeviceInfo {
        let mut info = self.executor.read_device_info(id_override).await;
        info.vendor = self.vendor().to_string();
        info.speaker_caps = SpeakerCapabilities {
            reopen_mic: true,
            capture_all: true,
            send_udp: true,
            outputs: self.output.capabilities(),
            native_tts: self.executor.probe_native_tts_capability().await,
            audio_session: Some(self.audio_session_capability()),
        };
        info
    }

    fn voice_inputs(&self) -> Vec<Arc<dyn VoiceInput>> {
        vec![
            self.hook_input.clone(),
            self.log_poll_input.clone(),
            self.aec_uplink_input.clone(),
            self.uplink_input.clone(),
        ]
    }

    fn default_input_id(&self) -> &'static str {
        self.default_input
    }

    fn auto_input_ids(&self) -> Vec<&'static str> {
        if self.default_input == "xiaomi_aivs_hook" {
            vec!["xiaomi_aivs_hook", "xiaomi_log_poll"]
        } else {
            vec!["xiaomi_log_poll"]
        }
    }

    fn fallback_input_ids(&self, provider_id: &str) -> Vec<&'static str> {
        match provider_id {
            "xiaomi_aivs_hook" => vec!["xiaomi_log_poll"],
            "xiaomi_aec_uplink" => {
                if self.default_input == "xiaomi_aivs_hook" {
                    vec!["pcm_uplink", "xiaomi_aivs_hook", "xiaomi_log_poll"]
                } else {
                    vec!["pcm_uplink", "xiaomi_log_poll"]
                }
            }
            "pcm_uplink" => {
                if self.default_input == "xiaomi_aivs_hook" {
                    vec!["xiaomi_aivs_hook", "xiaomi_log_poll"]
                } else {
                    vec!["xiaomi_log_poll"]
                }
            }
            _ => Vec::new(),
        }
    }

    fn audio_session_capability(&self) -> xa_agent_protocol::AudioSessionCapability {
        if xiaomi_aec_full_duplex_supported() {
            xa_agent_protocol::AudioSessionCapability {
                duplex: xa_agent_protocol::AudioDuplex::Full,
                // AEC runs inside the speaker's native PNS pipeline; no separate
                // playback reference stream is exposed to the server.
                echo_reference: false,
            }
        } else {
            xa_agent_protocol::AudioSessionCapability {
                duplex: xa_agent_protocol::AudioDuplex::Half,
                echo_reference: false,
            }
        }
    }

    fn audio_capture_ids(&self, duplex: xa_agent_protocol::AudioDuplex) -> Vec<&'static str> {
        match duplex {
            xa_agent_protocol::AudioDuplex::Full => vec!["xiaomi_aec_uplink"],
            xa_agent_protocol::AudioDuplex::Half => vec!["pcm_uplink", "xiaomi_aec_uplink"],
        }
    }

    fn continuous_audio_input_ids(&self) -> Vec<&'static str> {
        vec!["xiaomi_aec_uplink", "pcm_uplink"]
    }

    fn audio_output(&self) -> Arc<dyn AudioOutput> {
        self.output.clone()
    }

    fn media_control(&self) -> Arc<dyn MediaControl> {
        self.media.clone()
    }

    async fn set_indicator(&self, state: xa_agent_protocol::IndicatorState) -> Result<()> {
        use std::sync::atomic::Ordering;
        use xa_agent_protocol::IndicatorState;
        match state {
            IndicatorState::Listening => {
                // Pause active media via normal `pause` (keeps HTTP stream position instead of
                // `player_wakeup` which tears down & restarts `player_play_url` from 0:00!)
                if matches!(
                    self.executor.get_play_status().await,
                    Ok(PlaybackStatus::Playing)
                ) {
                    if self.executor.pause().await.is_ok() {
                        self.paused_by_wake.store(true, Ordering::Release);
                    }
                }
                let _ = run_ubus_quiet(&["call", "led", "shut", r#"{"L":2}"#]).await;
                let _ = run_ubus_quiet(&["call", "led", "show", r#"{"L":1}"#]).await;
            }
            IndicatorState::Thinking | IndicatorState::Speaking => {
                let _ = run_ubus_quiet(&["call", "led", "shut", r#"{"L":1}"#]).await;
                let _ = run_ubus_quiet(&["call", "led", "show", r#"{"L":2}"#]).await;
            }
            IndicatorState::Idle => {
                let _ = run_ubus_quiet(&["call", "led", "shut", r#"{"L":1}"#]).await;
                let _ = run_ubus_quiet(&["call", "led", "shut", r#"{"L":2}"#]).await;
                if self.paused_by_wake.swap(false, Ordering::AcqRel)
                    && matches!(
                        self.executor.get_play_status().await,
                        Ok(PlaybackStatus::Paused)
                    )
                {
                    let _ = self.executor.play().await;
                }
            }
        }
        Ok(())
    }

    async fn reopen_mic(&self) -> Result<()> {
        if std::path::Path::new("/tmp/mipns/mute").exists() {
            tracing::debug!("skipping reopen_mic because speaker mic is muted");
            return Ok(());
        }
        // Play the official Xiaomi multi-turn mic-open chime before opening the mic.
        let chime_path = [
            "/usr/share/common_sound/multirounds_tone.opus",
            "/usr/share/common_sound/wakeup.opus",
        ]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists());
        if let Some(path) = chime_path {
            let payload = serde_json::json!({ "play": path }).to_string();
            let _ = run_ubus_quiet(&["call", "qplayer", "play", &payload]).await;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let mut cmd = tokio::process::Command::new("ubus");
        cmd.args([
            "-t",
            "2",
            "call",
            "pnshelper",
            "event_notify",
            r#"{"src":1,"event":0}"#,
        ]);
        match tokio::time::timeout(Duration::from_secs(3), cmd.output()).await {
            Ok(Ok(out)) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if out.status.success()
                    && (stdout.contains("\"code\": 0") || stdout.contains("\"code\":0"))
                {
                    let _ = run_ubus_quiet(&["call", "led", "show", r#"{"L":1}"#]).await;
                    tracing::info!("reopened speaker microphone for multi-turn follow-up");
                } else {
                    tracing::warn!(
                        status = ?out.status.code(),
                        stdout = %stdout.trim(),
                        "pnshelper event_notify mic_open did not return code 0"
                    );
                }
            }
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "failed to execute ubus pnshelper mic_open");
            }
            Err(_) => {
                tracing::warn!("timed out waiting for ubus pnshelper mic_open");
            }
        }
        Ok(())
    }

    async fn self_update(
        &self,
        url: &str,
        expected_sha256: Option<&str>,
    ) -> Result<(PathBuf, PathBuf)> {
        self.executor.self_update(url, expected_sha256).await
    }
}

async fn run_ubus_quiet(args: &[&str]) -> Result<()> {
    let mut cmd = tokio::process::Command::new("ubus");
    cmd.arg("-t").arg("1").args(args);
    let _ = tokio::time::timeout(Duration::from_millis(1500), cmd.output()).await;
    Ok(())
}


#[cfg(test)]
mod pns_pcm_tests {
    use super::*;

    fn sample_frame(first: &[i16], second: &[i16]) -> Vec<u8> {
        first
            .iter()
            .chain(second.iter())
            .flat_map(|sample| sample.to_le_bytes())
            .collect()
    }

    #[test]
    fn extracts_first_channel_from_planar_duplicate_frames() {
        let first: Vec<i16> = (0..160).map(|i| ((i * 37) % 4000 - 2000) as i16).collect();
        let second: Vec<i16> = first
            .iter()
            .map(|sample| (*sample as f32 * 2.2).round() as i16)
            .collect();
        let raw = sample_frame(&first, &second);
        let mut decoder = PnsAecDecoder::new();
        let decoded = decoder.decode(&raw);
        assert_eq!(decoded.len(), 320);
        assert_eq!(decoder.layout, PnsAecLayout::PlanarStereo);
        assert_eq!(&decoded[..], &raw[..320]);
    }

    #[test]
    fn low_correlation_onset_frames_do_not_latch_mono_mode() {
        let first: Vec<i16> = (0..160)
            .map(|i| ((2.0 * std::f32::consts::PI * 440.0 * i as f32 / 16_000.0).sin() * 12_000.0) as i16)
            .collect();
        let mut seed = 0x9e37_79b9u32;
        let second: Vec<i16> = first
            .iter()
            .map(|sample| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let noise = ((seed >> 16) % 6_000) as i32 - 3_000;
                (*sample as i32 / 2 + noise).clamp(i16::MIN as i32, i16::MAX as i32) as i16
            })
            .collect();
        let raw = sample_frame(&first, &second);
        let mut decoder = PnsAecDecoder::new();
        for _ in 0..16 {
            let decoded = decoder.decode(&raw);
            assert_eq!(decoded.len(), 320);
        }
        assert_eq!(decoder.layout, PnsAecLayout::PlanarStereo);
    }

    #[test]
    fn keeps_silent_planar_frames_at_ten_milliseconds() {
        let raw = vec![0u8; 640];
        let mut decoder = PnsAecDecoder::new();
        assert_eq!(decoder.decode(&raw).len(), 320);
        assert_eq!(decoder.layout, PnsAecLayout::PlanarStereo);
    }

    #[test]
    fn passes_through_mono_frames_from_other_firmware() {
        let mut seed = 0x1234_5678u32;
        let first: Vec<i16> = (0..160)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                ((seed >> 16) % 6000) as i16 - 3000
            })
            .collect();
        let second: Vec<i16> = (0..160)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                ((seed >> 16) % 5000) as i16 - 2500
            })
            .collect();
        let raw = sample_frame(&first, &second);
        let mut decoder = PnsAecDecoder::new();
        for _ in 0..MONO_SWITCH_FRAMES {
            decoder.decode(&raw);
        }
        assert_eq!(decoder.layout, PnsAecLayout::Mono);
        assert_eq!(decoder.decode(&raw), raw);
    }
}
