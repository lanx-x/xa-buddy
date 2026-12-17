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
use tracing::debug;
#[cfg(target_os = "linux")]
use tracing::{info, warn};
#[cfg(target_os = "linux")]
use xa_agent_protocol::{AgentMessage, PcmFrame};
use xa_agent_protocol::{
    DeviceInfo, InputKind, InputProviderDesc, InterruptMode, OutputCapability, PlaybackStatus,
    SpeakerCapabilities,
};

use crate::config::AgentConfig;
use crate::executor::{PcmStreamManager, SpeakerExecutor};
use crate::hook_bridge::AivsHookBridge;
use crate::platform::{
    AudioOutput, DialogSignal, InputSink, MediaControl, SpeakerPlatform, VoiceInput,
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
            label: "小爱语音监听".to_string(),
            description: "从音箱记录中读取指令。小爱和技能可能同时回答。"
                .to_string(),
            kind: InputKind::Transcript,
            diagram_svg: Some(XIAOMI_LOG_POLL_SVG.to_string()),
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
            let _ = t.handle.await;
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
            label: "小爱语音接管".to_string(),
            description: "使用小爱的语音识别，匹配的指令由技能优先回答。".to_string(),
            kind: InputKind::Transcript,
            diagram_svg: Some(XIAOMI_AIVS_HOOK_SVG.to_string()),
        }
    }

    async fn start(&self, sink: InputSink, _params: serde_json::Value) -> Result<String> {
        self.stop().await?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = self
            .bridge
            .spawn_event_listener(sink.event_tx.clone(), sink.dedup, stop_rx);
        *self.task.lock().await = Some(RunningTask { stop_tx, handle });

        if self.bridge.activate(&sink.event_tx).await {
            Ok("embedded xa-aivs-hook.so active in mico_aivs_lab".to_string())
        } else {
            self.stop().await?;
            bail!("embedded xa-aivs-hook.so unavailable or unsupported on this firmware");
        }
    }

    async fn stop(&self) -> Result<()> {
        let prev = self.task.lock().await.take();
        if let Some(t) = prev {
            let _ = t.stop_tx.send(true);
            let _ = t.handle.await;
        }
        self.bridge.deactivate_and_unmount().await;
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
            label: "独立语音识别".to_string(),
            description: "使用自建语音引擎，支持自定义唤醒词。".to_string(),
            kind: InputKind::AudioStream,
            diagram_svg: Some(XIAOMI_AEC_UPLINK_SVG.to_string()),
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
                                    let frame = PcmFrame::new(stream_id, buf[..n].to_vec()).encode();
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
            let detail = format!("mipns-xiaomi pid={pid} -> 16000Hz 1ch S16_LE (AEC+BF+AGC)");
            info!(%detail, "xiaomi_aec_uplink started");
            Ok(detail)
        }
    }

    async fn stop(&self) -> Result<()> {
        let prev = self.task.lock().await.take();
        if let Some(t) = prev {
            let _ = t.stop_tx.send(true);
            let _ = t.handle.await;
        }
        #[cfg(target_os = "linux")]
        {
            let _ = std::fs::remove_file(PNS_AEC_SOCK_PATH);
            let has_hook = find_mipns_pid_with_hook().is_some();
            let has_init = Path::new(PNS_HOOK_INIT_PATH).exists();
            if has_hook || has_init {
                info!("unmounting xa-pns-hook.so and restoring stock pns");
                let _ = tokio::process::Command::new("umount")
                    .arg(PNS_STOCK_INIT_PATH)
                    .status()
                    .await;
                let _ = tokio::process::Command::new(PNS_STOCK_INIT_PATH)
                    .arg("restart")
                    .status()
                    .await;
                let _ = std::fs::remove_file(PNS_HOOK_INIT_PATH);
            }
        }
        Ok(())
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

    let _ = tokio::process::Command::new("umount")
        .arg(PNS_STOCK_INIT_PATH)
        .status()
        .await;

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
        let _ = tokio::process::Command::new("umount")
            .arg(PNS_STOCK_INIT_PATH)
            .status()
            .await;
        bail!("/etc/init.d/pns restart failed; rolled back bind mount");
    }

    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if let Some(pid) = find_mipns_pid_with_hook() {
            return Ok(pid);
        }
    }

    let _ = tokio::process::Command::new("umount")
        .arg(PNS_STOCK_INIT_PATH)
        .status()
        .await;
    let _ = tokio::process::Command::new(PNS_STOCK_INIT_PATH)
        .arg("restart")
        .status()
        .await;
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
        let start_generation = self.executor.playback_generation();
        // Retry briefly in case mibrain was just restarted by a hard interrupt,
        // unless a newer playback/interrupt superseded this utterance.
        for attempt in 1..=3 {
            match self.executor.speak(text).await {
                Ok(()) => return Ok(()),
                Err(err)
                    if attempt < 3
                        && self.executor.playback_generation() == start_generation =>
                {
                    debug!(attempt, error = %err, "mibrain TTS failed transiently; retrying");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    async fn play_url(&self, url: &str) -> Result<()> {
        self.executor.play_url(url).await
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
                reopen_mic:true,capture_all:true,send_udp:true,
            inputs: self.voice_inputs().iter().map(|i| i.descriptor()).collect(),
            outputs: self.output.capabilities(),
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

// ============================================================================
// Platform-owned animated SVG flow diagrams (theme-aware via CSS variables)
// ============================================================================

const XIAOMI_LOG_POLL_SVG: &str = r##"<svg viewBox="0 0 284 74" width="100%" height="100%" aria-hidden="true">
  <rect x="4" y="18" width="60" height="38" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)"/>
  <text x="34" y="34" text-anchor="middle" font-size="9" font-weight="700" fill="var(--sd-text)">原厂拾音</text>
  <text x="34" y="46" text-anchor="middle" font-size="7.5" fill="var(--sd-sub)">+ 原厂识别</text>
  <!-- Top path: 原厂识别直接触发官方响应 -->
  <path d="M64 26 L94 18 L192 18" fill="none" stroke="var(--sd-amber)" stroke-width="1.6"/>
  <circle r="2.8" fill="var(--sd-amber)">
    <animate attributeName="cx" values="66;94;190" keyTimes="0;0.24;1" dur="1.35s" repeatCount="indefinite"/>
    <animate attributeName="cy" values="26;18;18" keyTimes="0;0.24;1" dur="1.35s" repeatCount="indefinite"/>
  </circle>
  <text x="142" y="13" text-anchor="middle" font-size="7.5" fill="var(--sd-amber)">直接播报</text>
  <!-- Bottom path: 写日志 -> 本地轮询 -> 本地技能 -->
  <path d="M64 48 L92 52" fill="none" stroke="var(--sd-muted)" stroke-width="1.5"/>
  <rect x="92" y="34" width="62" height="34" rx="8" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)"/>
  <line x1="100" y1="43" x2="144" y2="43" stroke="var(--sd-muted)" stroke-width="1.8" stroke-linecap="round"/>
  <line x1="100" y1="51" x2="138" y2="51" stroke="var(--sd-muted)" stroke-width="1.8" stroke-linecap="round"/>
  <line x1="100" y1="59" x2="146" y2="59" stroke="var(--sd-muted)" stroke-width="1.8" stroke-linecap="round"/>
  <rect x="98" y="39" width="50" height="4.5" rx="2.2" fill="var(--sd-accent)" opacity="0.55"><animate attributeName="y" values="39;58;39" dur="1.6s" repeatCount="indefinite"/></rect>
  <text x="123" y="31" text-anchor="middle" font-size="7.2" fill="var(--sd-sub)">轮询日志</text>
  <line x1="154" y1="52" x2="192" y2="52" stroke="var(--sd-accent)" stroke-width="1.6"/>
  <circle r="2.8" cy="52" fill="var(--sd-accent)"><animate attributeName="cx" values="157;189" dur="1.35s" repeatCount="indefinite"/></circle>
  <!-- Right side: 官方响应 vs 本地响应 抢答 -->
  <rect x="192" y="6" width="88" height="24" rx="7" fill="var(--sd-box-fill)" stroke="var(--sd-amber)" stroke-width="1.3"/>
  <text x="236" y="21" text-anchor="middle" font-size="8.5" font-weight="600" fill="var(--sd-amber)">官方响应</text>
  <rect x="192" y="40" width="88" height="24" rx="7" fill="var(--sd-box-fill)" stroke="var(--sd-accent)" stroke-width="1.3"/>
  <text x="236" y="55" text-anchor="middle" font-size="8.5" font-weight="700" fill="var(--sd-text)">本地技能响应</text>
  <text x="236" y="37.5" text-anchor="middle" font-size="7.2" font-weight="700" fill="var(--sd-warn)">⇅ 两者抢答</text>
</svg>"##;

const XIAOMI_AIVS_HOOK_SVG: &str = r##"<svg viewBox="0 0 284 74" width="100%" height="100%" aria-hidden="true">
  <rect x="4" y="14" width="60" height="36" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)"/>
  <text x="34" y="30" text-anchor="middle" font-size="9" font-weight="700" fill="var(--sd-text)">原厂拾音</text>
  <text x="34" y="42" text-anchor="middle" font-size="7.5" fill="var(--sd-sub)">+ 原厂识别</text>
  <line x1="64" y1="32" x2="96" y2="32" stroke="var(--sd-stroke)" stroke-width="1.6"/>
  <circle r="3" cy="32" fill="var(--sd-stroke)"><animate attributeName="cx" values="67;93" dur="1.3s" repeatCount="indefinite"/></circle>
  <rect x="96" y="10" width="68" height="44" rx="10" fill="var(--sd-box-fill)" stroke="var(--sd-accent)" stroke-width="1.6"/>
  <text x="130" y="29" text-anchor="middle" font-size="9.5" font-weight="700" fill="var(--sd-text)">语音接管</text>
  <text x="130" y="43" text-anchor="middle" font-size="7.5" font-weight="600" fill="var(--sd-accent)">按规则过滤</text>
  <line x1="130" y1="54" x2="130" y2="65" stroke="var(--sd-warn)" stroke-width="1.4" stroke-dasharray="2 2"/>
  <circle cx="130" cy="64" r="5" fill="var(--sd-warn)" opacity="0.22"><animate attributeName="r" values="4;6.5;4" dur="1.6s" repeatCount="indefinite"/></circle>
  <path d="M127.5 61.5 L132.5 66.5 M132.5 61.5 L127.5 66.5" stroke="var(--sd-warn)" stroke-width="1.5" stroke-linecap="round"/>
  <text x="140" y="67.5" font-size="7.5" fill="var(--sd-warn)">丢弃官方响应</text>
  <line x1="164" y1="32" x2="212" y2="32" stroke="var(--sd-accent)" stroke-width="1.8"/>
  <circle r="3.2" cy="32" fill="var(--sd-accent)"><animate attributeName="cx" values="167;209" dur="1.1s" repeatCount="indefinite"/></circle>
  <rect x="212" y="14" width="68" height="36" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)"/>
  <text x="246" y="30" text-anchor="middle" font-size="9.5" font-weight="700" fill="var(--sd-text)">本地技能</text>
  <text x="246" y="42" text-anchor="middle" font-size="7.5" fill="var(--sd-accent)">独占响应</text>
</svg>"##;

const XIAOMI_AEC_UPLINK_SVG: &str = r##"<svg viewBox="0 0 284 74" width="100%" height="100%" aria-hidden="true">
  <rect x="4" y="12" width="64" height="42" rx="10" fill="var(--sd-box-fill)" stroke="var(--sd-accent)" stroke-width="1.6"/>
  <text x="36" y="30" text-anchor="middle" font-size="9.5" font-weight="700" fill="var(--sd-text)">原厂拾音</text>
  <text x="36" y="44" text-anchor="middle" font-size="7.5" font-weight="600" fill="var(--sd-accent)">纯净 AEC</text>
  <rect x="78" y="25" width="4" height="16" rx="2" fill="var(--sd-accent)" opacity="0.9"><animate attributeName="height" values="8;24;8" dur="1.0s" repeatCount="indefinite"/><animate attributeName="y" values="29;21;29" dur="1.0s" repeatCount="indefinite"/></rect>
  <rect x="86" y="25" width="4" height="16" rx="2" fill="var(--sd-accent)" opacity="0.9"><animate attributeName="height" values="20;8;20" dur="1.12s" repeatCount="indefinite"/><animate attributeName="y" values="23;29;23" dur="1.12s" repeatCount="indefinite"/></rect>
  <rect x="94" y="25" width="4" height="16" rx="2" fill="var(--sd-accent)" opacity="0.9"><animate attributeName="height" values="8;24;8" dur="1.24s" repeatCount="indefinite"/><animate attributeName="y" values="29;21;29" dur="1.24s" repeatCount="indefinite"/></rect>
  <rect x="102" y="25" width="4" height="16" rx="2" fill="var(--sd-accent)" opacity="0.9"><animate attributeName="height" values="20;8;20" dur="1.36s" repeatCount="indefinite"/><animate attributeName="y" values="23;29;23" dur="1.36s" repeatCount="indefinite"/></rect>
  <rect x="110" y="25" width="4" height="16" rx="2" fill="var(--sd-accent)" opacity="0.9"><animate attributeName="height" values="8;24;8" dur="1.48s" repeatCount="indefinite"/><animate attributeName="y" values="29;21;29" dur="1.48s" repeatCount="indefinite"/></rect>
  <text x="96" y="65" text-anchor="middle" font-size="7.5" fill="var(--sd-accent)">纯净音频流</text>
  <rect x="124" y="12" width="82" height="42" rx="10" fill="var(--sd-box-fill)" stroke="var(--sd-stroke)" stroke-width="1.5"/>
  <text x="165" y="30" text-anchor="middle" font-size="9" font-weight="700" fill="var(--sd-text)">第三方引擎</text>
  <text x="165" y="44" text-anchor="middle" font-size="7.5" fill="var(--sd-accent)">独立唤醒+识别</text>
  <line x1="206" y1="33" x2="228" y2="33" stroke="var(--sd-accent)" stroke-width="1.8"/>
  <circle r="3" cy="33" fill="var(--sd-accent)"><animate attributeName="cx" values="209;225" dur="1.1s" repeatCount="indefinite"/></circle>
  <rect x="228" y="15" width="52" height="36" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)"/>
  <text x="254" y="31" text-anchor="middle" font-size="9" font-weight="700" fill="var(--sd-text)">独立</text>
  <text x="254" y="43" text-anchor="middle" font-size="8" fill="var(--sd-accent)">响应链路</text>
</svg>"##;
