use std::collections::{HashSet, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::{broadcast, mpsc, watch, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use xa_agent_protocol::{
    AgentMessage, DeviceInfo, InterruptMode, NativeTtsCapability, NativeTtsVoice, PlaybackEvent,
    PlaybackStatus,
};

use crate::platforms::generic_linux::{force_kill_and_verify_dead, kill_and_reap};

const MAX_INTERRUPTED_DIALOGS: usize = 64;
const CMD_TIMEOUT_DEFAULT: Duration = Duration::from_secs(10);
const CMD_TIMEOUT_SPEAK: Duration = Duration::from_secs(60);
const CMD_TIMEOUT_RESTART: Duration = Duration::from_secs(15);
const PCM_QUEUE_CAPACITY: usize = 32;
const MAX_PCM_CHUNK_BYTES: usize = 64 * 1024;
const PCM_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const PCM_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const PCM_CANCEL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

const ALLOWED_PCM_FORMATS: &[&str] = &[
    "U8", "S16_LE", "S16_BE", "S24_LE", "S24_3LE", "S32_LE", "FLOAT_LE",
];

static NEXT_STREAM_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct SpeakerExecutor {
    interrupt_lock: Arc<Mutex<()>>,
    interrupted_dialogs: Arc<Mutex<(HashSet<String>, VecDeque<String>)>>,
    playback_gen: Arc<AtomicU64>,
}

impl Default for SpeakerExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeakerExecutor {
    pub fn new() -> Self {
        Self {
            interrupt_lock: Arc::new(Mutex::new(())),
            interrupted_dialogs: Arc::new(Mutex::new((HashSet::new(), VecDeque::new()))),
            playback_gen: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn playback_generation(&self) -> u64 {
        self.playback_gen.load(Ordering::Acquire)
    }

    pub fn bump_playback_generation(&self) {
        self.playback_gen.fetch_add(1, Ordering::AcqRel);
    }

    pub async fn read_device_info(&self, device_id_override: Option<&str>) -> DeviceInfo {
        let model = run_capture("micocfg_model", &[], CMD_TIMEOUT_DEFAULT)
            .await
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "LX06".to_string());
        let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()));
        let hostname = match hostname {
            Some(h) => h,
            None => run_capture("hostname", &[], CMD_TIMEOUT_DEFAULT)
                .await
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "xiaoai-speaker".to_string()),
        };
        let sn = run_capture("micocfg_sn", &[], CMD_TIMEOUT_DEFAULT)
            .await
            .ok()
            .filter(|s| !s.is_empty());

        let device_id = device_id_override
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                sn.as_deref()
                    .and_then(|s| s.rsplit('/').next())
                    .filter(|s| !s.is_empty())
                    .map(|suffix| format!("{}-{}", model.to_lowercase(), suffix.to_lowercase()))
            })
            .unwrap_or_else(|| format!("{}-{}", model.to_lowercase(), hostname.to_lowercase()));

        let firmware_version = read_firmware_version().await;
        let mic_muted = read_mic_muted().await;
        let volume = self.get_volume_pct().await;

        // Embed a discoverable marker in the binary so xa-server can read exact hosted build version
        const VERSION_MARKER: &str = concat!("XA_AGENT_VER=", env!("XA_AGENT_VERSION"), "\0");
        let agent_version = std::hint::black_box(VERSION_MARKER)
            .trim_end_matches('\0')
            .strip_prefix("XA_AGENT_VER=")
            .unwrap_or(env!("XA_AGENT_VERSION"))
            .to_string();

        DeviceInfo {
            device_id,
            vendor: "xiaomi".to_string(),
            model,
            hostname,

            agent_arch: std::env::consts::ARCH.into(),
            agent_version,
            speaker_caps: Default::default(),
            sn,
            firmware_version,
            mic_muted,
            volume,
            echo_probe: None,
        }
    }

    /// Probe whether the speaker's native TTS backend supports choosing a voice for a
    /// single utterance without changing the stock global voice setting.
    ///
    /// Only read-only queries are performed here; capability is reported only when the
    /// ubus method signature exposes the per-call `vendor` parameter and a non-empty
    /// voice list can be queried.
    pub async fn probe_native_tts_capability(&self) -> Option<NativeTtsCapability> {
        let list = run_capture("ubus", &["list", "-v", "mibrain"], CMD_TIMEOUT_DEFAULT)
            .await
            .ok()?;
        if !ubus_mibrain_supports_per_request_voice(&list) {
            return None;
        }
        let show = run_capture(
            "ubus",
            &["call", "mibrain", "tts_vendor_show"],
            CMD_TIMEOUT_DEFAULT,
        )
        .await
        .ok()?;
        let voices = parse_tts_vendor_show(&show)?;
        if voices.is_empty() {
            return None;
        }
        Some(NativeTtsCapability {
            per_request_voice: true,
            voices,
        })
    }

    pub async fn get_play_status(&self) -> Result<PlaybackStatus> {
        let out = run_capture("mphelper", &["mute_stat"], CMD_TIMEOUT_DEFAULT).await?;
        parse_mute_stat(&out)
    }

    /// Queries `mediaplayer player_get_play_status` for playback status plus optional
    /// track position/duration (ms), falling back to `mphelper mute_stat`.
    pub async fn get_play_snapshot(&self) -> Result<crate::platform::PlaybackSnapshot> {
        if let Ok(out) = run_capture(
            "ubus",
            &["-t2", "call", "mediaplayer", "player_get_play_status", "{}"],
            Duration::from_secs(3),
        )
        .await
        {
            if let Some(snap) = parse_play_snapshot_from_ubus(&out) {
                return Ok(snap);
            }
        }
        Ok(crate::platform::PlaybackSnapshot {
            status: self.get_play_status().await?,
            position_ms: None,
            duration_ms: None,
        })
    }

    /// Best-effort seek to `position_ms` on Xiaomi `mediaplayer`.
    /// Tries Xiaomi's `player_set_positon` (typo in stock LX06 firmware).
    /// NOTE: Never falls back to `player_play_operation { action: "seek" }` because on LX06
    /// that stops `player_play_url` streams (`status: 0`).
    pub async fn seek_position(&self, position_ms: u64) -> Result<()> {
        let pos_payload = serde_json::to_string(&json!({ "position": position_ms }))?;
        let out = run_capture(
            "ubus",
            &[
                "-t2",
                "call",
                "mediaplayer",
                "player_set_positon",
                &pos_payload,
            ],
            Duration::from_secs(3),
        )
        .await?;
        check_optional_json_ok("ubus player_set_positon", &out)
    }

    pub async fn set_volume_pct(&self, volume: u8) -> Result<()> {
        let vol = volume.min(100);
        let payload = serde_json::to_string(&json!({ "volume": vol, "media": "app_ios" }))?;
        let out = run_capture(
            "ubus",
            &["-t2", "call", "mediaplayer", "player_set_volume", &payload],
            Duration::from_secs(3),
        )
        .await?;
        check_optional_json_ok("ubus player_set_volume", &out)
    }

    pub async fn play(&self) -> Result<()> {
        let out = run_capture("mphelper", &["play"], CMD_TIMEOUT_DEFAULT).await?;
        check_mphelper_ok("mphelper play", &out)
    }

    pub async fn pause(&self) -> Result<()> {
        // Pause both mediaplayer (used by `player_play_url` for local music) and mphelper
        let ubus_res = run_capture(
            "ubus",
            &[
                "-t2",
                "call",
                "mediaplayer",
                "player_play_operation",
                r#"{"action":"pause"}"#,
            ],
            Duration::from_secs(3),
        )
        .await;
        let mp_res = run_capture("mphelper", &["pause"], CMD_TIMEOUT_DEFAULT).await;
        match mp_res {
            Ok(out) => check_mphelper_ok("mphelper pause", &out),
            Err(err) if ubus_res.is_ok() => {
                debug!(error = %err, "mphelper pause failed but ubus mediaplayer pause succeeded");
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// Best-effort immediate soft stop for factory TTS (`Speak` / `SpeakStream`) & media playback.
    /// Executes stop commands concurrently so latency stays ~30–60ms instead of 200–400ms.
    pub async fn stop_media_soft(&self) {
        self.bump_playback_generation();
        let f1 = run_capture(
            "ubus",
            &[
                "-t2",
                "call",
                "mediaplayer",
                "player_wakeup",
                r#"{"action":"stop"}"#,
            ],
            Duration::from_secs(2),
        );
        let f2 = run_capture(
            "ubus",
            &[
                "-t2",
                "call",
                "mediaplayer",
                "player_play_operation",
                r#"{"action":"stop","media":"tts"}"#,
            ],
            Duration::from_secs(2),
        );
        let f3 = run_capture(
            "ubus",
            &[
                "-t2",
                "call",
                "mediaplayer",
                "player_play_operation",
                r#"{"action":"stop"}"#,
            ],
            Duration::from_secs(2),
        );
        let f4 = run_capture("mphelper", &["pause"], Duration::from_secs(2));
        let _ = tokio::join!(f1, f2, f3, f4);
    }

    /// Reads current speaker volume percentage (0..=100) for UI/status reporting.
    /// Prefers `ubus mediaplayer player_get_play_status` (native 0..=100 scale) and
    /// falls back to scaling ALSA `mysoftvol` (0..=255 -> 0..=100).
    pub async fn get_volume_pct(&self) -> Option<u8> {
        if let Ok(out) = run_capture(
            "ubus",
            &["-t2", "call", "mediaplayer", "player_get_play_status", "{}"],
            Duration::from_secs(2),
        )
        .await
        {
            if let Some(v) = parse_volume_from_ubus(&out) {
                return Some(v.min(100));
            }
        }
        let out = run_capture("amixer", &["get", "mysoftvol"], Duration::from_secs(2))
            .await
            .ok()?;
        let raw = parse_amixer_volume(&out)?;
        Some((((raw as u16) * 100 + 127) / 255).min(100) as u8)
    }

    /// Reads current ALSA master software volume (`mysoftvol`, 0..=255) for instant silent mute/restore.
    /// Falls back to `ubus mediaplayer player_get_play_status` if `amixer` is unavailable.
    pub async fn get_volume(&self) -> Option<u8> {
        if let Ok(out) = run_capture("amixer", &["get", "mysoftvol"], Duration::from_secs(2)).await
        {
            if let Some(v) = parse_amixer_volume(&out) {
                return Some(v);
            }
        }
        let out = run_capture(
            "ubus",
            &["-t2", "call", "mediaplayer", "player_get_play_status", "{}"],
            Duration::from_secs(2),
        )
        .await
        .ok()?;
        parse_volume_from_ubus(&out)
    }

    /// Sets ALSA `mysoftvol` + `notifyvol` (0..=255) silently with zero beep, covering both
    /// `mediaplayer` and `mibrain`/`SpeakStream` audio channels.
    pub async fn set_volume(&self, volume: u8) {
        let vol_str = volume.to_string();
        let r1 = run_capture(
            "amixer",
            &["-q", "sset", "mysoftvol", &vol_str],
            Duration::from_secs(2),
        )
        .await;
        let r2 = run_capture(
            "amixer",
            &["-q", "sset", "notifyvol", &vol_str],
            Duration::from_secs(2),
        )
        .await;
        if r1.is_ok() || r2.is_ok() {
            return;
        }
        let payload = format!(
            r#"{{"volume":{},"beep":0,"tts_silence":true}}"#,
            volume.min(100)
        );
        let _ = run_capture(
            "ubus",
            &["-t2", "call", "mediaplayer", "player_set_volume", &payload],
            Duration::from_secs(2),
        )
        .await;
    }

    /// Downloads a new `xa-agent` binary from `url` into `/tmp` (RAM tmpfs, avoiding `/data`
    /// flash exhaustion on embedded speakers), verifies ELF magic & optional SHA-256,
    /// and returns `(staged_tmp_path, target_exe_path)` for the detached swap & restart helper.
    pub async fn self_update(
        &self,
        url: &str,
        expected_sha256: Option<&str>,
    ) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
        let clean_url = url.trim();
        if !(clean_url.starts_with("http://") || clean_url.starts_with("https://")) {
            bail!("self_update url must start with http:// or https://");
        }
        let current_exe =
            std::env::current_exe().context("failed to determine current xa-agent binary path")?;
        let tmp_dir = std::env::temp_dir();
        let tmp_path = tmp_dir.join(format!("xa-agent.update.{}.tmp", uuid::Uuid::new_v4()));
        let tmp_str = tmp_path.to_string_lossy().to_string();

        // Download with curl, falling back to BusyBox wget
        let dl_timeout = Duration::from_secs(60);
        let curl_res = run_capture("curl", &["-fsSL", "-o", &tmp_str, clean_url], dl_timeout).await;
        if let Err(curl_err) = curl_res {
            warn!(error = %curl_err, "curl download failed during self_update, trying wget");
            if let Err(wget_err) =
                run_capture("wget", &["-O", &tmp_str, clean_url], dl_timeout).await
            {
                let _ = std::fs::remove_file(&tmp_path);
                bail!("failed to download update via curl ({curl_err}) or wget ({wget_err})");
            }
        }

        let bytes = match tokio::fs::read(&tmp_path).await {
            Ok(b) => b,
            Err(err) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err).context("failed to read downloaded update binary");
            }
        };
        if bytes.len() < 4096 {
            let _ = std::fs::remove_file(&tmp_path);
            bail!(
                "downloaded binary is suspiciously small ({} bytes)",
                bytes.len()
            );
        }
        #[cfg(target_os = "linux")]
        if &bytes[..4] != b"\x7fELF" {
            let _ = std::fs::remove_file(&tmp_path);
            bail!("downloaded file is not a valid Linux ELF executable");
        }

        if let Some(expected) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
            let actual = xa_agent_protocol::sha256_hex(&bytes);
            if !actual.eq_ignore_ascii_case(expected) {
                let _ = std::fs::remove_file(&tmp_path);
                bail!("sha256 mismatch: expected {expected}, got {actual}");
            }
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&tmp_path)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&tmp_path, perms)?;
        }

        info!(
            staged = %tmp_path.display(),
            target = %current_exe.display(),
            bytes = bytes.len(),
            "xa-agent update verified in /tmp; scheduling swap & restart"
        );
        Ok((tmp_path, current_exe))
    }

    /// Spawns a detached shell helper that waits for the current process to exit (freeing
    /// both TCP/UDP ports and `/data` flash blocks), swaps the staged `/tmp` binary into
    /// `exe_path`, and relaunches `xa-agent` with its original CLI arguments.
    pub fn schedule_detached_restart(
        staged_tmp: &std::path::Path,
        exe_path: &std::path::Path,
    ) -> Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let old_pid = std::process::id().to_string();
        // If we were previously running from a fallback /tmp binary, still target /data/xa-agent/xa-agent when present
        let target_exe = if exe_path
            .to_string_lossy()
            .starts_with("/tmp/xa-agent.update.")
            && std::path::Path::new("/data/xa-agent/xa-agent")
                .parent()
                .is_some_and(|p| p.exists())
        {
            std::path::PathBuf::from("/data/xa-agent/xa-agent")
        } else {
            exe_path.to_path_buf()
        };

        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(
                r#"
                OLD_PID="$1"; TMP="$2"; EXE="$3"; shift 3
                i=0
                while [ $i -lt 30 ] && kill -0 "$OLD_PID" 2>/dev/null; do
                    sleep 0.2; i=$((i+1))
                done
                if kill -0 "$OLD_PID" 2>/dev/null; then kill -9 "$OLD_PID" 2>/dev/null || true; sleep 0.5; fi
                trap '' HUP
                start() {
                    if command -v setsid >/dev/null 2>&1; then
                        setsid "$EXE" "$@" </dev/null >>/tmp/xa-agent.log 2>&1 &
                    else
                        "$EXE" "$@" </dev/null >>/tmp/xa-agent.log 2>&1 &
                    fi
                    PID=$!
                }
                NEW="$EXE.new.$$"; OLD="$EXE.old.$$"
                if ln "$EXE" "$OLD" && cp "$TMP" "$NEW" && chmod 755 "$NEW" && mv -f "$NEW" "$EXE"; then
                    start "$@"
                    sleep 8
                    if ! kill -0 "$PID" 2>/dev/null; then
                        mv -f "$OLD" "$EXE" && start "$@"
                    fi
                else
                    start "$@"
                fi
                rm -f "$NEW" "$OLD" "$TMP"
                "#,
            )
            .arg("_")
            .arg(&old_pid)
            .arg(staged_tmp)
            .arg(&target_exe)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(false);
        cmd.spawn()
            .context("failed to spawn detached xa-agent restart helper")?;
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn speak(&self, text: &str) -> Result<()> {
        self.speak_with_voice(text, None).await
    }

    pub async fn speak_with_voice(&self, text: &str, voice: Option<&str>) -> Result<()> {
        // Capture the playback generation before starting TTS. Soft interrupts and new media
        // requests bump it so an interrupted TTS wait returns promptly instead of holding the
        // command worker until the full text has finished.
        let start_generation = self.playback_generation();

        // Subscribe to `play_status_broadcast_event` BEFORE invoking `text_to_speech` so we
        // can wait for the exact event-driven TTS completion (`status: 1` -> `status: 0/2`)
        // instead of guessing duration from character count.
        let mut listener = Command::new("ubus")
            .args(["listen", "play_status_broadcast_event"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok();

        // Call `mibrain text_to_speech` directly via ubus with JSON serialized by serde_json:
        // avoids both missing shebang in `/usr/sbin/tts_play.sh` and shell-quoting issues.
        let payload = native_tts_payload(text, voice)?;
        let out = run_capture(
            "ubus",
            &["call", "mibrain", "text_to_speech", &payload],
            CMD_TIMEOUT_SPEAK,
        )
        .await?;
        check_optional_json_ok("ubus mibrain text_to_speech", &out)?;

        if let Some(ref mut child) = listener {
            if let Some(stdout) = child.stdout.take() {
                wait_for_tts_playback_finish(stdout, start_generation, self.playback_gen.clone())
                    .await;
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        Ok(())
    }

    pub async fn play_url(&self, url: &str) -> Result<()> {
        self.bump_playback_generation();
        let payload = serde_json::to_string(&json!({ "url": url, "type": 1 }))?;
        let out = run_capture(
            "ubus",
            &["call", "mediaplayer", "player_play_url", &payload],
            CMD_TIMEOUT_DEFAULT,
        )
        .await?;
        check_optional_json_ok("ubus player_play_url", &out)
    }

    /// Idempotently interrupt official XiaoAi response for a given `dialog_id`.
    /// Serializes concurrent interrupt attempts so two servers never trigger a
    /// double hard-restart for the same `dialog_id`, while still allowing retries
    /// if an attempt fails.
    pub async fn interrupt(&self, dialog_id: Option<&str>, mode: InterruptMode) -> Result<()> {
        let _serial = self.interrupt_lock.lock().await;

        if mode == InterruptMode::Hard {
            if let Some(id) = dialog_id {
                let guard = self.interrupted_dialogs.lock().await;
                if guard.0.contains(id) {
                    debug!(dialog_id = %id, "dialog already hard-interrupted, skipping duplicate");
                    return Ok(());
                }
            }
        }

        let res: Result<()> = match mode {
            InterruptMode::Soft => {
                self.stop_media_soft().await;
                Ok(())
            }
            InterruptMode::Hard => {
                let mut cmd = Command::new("/etc/init.d/mico_aivs_lab");
                cmd.arg("restart")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true);
                let status = tokio::time::timeout(CMD_TIMEOUT_RESTART, cmd.status())
                    .await
                    .context("timed out waiting for /etc/init.d/mico_aivs_lab restart")?
                    .context("failed to execute /etc/init.d/mico_aivs_lab restart")?;
                if !status.success() {
                    bail!("mico_aivs_lab restart exited with {status}");
                }
                Ok(())
            }
        };

        res?;

        if mode == InterruptMode::Hard {
            if let Some(id) = dialog_id {
                let mut guard = self.interrupted_dialogs.lock().await;
                if guard.0.insert(id.to_string()) {
                    guard.1.push_back(id.to_string());
                    while guard.1.len() > MAX_INTERRUPTED_DIALOGS {
                        if let Some(old) = guard.1.pop_front() {
                            guard.0.remove(&old);
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

struct DoneSignalGuard {
    tx: watch::Sender<bool>,
}

impl Drop for DoneSignalGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(true);
    }
}

async fn wait_watch_true(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

struct ActiveStreamHandle {
    instance_id: u64,
    owner_session_id: u64,
    stream_id: u32,
    /// `None` once `end()` or cancellation has been requested.
    chunk_tx: Option<mpsc::Sender<Vec<u8>>>,
    cancel_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
    child_pid: Arc<AtomicU32>,
    handle: JoinHandle<()>,
}

/// Manages real-time PCM audio streaming piped directly into ALSA `aplay`.
/// Audio writes run in a dedicated background task fed by a bounded queue, so
/// global management locks are never held across pipe I/O and cancellation
/// remains immediate even while draining or when ALSA stalls.
///
/// Ownership of `ActiveStreamHandle` stays in `self.active` until BOTH the
/// player worker task has exited AND the `aplay` child PID is confirmed dead,
/// matching the ALSA capture supervisor so cancelled/timed-out stops remain
/// retryable during standby recovery.
#[derive(Clone)]
pub struct PcmStreamManager {
    alsa_device: Option<String>,
    /// Serializes start/cancel lifecycle transitions without blocking `write_chunk`.
    lifecycle_lock: Arc<Mutex<()>>,
    active: Arc<Mutex<Option<ActiveStreamHandle>>>,
    #[cfg(test)]
    kill_verifier: Option<Arc<dyn Fn(u32) -> bool + Send + Sync>>,
}

impl PcmStreamManager {
    pub fn new(alsa_device: Option<String>) -> Self {
        Self {
            alsa_device,
            lifecycle_lock: Arc::new(Mutex::new(())),
            active: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            kill_verifier: None,
        }
    }

    async fn verify_child_dead(&self, pid: u32) -> bool {
        #[cfg(test)]
        if let Some(verifier) = &self.kill_verifier {
            return verifier(pid);
        }
        force_kill_and_verify_dead(pid).await
    }

    /// Signals cancellation to any active player without blocking on
    /// `lifecycle_lock` or removing ownership. Used by `enter_standby` before
    /// draining in-flight commands so writers/drainers unblock immediately while
    /// confirmed process reap still runs during standby cleanup.
    pub async fn signal_cancel_all(&self) {
        let mut guard = self.active.lock().await;
        if let Some(h) = guard.as_mut() {
            h.chunk_tx = None;
            let _ = h.cancel_tx.send(true);
        }
    }

    pub async fn start(
        &self,
        owner_session_id: u64,
        stream_id: u32,
        sample_rate: u32,
        channels: u8,
        format: &str,
    ) -> Result<()> {
        validate_pcm_params(sample_rate, channels, format)?;
        let _lifecycle = self.lifecycle_lock.lock().await;

        // Confirm any previous active or draining stream has exited before
        // spawning a replacement `aplay` process.
        self.cancel_matching_locked(|_| true).await?;

        let rate_str = sample_rate.to_string();
        let ch_str = channels.to_string();
        let mut cmd = Command::new("aplay");
        cmd.args([
            "-q", "-t", "raw", "-f", format, "-r", &rate_str, "-c", &ch_str,
        ]);
        if let Some(dev) = &self.alsa_device {
            cmd.args(["-D", dev]);
        }
        cmd.arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .context("failed to spawn aplay for PCM streaming")?;
        let child_pid = Arc::new(AtomicU32::new(child.id().unwrap_or(0)));
        let mut stdin = match child.stdin.take() {
            Some(s) => s,
            None => {
                let _ = kill_and_reap(&mut child, &child_pid).await;
                bail!("aplay stdin unavailable");
            }
        };

        let instance_id = NEXT_STREAM_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        let (chunk_tx, mut chunk_rx) = mpsc::channel::<Vec<u8>>(PCM_QUEUE_CAPACITY);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);

        let active_ref = Arc::clone(&self.active);
        let child_pid_worker = Arc::clone(&child_pid);
        let handle = tokio::spawn(async move {
            let _done_guard = DoneSignalGuard { tx: done_tx };
            let mut cancelled = *cancel_rx.borrow();
            while !cancelled {
                tokio::select! {
                    biased;
                    _ = wait_watch_true(&mut cancel_rx) => {
                        cancelled = true;
                        break;
                    }
                    maybe_chunk = chunk_rx.recv() => {
                        match maybe_chunk {
                            Some(data) => {
                                tokio::select! {
                                    biased;
                                    _ = wait_watch_true(&mut cancel_rx) => {
                                        cancelled = true;
                                        break;
                                    }
                                    write_res = tokio::time::timeout(PCM_WRITE_TIMEOUT, stdin.write_all(&data)) => {
                                        match write_res {
                                            Ok(Ok(())) => {}
                                            Ok(Err(err)) => {
                                                warn!(stream_id, error = %err, "aplay stdin write failed");
                                                cancelled = true;
                                                break;
                                            }
                                            Err(_) => {
                                                warn!(stream_id, "aplay stdin write timed out, killing player");
                                                cancelled = true;
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            None => {
                                // `end()` closed the sender; proceed to graceful drain.
                                break;
                            }
                        }
                    }
                }
            }

            drop(stdin);

            if cancelled {
                let _ = kill_and_reap(&mut child, &child_pid_worker).await;
                info!(owner_session_id, stream_id, "cancelled aplay PCM stream");
            } else {
                // Draining state: still cancellable until aplay exits or drain timeout elapses.
                tokio::select! {
                    biased;
                    _ = wait_watch_true(&mut cancel_rx) => {
                        let _ = kill_and_reap(&mut child, &child_pid_worker).await;
                        info!(owner_session_id, stream_id, "cancelled draining aplay PCM stream");
                    }
                    wait_res = tokio::time::timeout(PCM_DRAIN_TIMEOUT, child.wait()) => {
                        match wait_res {
                            Ok(Ok(_)) => {
                                child_pid_worker.store(0, Ordering::Release);
                                info!(owner_session_id, stream_id, "finished aplay PCM stream");
                            }
                            Ok(Err(err)) => {
                                warn!(stream_id, error = %err, "aplay wait error");
                                let _ = kill_and_reap(&mut child, &child_pid_worker).await;
                            }
                            Err(_) => {
                                warn!(stream_id, "aplay drain timed out, killing player");
                                let _ = kill_and_reap(&mut child, &child_pid_worker).await;
                            }
                        }
                    }
                }
            }

            // Only clear ownership automatically when the child process is
            // confirmed reaped; otherwise keep the handle so cancel/standby
            // recovery can force-kill and verify exit.
            if child_pid_worker.load(Ordering::Acquire) == 0 {
                let mut guard = active_ref.lock().await;
                if guard.as_ref().map(|h| h.instance_id) == Some(instance_id) {
                    guard.take();
                }
            }
        });

        info!(
            owner_session_id,
            stream_id, sample_rate, channels, format, "started aplay PCM stream"
        );

        let mut guard = self.active.lock().await;
        *guard = Some(ActiveStreamHandle {
            instance_id,
            owner_session_id,
            stream_id,
            chunk_tx: Some(chunk_tx),
            cancel_tx,
            done_rx,
            child_pid,
            handle,
        });
        Ok(())
    }

    pub async fn write_chunk(
        &self,
        owner_session_id: u64,
        stream_id: u32,
        payload: Vec<u8>,
    ) -> Result<()> {
        if payload.len() > MAX_PCM_CHUNK_BYTES {
            bail!(
                "PCM chunk too large: {} bytes (max {})",
                payload.len(),
                MAX_PCM_CHUNK_BYTES
            );
        }

        let tx = {
            let guard = self.active.lock().await;
            match guard.as_ref() {
                Some(h) if h.owner_session_id == owner_session_id && h.stream_id == stream_id => {
                    h.chunk_tx.clone()
                }
                _ => return Ok(()),
            }
        };

        let Some(tx) = tx else {
            return Ok(());
        };

        tokio::time::timeout(PCM_WRITE_TIMEOUT, tx.send(payload))
            .await
            .context("timed out enqueueing PCM chunk (player stalled)")?
            .map_err(|_| anyhow::anyhow!("PCM player channel closed"))?;
        Ok(())
    }

    pub async fn end(&self, owner_session_id: u64, stream_id: u32) -> Result<()> {
        let (mut done_rx, child_pid) = {
            let mut guard = self.active.lock().await;
            let Some(h) = guard.as_mut() else {
                return Ok(());
            };
            if h.owner_session_id != owner_session_id || h.stream_id != stream_id {
                return Ok(());
            }
            // Closing chunk_tx moves the player task into the cancellable Draining state.
            h.chunk_tx = None;
            (h.done_rx.clone(), Arc::clone(&h.child_pid))
        };
        wait_watch_true(&mut done_rx).await;
        let pid = child_pid.load(Ordering::Acquire);
        if pid != 0 {
            bail!("aplay process (pid {pid}) did not exit cleanly after drain");
        }
        Ok(())
    }

    async fn cancel_matching_locked(
        &self,
        predicate: impl Fn(&ActiveStreamHandle) -> bool,
    ) -> Result<()> {
        let (instance_id, mut done_rx, child_pid) = {
            let mut guard = self.active.lock().await;
            let Some(h) = guard.as_mut() else {
                return Ok(());
            };
            if !predicate(h) {
                return Ok(());
            }
            h.chunk_tx = None;
            let _ = h.cancel_tx.send(true);
            (h.instance_id, h.done_rx.clone(), Arc::clone(&h.child_pid))
        };

        // Wait outside `self.active` so the worker can finish and release
        // cleanly. If this future is cancelled mid-await, `ActiveStreamHandle`
        // remains in `self.active` for subsequent cancel/standby retries.
        let worker_exited =
            tokio::time::timeout(PCM_CANCEL_WAIT_TIMEOUT, wait_watch_true(&mut done_rx))
                .await
                .is_ok();
        if !worker_exited {
            {
                let guard = self.active.lock().await;
                if let Some(h) = guard.as_ref().filter(|h| h.instance_id == instance_id) {
                    h.handle.abort();
                }
            }
            if tokio::time::timeout(Duration::from_millis(500), wait_watch_true(&mut done_rx))
                .await
                .is_err()
            {
                bail!("aplay worker task did not terminate after abort; retry cancel to recover");
            }
        }

        // Always confirm the `aplay` child PID is dead before clearing
        // ownership, even on a retry after the worker already exited.
        let pid = child_pid.load(Ordering::Acquire);
        if pid != 0 {
            if !self.verify_child_dead(pid).await {
                bail!(
                    "aplay process (pid {pid}) failed to exit after SIGKILL; retry cancel to recover"
                );
            }
            child_pid.store(0, Ordering::Release);
        }

        let mut guard = self.active.lock().await;
        if guard.as_ref().map(|h| h.instance_id) == Some(instance_id) {
            guard.take();
        }
        Ok(())
    }

    pub async fn cancel(&self, owner_session_id: u64, stream_id: u32) -> Result<()> {
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.cancel_matching_locked(|h| {
            h.owner_session_id == owner_session_id && h.stream_id == stream_id
        })
        .await
    }

    pub async fn cancel_by_owner(&self, owner_session_id: u64) -> Result<()> {
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.cancel_matching_locked(|h| h.owner_session_id == owner_session_id)
            .await
    }

    pub async fn cancel_all(&self) -> Result<()> {
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.cancel_matching_locked(|_| true).await
    }
}

pub fn spawn_playback_monitor(
    media: Arc<dyn crate::platform::MediaControl>,
    poll_interval: Duration,
    event_tx: broadcast::Sender<AgentMessage>,
    mut current: watch::Receiver<Option<String>>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    const MIN_RESUME_POS_MS: u64 = 3_000;
    const NATURAL_END_TOLERANCE_MS: u64 = 8_000;

    tokio::spawn(async move {
        let mut last_status: Option<PlaybackStatus> = None;
        let mut last_gen: u64 = media.playback_generation();
        let mut last_pos_ms: Option<u64> = None;
        let mut last_dur_ms: Option<u64> = None;
        let mut last_progress_emit = std::time::Instant::now();
        let mut ticker = tokio::time::interval(poll_interval);
        let mut fast_until = None;
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                changed=current.changed()=> {
                    if changed.is_err(){break}
                    last_status=None;
                    last_pos_ms=None;
                    last_dur_ms=None;
                    let fast=current.borrow().as_ref().is_some_and(|id|id.starts_with("reply-"));
                    fast_until=fast.then(||std::time::Instant::now()+Duration::from_secs(300));
                    ticker=tokio::time::interval(if fast {Duration::from_millis(100)} else {poll_interval});
                }
                _ = ticker.tick() => {
                    if fast_until.is_some_and(|end|std::time::Instant::now()>=end){
                        fast_until=None;
                        ticker=tokio::time::interval(poll_interval);
                    }
                    let playback_id=current.borrow().clone();
                    let cur_gen = media.playback_generation();
                    if cur_gen != last_gen {
                        last_gen = cur_gen;last_status=None;
                        last_pos_ms = None;
                        last_dur_ms = None;
                    }

                    let snap = match media.playback_snapshot().await {
                        Ok(s) => s,
                        Err(err) => {
                            debug!(error = %err, "playback status poll failed, preserving last state");
                            continue;
                        }
                    };
                    let now = std::time::Instant::now();
                    if current.has_changed().unwrap_or(true)||media.playback_generation()!=cur_gen{continue}
                    let status = snap.status;
                    if status == PlaybackStatus::Playing {
                        last_pos_ms = snap.position_ms;
                        last_dur_ms = snap.duration_ms.filter(|&d| d > 0);
                    }

                    let status_changed = last_status != Some(status);
                    let periodic_progress = !status_changed
                        && status == PlaybackStatus::Playing
                        && snap.position_ms.is_some()
                        && now.saturating_duration_since(last_progress_emit) >= Duration::from_secs(5);

                    if status_changed {
                        let was_playing = matches!(last_status, Some(PlaybackStatus::Playing));
                        let event = if was_playing && status == PlaybackStatus::Idle {
                            let interrupted_mid_track = match (last_pos_ms, last_dur_ms) {
                                (Some(pos), Some(dur))
                                    if dur > 15_000
                                        && pos >= MIN_RESUME_POS_MS
                                        && pos.saturating_add(NATURAL_END_TOLERANCE_MS) < dur =>
                                {
                                    true
                                }
                                _ => false,
                            };
                            if interrupted_mid_track {
                                debug!(
                                    pos_ms = ?last_pos_ms,
                                    dur_ms = ?last_dur_ms,
                                    "reporting mid-track interruption as StateChanged (not Finished)"
                                );
                                PlaybackEvent::StateChanged
                            } else {
                                PlaybackEvent::Finished
                            }
                        } else {
                            PlaybackEvent::StateChanged
                        };
                        let report_pos = if status == PlaybackStatus::Playing {
                            snap.position_ms
                        } else {
                            last_pos_ms
                        };
                        let report_dur = snap.duration_ms.or(last_dur_ms);
                        if status == PlaybackStatus::Idle {
                            last_pos_ms = None;
                            last_dur_ms = None;
                        }
                        if status==PlaybackStatus::Idle && was_playing { fast_until=None; ticker=tokio::time::interval(poll_interval); }
                        last_status = Some(status);
                        last_progress_emit = now;
                        let _ = event_tx.send(AgentMessage::PlaybackState {playback_id,
                            status,
                            event,
                            position_ms: report_pos,
                            duration_ms: report_dur,
                        });
                    } else if periodic_progress {
                        last_progress_emit = now;
                        let _ = event_tx.send(AgentMessage::PlaybackState {playback_id,
                            status,
                            event: PlaybackEvent::StateChanged,
                            position_ms: snap.position_ms,
                            duration_ms: snap.duration_ms.or(last_dur_ms),
                        });
                    }
                }
            }
        }
    })
}

fn parse_amixer_volume(out: &str) -> Option<u8> {
    // Matches actual channel lines like:
    //   "  Front Left: 125 [49%]"
    //   "  Mono: Playback 125 [49%]"
    // Explicitly skips metadata lines like "  Limits: 0 - 255" which previously parsed as Some(0)!
    for line in out.lines() {
        let trimmed = line.trim();
        let Some((label, rest)) = trimmed.split_once(':') else {
            continue;
        };
        if label.eq_ignore_ascii_case("Limits")
            || label.eq_ignore_ascii_case("Capabilities")
            || label.starts_with("Playback channels")
            || label.starts_with("Capture channels")
        {
            continue;
        }
        if !rest.contains('%') {
            continue;
        }
        for token in rest.split_whitespace() {
            if let Ok(v) = token.parse::<u16>() {
                return Some(v.min(255) as u8);
            }
        }
    }
    None
}

fn json_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn extract_pos_dur(obj: &serde_json::Map<String, Value>) -> (Option<u64>, Option<u64>) {
    let mut pos = obj.get("position").and_then(json_u64);
    let mut dur = obj.get("duration").and_then(json_u64);
    if let Some(detail) = obj.get("play_song_detail").and_then(|v| v.as_object()) {
        if pos.is_none() {
            pos = detail.get("position").and_then(json_u64);
        }
        if dur.is_none() {
            dur = detail.get("duration").and_then(json_u64);
        }
    }
    (pos, dur)
}

fn parse_play_snapshot_from_ubus(out: &str) -> Option<crate::platform::PlaybackSnapshot> {
    let val: Value = serde_json::from_str(out.trim()).ok()?;
    if let Some(code_val) = val.get("code") {
        if code_val.as_i64() != Some(0) {
            return None;
        }
    }
    let info_val: Value = if let Some(info_str) = val.get("info").and_then(|v| v.as_str()) {
        serde_json::from_str(info_str).ok()?
    } else if let Some(info_obj) = val.get("info").filter(|v| v.is_object()) {
        info_obj.clone()
    } else {
        val
    };
    let status = status_from_json(&info_val)?;
    let (position_ms, duration_ms) = info_val
        .as_object()
        .map(extract_pos_dur)
        .unwrap_or((None, None));
    Some(crate::platform::PlaybackSnapshot {
        status,
        position_ms,
        duration_ms,
    })
}

fn parse_volume_from_ubus(out: &str) -> Option<u8> {
    let val: Value = serde_json::from_str(out.trim()).ok()?;
    if let Some(v) = val.get("volume").and_then(|v| v.as_u64()) {
        return Some(v.min(100) as u8);
    }
    if let Some(info_str) = val.get("info").and_then(|v| v.as_str()) {
        if let Ok(info_val) = serde_json::from_str::<Value>(info_str) {
            if let Some(v) = info_val.get("volume").and_then(|v| v.as_u64()) {
                return Some(v.min(100) as u8);
            }
        }
    }
    None
}

fn validate_pcm_params(sample_rate: u32, channels: u8, format: &str) -> Result<()> {
    if !(8_000..=192_000).contains(&sample_rate) {
        bail!("invalid PCM sample_rate {sample_rate}: expected 8000..=192000");
    }
    if !(1..=2).contains(&channels) {
        bail!("invalid PCM channels {channels}: expected 1 or 2");
    }
    if !ALLOWED_PCM_FORMATS.contains(&format) {
        bail!("unsupported PCM format `{format}`");
    }
    Ok(())
}

fn parse_mute_stat(raw: &str) -> Result<PlaybackStatus> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("mphelper mute_stat returned empty output");
    }

    if let Some(status) = status_from_token(trimmed) {
        return Ok(status);
    }

    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(code_val) = val.get("code") {
            if code_val.as_i64() != Some(0) {
                bail!("mphelper mute_stat returned non-zero/invalid code {code_val}: {trimmed}");
            }
        }
        if let Some(status) = status_from_json(&val) {
            return Ok(status);
        }
        bail!("mphelper mute_stat JSON missing recognizable status: {trimmed}");
    }

    for line in trimmed.lines() {
        if let Some(status) = status_from_token(line.trim()) {
            return Ok(status);
        }
    }

    bail!("unrecognized mphelper mute_stat output: {trimmed}")
}

fn status_from_token(token: &str) -> Option<PlaybackStatus> {
    match token {
        "1" => Some(PlaybackStatus::Playing),
        "2" => Some(PlaybackStatus::Paused),
        "0" | "3" => Some(PlaybackStatus::Idle),
        _ => None,
    }
}

fn status_from_json(val: &Value) -> Option<PlaybackStatus> {
    if let Some(n) = val.as_i64() {
        return match n {
            1 => Some(PlaybackStatus::Playing),
            2 => Some(PlaybackStatus::Paused),
            0 | 3 => Some(PlaybackStatus::Idle),
            _ => None,
        };
    }
    if let Some(s) = val.as_str() {
        if let Some(st) = status_from_token(s.trim()) {
            return Some(st);
        }
        if let Ok(nested) = serde_json::from_str::<Value>(s) {
            return status_from_json(&nested);
        }
    }
    if let Some(obj) = val.as_object() {
        if let Some(st) = obj.get("status").and_then(status_from_json) {
            return Some(st);
        }
        if let Some(info) = obj.get("info").and_then(status_from_json) {
            return Some(info);
        }
    }
    None
}

async fn read_firmware_version() -> Option<String> {
    if let Ok(ver) = run_capture("micocfg_version", &[], CMD_TIMEOUT_DEFAULT).await {
        let trimmed = ver.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Ok(raw) = std::fs::read_to_string("/usr/share/mico/version.cfg") {
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("option ROM") || trimmed.starts_with("ROM_VER") {
                if let Some(val) = trimmed
                    .split(['\'', '"', '='])
                    .filter(|s| !s.trim().is_empty())
                    .last()
                {
                    let v = val.trim();
                    if !v.is_empty() {
                        return Some(v.to_string());
                    }
                }
            }
        }
    }
    None
}

async fn read_mic_muted() -> Option<bool> {
    // 1. Try OpenWrt/LEDE mico ubus mic status
    if let Ok(out) = run_capture(
        "ubus",
        &["-t2", "call", "mico_aivs_lab", "get_mic_status"],
        Duration::from_secs(3),
    )
    .await
    {
        if let Ok(val) = serde_json::from_str::<Value>(&out) {
            if let Some(m) = val.get("mute").and_then(|v| v.as_bool()) {
                return Some(m);
            }
            if let Some(code) = val.get("status").and_then(|v| v.as_i64()) {
                return Some(code != 0);
            }
        }
    }
    // 2. Fallback: check ALSA Capture mute switch via amixer
    if let Ok(out) = run_capture("amixer", &["sget", "Capture"], Duration::from_secs(3)).await {
        if out.contains("[off]") {
            return Some(true);
        }
        if out.contains("[on]") {
            return Some(false);
        }
    }
    None
}

async fn run_capture(program: &str, args: &[&str], timeout: Duration) -> Result<String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .with_context(|| format!("command `{program}` timed out after {}s", timeout.as_secs()))?
        .with_context(|| format!("failed to execute `{program}`"))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        warn!(program, %stderr, status = %output.status, "command exited with non-zero status");
        bail!("`{program}` exited with {}: {}", output.status, stderr);
    }
    Ok(stdout)
}

/// Strict check for `mphelper play` / `mphelper pause`: requires a JSON object
/// whose root `code` field is `0`.
fn check_mphelper_ok(label: &str, stdout: &str) -> Result<()> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        bail!("{label} returned empty output (expected JSON with code=0)");
    }
    let val: Value = serde_json::from_str(trimmed)
        .with_context(|| format!("{label} returned non-JSON output: {trimmed}"))?;
    match val.get("code").and_then(Value::as_i64) {
        Some(0) => Ok(()),
        other => bail!("{label} returned unexpected code {other:?}: {trimmed}"),
    }
}

fn native_tts_payload(text: &str, voice: Option<&str>) -> Result<String> {
    let mut payload = json!({ "text": text, "save": 0 });
    if let Some(voice) = voice.map(str::trim).filter(|voice| !voice.is_empty()) {
        payload["vendor"] = json!(voice);
    }
    Ok(serde_json::to_string(&payload)?)
}

fn ubus_mibrain_supports_per_request_voice(list_output: &str) -> bool {
    let Some(method_line) = list_output
        .lines()
        .find(|line| line.contains("text_to_speech"))
    else {
        return false;
    };
    if method_line.contains("\"vendor\"") {
        return true;
    }
    // Some ubus builds pretty-print each parameter on its own line; allow a nearby
    // vendor field as long as text_to_speech was found in the same mibrain listing.
    list_output.contains("\"vendor\"") && list_output.contains("mibrain")
}

fn parse_tts_vendor_show(output: &str) -> Option<Vec<NativeTtsVoice>> {
    let outer: Value = serde_json::from_str(output.trim()).ok()?;
    if let Some(code) = outer.get("code").and_then(Value::as_i64) {
        if code != 0 {
            return None;
        }
    }
    let info = match outer.get("info") {
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw).ok()?,
        Some(Value::Object(_)) => outer.get("info")?.clone(),
        _ => outer,
    };
    let vendors = info.get("vendor").and_then(Value::as_array)?;
    let mut voices = Vec::new();
    for vendor in vendors {
        let Some(id) = vendor
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let label = vendor
            .get("desc")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(id);
        if voices.iter().any(|voice: &NativeTtsVoice| voice.id == id) {
            continue;
        }
        voices.push(NativeTtsVoice {
            id: id.to_string(),
            label: label.to_string(),
        });
    }
    Some(voices)
}

/// Check for `tts_play.sh` and `ubus`: empty stdout is valid on exit code 0,
/// and if JSON with a root `code` field is returned it must be integer `0`.
fn check_optional_json_ok(label: &str, stdout: &str) -> Result<()> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(code_val) = val.get("code") {
            if code_val.as_i64() != Some(0) {
                bail!("{label} returned non-zero/invalid code {code_val}: {trimmed}");
            }
        }
    }
    Ok(())
}

/// Parses a single line from `ubus listen play_status_broadcast_event`, e.g.:
/// `{ "play_status_broadcast_event": {"status":1} }`
fn parse_ubus_broadcast_play_status(line: &str) -> Option<i64> {
    let val: Value = serde_json::from_str(line.trim()).ok()?;
    val.get("play_status_broadcast_event")
        .and_then(|v| v.get("status"))
        .and_then(|s| s.as_i64())
}

/// Waits on `ubus listen play_status_broadcast_event` until native TTS finishes playing
/// (`status: 1` -> `status != 1`) or the playback generation changes (interrupt/new media).
/// Bounded by safe start/playback timeouts so it never hangs.
async fn wait_for_tts_playback_finish(
    stdout: tokio::process::ChildStdout,
    start_generation: u64,
    playback_gen: Arc<AtomicU64>,
) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(stdout).lines();
    let mut seen_playing = false;
    let start_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let max_deadline = tokio::time::Instant::now() + Duration::from_secs(55);

    loop {
        if playback_gen.load(Ordering::Acquire) != start_generation {
            debug!("native TTS interrupted (playback generation changed)");
            return;
        }
        let deadline = if seen_playing {
            max_deadline
        } else {
            start_deadline
        };
        let wait_until = deadline.min(tokio::time::Instant::now() + Duration::from_millis(100));
        match tokio::time::timeout_at(wait_until, lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                if let Some(status) = parse_ubus_broadcast_play_status(&line) {
                    debug!(
                        status,
                        seen_playing, "observed ubus play_status_broadcast_event during TTS"
                    );
                    if status == 1 {
                        seen_playing = true;
                    } else if seen_playing {
                        debug!(status, "native TTS finished playback (ubus event)");
                        return;
                    }
                }
            }
            Ok(Ok(None)) | Ok(Err(_)) => {
                debug!(seen_playing, "exiting TTS ubus wait loop");
                return;
            }
            Err(_) => {
                if tokio::time::Instant::now() >= deadline {
                    debug!(seen_playing, "TTS wait deadline reached");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ubus_broadcast_play_status_lines() {
        assert_eq!(
            parse_ubus_broadcast_play_status(r#"{ "play_status_broadcast_event": {"status":1} }"#),
            Some(1)
        );
        assert_eq!(
            parse_ubus_broadcast_play_status(r#"{ "play_status_broadcast_event": {"status":0} }"#),
            Some(0)
        );
        assert_eq!(
            parse_ubus_broadcast_play_status(r#"{ "other_event": {"status":1} }"#),
            None
        );
    }

    #[test]
    fn parses_mute_stat_accurately() {
        assert_eq!(parse_mute_stat("1\n").unwrap(), PlaybackStatus::Playing);
        assert_eq!(parse_mute_stat("2").unwrap(), PlaybackStatus::Paused);
        assert_eq!(parse_mute_stat("0").unwrap(), PlaybackStatus::Idle);
        assert_eq!(parse_mute_stat("3\n").unwrap(), PlaybackStatus::Idle);
        assert_eq!(
            parse_mute_stat(r#"{"code": 0, "info": "{\"status\": 2}"}"#).unwrap(),
            PlaybackStatus::Paused
        );
        // Error payloads must return Err instead of Idle to avoid false Finished events
        assert!(parse_mute_stat(r#"{"code": 1, "msg": "error"}"#).is_err());
        assert!(parse_mute_stat("").is_err());
        assert!(parse_mute_stat("unknown_garbage").is_err());
    }

    #[test]
    fn checks_mphelper_root_code_strictly() {
        assert!(check_mphelper_ok("mphelper play", r#"{"code":0}"#).is_ok());
        assert!(check_mphelper_ok("mphelper play", r#"{"code": 0, "info": "ok"}"#).is_ok());
        assert!(check_mphelper_ok("mphelper play", "").is_err());
        assert!(
            check_mphelper_ok("mphelper play", r#"{"code": 1, "nested": {"code": 0}}"#).is_err()
        );
    }

    #[test]
    fn validates_pcm_stream_params() {
        assert!(validate_pcm_params(24_000, 1, "S16_LE").is_ok());
        assert!(validate_pcm_params(48_000, 2, "FLOAT_LE").is_ok());
        assert!(validate_pcm_params(100, 1, "S16_LE").is_err());
        assert!(validate_pcm_params(24_000, 0, "S16_LE").is_err());
        assert!(validate_pcm_params(24_000, 1, "--bad-flag").is_err());
    }

    #[tokio::test]
    async fn pcm_stream_end_waits_for_drain_completion() {
        use std::sync::Arc;
        use tokio::sync::{mpsc, watch, Mutex};

        let manager = PcmStreamManager {
            alsa_device: None,
            lifecycle_lock: Arc::new(Mutex::new(())),
            active: Arc::new(Mutex::new(None)),
            kill_verifier: None,
        };
        let (chunk_tx, _chunk_rx) = mpsc::channel(4);
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        *manager.active.lock().await = Some(ActiveStreamHandle {
            instance_id: 1,
            owner_session_id: 11,
            stream_id: 22,
            chunk_tx: Some(chunk_tx),
            cancel_tx,
            done_rx,
            child_pid: Arc::new(AtomicU32::new(0)),
            handle: tokio::spawn(async {}),
        });
        let end = tokio::spawn({
            let manager = manager.clone();
            async move { manager.end(11, 22).await }
        });
        tokio::task::yield_now().await;
        assert!(!end.is_finished(), "end returned before aplay drained");
        assert!(manager
            .active
            .lock()
            .await
            .as_ref()
            .expect("active handle")
            .chunk_tx
            .is_none());
        done_tx.send(true).unwrap();
        end.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn pcm_cancel_all_keeps_handle_and_fails_while_aplay_pid_survives() {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_hook = attempts.clone();
        let mut manager = PcmStreamManager::new(None);
        manager.kill_verifier = Some(Arc::new(move |pid| {
            assert_eq!(pid, 51_515);
            attempts_hook.fetch_add(1, Ordering::SeqCst) >= 2
        }));

        let (chunk_tx, _chunk_rx) = mpsc::channel(4);
        let (cancel_tx, _cancel_rx) = watch::channel(true);
        let (_done_tx, done_rx) = watch::channel(true);
        *manager.active.lock().await = Some(ActiveStreamHandle {
            instance_id: 7,
            owner_session_id: 1,
            stream_id: 99,
            chunk_tx: Some(chunk_tx),
            cancel_tx,
            done_rx,
            child_pid: Arc::new(AtomicU32::new(51_515)),
            handle: tokio::spawn(async {}),
        });

        // Both first and second cancel attempts must fail and retain ownership.
        assert!(manager.cancel_all().await.is_err());
        assert!(manager.active.lock().await.is_some());
        assert!(manager.cancel_all().await.is_err());
        assert!(manager.active.lock().await.is_some());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        // Third attempt confirms process exit and releases ownership.
        manager
            .cancel_all()
            .await
            .expect("third cancel must succeed once aplay exits");
        assert!(manager.active.lock().await.is_none());
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn cancelled_pcm_cancel_all_retains_handle_for_standby_reap() {
        let manager = PcmStreamManager::new(None);
        let (chunk_tx, _chunk_rx) = mpsc::channel(4);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        let release = Arc::new(tokio::sync::Notify::new());
        let release_worker = release.clone();
        let handle = tokio::spawn(async move {
            let _guard = DoneSignalGuard { tx: done_tx };
            wait_watch_true(&mut cancel_rx).await;
            release_worker.notified().await;
        });

        *manager.active.lock().await = Some(ActiveStreamHandle {
            instance_id: 8,
            owner_session_id: 1,
            stream_id: 100,
            chunk_tx: Some(chunk_tx),
            cancel_tx,
            done_rx,
            child_pid: Arc::new(AtomicU32::new(0)),
            handle,
        });

        // Simulate epoch cancellation dropping an in-flight cancel_all() future.
        let timed_out = tokio::time::timeout(Duration::from_millis(30), manager.cancel_all()).await;
        assert!(timed_out.is_err(), "cancel_all should be cancelled mid-await");
        assert!(
            manager.active.lock().await.is_some(),
            "handle must stay registered after mid-await cancellation"
        );

        // Standby retry waits for the same handle and cleans it up cleanly.
        release.notify_one();
        manager
            .cancel_all()
            .await
            .expect("standby cancel_all retry must succeed");
        assert!(manager.active.lock().await.is_none());
    }

    #[test]
    fn parses_lx06_amixer_volume_skipping_limits_line() {
        let lx06_out = "\
Simple mixer control 'mysoftvol',0
  Capabilities: volume
  Playback channels: Front Left - Front Right
  Capture channels: Front Left - Front Right
  Limits: 0 - 255
  Front Left: 125 [49%]
  Front Right: 125 [49%]
";
        assert_eq!(parse_amixer_volume(lx06_out), Some(125));
    }

    #[test]
    fn native_tts_payload_adds_only_explicit_vendor() {
        let plain: Value =
            serde_json::from_str(&native_tts_payload("你好", None).unwrap()).unwrap();
        assert_eq!(plain["text"], "你好");
        assert_eq!(plain["save"], 0);
        assert!(plain.get("vendor").is_none());

        let voiced: Value =
            serde_json::from_str(&native_tts_payload("你好", Some(" XiaoMi_M88 ")).unwrap())
                .unwrap();
        assert_eq!(voiced["vendor"], "XiaoMi_M88");
    }

    #[test]
    fn probes_and_parses_native_tts_voice_catalog() {
        let list = r#"
'mibrain' @cedcbb7c
        "text_to_speech":{"text":"String","caller":"String","vendor":"String","codec":"String","save":"Integer"}
        "tts_vendor_show":{}
"#;
        assert!(ubus_mibrain_supports_per_request_voice(list));
        assert!(!ubus_mibrain_supports_per_request_voice(
            r#""text_to_speech":{"text":"String","save":"Integer"}"#
        ));

        let show = r#"{"code":0,"info":"{ \"vendor\": [ { \"name\": \"XiaoMi_M88\", \"desc\": \"青葱（阳光活力男声）\", \"selected\": true }, { \"name\": \"XiaoMi\", \"desc\": \"茉莉（温柔知性女声）\", \"selected\": false } ] }"}"#;
        let voices = parse_tts_vendor_show(show).unwrap();
        assert_eq!(voices.len(), 2);
        assert_eq!(voices[0].id, "XiaoMi_M88");
        assert_eq!(voices[0].label, "青葱（阳光活力男声）");
        assert_eq!(voices[1].id, "XiaoMi");
        assert!(parse_tts_vendor_show(r#"{"code":1,"info":"{}"}"#).is_none());
    }

    #[test]
    fn parses_ubus_play_snapshot_with_position_and_duration() {
        let raw = r#"{"code":0,"info":"{\"status\":1,\"volume\":50,\"play_song_detail\":{\"position\":79120,\"duration\":245000}}"}"#;
        let snap = parse_play_snapshot_from_ubus(raw).unwrap();
        assert_eq!(snap.status, PlaybackStatus::Playing);
        assert_eq!(snap.position_ms, Some(79120));
        assert_eq!(snap.duration_ms, Some(245000));

        let err_raw = r#"{"code":1,"info":"{}"}"#;
        assert!(parse_play_snapshot_from_ubus(err_raw).is_none());
    }
}
