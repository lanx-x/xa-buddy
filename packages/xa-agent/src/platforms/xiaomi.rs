#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicBool, Ordering};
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
const PNS_LOOPBACK_BEFORE_PATH: &str = "/tmp/xa-agent/loopback.before";
#[cfg(target_os = "linux")]
const PNS_HOOK_INIT_PATH: &str = "/tmp/xa-agent/pns.init";

#[cfg(target_os = "linux")]
static NEXT_AEC_STREAM_ID: AtomicU32 = AtomicU32::new(2000);

/// Reframe synchronous 8 ms LX06 mic/loopback pairs into AEC3's 10 ms blocks.
#[cfg(any(target_os = "linux", test))]
struct PnsAecDecoder {
    pipeline: aec3::pipelines::linear::LinearPipeline,
    mic: [f32; 160],
    reference: [f32; 160],
    used: usize,
    uplink: Vec<u8>,
}

#[cfg(any(target_os = "linux", test))]
impl PnsAecDecoder {
    fn new() -> Result<Self> {
        let format = aec3::nodes::audio::AudioFormat::ten_ms(16_000, 1);
        // The LX06 loopback is post-volume. Compensate its low level in
        // the echo model so quiet playback still drives filter adaptation.
        let mut config = aec3::api::config::EchoCanceller3Config::default();
        // Both planes share a clock. The measured acoustic path is ~41
        // samples, within the first 64-sample block even at startup.
        config.delay.default_delay = 0;
        config.transparent_mode.enabled = false;
        config.render_levels.render_power_gain_db = 10.;
        let pipeline = aec3::pipelines::linear::builder(format, format)
            .aec3_config(config)
            .enable_gain_controller2(false)
            .enable_noise_suppression(false)
            .enable_post_filter(false)
            .build()?;
        Ok(Self {
            pipeline,
            mic: [0.; 160],
            reference: [0.; 160],
            used: 0,
            uplink: Vec::with_capacity(640),
        })
    }

    fn decode(&mut self, packet: &[u8]) -> Result<Option<Vec<u8>>> {
        anyhow::ensure!(packet.len() == 512, "invalid LX06 recorder packet");
        let (mic, reference) = packet.split_at(256);
        let sample = |b: &[u8]| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.;
        let mut frame = None;
        for (m, r) in mic.chunks_exact(2).zip(reference.chunks_exact(2)) {
            self.mic[self.used] = sample(m);
            self.reference[self.used] = sample(r);
            self.used += 1;
            if self.used == self.mic.len() {
                self.used = 0;
                self.pipeline.handle_render_frame(&self.reference)?;
                let mut out = [0.; 160];
                if self.pipeline.process_capture_frame(&self.mic, &mut out)? {
                    // Raw PNS microphones precede the firmware's gain stage.
                    const MIC_GAIN: f32 = 16.;
                    self.uplink.extend(
                        out.into_iter()
                            .flat_map(|x| ((x * 32768. * MIC_GAIN) as i16).to_le_bytes()),
                    );
                    // Send 20 ms of 16 kHz mono S16_LE per uplink packet.
                    if self.uplink.len() == 640 {
                        frame = Some(std::mem::replace(&mut self.uplink, Vec::with_capacity(640)));
                    }
                }
            }
        }
        Ok(frame)
    }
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

            std::fs::create_dir_all(PNS_HOOK_DIR)?;
            let _ = std::fs::remove_file(PNS_AEC_SOCK_PATH);
            let socket = std::os::unix::net::UnixDatagram::bind(PNS_AEC_SOCK_PATH)
                .with_context(|| format!("failed to bind {PNS_AEC_SOCK_PATH}"))?;
            socket.set_read_timeout(Some(Duration::from_millis(50)))?;
            if let Ok(meta) = std::fs::metadata(PNS_AEC_SOCK_PATH) {
                let mut perms = meta.permissions();
                perms.set_mode(0o666);
                let _ = std::fs::set_permissions(PNS_AEC_SOCK_PATH, perms);
            }

            let stream_id = NEXT_AEC_STREAM_ID.fetch_add(1, Ordering::Relaxed);
            let (stop_tx, stop_rx) = watch::channel(false);
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            // Keep the thread-local DSP graph off the async control path.
            let handle = tokio::task::spawn_blocking(move || {
                let mut ready = Some(ready_tx);
                let mut run = || -> Result<()> {
                    let mut decoder = PnsAecDecoder::new()?;
                    let mut buf = [0u8; 513];
                    while !*stop_rx.borrow() && stop_rx.has_changed().is_ok() {
                        let n = match socket.recv(&mut buf) {
                            Ok(n) => n,
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) =>
                            {
                                continue
                            }
                            Err(e) => return Err(e.into()),
                        };
                        let Some(pcm) = decoder.decode(&buf[..n])? else {
                            continue;
                        };
                        if let Some(tx) = ready.take() {
                            let _ = sink.event_tx.send(AgentMessage::AudioUplinkStart {
                                stream_id,
                                sample_rate: 16_000,
                                channels: 1,
                                format: "S16_LE".to_string(),
                                s32_shift: 0,
                            });
                            let _ = tx.send(());
                        }
                        let _ = sink
                            .audio_uplink_tx
                            .send(PcmFrame::new(stream_id, pcm).encode());
                    }
                    Ok(())
                };
                if let Err(err) = run() {
                    warn!(%err, "PNS echo cancellation stopped");
                }
                if ready.is_none() {
                    let _ = sink
                        .event_tx
                        .send(AgentMessage::AudioUplinkStop { stream_id });
                }
            });

            *self.task.lock().await = Some(RunningTask { stop_tx, handle });
            let start = async {
                let pid = ensure_pns_preloaded(so_bytes).await?;
                tokio::time::timeout(Duration::from_secs(2), ready_rx)
                    .await
                    .context("no LX06 recorder frames")??;
                Ok::<_, anyhow::Error>(pid)
            }
            .await;
            let pid = match start {
                Ok(pid) => pid,
                Err(err) => {
                    self.stop()
                        .await
                        .context(format!("PNS setup failed: {err}"))?;
                    return Err(err);
                }
            };
            let detail = format!("mipns-xiaomi pid={pid} -> 16000Hz mono S16_LE (AEC3)");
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
            if let Err(err) = restore_pns_loopback_reference().await {
                errors.push(err.to_string());
            }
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
            bail!(
                "无法恢复原厂 pns，麦克风采集可能仍被占用: {}",
                errors.join("; ")
            )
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

    // The patched init script enables loopback before opening capture.
    // Save the original setting across agent restarts until stop restores it.
    let previous = read_pns_loopback_reference().await?;
    std::fs::write(PNS_LOOPBACK_BEFORE_PATH, previous)?;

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
        bail!("/etc/init.d/pns restart failed");
    }

    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if let Some(pid) = find_mipns_pid_with_hook() {
            if read_pns_loopback_reference().await? != "Enable" {
                bail!("PNS started without a playback reference");
            }
            return Ok(pid);
        }
    }

    bail!("mipns-xiaomi did not load xa-pns-hook.so within 5s");
}

#[cfg(any(target_os = "linux", test))]
fn parse_loopback_enable(stdout: &str) -> Option<String> {
    stdout.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Item0:")?.trim();
        let value = rest.strip_prefix('\'')?.strip_suffix('\'')?;
        matches!(value, "Enable" | "Disable").then(|| value.to_string())
    })
}

#[cfg(target_os = "linux")]
async fn read_pns_loopback_reference() -> Result<String> {
    let out = tokio::process::Command::new("amixer")
        .args(["-c", "0", "sget", "Loopback Enable"])
        .output()
        .await
        .context("failed to execute amixer for Loopback Enable")?;
    if !out.status.success() {
        bail!("amixer could not read Loopback Enable");
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_loopback_enable(&stdout).context("Loopback Enable control not available")
}

#[cfg(target_os = "linux")]
async fn restore_pns_loopback_reference() -> Result<()> {
    let save_path = Path::new(PNS_LOOPBACK_BEFORE_PATH);
    if !save_path.exists() {
        return Ok(());
    }
    let previous = std::fs::read_to_string(save_path)?.trim().to_string();
    if previous != "Enable" && previous != "Disable" {
        bail!("invalid saved Loopback Enable value: {previous}");
    }
    let status = tokio::process::Command::new("amixer")
        .args(["-c", "0", "sset", "Loopback Enable", &previous])
        .status()
        .await
        .context("failed to execute amixer to restore Loopback Enable")?;
    if !status.success() || read_pns_loopback_reference().await? != previous {
        bail!("failed to restore Loopback Enable={previous}");
    }
    std::fs::remove_file(save_path)?;
    Ok(())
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
            // Keep the hardware reference lane enabled whenever procd starts
            // mipns-xiaomi (restarting PNS may reset codec routing on LX06).
            out.push_str(
                "    amixer -c 0 sset 'Loopback Enable' Enable >/dev/null 2>&1 || return 1\n",
            );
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
#[cfg(target_os = "linux")]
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
    aec_available: AtomicBool,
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
            aec_available: AtomicBool::new(false),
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
        // Only LX06 has a verified seven-plane recorder layout.
        #[cfg(target_os = "linux")]
        self.aec_available.store(
            info.model.eq_ignore_ascii_case("LX06")
                && xiaomi_aec_full_duplex_supported()
                && read_pns_loopback_reference().await.is_ok(),
            Ordering::Relaxed,
        );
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
        if self.aec_available.load(Ordering::Relaxed) {
            xa_agent_protocol::AudioSessionCapability {
                duplex: xa_agent_protocol::AudioDuplex::Full,
                // AEC runs locally in xa-agent; no separate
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

    #[test]
    fn pns_init_patch_enables_loopback_before_preload() {
        let stock = "_start_mipns_xiaomi() {\n\tprocd_open_instance\n\tprocd_set_param command /usr/bin/mipns-xiaomi\n}\n";
        let patched = inject_pns_ld_preload(stock, "/tmp/xa-agent/xa-pns-hook.so").unwrap();
        let amixer = patched.find("Loopback Enable' Enable").unwrap();
        let preload = patched
            .find("LD_PRELOAD=/tmp/xa-agent/xa-pns-hook.so")
            .unwrap();
        assert!(amixer < preload);
    }

    #[test]
    fn parses_loopback_enable_control_value() {
        let enabled = "Simple mixer control 'Loopback Enable',0\n  Capabilities: enum\n  Items: 'Disable' 'Enable'\n  Item0: 'Enable'\n";
        let disabled = "Simple mixer control 'Loopback Enable',0\n  Capabilities: enum\n  Items: 'Disable' 'Enable'\n  Item0: 'Disable'\n";
        assert_eq!(parse_loopback_enable(enabled).as_deref(), Some("Enable"));
        assert_eq!(parse_loopback_enable(disabled).as_deref(), Some("Disable"));
        assert_eq!(parse_loopback_enable("no control"), None);
    }

    fn sample_frame(first: &[i16], second: &[i16]) -> Vec<u8> {
        first
            .iter()
            .chain(second.iter())
            .flat_map(|sample| sample.to_le_bytes())
            .collect()
    }

    #[test]
    fn preserves_sample_count_across_packet_boundaries() {
        let mut decoder = PnsAecDecoder::new().unwrap();
        assert!(decoder.decode(&[0; 511]).is_err());
        let frames: Vec<_> = (0..5)
            .filter_map(|_| decoder.decode(&[0; 512]).unwrap())
            .collect();
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|f| f.len() == 640));
    }

    #[test]
    fn suppresses_delayed_echo_and_preserves_double_talk() {
        let mut decoder = PnsAecDecoder::new().unwrap();
        let mut seed = 123u32;
        let mut delay = [0i16; 41];
        let mut energy = [0f64; 4];
        for n in 0..500 {
            let reference = std::array::from_fn::<_, 128, _>(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (seed as i32 >> 19) as i16
            });
            let mut mic = [0i16; 128];
            mic[..41].copy_from_slice(&delay);
            mic[41..].copy_from_slice(&reference[..87]);
            delay.copy_from_slice(&reference[87..]);
            for sample in &mut mic {
                *sample /= 4;
            }
            if n >= 375 {
                for (i, v) in mic.iter_mut().enumerate() {
                    *v += (500. * (0.17 * (128 * n + i) as f32).sin()) as i16;
                }
            }
            if let Some(frame) = decoder.decode(&sample_frame(&mic, &reference)).unwrap() {
                for b in frame.chunks_exact(2) {
                    energy[n / 125] += (i16::from_le_bytes([b[0], b[1]]) as f64).powi(2);
                }
            }
        }
        let rms = energy.map(|e| (e / 16000.).sqrt());
        assert!(rms[2] < 100. && rms[3] > 1600., "{rms:?}");
    }
}
