#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
#[cfg(target_os = "linux")]
use tracing::info;
use xa_agent_protocol::{
    DeviceInfo, EchoProbeSummary, InterruptMode, NativeTtsCapability, OutputCapability,
    PlaybackStatus, SpeakerCapabilities,
};

#[cfg(target_os = "linux")]
use crate::audio_probe::{ProbeError, ProbeProcessTracker};
#[cfg(target_os = "linux")]
use crate::audio_profile::EchoRefProfile;
use crate::audio_profile::AudioProfile;
use crate::config::AgentConfig;
use crate::executor::{PcmStreamManager, SpeakerExecutor};
use crate::hook_bridge::AivsHookBridge;
use crate::platform::{
    AudioOutput, DialogSignal, InputKind, InputProviderDesc, InputSink, MediaControl,
    SpeakerPlatform, VoiceInput,
};
#[cfg(target_os = "linux")]
use crate::platforms::generic_linux::EchoRefPacker;
use crate::platforms::generic_linux::{AlsaCaptureObserver, AlsaCaptureRole, AlsaUplinkInput};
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
// 2b. XiaomiAecUplinkInput: LX06 ALSA dsnoop capture with hardware echo reference
// ============================================================================

#[cfg(target_os = "linux")]
const LOOPBACK_STATE_DIR: &str = "/tmp/xa-agent";
#[cfg(target_os = "linux")]
const LOOPBACK_BEFORE_PATH: &str = "/tmp/xa-agent/loopback.before";

/// Captures the model's configured ALSA echo-reference PCM stream alongside
/// stock `mipns-xiaomi` without `LD_PRELOAD` or restarting PNS. The active
/// `AudioProfile` determines device, native format, channel layout, decimation
/// and gain metadata.
pub struct XiaomiAecUplinkInput {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    profile_initialized: Arc<AtomicBool>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    available: Arc<AtomicBool>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    profile: Arc<RwLock<AudioProfile>>,
    inner: AlsaUplinkInput,
}

impl XiaomiAecUplinkInput {
    fn new(
        profile_initialized: Arc<AtomicBool>,
        available: Arc<AtomicBool>,
        profile: Arc<RwLock<AudioProfile>>,
        _led: Arc<XiaomiLed>,
    ) -> Self {
        Self {
            profile_initialized,
            available,
            inner: AlsaUplinkInput::with_profile(
                "xiaomi_aec_uplink",
                profile.clone(),
                AlsaCaptureRole::FullDuplexEchoReference,
            ),
            profile,
        }
    }
}

const INDICATOR_LED_TIMEOUT: Duration = Duration::from_secs(90);

struct XiaomiLedState {
    indicator: xa_agent_protocol::IndicatorState,
    indicator_since: Option<tokio::time::Instant>,
    capture_active: bool,
    l1_on: bool,
    l2_on: bool,
    refresher: Option<(watch::Sender<bool>, JoinHandle<()>)>,
}

impl XiaomiLedState {
    fn is_active(&self) -> bool {
        self.capture_active || !matches!(self.indicator, xa_agent_protocol::IndicatorState::Idle)
    }
}

/// Serialized LED state controller shared by server `SetIndicator` commands and
/// local microphone capture lifecycle events. The microphone-in-use light (L1)
/// stays lit whenever ALSA capture is active unless the server requested the
/// Thinking/Speaking effect (L2).
///
/// Stock `mipns-xiaomi` runs its own LED state machine and can switch these
/// effects off while a realtime session is capturing, so while active a
/// refresher polls `led status` every 2 s and only re-shows a missing effect
/// (without shutting a running breathing effect). When returning to Idle or
/// entering standby, the refresher is explicitly cancelled and awaited so zero
/// hardware polling occurs in idle/standby.
struct XiaomiLed {
    state: Mutex<XiaomiLedState>,
}

impl XiaomiLed {
    fn new() -> Self {
        Self {
            state: Mutex::new(XiaomiLedState {
                indicator: xa_agent_protocol::IndicatorState::Idle,
                indicator_since: None,
                capture_active: false,
                l1_on: false,
                l2_on: false,
                refresher: None,
            }),
        }
    }

    async fn set_indicator(self: &Arc<Self>, state: xa_agent_protocol::IndicatorState) {
        let stop_handle = {
            let mut st = self.state.lock().await;
            st.indicator = state;
            st.indicator_since = if matches!(state, xa_agent_protocol::IndicatorState::Idle) {
                None
            } else {
                Some(tokio::time::Instant::now())
            };
            self.apply_locked(&mut st).await;
            self.reconcile_refresher_locked(&mut st)
        };
        Self::stop_refresher_handle(stop_handle).await;
    }

    #[allow(dead_code)]
    async fn set_capture_active(self: &Arc<Self>, active: bool) {
        let stop_handle = {
            let mut st = self.state.lock().await;
            st.capture_active = active;
            self.apply_locked(&mut st).await;
            self.reconcile_refresher_locked(&mut st)
        };
        Self::stop_refresher_handle(stop_handle).await;
    }

    /// Stops any active LED refresher task, resets indicator/capture state to
    /// Idle, and explicitly turns off L1/L2 on hardware. Called during standby
    /// and disconnect cleanup to guarantee zero-footprint standby. Only marks
    /// hardware LEDs off when `ubus` confirms success so failed shutoffs remain
    /// retryable on subsequent transitions.
    async fn shutdown(self: &Arc<Self>) -> Result<()> {
        let stop_handle = {
            let mut st = self.state.lock().await;
            st.indicator = xa_agent_protocol::IndicatorState::Idle;
            st.indicator_since = None;
            st.capture_active = false;
            st.refresher.take()
        };
        Self::stop_refresher_handle(stop_handle).await;
        let mut st = self.state.lock().await;
        let mut errors = Vec::new();
        if st.l1_on {
            match run_ubus_quiet(&["call", "led", "shut", r#"{"L":6}"#]).await {
                Ok(()) => st.l1_on = false,
                Err(err) => errors.push(format!("L6 shut: {err}")),
            }
        }
        if st.l2_on {
            match run_ubus_quiet(&["call", "led", "shut", r#"{"L":2}"#]).await {
                Ok(()) => st.l2_on = false,
                Err(err) => errors.push(format!("L2 shut: {err}")),
            }
        }
        if !errors.is_empty() {
            bail!("failed to extinguish speaker LEDs: {}", errors.join("; "));
        }
        Ok(())
    }

    fn reconcile_refresher_locked(
        self: &Arc<Self>,
        st: &mut XiaomiLedState,
    ) -> Option<(watch::Sender<bool>, JoinHandle<()>)> {
        if st.is_active() {
            if st.refresher.is_none() {
                let (stop_tx, mut stop_rx) = watch::channel(false);
                let led = self.clone();
                let handle = tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            biased;
                            _ = stop_rx.changed() => {
                                if *stop_rx.borrow() {
                                    break;
                                }
                            }
                            _ = tokio::time::sleep(Duration::from_millis(2000)) => {}
                        }
                        if *stop_rx.borrow() {
                            break;
                        }
                        let effects = tokio::select! {
                            biased;
                            _ = stop_rx.changed() => break,
                            effects = led_status_effects() => effects,
                        };
                        let mut st = led.state.lock().await;
                        if *stop_rx.borrow() || !st.is_active() {
                            break;
                        }
                        // Timeout guard: extinguish stale interaction LEDs if the server
                        // stops updating (e.g. crash or dropped Idle command).
                        if !st.capture_active
                            && st
                                .indicator_since
                                .is_some_and(|since| since.elapsed() >= INDICATOR_LED_TIMEOUT)
                        {
                            st.indicator = xa_agent_protocol::IndicatorState::Idle;
                            st.indicator_since = None;
                            led.apply_locked(&mut st).await;
                            st.refresher = None;
                            break;
                        }
                        // Only sync tracked on/off when `ubus call led status`
                        // succeeded; query timeouts/errors must not overwrite
                        // tracked state as extinguished.
                        if let Some((has_l1, has_l2)) = effects {
                            st.l1_on = has_l1;
                            st.l2_on = has_l2;
                            led.apply_locked(&mut st).await;
                        }
                    }
                });
                st.refresher = Some((stop_tx, handle));
            }
            None
        } else {
            st.refresher.take()
        }
    }

    async fn stop_refresher_handle(handle: Option<(watch::Sender<bool>, JoinHandle<()>)>) {
        if let Some((stop_tx, mut handle)) = handle {
            let _ = stop_tx.send(true);
            if tokio::time::timeout(Duration::from_millis(500), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
                let _ = handle.await;
            }
        }
    }

    async fn apply_locked(&self, st: &mut XiaomiLedState) {
        use xa_agent_protocol::IndicatorState;
        let want_l2 = matches!(
            st.indicator,
            IndicatorState::Thinking | IndicatorState::Speaking
        );
        let want_l1 =
            !want_l2 && (matches!(st.indicator, IndicatorState::Listening) || st.capture_active);
        if want_l2 {
            if st.l1_on {
                match run_ubus_quiet(&["call", "led", "shut", r#"{"L":6}"#]).await {
                    Ok(()) => st.l1_on = false,
                    Err(err) => warn!(error = %err, "failed to shut LED L6"),
                }
            }
            if !st.l2_on {
                match run_ubus_quiet(&["call", "led", "show", r#"{"L":2}"#]).await {
                    Ok(()) => st.l2_on = true,
                    Err(err) => warn!(error = %err, "failed to show LED L2"),
                }
            }
        } else if want_l1 {
            if st.l2_on {
                match run_ubus_quiet(&["call", "led", "shut", r#"{"L":2}"#]).await {
                    Ok(()) => st.l2_on = false,
                    Err(err) => warn!(error = %err, "failed to shut LED L2"),
                }
            }
            if !st.l1_on {
                match run_ubus_quiet(&["call", "led", "show", r#"{"L":6}"#]).await {
                    Ok(()) => st.l1_on = true,
                    Err(err) => warn!(error = %err, "failed to show LED L6"),
                }
            }
        } else {
            if st.l1_on {
                match run_ubus_quiet(&["call", "led", "shut", r#"{"L":6}"#]).await {
                    Ok(()) => st.l1_on = false,
                    Err(err) => warn!(error = %err, "failed to shut LED L6"),
                }
            }
            if st.l2_on {
                match run_ubus_quiet(&["call", "led", "shut", r#"{"L":2}"#]).await {
                    Ok(()) => st.l2_on = false,
                    Err(err) => warn!(error = %err, "failed to shut LED L2"),
                }
            }
        }
    }
}

async fn led_status_effects() -> Option<(bool, bool)> {
    let mut cmd = tokio::process::Command::new("ubus");
    cmd.args(["-t", "1", "call", "led", "status"])
        .kill_on_drop(true);
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_millis(1500), cmd.output()).await else {
        return None;
    };
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Some((
        text.contains("\"type\": 6") || text.contains("\"type\":6"),
        text.contains("\"type\": 2") || text.contains("\"type\":2"),
    ))
}

#[allow(dead_code)]
struct XiaomiCaptureLed {
    led: Arc<XiaomiLed>,
}

#[async_trait]
impl AlsaCaptureObserver for XiaomiCaptureLed {
    async fn on_capture_started(&self) {
        self.led.set_capture_active(true).await;
    }

    async fn on_capture_stopped(&self) {
        self.led.set_capture_active(false).await;
    }
}

#[cfg(target_os = "linux")]
fn active_loopback_control(profile: &Arc<RwLock<AudioProfile>>) -> Option<String> {
    let guard = profile.read().unwrap_or_else(|e| e.into_inner());
    guard
        .full_duplex
        .as_ref()
        .and_then(|full| full.loopback_control.clone())
}

#[async_trait]
impl VoiceInput for XiaomiAecUplinkInput {
    fn descriptor(&self) -> InputProviderDesc {
        self.inner.descriptor()
    }

    async fn start(&self, sink: InputSink, params: serde_json::Value) -> Result<String> {
        self.stop().await?;

        #[cfg(not(target_os = "linux"))]
        {
            let _ = (sink, params);
            bail!("xiaomi_aec_uplink is only supported on Linux speakers");
        }

        #[cfg(target_os = "linux")]
        {
            if !self.profile_initialized.load(Ordering::Acquire) {
                bail!("xiaomi_aec_uplink 音频配置尚未初始化");
            }
            if !self.available.load(Ordering::Acquire) {
                bail!("xiaomi_aec_uplink 未通过回声参考探测，仅支持半双工");
            }
            let control = active_loopback_control(&self.profile);
            let lease = if let Some(control) = control.as_deref() {
                Some(LoopbackLease::acquire(control).await.map_err(|err| match err {
                    LoopbackAcquireError::Unavailable(e)
                    | LoopbackAcquireError::RecoveryRequired(e) => e,
                })?)
            } else {
                None
            };
            match self.inner.start(sink, params).await {
                Ok(detail) => {
                    info!(%detail, "xiaomi_aec_uplink started (ALSA echo-ref -> server AEC3)");
                    Ok(detail)
                }
                Err(err) => {
                    if let Some(lease) = lease {
                        if let Err(restore_err) = lease.restore().await {
                            return Err(err.context(format!(
                                "failed to restore loopback mixer state after start failure: {restore_err:#}"
                            )));
                        }
                    }
                    Err(err)
                }
            }
        }
    }

    async fn stop(&self) -> Result<()> {
        let mut errors = Vec::new();
        if let Err(err) = self.inner.stop().await {
            errors.push(err.to_string());
        }
        #[cfg(target_os = "linux")]
        if let Err(err) = LoopbackLease::recover_saved_state().await {
            errors.push(err.to_string());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            bail!(
                "无法完全停止 ALSA 回声参考采集: {}",
                errors.join("; ")
            )
        }
    }

    fn active_uplink_stream(&self) -> Option<(u32, bool)> {
        self.inner.active_uplink_stream()
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_loopback_enable(stdout: &str) -> Option<String> {
    stdout.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Item0:")?.trim();
        let value = rest.strip_prefix('\'')?.strip_suffix('\'')?;
        matches!(value, "Enable" | "Disable").then(|| value.to_string())
    })
}

/// Categorized error from acquiring a transactional ALSA loopback mixer lease.
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug)]
enum LoopbackAcquireError {
    /// Failed before mutating hardware or rolled back cleanly after a failure.
    Unavailable(anyhow::Error),
    /// Mixer state may have been mutated and rollback failed — caller MUST
    /// enter `RecoveryRequired` rather than treating it as ordinary unsupported.
    RecoveryRequired(anyhow::Error),
}

/// Pure transactional state machine for acquiring a mixer control lease:
/// persists the prior value before any write, rolls back on ANY write/verify
/// error, and promotes rollback failures to `RecoveryRequired`.
#[cfg(any(target_os = "linux", test))]
async fn acquire_loopback_transaction<FRead, FutRead, FSave, FWrite, FutWrite, FRecover, FutRecover>(
    control: &str,
    mut read_control: FRead,
    mut save_before: FSave,
    mut write_enable: FWrite,
    mut recover_saved: FRecover,
) -> std::result::Result<bool, LoopbackAcquireError>
where
    FRead: FnMut() -> FutRead,
    FutRead: std::future::Future<Output = Result<String>>,
    FSave: FnMut(&str) -> Result<()>,
    FWrite: FnMut() -> FutWrite,
    FutWrite: std::future::Future<Output = Result<()>>,
    FRecover: FnMut() -> FutRecover,
    FutRecover: std::future::Future<Output = Result<()>>,
{
    let current = read_control()
        .await
        .map_err(LoopbackAcquireError::Unavailable)?;
    if current == "Enable" {
        return Ok(false);
    }
    save_before(&current).map_err(LoopbackAcquireError::Unavailable)?;

    let apply_result: Result<()> = async {
        write_enable().await?;
        let verified = read_control().await?;
        if verified != "Enable" {
            bail!("mixer control '{control}' read back '{verified}' instead of 'Enable'");
        }
        Ok(())
    }
    .await;

    if let Err(apply_err) = apply_result {
        match recover_saved().await {
            Ok(()) => Err(LoopbackAcquireError::Unavailable(apply_err)),
            Err(recover_err) => Err(LoopbackAcquireError::RecoveryRequired(
                apply_err.context(format!(
                    "failed to roll back mixer control '{control}': {recover_err:#}"
                )),
            )),
        }
    } else {
        Ok(true)
    }
}

#[cfg(target_os = "linux")]
const AMIXER_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(target_os = "linux")]
struct LoopbackLease {
    owns_restore: bool,
}

#[cfg(target_os = "linux")]
impl LoopbackLease {
    async fn acquire(control: &str) -> std::result::Result<Self, LoopbackAcquireError> {
        let owns_restore = acquire_loopback_transaction(
            control,
            || read_loopback_control(control),
            |current| {
                let save_path = Path::new(LOOPBACK_BEFORE_PATH);
                if !save_path.exists() {
                    std::fs::create_dir_all(LOOPBACK_STATE_DIR)?;
                    let tmp_path = format!("{LOOPBACK_BEFORE_PATH}.tmp");
                    std::fs::write(&tmp_path, format!("{control}\t{current}\n"))?;
                    std::fs::rename(&tmp_path, save_path)?;
                }
                Ok(())
            },
            || write_loopback_control(control, "Enable"),
            || Self::recover_saved_state(),
        )
        .await?;
        Ok(Self { owns_restore })
    }

    async fn restore(self) -> Result<()> {
        if self.owns_restore {
            Self::recover_saved_state().await?;
        }
        Ok(())
    }

    /// Restores any ALSA loopback mixer override recorded in
    /// [`LOOPBACK_BEFORE_PATH`], regardless of the currently configured profile.
    /// Safe to invoke during cold-boot/standby recovery after a crash or failed probe.
    async fn recover_saved_state() -> Result<()> {
        let save_path = Path::new(LOOPBACK_BEFORE_PATH);
        if !save_path.exists() {
            return Ok(());
        }
        let saved = std::fs::read_to_string(save_path)?;
        let (saved_control, previous) = match saved.trim().split_once('\t') {
            Some((saved_control, previous)) => {
                (saved_control.trim().to_string(), previous.trim().to_string())
            }
            None => ("Loopback Enable".to_string(), saved.trim().to_string()),
        };
        if previous != "Enable" && previous != "Disable" {
            bail!("invalid saved mixer control value: {previous}");
        }
        let target_control = if saved_control.is_empty() {
            "Loopback Enable"
        } else {
            saved_control.as_str()
        };
        write_loopback_control(target_control, &previous).await?;
        let verified = read_loopback_control(target_control).await?;
        if verified != previous {
            bail!("failed to restore mixer control '{target_control}'={previous} (got {verified})");
        }
        std::fs::remove_file(save_path)?;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
async fn read_loopback_control(control: &str) -> Result<String> {
    let mut cmd = tokio::process::Command::new("amixer");
    cmd.args(["-c", "0", "sget", control]).kill_on_drop(true);
    let out = tokio::time::timeout(AMIXER_TIMEOUT, cmd.output())
        .await
        .with_context(|| format!("timed out executing amixer sget '{control}'"))?
        .with_context(|| format!("failed to execute amixer sget '{control}'"))?;
    if !out.status.success() {
        bail!("amixer could not read mixer control '{control}'");
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_loopback_enable(&stdout).with_context(|| format!("mixer control '{control}' not available"))
}

#[cfg(target_os = "linux")]
async fn write_loopback_control(control: &str, value: &str) -> Result<()> {
    let mut cmd = tokio::process::Command::new("amixer");
    cmd.args(["-c", "0", "sset", control, value])
        .kill_on_drop(true);
    let status = tokio::time::timeout(AMIXER_TIMEOUT, cmd.status())
        .await
        .with_context(|| format!("timed out executing amixer sset '{control}' {value}"))?
        .with_context(|| format!("failed to execute amixer sset '{control}' {value}"))?;
    if !status.success() {
        bail!("amixer sset '{control}' {value} exited with {status}");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
enum XiaomiProbeOutcome {
    Passed(crate::audio_probe::EchoProbeReport),
    Busy(String),
    Unsupported(String),
    RestoreFailed(String),
}

#[cfg(target_os = "linux")]
async fn probe_xiaomi_echo_reference(
    full: &EchoRefProfile,
    playback_device: Option<&str>,
    tracker: &ProbeProcessTracker,
) -> XiaomiProbeOutcome {
    // Validate the full packing pipeline before touching any ALSA mixer control.
    if let Err(err) = EchoRefPacker::from_profile(full) {
        return XiaomiProbeOutcome::Unsupported(format!(
            "echo reference packing pipeline validation failed: {err:#}"
        ));
    }
    let lease = if let Some(control) = full.loopback_control.as_deref() {
        match LoopbackLease::acquire(control).await {
            Ok(lease) => Some(lease),
            Err(LoopbackAcquireError::Unavailable(err)) => {
                return XiaomiProbeOutcome::Unsupported(format!("{err:#}"));
            }
            Err(LoopbackAcquireError::RecoveryRequired(err)) => {
                return XiaomiProbeOutcome::RestoreFailed(format!("{err:#}"));
            }
        }
    } else {
        None
    };
    let probe_result =
        crate::audio_probe::probe_echo_reference(full, playback_device, tracker).await;
    let restore_result = if let Some(lease) = lease {
        lease.restore().await
    } else {
        Ok(())
    };
    match (probe_result, restore_result) {
        (Ok(report), Ok(())) => XiaomiProbeOutcome::Passed(report),
        (Err(ProbeError::Busy(err)), Ok(())) => XiaomiProbeOutcome::Busy(format!("{err:#}")),
        (Err(ProbeError::Unsupported(err)), Ok(())) => {
            XiaomiProbeOutcome::Unsupported(format!("{err:#}"))
        }
        (Err(ProbeError::RecoveryRequired(err)), Ok(())) => {
            XiaomiProbeOutcome::RestoreFailed(format!("{err:#}"))
        }
        (Err(ProbeError::RecoveryRequired(err)), Err(restore_err)) => {
            XiaomiProbeOutcome::RestoreFailed(format!(
                "{err:#}; also failed to restore loopback mixer state: {restore_err:#}"
            ))
        }
        (Ok(_), Err(restore_err)) => XiaomiProbeOutcome::RestoreFailed(format!(
            "echo probe passed but failed to restore loopback mixer state: {restore_err:#}"
        )),
        (Err(ProbeError::Busy(err) | ProbeError::Unsupported(err)), Err(restore_err)) => {
            XiaomiProbeOutcome::RestoreFailed(format!(
                "echo probe failed ({err:#}) and failed to restore loopback mixer state: {restore_err:#}"
            ))
        }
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
        self.pcm_streams.cancel_all().await?;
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

struct CachedXiaomiIdentity {
    base_info: DeviceInfo,
    native_tts: Option<NativeTtsCapability>,
}

pub struct XiaomiPlatform {
    default_input: &'static str,
    profile_initialized: Arc<AtomicBool>,
    aec_available: Arc<AtomicBool>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    profile: Arc<RwLock<AudioProfile>>,
    cached_identity: RwLock<Option<CachedXiaomiIdentity>>,
    probe_lock: Mutex<()>,
    probe_summary: RwLock<EchoProbeSummary>,
    #[cfg(target_os = "linux")]
    probe_processes: ProbeProcessTracker,
    led: Arc<XiaomiLed>,
    audio_config: crate::config::AudioConfig,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    playback_alsa_device: Option<String>,
    hook_input: Arc<XiaomiAivsHookInput>,
    log_poll_input: Arc<XiaomiLogPollInput>,
    aec_uplink_input: Arc<XiaomiAecUplinkInput>,
    uplink_input: Arc<AlsaUplinkInput>,
    output: Arc<XiaomiAudioOutput>,
    media: Arc<XiaomiMediaControl>,
    executor: SpeakerExecutor,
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
        let profile_initialized = Arc::new(AtomicBool::new(false));
        let aec_available = Arc::new(AtomicBool::new(false));
        let led = Arc::new(XiaomiLed::new());
        let profile = Arc::new(RwLock::new(AudioProfile::portable_default()));
        Self {
            default_input,
            aec_uplink_input: Arc::new(XiaomiAecUplinkInput::new(
                profile_initialized.clone(),
                aec_available.clone(),
                profile.clone(),
                led.clone(),
            )),
            profile_initialized,
            aec_available,
            profile: profile.clone(),
            cached_identity: RwLock::new(None),
            probe_lock: Mutex::new(()),
            probe_summary: RwLock::new(EchoProbeSummary::NotProbed),
            #[cfg(target_os = "linux")]
            probe_processes: ProbeProcessTracker::new(),
            led: led.clone(),
            audio_config: config.audio.clone(),
            playback_alsa_device: config.playback.alsa_device.clone(),
            hook_input: Arc::new(XiaomiAivsHookInput::new(config.watcher.enable_aivs_hook)),
            log_poll_input: Arc::new(XiaomiLogPollInput::new(config, executor.clone())),
            uplink_input: Arc::new(AlsaUplinkInput::with_profile(
                "pcm_uplink",
                profile,
                AlsaCaptureRole::HalfDuplex,
            )),
            output: Arc::new(XiaomiAudioOutput {
                executor: executor.clone(),
                pcm_streams,
            }),
            media: Arc::new(XiaomiMediaControl {
                executor: executor.clone(),
            }),
            executor,
        }
    }

    fn current_probe_summary(&self) -> EchoProbeSummary {
        self.probe_summary
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_probe_summary(&self, next: EchoProbeSummary) -> bool {
        let mut guard = self.probe_summary.write().unwrap_or_else(|e| e.into_inner());
        if *guard == next {
            false
        } else {
            *guard = next;
            true
        }
    }
}

#[async_trait]
impl SpeakerPlatform for XiaomiPlatform {
    fn vendor(&self) -> &'static str {
        "xiaomi"
    }

    async fn initialize(&self, id_override: Option<&str>) -> Result<()> {
        let mut base_info = self.executor.read_device_info(id_override).await;
        base_info.vendor = self.vendor().to_string();
        let resolved = AudioProfile::resolve(&base_info.model, &self.audio_config);
        *self.profile.write().unwrap_or_else(|e| e.into_inner()) = resolved.clone();
        self.profile_initialized.store(true, Ordering::Release);
        let initial_summary = if resolved.full_duplex.is_some() {
            EchoProbeSummary::NotProbed
        } else {
            EchoProbeSummary::NotConfigured
        };
        let _ = self.set_probe_summary(initial_summary);
        let native_tts = self.executor.probe_native_tts_capability().await;
        *self
            .cached_identity
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(CachedXiaomiIdentity {
            base_info,
            native_tts,
        });
        Ok(())
    }

    async fn device_info(&self, id_override: Option<&str>) -> DeviceInfo {
        let cached = {
            self.cached_identity
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|c| (c.base_info.clone(), c.native_tts.clone()))
        };
        let (mut info, native_tts) = match cached {
            Some(pair) => pair,
            None => {
                let mut info = self.executor.read_device_info(id_override).await;
                info.vendor = self.vendor().to_string();
                let native_tts = self.executor.probe_native_tts_capability().await;
                (info, native_tts)
            }
        };
        // Dynamic microphone mute state is never frozen in the static identity
        // cache: refresh it on every snapshot so reconnects see live status.
        info.mic_muted = self.mic_muted().await;
        info.speaker_caps = SpeakerCapabilities {
            reopen_mic: true,
            capture_all: true,
            send_udp: true,
            outputs: self.output.capabilities(),
            native_tts,
            audio_session: Some(self.audio_session_capability()),
        };
        info.echo_probe = Some(self.current_probe_summary());
        info
    }

    async fn mic_muted(&self) -> Option<bool> {
        #[cfg(target_os = "linux")]
        {
            let dir = Path::new("/tmp/mipns");
            dir.is_dir().then(|| dir.join("mute").try_exists().ok()).flatten()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    async fn probe_audio_capability(&self) -> Result<bool> {
        let _guard = self.probe_lock.lock().await;
        if !self.profile_initialized.load(Ordering::Acquire) {
            bail!("音箱音频配置尚未初始化，请先执行平台初始化");
        }
        match self.current_probe_summary() {
            EchoProbeSummary::Passed { .. }
            | EchoProbeSummary::NotConfigured
            | EchoProbeSummary::Unsupported { .. } => return Ok(false),
            EchoProbeSummary::RecoveryRequired { reason } => {
                #[cfg(target_os = "linux")]
                if let Err(err) = LoopbackLease::recover_saved_state().await {
                    bail!("ALSA loopback 混音器状态尚未恢复 ({reason}): {err}");
                }
                #[cfg(not(target_os = "linux"))]
                let _ = reason;
                let _ = self.set_probe_summary(EchoProbeSummary::NotProbed);
            }
            EchoProbeSummary::NotProbed | EchoProbeSummary::Busy { .. } => {}
        }

        let full = {
            let guard = self.profile.read().unwrap_or_else(|e| e.into_inner());
            guard.full_duplex.clone()
        };
        let model = {
            let guard = self
                .cached_identity
                .read()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .map(|c| c.base_info.model.clone())
                .unwrap_or_else(|| "unknown".to_string())
        };
        let Some(full) = full else {
            debug!(
                %model,
                "no echo reference audio profile for model; reporting half-duplex"
            );
            let prev = self.aec_available.swap(false, Ordering::AcqRel);
            let summary_changed = self.set_probe_summary(EchoProbeSummary::NotConfigured);
            return Ok(prev || summary_changed);
        };

        #[cfg(target_os = "linux")]
        {
            if matches!(
                self.executor.get_play_status().await,
                Ok(PlaybackStatus::Playing)
            ) {
                let reason = "音箱正在播放，推迟回声参考探测".to_string();
                warn!(%model, %reason, "echo reference probe deferred due to active playback");
                let prev = self.aec_available.swap(false, Ordering::AcqRel);
                let summary_changed =
                    self.set_probe_summary(EchoProbeSummary::Busy { reason });
                return Ok(prev || summary_changed);
            }
            match probe_xiaomi_echo_reference(
                &full,
                self.playback_alsa_device.as_deref(),
                &self.probe_processes,
            )
            .await
            {
                XiaomiProbeOutcome::Passed(report) => {
                    info!(
                        %model,
                        device = %full.capture.device,
                        frames = report.frames,
                        mic_rms = report.mic_rms,
                        reference_rms = report.reference_rms,
                        max_correlation = report.max_correlation,
                        best_lag_samples = report.best_lag_samples,
                        "echo reference activation probe passed"
                    );
                    let prev = self.aec_available.swap(true, Ordering::AcqRel);
                    let summary_changed = self.set_probe_summary(report.to_summary());
                    Ok(!prev || summary_changed)
                }
                XiaomiProbeOutcome::Busy(reason) => {
                    warn!(
                        %model,
                        error = %reason,
                        "echo reference probe hit transient busy state; reporting half-duplex and will retry"
                    );
                    let prev = self.aec_available.swap(false, Ordering::AcqRel);
                    let summary_changed =
                        self.set_probe_summary(EchoProbeSummary::Busy { reason });
                    Ok(prev || summary_changed)
                }
                XiaomiProbeOutcome::Unsupported(reason) => {
                    warn!(
                        %model,
                        error = %reason,
                        "echo reference probe failed; reporting half-duplex"
                    );
                    let prev = self.aec_available.swap(false, Ordering::AcqRel);
                    let summary_changed =
                        self.set_probe_summary(EchoProbeSummary::Unsupported { reason });
                    Ok(prev || summary_changed)
                }
                XiaomiProbeOutcome::RestoreFailed(reason) => {
                    tracing::error!(
                        %model,
                        error = %reason,
                        "echo reference probe failed to restore loopback mixer; entering recovery state"
                    );
                    self.aec_available.store(false, Ordering::Release);
                    let _ = self.set_probe_summary(EchoProbeSummary::RecoveryRequired {
                        reason: reason.clone(),
                    });
                    bail!(reason)
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (full, model);
            let prev = self.aec_available.swap(false, Ordering::AcqRel);
            let summary_changed = self.set_probe_summary(EchoProbeSummary::Unsupported {
                reason: "echo reference probe requires Linux".to_string(),
            });
            Ok(prev || summary_changed)
        }
    }

    async fn cleanup_hardware(&self) -> Result<()> {
        // LED is non-critical visual hardware (best-effort shutoff with
        // retained state so subsequent transitions retry); never let a transient
        // LED ubus glitch skip reaping audio subprocesses or restoring loopback.
        if let Err(err) = self.led.shutdown().await {
            warn!(error = %err, "LED shutdown reported best-effort hardware error during cleanup");
        }
        let _guard = self.probe_lock.lock().await;
        #[cfg(target_os = "linux")]
        {
            let mut errors = Vec::new();
            if let Err(err) = self.probe_processes.reap_all().await {
                errors.push(format!("probe subprocess cleanup: {err}"));
            }
            if let Err(err) = LoopbackLease::recover_saved_state().await {
                errors.push(format!("loopback mixer cleanup: {err}"));
            }
            if !errors.is_empty() {
                let reason = errors.join("; ");
                let _ = self.set_probe_summary(EchoProbeSummary::RecoveryRequired {
                    reason: reason.clone(),
                });
                bail!(reason);
            }
        }
        if matches!(
            self.current_probe_summary(),
            EchoProbeSummary::RecoveryRequired { .. }
        ) {
            let _ = self.set_probe_summary(EchoProbeSummary::NotProbed);
        }
        Ok(())
    }

    fn hardware_recovery_required(&self) -> Option<String> {
        #[cfg(target_os = "linux")]
        if self.probe_processes.has_unconfirmed() {
            return Some("probe subprocesses still awaiting confirmed exit".to_string());
        }
        match self.current_probe_summary() {
            EchoProbeSummary::RecoveryRequired { reason } => Some(reason),
            _ => None,
        }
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
                // Synchronized mic + hardware playback reference are streamed to
                // xa-server, which runs AEC3 before delivering mono PCM to skills.
                echo_reference: true,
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
        // Indicator commands are strictly visual presentation (LED ring).
        // Media pause/resume arbitration belongs to server PlaybackCoordinator.
        self.led.set_indicator(state).await;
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
    cmd.arg("-t").arg("1").args(args).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_millis(1500), cmd.output())
        .await
        .context("ubus command timed out")?
        .context("failed to execute ubus")?;
    if !out.status.success() {
        bail!("ubus exited with {}", out.status);
    }
    Ok(())
}

#[cfg(test)]
mod loopback_tests {
    use super::*;

    #[test]
    fn parses_loopback_enable_control_value() {
        let enabled = "Simple mixer control 'Loopback Enable',0\n  Capabilities: enum\n  Items: 'Disable' 'Enable'\n  Item0: 'Enable'\n";
        let disabled = "Simple mixer control 'Loopback Enable',0\n  Capabilities: enum\n  Items: 'Disable' 'Enable'\n  Item0: 'Disable'\n";
        assert_eq!(parse_loopback_enable(enabled).as_deref(), Some("Enable"));
        assert_eq!(parse_loopback_enable(disabled).as_deref(), Some("Disable"));
        assert_eq!(parse_loopback_enable("no control"), None);
    }

    #[tokio::test]
    async fn probe_requires_explicit_initialize_and_cleanup_clears_recovery() {
        let mut cfg = AgentConfig::default();
        cfg.audio.profile = Some(crate::config::AudioProfileOverride {
            full_duplex: Some(crate::config::FullDuplexOverride {
                enabled: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        });
        let platform = XiaomiPlatform::new(&cfg);

        // Calling probe before initialize must fail explicitly instead of
        // relying on implicit `device_info()` side effects.
        let err = platform
            .probe_audio_capability()
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("尚未初始化"), "{err}");

        // Pure read-only device_info must NOT initialize profile or run probe.
        let info = platform.device_info(Some("test-dev")).await;
        assert_eq!(info.device_id, "test-dev");
        assert_eq!(info.echo_probe, Some(EchoProbeSummary::NotProbed));
        assert!(!platform.profile_initialized.load(Ordering::Acquire));

        // Explicit initialize resolves profile without probing.
        platform.initialize(Some("test-dev")).await.unwrap();
        assert!(platform.profile_initialized.load(Ordering::Acquire));
        assert_eq!(platform.current_probe_summary(), EchoProbeSummary::NotProbed);

        // Simulate RecoveryRequired and verify cleanup_hardware resets it.
        platform.set_probe_summary(EchoProbeSummary::RecoveryRequired {
            reason: "simulated restore error".into(),
        });
        platform.cleanup_hardware().await.unwrap();
        assert_eq!(platform.current_probe_summary(), EchoProbeSummary::NotProbed);
    }

    #[tokio::test]
    async fn loopback_transaction_rolls_back_or_enters_recovery_on_verify_read_failure() {
        // Case 1: initial read = Disable, write succeeds, verify read fails, rollback succeeds -> Unavailable.
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let saved = std::sync::atomic::AtomicBool::new(false);
        let recovered = std::sync::atomic::AtomicBool::new(false);
        let err = acquire_loopback_transaction(
            "Loopback Enable",
            || {
                let n = reads.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        Ok("Disable".to_string())
                    } else {
                        bail!("amixer sget verify failed")
                    }
                }
            },
            |val| {
                assert_eq!(val, "Disable");
                saved.store(true, Ordering::SeqCst);
                Ok(())
            },
            || async { Ok(()) },
            || {
                recovered.store(true, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await
        .unwrap_err();
        assert!(saved.load(Ordering::SeqCst));
        assert!(recovered.load(Ordering::SeqCst));
        assert!(matches!(err, LoopbackAcquireError::Unavailable(_)));

        // Case 2: write succeeds, verify read fails, rollback ALSO fails -> RecoveryRequired!
        let reads2 = std::sync::atomic::AtomicUsize::new(0);
        let err2 = acquire_loopback_transaction(
            "Loopback Enable",
            || {
                let n = reads2.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        Ok("Disable".to_string())
                    } else {
                        bail!("amixer sget verify timed out")
                    }
                }
            },
            |_| Ok(()),
            || async { Ok(()) },
            || async { bail!("amixer restore also failed") },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err2, LoopbackAcquireError::RecoveryRequired(_)),
            "failed rollback must promote to RecoveryRequired, got {err2:?}"
        );
    }

    #[tokio::test]
    async fn xiaomi_led_refresher_runs_only_while_active_and_stops_on_shutdown() {
        let led = Arc::new(XiaomiLed::new());
        assert!(led.state.lock().await.refresher.is_none());

        // Listening starts refresher.
        led.set_indicator(xa_agent_protocol::IndicatorState::Listening)
            .await;
        assert!(led.state.lock().await.refresher.is_some());

        // Returning to Idle stops refresher (zero idle polling).
        led.set_indicator(xa_agent_protocol::IndicatorState::Idle)
            .await;
        assert!(led.state.lock().await.refresher.is_none());

        // Listening + disconnect/standby shutdown resets indicator & stops refresher.
        led.set_indicator(xa_agent_protocol::IndicatorState::Listening)
            .await;
        assert!(led.state.lock().await.refresher.is_some());
        let _ = led.shutdown().await;
        let st = led.state.lock().await;
        assert!(st.refresher.is_none());
        assert_eq!(st.indicator, xa_agent_protocol::IndicatorState::Idle);
        assert!(!st.capture_active);
        assert!(!st.l1_on && !st.l2_on);
    }
}
