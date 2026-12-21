use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::bail;
use serde::Deserialize;
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};
use xa_agent_protocol::{AgentMessage, PreemptCounts};

#[cfg(target_os = "linux")]
pub const HOOK_RUNTIME_DIR: &str = "/tmp/xa-agent";
#[cfg(target_os = "linux")]
pub const HOOK_SO_PATH: &str = "/tmp/xa-agent/xa-aivs-hook.so";
#[cfg(target_os = "linux")]
pub const HOOK_INIT_PATH: &str = "/tmp/xa-agent/mico_aivs_lab.init";
pub const HOOK_TRIGGERS_PATH: &str = "/tmp/xa-agent/triggers.conf";
pub const HOOK_SOCK_PATH: &str = "/tmp/xa-agent/events.sock";

#[cfg(target_os = "linux")]
const STOCK_INIT_PATH: &str = "/etc/init.d/mico_aivs_lab";
#[cfg(target_os = "linux")]
const MICO_AIVS_BIN: &str = "/usr/bin/mico_aivs_lab";
#[cfg(target_os = "linux")]
const AIVS_SDK_LIB: &str = "/usr/lib/libaivs_sdk.so";
#[cfg(target_os = "linux")]
const OUR_READER_SYMBOL: &[u8] = b"_ZN4Json9OurReader5parseEPKcS2_RNS_5ValueEb";

const MAX_DEDUP_DIALOGS: usize = 64;

#[cfg(has_embedded_aivs_hook)]
const EMBEDDED_HOOK_SO: Option<&[u8]> =
    Some(include_bytes!(concat!(env!("OUT_DIR"), "/xa-aivs-hook.so")));

#[cfg(not(has_embedded_aivs_hook))]
const EMBEDDED_HOOK_SO: Option<&[u8]> = None;

#[derive(Debug, PartialEq, Eq)]
enum PreemptReport {
    Forward,
    Summary(PreemptCounts),
}

// Bound memory even when the firmware never sends Dialog.Finish.
#[derive(Default)]
struct PreemptTracker(VecDeque<(String, PreemptCounts)>);

impl PreemptTracker {
    fn observe(
        &mut self,
        stage: &str,
        id: &str,
        namespace: &str,
        name: &str,
    ) -> Option<PreemptReport> {
        match stage {
            "suppressed" => {
                if self.0.iter().any(|(key, _)| key == id) {
                    return None;
                }
                if self.0.len() == MAX_DEDUP_DIALOGS {
                    self.0.pop_front();
                    warn!("evicted unfinished interception summary");
                }
                self.0.push_back((id.to_owned(), PreemptCounts::default()));
                info!(dialog_id = id, "已接管小爱对话");
            }
            "dropped" => {
                tracing::trace!(dialog_id = id, namespace, name, "已拦截原厂指令");
                if let Some((_, counts)) = self.0.iter_mut().find(|(key, _)| key == id) {
                    match namespace {
                        "SpeechSynthesizer" => counts.speech += 1,
                        "Template" => counts.display += 1,
                        _ => counts.other += 1,
                    }
                }
                return None;
            }
            "dialog_finish" => {
                let index = self.0.iter().position(|(key, _)| key == id)?;
                let (_, counts) = self.0.remove(index)?;
                debug!(dialog_id = id, ?counts, "小爱原厂对话结束");
                return Some(PreemptReport::Summary(counts));
            }
            "hook_ready" => info!("语音拦截已就绪"),
            _ => warn!(stage, dialog_id = id, "语音拦截异常"),
        }
        Some(PreemptReport::Forward)
    }
}

/// Thread-safe bounded dialog_id deduplicator shared between `AivsHookBridge`
/// and the fallback `InstructionLogPoller` so a voice command is never emitted twice.
#[derive(Clone, Default)]
pub struct SharedDialogDedup {
    inner: Arc<Mutex<(HashSet<String>, VecDeque<String>)>>,
}

impl SharedDialogDedup {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark_if_new(&self, dialog_id: &str) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.0.contains(dialog_id) {
            return false;
        }
        let id = dialog_id.to_string();
        guard.0.insert(id.clone());
        guard.1.push_back(id);
        while guard.1.len() > MAX_DEDUP_DIALOGS {
            if let Some(oldest) = guard.1.pop_front() {
                guard.0.remove(&oldest);
            }
        }
        true
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HookDatagram {
    VoiceCommand {
        dialog_id: String,
        text: String,
        #[serde(default)]
        voiceprint_name: String,
        #[serde(default)]
        hook_suppressed: bool,
        #[serde(default)]
        matched_rule: String,
    },
    PreemptEvent {
        stage: String,
        #[serde(default)]
        dialog_id: String,
        #[serde(default)]
        namespace: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        detail: String,
    },
    DialogEvent {
        dialog_id: String,
        phase: String,
        #[serde(default)]
        is_factory: bool,
        #[serde(default)]
        estimated_tts_ms: Option<u64>,
    },
    FactoryMediaStarted {
        dialog_id: String,
    },
}

/// Manages the embedded `xa-aivs-hook.so` lifecycle, trigger rule sync,
/// and real-time Unix datagram event reception.
#[derive(Clone)]
pub struct AivsHookBridge {
    enabled: bool,
    active: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    capture_all: Arc<AtomicBool>,
    cached_rules: Arc<Mutex<(Vec<String>, Vec<String>)>>,
    triggers_path: String,
    sock_path: String,
}

impl AivsHookBridge {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            active: Arc::new(AtomicBool::new(false)),
            ready: Arc::new(AtomicBool::new(false)),
            capture_all: Arc::new(AtomicBool::new(false)),
            cached_rules: Arc::new(Mutex::new((Vec::new(), Vec::new()))),
            triggers_path: HOOK_TRIGGERS_PATH.to_string(),
            sock_path: HOOK_SOCK_PATH.to_string(),
        }
    }

    /// Removes `triggers.conf` and `events.sock` so an already-loaded `xa-aivs-hook.so`
    /// immediately fails open without needing to restart `mico_aivs_lab`.
    pub fn pause_fail_open(&self) {
        self.active.store(false, Ordering::Relaxed);
        self.ready.store(false, Ordering::Relaxed);
        self.capture_all.store(false, Ordering::Relaxed);
        let _ = std::fs::remove_file(&self.triggers_path);
        let _ = std::fs::remove_file(&self.sock_path);
    }

    /// Atomically writes `PID=<self>`, optional `CAPTURE_ALL=1`, keywords (`K:...`),
    /// and POSIX-ERE normalized regexes (`R:...`) to `/tmp/xa-agent/triggers.conf`.
    pub fn sync_triggers(&self, keywords: &[String], regexes: &[String]) {
        if !self.enabled {
            return;
        }
        {
            let mut guard = self.cached_rules.lock().unwrap_or_else(|e| e.into_inner());
            guard.0 = keywords.to_vec();
            guard.1 = regexes.to_vec();
        }
        let capture = self.capture_all.load(Ordering::Relaxed);
        if let Err(err) = write_triggers_file(&self.triggers_path, keywords, regexes, capture) {
            warn!(error = %err, path = %self.triggers_path, "failed to sync triggers.conf for aivs hook");
        }
    }

    /// Enables or disables temporary catch-all interception for an active multi-turn session.
    pub fn set_voice_capture(&self, active: bool) {
        if !self.enabled {
            return;
        }
        let prev = self.capture_all.swap(active, Ordering::Relaxed);
        if prev == active {
            return;
        }
        let (keywords, regexes) = {
            let guard = self.cached_rules.lock().unwrap_or_else(|e| e.into_inner());
            (guard.0.clone(), guard.1.clone())
        };
        if let Err(err) = write_triggers_file(&self.triggers_path, &keywords, &regexes, active) {
            warn!(error = %err, path = %self.triggers_path, active, "failed to update voice capture in triggers.conf");
        } else {
            info!(active, "updated aivs hook voice capture mode");
        }
    }

    /// Waits for the hook constructor handshake (`hook_ready` datagram) after activation.
    pub async fn wait_ready(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if self.ready.load(Ordering::Relaxed) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        self.ready.load(Ordering::Relaxed)
    }

    /// Periodic health check: verifies hook process still has the `.so` mapped,
    /// listener socket exists and trigger rules are present. Any failure makes
    /// `InputRouter` roll back to instruction.log polling.
    pub fn health_check(&self) -> anyhow::Result<()> {
        if !self.enabled {
            bail!("aivs hook disabled");
        }
        if !self.active.load(Ordering::Relaxed) {
            bail!("aivs hook not active");
        }
        if !Path::new(&self.triggers_path).exists() {
            bail!("aivs hook triggers.conf missing");
        }
        if !Path::new(&self.sock_path).exists() {
            bail!("aivs hook events.sock missing");
        }
        #[cfg(target_os = "linux")]
        {
            if find_mico_aivs_pid_with_hook().is_none() {
                bail!("mico_aivs_lab no longer has xa-aivs-hook.so loaded");
            }
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        {
            bail!("aivs hook is only supported on Linux speakers");
        }
    }

    /// Extracts embedded `xa-aivs-hook.so` into RAM `/tmp/xa-agent/` and activates
    /// it in `/usr/bin/mico_aivs_lab` via a reversible `/tmp` bind mount.
    /// Automatically rolls back and returns `false` on any error or unsupported platform.
    pub async fn activate(&self, _event_tx: &broadcast::Sender<AgentMessage>) -> bool {
        if !self.enabled {
            info!("embedded aivs hook disabled by configuration");
            return false;
        }
        let Some(so_bytes) = EMBEDDED_HOOK_SO else {
            debug!("no embedded xa-aivs-hook.so in this build; using instruction.log fallback");
            return false;
        };

        #[cfg(not(target_os = "linux"))]
        {
            let _ = (so_bytes, _event_tx);
            return false;
        }

        #[cfg(target_os = "linux")]
        {
            self.ready.store(false, Ordering::Relaxed);
            match activate_linux_hook(so_bytes, &self.triggers_path).await {
                Ok(pid) => {
                    self.active.store(true, Ordering::Relaxed);
                    info!(
                        mico_aivs_pid = pid,
                        so_bytes = so_bytes.len(),
                        "embedded xa-aivs-hook.so active in mico_aivs_lab"
                    );
                    true
                }
                Err(err) => {
                    warn!(error = %err, "aivs hook activation failed; falling back to instruction.log polling");
                    self.active.store(false, Ordering::Relaxed);
                    false
                }
            }
        }
    }

    /// Fully deactivates `xa-aivs-hook.so`: removes triggers/socket, unmounts
    /// the bind-mounted init script, and restarts clean stock `mico_aivs_lab`.
    pub async fn deactivate_and_unmount(&self) -> anyhow::Result<()> {
        self.pause_fail_open();
        let _ = std::fs::remove_file(&self.sock_path);
        #[cfg(target_os = "linux")]
        {
            let has_hook = find_mico_aivs_pid_with_hook().is_some();
            let has_init = Path::new(HOOK_INIT_PATH).exists();
            let mounted = is_bind_mounted(STOCK_INIT_PATH)?;
            if has_hook || has_init || mounted {
                info!("unmounting xa-aivs-hook.so and restoring stock mico_aivs_lab");
                restore_stock_service(STOCK_INIT_PATH, HOOK_INIT_PATH, "mico_aivs_lab").await?;
            }
        }
        Ok(())
    }

    /// Spawns the non-blocking Unix datagram socket listener receiving real-time
    /// `VoiceCommand` and `PreemptEvent` messages from `xa-aivs-hook.so`.
    /// The socket is bound before returning so a hook restart handshake cannot race it.
    pub async fn spawn_event_listener(
        &self,
        event_tx: broadcast::Sender<AgentMessage>,
        dedup: SharedDialogDedup,
        mut shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<tokio::task::JoinHandle<()>> {
        let sock_path = self.sock_path.clone();
        let active = Arc::clone(&self.active);
        let ready = Arc::clone(&self.ready);
        if !self.enabled {
            return Ok(tokio::spawn(async move {
                let _ = shutdown.changed().await;
            }));
        }
        #[cfg(unix)]
        let socket = {
            if let Some(parent) = Path::new(&sock_path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::remove_file(&sock_path);
            let socket = tokio::net::UnixDatagram::bind(&sock_path)?;
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&sock_path) {
                let mut perms = meta.permissions();
                perms.set_mode(0o666);
                let _ = std::fs::set_permissions(&sock_path, perms);
            }
            info!(path = %sock_path, "aivs hook Unix datagram listener ready");
            socket
        };
        let handle = tokio::spawn(async move {
            #[cfg(unix)]
            {
                let socket = socket;
                let mut preempt = PreemptTracker::default();
                let mut buf = vec![0u8; 8192];
                loop {
                    tokio::select! {
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() {
                                break;
                            }
                        }
                        recv_res = socket.recv(&mut buf) => {
                            match recv_res {
                                Ok(n) if n > 0 => {
                                    let raw = String::from_utf8_lossy(&buf[..n]);
                                    match serde_json::from_str::<HookDatagram>(&raw) {
                                        Ok(HookDatagram::VoiceCommand {
                                            dialog_id,
                                            text,
                                            voiceprint_name,
                                            hook_suppressed,
                                            matched_rule,
                                        }) => {
                                            active.store(true, Ordering::Relaxed);
                                            if dedup.mark_if_new(&dialog_id) {
                                                info!(
                                                    %dialog_id,
                                                    hook_suppressed,
                                                    %matched_rule,
                                                    "detected final voice command via aivs-hook"
                                                );
                                                let _ = event_tx.send(AgentMessage::VoiceCommand {
                                                    dialog_id,
                                                    text,
                                                    voiceprint_name,
                                                    wake_word: None,
                                                    target_skill: None,
                                                });
                                            }
                                        }
                                        Ok(HookDatagram::PreemptEvent {
                                            stage,
                                            dialog_id,
                                            namespace,
                                            name,
                                            detail,
                                        }) => {
                                            active.store(true, Ordering::Relaxed);
                                            if stage == "hook_ready" {
                                                ready.store(true, Ordering::Relaxed);
                                            }
                                            let counts = match preempt.observe(&stage, &dialog_id, &namespace, &name) {
                                                None => continue,
                                                Some(PreemptReport::Forward) => None,
                                                Some(PreemptReport::Summary(counts)) => Some(counts),
                                            };
                                            let _ = event_tx.send(AgentMessage::PreemptEvent {
                                                counts,
                                                stage,
                                                dialog_id,
                                                namespace,
                                                name,
                                                detail,
                                            });
                                        }
                                        Ok(HookDatagram::DialogEvent {
                                            dialog_id,
                                            phase,
                                            is_factory,
                                            estimated_tts_ms,
                                        }) => {
                                            active.store(true, Ordering::Relaxed);
                                            let parsed_phase = match phase.as_str() {
                                                "started" => Some(xa_agent_protocol::DialogPhase::Started),
                                                "finished" => Some(xa_agent_protocol::DialogPhase::Finished),
                                                _ => None,
                                            };
                                            if let Some(p) = parsed_phase {
                                                debug!(%dialog_id, ?p, is_factory, ?estimated_tts_ms, "aivs-hook dialog lifecycle event");
                                                let _ = event_tx.send(AgentMessage::DialogEvent {
                                                    dialog_id,
                                                    phase: p,
                                                    is_factory,
                                                    estimated_tts_ms,
                                                });
                                            }
                                        }
                                        Ok(HookDatagram::FactoryMediaStarted { dialog_id }) => {
                                            active.store(true, Ordering::Relaxed);
                                            info!(%dialog_id, "aivs-hook observed factory AudioPlayer.Play");
                                            let _ = event_tx.send(AgentMessage::FactoryMediaStarted {
                                                dialog_id,
                                            });
                                        }
                                        Err(err) => {
                                            debug!(error = %err, raw = %raw, "ignoring malformed aivs-hook datagram");
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    warn!(error = %err, "aivs-hook Unix socket recv error");
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                }
                            }
                        }
                    }
                }
            }
        });
        Ok(handle)
    }
}

/// Converts a Rust `regex` pattern into a POSIX ERE (`regcomp(REG_EXTENDED)`)
/// compatible pattern, returning `None` for catch-all or unsupported patterns.
pub fn rust_regex_to_posix_ere(pat: &str) -> Option<String> {
    let trimmed = pat.trim();
    if trimmed.is_empty() || matches!(trimmed, ".+" | ".*" | "^.+$" | "^.*$") {
        return None;
    }
    // Reject lookaround / backreference constructs unsupported by POSIX ERE
    if trimmed.contains("(?=")
        || trimmed.contains("(?!")
        || trimmed.contains("(?<")
        || trimmed.contains("\\b")
        || trimmed.contains("\\d")
        || trimmed.contains("\\w")
    {
        return None;
    }
    // Replace non-capturing group `(?:` with `(`
    let step1 = trimmed.replace("(?:", "(");
    // Replace `\s` cleanly: inside `[...]` use `[:space:]`, outside use `[[:space:]]`
    let mut out = String::with_capacity(step1.len() + 16);
    let bytes = step1.as_bytes();
    let mut i = 0;
    let mut in_bracket = false;
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if ch == '\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1] as char;
            if next == 's' {
                if in_bracket {
                    out.push_str("[:space:]");
                } else {
                    out.push_str("[[:space:]]");
                }
                i += 2;
                continue;
            }
            out.push('\\');
            out.push(next);
            i += 2;
            continue;
        }
        if ch == '[' {
            in_bracket = true;
        } else if ch == ']' {
            in_bracket = false;
        }
        // Copy UTF-8 character safely; in byte-oriented POSIX ERE (C locale),
        // quantifiers (`?`, `*`, `+`, `{`) after a multi-byte UTF-8 char only
        // apply to its final byte unless wrapped in parentheses.
        let rest = &step1[i..];
        if let Some(c) = rest.chars().next() {
            let next_i = i + c.len_utf8();
            let followed_by_quantifier = !in_bracket
                && c.len_utf8() > 1
                && next_i < bytes.len()
                && matches!(bytes[next_i], b'?' | b'*' | b'+' | b'{');
            if followed_by_quantifier {
                out.push('(');
                out.push(c);
                out.push(')');
            } else {
                out.push(c);
            }
            i = next_i;
        } else {
            break;
        }
    }
    Some(out)
}

fn write_triggers_file(
    path: &str,
    keywords: &[String],
    regexes: &[String],
    capture_all: bool,
) -> std::io::Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut content = format!("PID={}\n", std::process::id());
    if capture_all {
        content.push_str("CAPTURE_ALL=1\n");
    }
    for kw in keywords {
        let clean = kw.trim();
        if !clean.is_empty() && !clean.contains('\n') && !clean.contains('\r') {
            content.push_str("K:");
            content.push_str(clean);
            content.push('\n');
        }
    }
    for pat in regexes {
        if let Some(ere) = rust_regex_to_posix_ere(pat) {
            if !ere.contains('\n') && !ere.contains('\r') {
                content.push_str("R:");
                content.push_str(&ere);
                content.push('\n');
            }
        }
    }
    let tmp = format!("{path}.tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(target_os = "linux")]
async fn activate_linux_hook(so_bytes: &[u8], triggers_path: &str) -> anyhow::Result<u32> {
    use anyhow::{bail, Context};
    use std::os::unix::fs::PermissionsExt;
    use tokio::process::Command;

    // 1. Verify /usr/bin/mico_aivs_lab is 32-bit little-endian ARM ELF (EM_ARM = 0x28)
    let elf_hdr =
        std::fs::read(MICO_AIVS_BIN).with_context(|| format!("{MICO_AIVS_BIN} not found"))?;
    if elf_hdr.len() < 20
        || &elf_hdr[..5] != b"\x7fELF\x01"
        || elf_hdr[18] != 0x28
        || elf_hdr[19] != 0x00
    {
        bail!("{MICO_AIVS_BIN} is not 32-bit ARM ELF; skipping aivs hook");
    }

    // 2. Verify libaivs_sdk.so exports Json::OurReader::parse
    let sdk_bytes =
        std::fs::read(AIVS_SDK_LIB).with_context(|| format!("{AIVS_SDK_LIB} not found"))?;
    if !sdk_bytes
        .windows(OUR_READER_SYMBOL.len())
        .any(|w| w == OUR_READER_SYMBOL)
    {
        bail!("{AIVS_SDK_LIB} does not contain Json::OurReader::parse symbol");
    }

    // 3. Stage embedded .so into /tmp/xa-agent/xa-aivs-hook.so (RAM tmpfs)
    std::fs::create_dir_all(HOOK_RUNTIME_DIR)?;
    let desired_sha = xa_agent_protocol::sha256_hex(so_bytes);
    let existing_matches = std::fs::read(HOOK_SO_PATH)
        .map(|b| xa_agent_protocol::sha256_hex(&b) == desired_sha)
        .unwrap_or(false);

    if !existing_matches {
        let tmp_so = format!("{HOOK_SO_PATH}.tmp");
        std::fs::write(&tmp_so, so_bytes)?;
        let mut perms = std::fs::metadata(&tmp_so)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&tmp_so, perms)?;
        std::fs::rename(&tmp_so, HOOK_SO_PATH)?;
    }

    // Ensure triggers.conf has our live PID before mico_aivs_lab starts/reloads
    if !Path::new(triggers_path).exists() {
        let _ = write_triggers_file(triggers_path, &[], &[], false);
    }

    // 4. If mico_aivs_lab already has the exact same .so loaded, skip restart!
    if existing_matches {
        if let Some(pid) = find_mico_aivs_pid_with_hook() {
            return Ok(pid);
        }
    }

    // 5. Unmount any prior bind mount first so we read the clean stock init script
    unmount_if_mounted(STOCK_INIT_PATH).await?;

    let stock_init = std::fs::read_to_string(STOCK_INIT_PATH)
        .with_context(|| format!("failed to read {STOCK_INIT_PATH}"))?;
    let patched_init = inject_ld_preload_init(&stock_init, HOOK_SO_PATH)
        .context("could not locate procd_set_param command in mico_aivs_lab init script")?;

    std::fs::write(HOOK_INIT_PATH, patched_init)?;
    let mut init_perms = std::fs::metadata(HOOK_INIT_PATH)?.permissions();
    init_perms.set_mode(0o755);
    std::fs::set_permissions(HOOK_INIT_PATH, init_perms)?;

    // 6. Reversible RAM bind mount + service restart
    let mount_status = Command::new("mount")
        .args(["--bind", HOOK_INIT_PATH, STOCK_INIT_PATH])
        .status()
        .await
        .context("failed to execute mount --bind for mico_aivs_lab init")?;
    if !mount_status.success() {
        bail!("mount --bind exited with {mount_status}");
    }

    let restart_status = Command::new(STOCK_INIT_PATH).arg("restart").status().await;
    if !matches!(restart_status, Ok(s) if s.success()) {
        if let Err(err) =
            restore_stock_service(STOCK_INIT_PATH, HOOK_INIT_PATH, "mico_aivs_lab").await
        {
            warn!(error = %err, "rollback after failed mico_aivs_lab restart also failed");
            bail!("mico_aivs_lab restart failed and rollback failed: {err}");
        }
        bail!("mico_aivs_lab restart failed; rolled back bind mount");
    }

    // 7. Verify within 4s that new mico_aivs_lab PID has xa-aivs-hook.so mapped
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if let Some(pid) = find_mico_aivs_pid_with_hook() {
            return Ok(pid);
        }
    }

    if let Err(err) = restore_stock_service(STOCK_INIT_PATH, HOOK_INIT_PATH, "mico_aivs_lab").await
    {
        warn!(error = %err, "rollback after hook load timeout also failed");
        bail!("mico_aivs_lab did not load xa-aivs-hook.so within 4s and rollback failed: {err}");
    }
    bail!("mico_aivs_lab did not load xa-aivs-hook.so within 4s; rolled back to stock");
}

#[cfg(target_os = "linux")]
fn mounts_contain_target(content: &str, target: &str) -> bool {
    content
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(target))
}

#[cfg(target_os = "linux")]
pub(crate) fn is_bind_mounted(target: &str) -> anyhow::Result<bool> {
    let content = std::fs::read_to_string("/proc/mounts")
        .map_err(|err| anyhow::anyhow!("failed to read /proc/mounts: {err}"))?;
    Ok(mounts_contain_target(&content, target))
}

/// Ensures `target` is not bind-mounted, treating an already-clean state as
/// success. Used before reading the stock init script during activation.
#[cfg(target_os = "linux")]
pub(crate) async fn unmount_if_mounted(target: &str) -> anyhow::Result<()> {
    use tokio::process::Command;
    if !is_bind_mounted(target)? {
        return Ok(());
    }
    let status = Command::new("umount").arg(target).status().await;
    match status {
        Ok(status) if status.success() => Ok(()),
        other => {
            if !is_bind_mounted(target)? {
                info!(target, ?other, "target is no longer mounted after umount attempt");
                Ok(())
            } else {
                bail!("failed to unmount {target}: {other:?}")
            }
        }
    }
}

/// Restores a stock speaker service after a temporary hook bind mount.
/// Idempotent: an already-unmounted target is not an error, while a failed
/// stock service restart is reported and keeps the hook init marker for retry.
#[cfg(target_os = "linux")]
pub(crate) async fn restore_stock_service(
    stock_init: &str,
    hook_init: &str,
    label: &str,
) -> anyhow::Result<()> {
    use tokio::process::Command;
    unmount_if_mounted(stock_init).await?;
    let restart = Command::new(stock_init).arg("restart").status().await;
    match restart {
        Ok(status) if status.success() => {}
        other => bail!("failed to restart stock {label}: {other:?}"),
    }
    let _ = std::fs::remove_file(hook_init);
    Ok(())
}

#[cfg(target_os = "linux")]
fn find_mico_aivs_pid_with_hook() -> Option<u32> {
    let entries = std::fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
        if exe.as_deref() != Some(Path::new(MICO_AIVS_BIN)) {
            continue;
        }
        if let Ok(maps) = std::fs::read_to_string(format!("/proc/{pid}/maps")) {
            if maps.contains("xa-aivs-hook.so") {
                return Some(pid);
            }
        }
    }
    None
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn inject_ld_preload_init(stock_init: &str, so_path: &str) -> Option<String> {
    let mut out = String::with_capacity(stock_init.len() + 96);
    let mut inserted = false;
    for line in stock_init.lines() {
        out.push_str(line);
        out.push('\n');
        if !inserted && line.contains("procd_set_param command /usr/bin/mico_aivs_lab") {
            out.push_str(&format!("    procd_set_param env LD_PRELOAD={so_path}\n"));
            inserted = true;
        }
    }
    if inserted {
        Some(out)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_stay_local_and_summaries_are_per_dialog() {
        let mut tracker = PreemptTracker::default();
        for id in ["a", "b"] {
            assert_eq!(
                tracker.observe("suppressed", id, "", ""),
                Some(PreemptReport::Forward)
            );
        }
        for _ in 0..50 {
            assert_eq!(
                tracker.observe("dropped", "a", "SpeechSynthesizer", "SpeakStream"),
                None
            );
            assert_eq!(
                tracker.observe("dropped", "a", "Template", "ToastStream"),
                None
            );
        }
        assert_eq!(tracker.observe("suppressed", "a", "", ""), None);
        assert_eq!(tracker.observe("dropped", "b", "Nlp", "StartAnswer"), None);
        assert_eq!(
            tracker.observe("dialog_finish", "b", "", ""),
            Some(PreemptReport::Summary(PreemptCounts {
                speech: 0,
                display: 0,
                other: 1
            }))
        );
        assert_eq!(
            tracker.observe("dialog_finish", "a", "", ""),
            Some(PreemptReport::Summary(PreemptCounts {
                speech: 50,
                display: 50,
                other: 0
            }))
        );
        assert_eq!(tracker.observe("dialog_finish", "a", "", ""), None);
    }

    #[test]
    fn converts_rust_regex_to_posix_ere() {
        let quiet = r"^(?:请)?(?:帮我)?(?:安静(?:一下|点)?|闭嘴)[吧呀啊了。！!，,\s]*$";
        let ere = rust_regex_to_posix_ere(quiet).unwrap();
        assert!(!ere.contains("(?:"));
        assert!(!ere.contains("\\s"));
        assert!(ere.contains("[:space:]"));

        let zh = rust_regex_to_posix_ere("显示器切换?到?(电脑|台式机)").unwrap();
        assert_eq!(zh, "显示器切(换)?(到)?(电脑|台式机)");

        assert!(rust_regex_to_posix_ere(".+").is_none());
        assert!(rust_regex_to_posix_ere(".*").is_none());
        assert!(rust_regex_to_posix_ere("(?=foo)").is_none());
    }

    #[test]
    fn patches_procd_init_script_cleanly() {
        let stock = "start_service() {\n    procd_open_instance\n    procd_set_param command /usr/bin/mico_aivs_lab\n    procd_close_instance\n}\n";
        let patched = inject_ld_preload_init(stock, "/tmp/xa-agent/xa-aivs-hook.so").unwrap();
        assert!(patched.contains("procd_set_param env LD_PRELOAD=/tmp/xa-agent/xa-aivs-hook.so"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_bind_mount_entries() {
        let mounts = "rootfs / rootfs rw 0 0\n/dev/root /etc/init.d mount rw 0 0\n";
        assert!(mounts_contain_target(mounts, "/etc/init.d"));
        assert!(!mounts_contain_target(mounts, "/etc/init.d/pns"));
        assert!(!mounts_contain_target("garbage", "/etc/init.d"));
    }

    #[test]
    fn shared_dedup_prevents_duplicates() {
        let dedup = SharedDialogDedup::new();
        assert!(dedup.mark_if_new("dlg-1"));
        assert!(!dedup.mark_if_new("dlg-1"));
        assert!(dedup.mark_if_new("dlg-2"));
    }
}
