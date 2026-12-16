use std::collections::{HashMap, HashSet, VecDeque};
use std::net::TcpListener as StdTcpListener;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, RwLock, broadcast, watch};
use tracing::{debug, info, warn};
use uuid::Uuid;
use xa_protocol::PlaybackEvent;
use xa_protocol::skill::{
    CoreDynamicTriggersRequest, EventInvokeRequest, MediaEventRequest, SkillManifest,
    SkillTriggers, VoiceInvokeRequest, VoiceInvokeResponse, env_vars,
};

use crate::events::SseEvent;
use crate::store::{PersistentStore, SkillSourceRecord, SkillsStateRecord};

const MAX_CONSECUTIVE_HEALTH_FAILURES: u32 = 3;
const MAX_SKILL_LOG_LINES: usize = 500;
const SETUP_TIMEOUT: Duration = Duration::from_secs(300);

/// Regex matching universal quiet/stop voice commands handled directly by `xa-server` core.
pub const GLOBAL_QUIET_REGEX: &str =
    r"^(?:请)?(?:帮我)?(?:安静(?:一下|点)?|闭嘴|别说了?|别放了?|别唱了?|停下?来?|停止(?:播放)?|暂停(?:播放)?|退下|关闭音乐|关掉音乐|不要(?:播放|放了?))[吧呀啊了。！!，,\s]*$";

/// Returns true when the utterance is a short, explicit global quiet/stop command
/// (e.g. "安静", "闭嘴", "停止播放", "暂停", "别放了") that should immediately silence
/// any active playback (local music, TTS, or factory audio).
pub fn is_global_quiet_command(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(GLOBAL_QUIET_REGEX).expect("valid global quiet regex"))
        .is_match(trimmed)
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SkillRunStatus {
    Installing,
    Running,
    Stopped,
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillSummary {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub icon: Option<String>,
    pub source: String,
    pub enabled: bool,
    pub status: SkillRunStatus,
    pub error: Option<String>,
    pub ui_mount: Option<String>,
    pub api_mount: String,
    pub triggers: SkillTriggers,
    pub triggers_customized: bool,
    pub config_schema: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillLogEntry {
    pub ts_ms: u64,
    /// `"stdout"` | `"stderr"` | `"system"`
    pub stream: String,
    pub line: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillPathsMeta {
    pub skills_dir: String,
    pub custom_skills_dir: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillDeployInfo {
    pub server_version: String,
    pub os: String,
    pub arch: String,
    pub libc: String,
    pub in_docker: bool,
    pub rust_target: String,
    pub go_os: String,
    pub go_arch: String,
    pub static_binary_required: bool,
    pub custom_skills_dir: String,
    pub deploy_endpoint: String,
    pub binary_deploy_endpoint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteSkillAsset {
    pub url: String,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteSkillEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    /// Legacy single-URL format (equivalent to `assets["any"]`).
    #[serde(default)]
    pub download_url: Option<String>,
    /// v1 multi-platform asset map keyed by platform (`linux-x86_64-musl`, `any`, etc.).
    #[serde(default)]
    pub assets: HashMap<String, RemoteSkillAsset>,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub min_server_version: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct RemoteSourceIndex {
    #[serde(default)]
    #[allow(dead_code)]
    schema_version: Option<u32>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    skills: Vec<RemoteSkillEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteCatalogSkill {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: Option<String>,
    pub icon: Option<String>,
    pub download_url: Option<String>,
    pub sha256: Option<String>,
    pub size: Option<u64>,
    pub compatible: bool,
    pub matched_platform: Option<String>,
    pub supported_platforms: Vec<String>,
    pub min_server_version: Option<String>,
    pub homepage: Option<String>,
    pub keywords: Vec<String>,
    pub source_id: String,
    pub source_name: String,
    pub installed: bool,
    pub installed_version: Option<String>,
    pub has_update: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteSourceCatalog {
    pub id: String,
    pub name: String,
    pub url: String,
    pub enabled: bool,
    pub builtin: bool,
    pub ok: bool,
    pub error: Option<String>,
    pub description: Option<String>,
    pub updated_at: Option<String>,
    pub skills: Vec<RemoteCatalogSkill>,
}

struct RunningSkill {
    gen: u64,
    listen_addr: String,
    secret: String,
    child: Arc<Mutex<Child>>,
    stop_tx: watch::Sender<bool>,
}

struct ManagedSkill {
    dir: PathBuf,
    source: String,
    manifest: SkillManifest,
    effective_triggers: SkillTriggers,
    triggers_customized: bool,
    compiled_regex: Vec<Regex>,
    dynamic_triggers: CoreDynamicTriggersRequest,
    compiled_dynamic_regex: Vec<Regex>,
    enabled: bool,
    status: SkillRunStatus,
    last_error: Option<String>,
    running: Option<RunningSkill>,
    setup_cancel: Option<watch::Sender<bool>>,
}

pub struct SkillManager {
    skills_dir: PathBuf,
    custom_skills_dir: PathBuf,
    core_api_url: String,
    store: PersistentStore,
    sse_tx: broadcast::Sender<SseEvent>,
    http: reqwest::Client,
    proxy_http: reqwest::Client,
    skills: Arc<RwLock<HashMap<String, ManagedSkill>>>,
    logs: Arc<StdRwLock<HashMap<String, VecDeque<SkillLogEntry>>>>,
    uninstalled: RwLock<HashSet<String>>,
    trigger_overrides: RwLock<HashMap<String, SkillTriggers>>,
    lifecycle_lock: Mutex<()>,
    next_gen: std::sync::atomic::AtomicU64,
}

impl SkillManager {
    pub fn new(
        skills_dir: PathBuf,
        custom_skills_dir: PathBuf,
        core_api_url: String,
        store: PersistentStore,
        sse_tx: broadcast::Sender<SseEvent>,
    ) -> Result<Arc<Self>> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .context("failed to build SkillManager HTTP client")?;
        let proxy_http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("failed to build SkillManager proxy HTTP client")?;

        let _ = std::fs::create_dir_all(&custom_skills_dir);
        let saved = store.load_skills_state().unwrap_or_default();

        Ok(Arc::new(Self {
            skills_dir,
            custom_skills_dir,
            core_api_url: core_api_url.trim_end_matches('/').to_string(),
            store,
            sse_tx,
            http,
            proxy_http,
            skills: Arc::new(RwLock::new(HashMap::new())),
            logs: Arc::new(StdRwLock::new(HashMap::new())),
            uninstalled: RwLock::new(saved.uninstalled),
            trigger_overrides: RwLock::new(saved.trigger_overrides),
            lifecycle_lock: Mutex::new(()),
            next_gen: std::sync::atomic::AtomicU64::new(1),
        }))
    }

    pub fn paths_meta(&self) -> SkillPathsMeta {
        let display_path = |p: &Path| {
            let s = p.to_string_lossy().to_string();
            if let Ok(cwd) = std::env::current_dir() {
                if let Ok(rel) = p.strip_prefix(&cwd) {
                    return rel.to_string_lossy().to_string();
                }
            }
            s
        };
        SkillPathsMeta {
            skills_dir: display_path(&self.skills_dir),
            custom_skills_dir: display_path(&self.custom_skills_dir),
        }
    }

    /// Returns host platform & binary target metadata so developers, CI pipelines,
    /// or AI agents can compile the exact matching binary and deploy it via HTTP.
    pub fn deploy_info(&self) -> SkillDeployInfo {
        let paths = self.paths_meta();
        let os = std::env::consts::OS.to_string();
        let arch = std::env::consts::ARCH.to_string();
        let in_docker = Path::new("/.dockerenv").exists();
        let libc = detect_host_libc(&os).to_string();
        let rust_target = recommend_rust_target(&os, &arch, &libc);
        let go_os = match os.as_str() {
            "macos" => "darwin",
            other => other,
        }
        .to_string();
        let go_arch = match arch.as_str() {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            "arm" => "arm",
            other => other,
        }
        .to_string();
        let static_binary_required = libc == "musl";

        SkillDeployInfo {
            server_version: env!("CARGO_PKG_VERSION").to_string(),
            os,
            arch,
            libc,
            in_docker,
            rust_target,
            go_os,
            go_arch,
            static_binary_required,
            custom_skills_dir: paths.custom_skills_dir,
            deploy_endpoint: "/api/v1/skills/deploy".to_string(),
            binary_deploy_endpoint: "/api/v1/skills/{id}/binary".to_string(),
        }
    }

    /// Canonical Skill Registry v1 platform key for the current host (e.g. `linux-aarch64-musl`, `darwin-aarch64`).
    pub fn host_platform_key(&self) -> String {
        let info = self.deploy_info();
        format_platform_key(&info.os, &info.arch, &info.libc)
    }

    pub fn get_logs(&self, skill_id: &str, tail: usize) -> Vec<SkillLogEntry> {
        let guard = self.logs.read().unwrap_or_else(|e| e.into_inner());
        let Some(buf) = guard.get(skill_id) else {
            return Vec::new();
        };
        let limit = tail.clamp(1, MAX_SKILL_LOG_LINES);
        let skip = buf.len().saturating_sub(limit);
        buf.iter().skip(skip).cloned().collect()
    }

    pub fn clear_logs(&self, skill_id: &str) {
        let mut guard = self.logs.write().unwrap_or_else(|e| e.into_inner());
        if let Some(buf) = guard.get_mut(skill_id) {
            buf.clear();
        }
    }

    fn append_log(&self, skill_id: &str, stream: &str, line: String) {
        append_log_entry(&self.logs, skill_id, stream, line);
    }

    /// Scans `skills_dir` for `*/skill.toml`, reconciles persisted enablement state
    /// (skipping tombstoned uninstalled skills), and starts enabled skills.
    pub async fn scan_and_start(self: &Arc<Self>) -> Result<Vec<SkillSummary>> {
        let _guard = self.lifecycle_lock.lock().await;
        self.scan_and_start_locked(false).await
    }

    /// Explicitly installs/reinstalls skills found in `skills_dir`, clearing tombstones
    /// (either for a specific `skill_id` or for all discovered packages).
    pub async fn install_rescan(
        self: &Arc<Self>,
        skill_id: Option<&str>,
    ) -> Result<Vec<SkillSummary>> {
        let _guard = self.lifecycle_lock.lock().await;
        {
            let mut tombstones = self.uninstalled.write().await;
            if let Some(id) = skill_id {
                tombstones.remove(id);
            } else {
                tombstones.clear();
            }
        }
        let res = self.scan_and_start_locked(false).await?;
        self.persist_state().await?;
        Ok(res)
    }

    /// Safely installs a `.zip` Skill package into `skills_dir/<skill_id>` with Zip Slip protection,
    /// validates `skill.toml`, and starts the newly installed Skill without restarting `xa-server`.
    pub async fn install_zip_package(
        self: &Arc<Self>,
        zip_bytes: &[u8],
    ) -> Result<Vec<SkillSummary>> {
        let _guard = self.lifecycle_lock.lock().await;
        let tmp_dir = std::env::temp_dir().join(format!("xa-skill-zip-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_dir)?;

        let extract_result = (|| -> Result<String> {
            let cursor = std::io::Cursor::new(zip_bytes);
            let mut archive = zip::ZipArchive::new(cursor).context("invalid zip archive")?;
            if archive.len() > 2048 {
                bail!("zip archive contains too many entries");
            }

            let mut total_bytes: u64 = 0;
            const MAX_UNZIPPED_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB

            for i in 0..archive.len() {
                let mut file = archive.by_index(i)?;
                let Some(enclosed) = file.enclosed_name().map(|p| p.to_path_buf()) else {
                    bail!("zip archive contains unsafe path");
                };
                let dest = tmp_dir.join(&enclosed);
                if file.is_dir() {
                    std::fs::create_dir_all(&dest)?;
                } else {
                    total_bytes = total_bytes.saturating_add(file.size());
                    if total_bytes > MAX_UNZIPPED_BYTES {
                        bail!("zip archive exceeds maximum allowed size");
                    }
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    let mut out = std::fs::File::create(&dest)?;
                    std::io::copy(&mut file, &mut out)?;
                }
            }

            // Locate skill.toml at root or one level deep
            let pkg_root = if tmp_dir.join("skill.toml").is_file() {
                tmp_dir.clone()
            } else {
                let mut found = None;
                for entry in std::fs::read_dir(&tmp_dir)? {
                    let p = entry?.path();
                    if p.is_dir() && p.join("skill.toml").is_file() {
                        found = Some(p);
                        break;
                    }
                }
                found.ok_or_else(|| anyhow::anyhow!("skill.toml not found in zip package"))?
            };

            let (manifest, _) = load_manifest(&pkg_root.join("skill.toml"))?;
            let skill_id = manifest.id.clone();

            let ep = pkg_root.join(&manifest.entrypoint);
            if ep.is_file() {
                if let Ok(head) = read_file_head(&ep, 64) {
                    validate_binary_for_host(&head, &self.deploy_info())?;
                }
            }

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if ep.is_file() {
                    let mut perms = std::fs::metadata(&ep)?.permissions();
                    perms.set_mode(0o755);
                    let _ = std::fs::set_permissions(&ep, perms);
                }
            }

            std::fs::create_dir_all(&self.custom_skills_dir)?;
            let target_dir = self.custom_skills_dir.join(&skill_id);
            if target_dir.exists() {
                std::fs::remove_dir_all(&target_dir)?;
            }
            copy_dir_recursive(&pkg_root, &target_dir)?;
            Ok(skill_id)
        })();

        let _ = std::fs::remove_dir_all(&tmp_dir);
        let skill_id = extract_result?;

        {
            let mut tombstones = self.uninstalled.write().await;
            tombstones.remove(&skill_id);
        }
        // Invalidate previous setup stamp so re-uploaded packages re-run `setup` cleanly.
        let _ = std::fs::remove_file(self.store.skill_data_dir(&skill_id).join(".setup_stamp"));
        // If this skill was already running or installing, stop it so scan_and_start_locked relaunches the new version
        let prev_running = {
            let mut map = self.skills.write().await;
            if let Some(s) = map.get_mut(&skill_id) {
                if let Some(cancel) = s.setup_cancel.take() {
                    let _ = cancel.send(true);
                }
                s.running.take()
            } else {
                None
            }
        };
        if let Some(old) = prev_running {
            stop_child_gracefully(&skill_id, old).await;
        }
        let res = self.scan_and_start_locked(false).await?;
        self.persist_state().await?;
        Ok(res)
    }

    /// Replaces the executable binary of an existing custom skill (`data/custom-skills/<id>`)
    /// and hot-restarts it without requiring a full `.zip` re-upload.
    pub async fn deploy_skill_binary(
        self: &Arc<Self>,
        skill_id: &str,
        binary_bytes: &[u8],
    ) -> Result<SkillSummary> {
        if binary_bytes.is_empty() {
            bail!("uploaded binary is empty");
        }
        const MAX_BINARY_BYTES: usize = 64 * 1024 * 1024;
        if binary_bytes.len() > MAX_BINARY_BYTES {
            bail!("uploaded binary exceeds 64 MiB limit");
        }
        if skill_id.is_empty()
            || skill_id.contains('/')
            || skill_id.contains('\\')
            || skill_id.contains("..")
        {
            bail!("invalid skill_id `{skill_id}`");
        }

        validate_binary_for_host(binary_bytes, &self.deploy_info())?;

        let _guard = self.lifecycle_lock.lock().await;
        let skill_dir = self.custom_skills_dir.join(skill_id);
        let manifest_path = skill_dir.join("skill.toml");
        if !manifest_path.is_file() {
            bail!(
                "custom skill `{skill_id}` not found in `{}`; upload a .zip package containing skill.toml via POST /api/v1/skills/deploy first",
                self.custom_skills_dir.display()
            );
        }
        let (manifest, _) = load_manifest(&manifest_path)?;
        let rel_ep = Path::new(&manifest.entrypoint);
        if rel_ep.is_absolute()
            || rel_ep
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            bail!("unsafe entrypoint path `{}`", manifest.entrypoint);
        }
        let target_ep = skill_dir.join(rel_ep);
        if let Some(parent) = target_ep.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Stop running instance before overwriting executable (avoids ETXTBSY on Linux)
        let prev_running = {
            let mut map = self.skills.write().await;
            map.get_mut(skill_id).and_then(|s| s.running.take())
        };
        if let Some(old) = prev_running {
            stop_child_gracefully(skill_id, old).await;
        }

        let tmp_path = target_ep.with_extension(format!("tmp-{}", Uuid::new_v4()));
        std::fs::write(&tmp_path, binary_bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&tmp_path)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&tmp_path, perms)?;
        }
        std::fs::rename(&tmp_path, &target_ep)?;

        {
            let mut tombstones = self.uninstalled.write().await;
            tombstones.remove(skill_id);
        }

        let list = self.scan_and_start_locked(false).await?;
        self.persist_state().await?;
        list.into_iter()
            .find(|s| s.id == skill_id)
            .ok_or_else(|| anyhow::anyhow!("skill `{skill_id}` did not appear after binary deploy"))
    }

    async fn scan_and_start_locked(
        self: &Arc<Self>,
        ignore_tombstones: bool,
    ) -> Result<Vec<SkillSummary>> {
        let saved_state = self.store.load_skills_state().unwrap_or_default();
        let tombstones = self.uninstalled.read().await.clone();
        // Scan built-in skills first, then custom/mounted skills (custom overrides built-in on same ID)
        let mut discovered_map: HashMap<String, (PathBuf, String, SkillManifest, Vec<Regex>)> =
            HashMap::new();
        for (root_dir, source) in [
            (&self.skills_dir, "builtin"),
            (&self.custom_skills_dir, "custom"),
        ] {
            if !root_dir.exists() {
                debug!(dir = ?root_dir, source, "skills directory does not exist yet");
                continue;
            }
            let entries = match std::fs::read_dir(root_dir) {
                Ok(e) => e,
                Err(err) => {
                    warn!(dir = ?root_dir, error = %err, "failed to read skills directory");
                    continue;
                }
            };
            for entry in entries {
                let Ok(entry) = entry else { continue };
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let manifest_path = path.join("skill.toml");
                if !manifest_path.is_file() {
                    continue;
                }
                match load_manifest(&manifest_path) {
                    Ok((manifest, compiled_regex)) => {
                        if !ignore_tombstones && tombstones.contains(&manifest.id) {
                            debug!(skill_id = %manifest.id, "skipping uninstalled skill tombstone");
                            continue;
                        }
                        discovered_map.insert(
                            manifest.id.clone(),
                            (path, source.to_string(), manifest, compiled_regex),
                        );
                    }
                    Err(err) => {
                        warn!(path = ?manifest_path, error = %err, "skipping invalid skill.toml");
                    }
                }
            }
        }
        let discovered: Vec<_> = discovered_map.into_values().collect();

        let overrides = self.trigger_overrides.read().await.clone();
        let mut to_start = Vec::new();
        {
            let mut map = self.skills.write().await;
            for (dir, source, manifest, default_regex) in discovered {
                let id = manifest.id.clone();
                let (effective_triggers, triggers_customized, compiled_regex) =
                    if let Some(custom) = overrides.get(&id) {
                        match compile_trigger_regexes(&id, &custom.regex) {
                            Ok(re) => (custom.clone(), true, re),
                            Err(err) => {
                                warn!(skill_id = %id, error = %err, "invalid persisted trigger override; using manifest defaults");
                                (manifest.triggers.clone(), false, default_regex)
                            }
                        }
                    } else {
                        (manifest.triggers.clone(), false, default_regex)
                    };

                if let Some(existing) = map.get_mut(&id) {
                    existing.dir = dir;
                    existing.source = source;
                    existing.manifest = manifest;
                    existing.effective_triggers = effective_triggers;
                    existing.triggers_customized = triggers_customized;
                    existing.compiled_regex = compiled_regex;
                    if existing.enabled && existing.running.is_none() {
                        to_start.push(id);
                    }
                } else {
                    let enabled = *saved_state.enabled.get(&id).unwrap_or(&true);
                    map.insert(
                        id.clone(),
                        ManagedSkill {
                            dir,
                            source,
                            manifest,
                            effective_triggers,
                            triggers_customized,
                            compiled_regex,
                            dynamic_triggers: CoreDynamicTriggersRequest::default(),
                            compiled_dynamic_regex: Vec::new(),
                            enabled,
                            status: SkillRunStatus::Stopped,
                            last_error: None,
                            running: None,
                            setup_cancel: None,
                        },
                    );
                    if enabled {
                        to_start.push(id);
                    }
                }
            }
        }

        for id in to_start {
            if let Err(err) = self.start_skill_process_locked(&id).await {
                warn!(skill_id = %id, error = %err, "failed to start skill on scan");
            }
        }

        Ok(self.list_skills().await)
    }

    pub async fn list_skills(&self) -> Vec<SkillSummary> {
        let map = self.skills.read().await;
        let mut list: Vec<SkillSummary> = map.values().map(to_summary).collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    pub async fn enable_skill(self: &Arc<Self>, skill_id: &str) -> Result<SkillSummary> {
        let _guard = self.lifecycle_lock.lock().await;
        {
            let mut map = self.skills.write().await;
            let Some(skill) = map.get_mut(skill_id) else {
                bail!("skill `{skill_id}` not found");
            };
            skill.enabled = true;
        }
        self.persist_state().await?;

        let already_active = {
            let map = self.skills.read().await;
            map.get(skill_id)
                .map(|s| {
                    (s.running.is_some() && s.status == SkillRunStatus::Running)
                        || s.status == SkillRunStatus::Installing
                })
                .unwrap_or(false)
        };

        if !already_active {
            self.start_skill_process_locked(skill_id).await?;
        }

        let map = self.skills.read().await;
        map.get(skill_id)
            .map(to_summary)
            .ok_or_else(|| anyhow::anyhow!("skill `{skill_id}` not found"))
    }

    pub async fn disable_skill(&self, skill_id: &str) -> Result<SkillSummary> {
        let _guard = self.lifecycle_lock.lock().await;
        let running = {
            let mut map = self.skills.write().await;
            let Some(skill) = map.get_mut(skill_id) else {
                bail!("skill `{skill_id}` not found");
            };
            skill.enabled = false;
            skill.status = SkillRunStatus::Stopped;
            skill.last_error = None;
            if let Some(cancel) = skill.setup_cancel.take() {
                let _ = cancel.send(true);
            }
            skill.running.take()
        };

        if let Some(proc_handle) = running {
            stop_child_gracefully(skill_id, proc_handle).await;
        }

        self.persist_state().await?;
        let _ = self.sse_tx.send(SseEvent::SkillStatus {
            skill_id: skill_id.to_string(),
            status: "stopped".to_string(),
            error: None,
        });

        let map = self.skills.read().await;
        map.get(skill_id)
            .map(to_summary)
            .ok_or_else(|| anyhow::anyhow!("skill `{skill_id}` not found"))
    }

    /// Stops and relaunches a skill subprocess (re-reading its `skill.toml` from disk)
    /// for fast local development iteration.
    pub async fn restart_skill(self: &Arc<Self>, skill_id: &str) -> Result<SkillSummary> {
        let _guard = self.lifecycle_lock.lock().await;
        let (running, dir) = {
            let mut map = self.skills.write().await;
            let Some(skill) = map.get_mut(skill_id) else {
                bail!("skill `{skill_id}` not found");
            };
            skill.enabled = true;
            skill.status = SkillRunStatus::Stopped;
            skill.last_error = None;
            if let Some(cancel) = skill.setup_cancel.take() {
                let _ = cancel.send(true);
            }
            (skill.running.take(), skill.dir.clone())
        };
        if let Some(proc_handle) = running {
            stop_child_gracefully(skill_id, proc_handle).await;
        }
        // Reload skill.toml if still present so manifest changes take effect on restart
        let manifest_path = dir.join("skill.toml");
        if manifest_path.is_file() {
            if let Ok((manifest, default_regex)) = load_manifest(&manifest_path) {
                let overrides = self.trigger_overrides.read().await.clone();
                let mut map = self.skills.write().await;
                if let Some(skill) = map.get_mut(skill_id) {
                    if !overrides.contains_key(skill_id) {
                        skill.effective_triggers = manifest.triggers.clone();
                        skill.compiled_regex = default_regex;
                    }
                    skill.manifest = manifest;
                }
            }
        }
        self.append_log(skill_id, "system", "restarting skill subprocess...".to_string());
        self.start_skill_process_locked(skill_id).await?;
        self.persist_state().await?;

        let map = self.skills.read().await;
        map.get(skill_id)
            .map(to_summary)
            .ok_or_else(|| anyhow::anyhow!("skill `{skill_id}` not found"))
    }

    pub async fn uninstall_skill(&self, skill_id: &str, purge_data: bool) -> Result<bool> {
        let _guard = self.lifecycle_lock.lock().await;
        {
            let map = self.skills.read().await;
            let Some(skill) = map.get(skill_id) else {
                return Ok(false);
            };
            if skill.source != "custom" {
                bail!("内置技能不支持删除");
            }
            if skill.enabled {
                bail!("请先停用该技能后再删除");
            }
        }

        let removed = {
            let mut map = self.skills.write().await;
            map.remove(skill_id)
        };
        let Some(mut skill) = removed else {
            return Ok(false);
        };
        if let Some(cancel) = skill.setup_cancel.take() {
            let _ = cancel.send(true);
        }
        if let Some(proc_handle) = skill.running.take() {
            stop_child_gracefully(skill_id, proc_handle).await;
        }

        // Remove custom skill package directory strictly inside `custom_skills_dir`
        if skill.dir.exists() {
            if let (Ok(base_canon), Ok(skill_canon)) = (
                std::fs::canonicalize(&self.custom_skills_dir),
                std::fs::canonicalize(&skill.dir),
            ) {
                if skill_canon.starts_with(&base_canon) && skill_canon != base_canon {
                    std::fs::remove_dir_all(&skill_canon).with_context(|| {
                        format!(
                            "failed to remove custom skill directory {}",
                            skill_canon.display()
                        )
                    })?;
                    info!(skill_id, dir = %skill_canon.display(), "removed custom skill package directory");
                } else {
                    warn!(
                        skill_id,
                        dir = %skill_canon.display(),
                        base = %base_canon.display(),
                        "refused to delete skill directory outside custom_skills_dir"
                    );
                }
            }
        }

        if purge_data {
            let data_dir = self.store.skill_data_dir(skill_id);
            if data_dir.exists() {
                std::fs::remove_dir_all(&data_dir).with_context(|| {
                    format!("failed to remove skill config/data directory {}", data_dir.display())
                })?;
                info!(skill_id, dir = %data_dir.display(), "removed skill config and data directory");
            }
            let mut overrides = self.trigger_overrides.write().await;
            overrides.remove(skill_id);
        }

        {
            let mut tombstones = self.uninstalled.write().await;
            tombstones.remove(skill_id);
        }
        {
            let mut logs = self.logs.write().unwrap_or_else(|e| e.into_inner());
            logs.remove(skill_id);
        }
        self.persist_state().await?;
        let _ = self.sse_tx.send(SseEvent::SkillStatus {
            skill_id: skill_id.to_string(),
            status: "uninstalled".to_string(),
            error: None,
        });
        Ok(true)
    }

    /// Updates a Skill's voice/event triggers (keywords, regex, priority) at runtime and persists them.
    pub async fn update_triggers(
        &self,
        skill_id: &str,
        mut triggers: SkillTriggers,
    ) -> Result<SkillSummary> {
        let _guard = self.lifecycle_lock.lock().await;
        triggers.keywords = triggers
            .keywords
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        triggers.regex = triggers
            .regex
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        triggers.wake_words = triggers
            .wake_words
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let compiled = compile_trigger_regexes(skill_id, &triggers.regex)?;

        let summary = {
            let mut map = self.skills.write().await;
            let Some(skill) = map.get_mut(skill_id) else {
                bail!("skill `{skill_id}` not found");
            };
            skill.effective_triggers = triggers.clone();
            skill.triggers_customized = true;
            skill.compiled_regex = compiled;
            to_summary(skill)
        };
        {
            let mut overrides = self.trigger_overrides.write().await;
            overrides.insert(skill_id.to_string(), triggers);
        }
        self.persist_state().await?;
        let _ = self.sse_tx.send(SseEvent::SkillStatus {
            skill_id: skill_id.to_string(),
            status: "triggers_updated".to_string(),
            error: None,
        });
        Ok(summary)
    }

    /// Resets a Skill's triggers back to `skill.toml` defaults.
    pub async fn reset_triggers(&self, skill_id: &str) -> Result<SkillSummary> {
        let _guard = self.lifecycle_lock.lock().await;
        let summary = {
            let mut map = self.skills.write().await;
            let Some(skill) = map.get_mut(skill_id) else {
                bail!("skill `{skill_id}` not found");
            };
            let defaults = skill.manifest.triggers.clone();
            let compiled = compile_trigger_regexes(skill_id, &defaults.regex)?;
            skill.effective_triggers = defaults;
            skill.triggers_customized = false;
            skill.compiled_regex = compiled;
            to_summary(skill)
        };
        {
            let mut overrides = self.trigger_overrides.write().await;
            overrides.remove(skill_id);
        }
        self.persist_state().await?;
        let _ = self.sse_tx.send(SseEvent::SkillStatus {
            skill_id: skill_id.to_string(),
            status: "triggers_reset".to_string(),
            error: None,
        });
        Ok(summary)
    }

    pub async fn get_config(&self, skill_id: &str) -> Result<serde_json::Value> {
        let exists = self.skills.read().await.contains_key(skill_id);
        if !exists {
            bail!("skill `{skill_id}` not found");
        }
        let path = self.store.skill_config_path(skill_id);
        if !path.exists() {
            return Ok(serde_json::json!({}));
        }
        let raw = std::fs::read_to_string(&path)?;
        if raw.trim().is_empty() {
            return Ok(serde_json::json!({}));
        }
        Ok(serde_json::from_str(&raw)?)
    }

    pub async fn update_config(
        &self,
        skill_id: &str,
        value: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let target = {
            let map = self.skills.read().await;
            let Some(skill) = map.get(skill_id) else {
                bail!("skill `{skill_id}` not found");
            };
            skill
                .running
                .as_ref()
                .map(|r| (r.listen_addr.clone(), r.secret.clone()))
        };

        self.store.save_skill_config(skill_id, &value)?;

        if let Some((addr, secret)) = target {
            let url = format!("http://{addr}/config/reload");
            let resp = self
                .http
                .post(&url)
                .header("authorization", format!("Bearer {secret}"))
                .send()
                .await
                .with_context(|| format!("failed to notify skill `{skill_id}` config reload"))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                bail!("skill `{skill_id}` rejected config reload ({status}): {body}");
            }
        }

        Ok(value)
    }

    /// Verifies `Authorization: Bearer <secret>` for `/internal/v1/*` and returns the caller's `skill_id`.
    pub async fn verify_skill_secret(&self, token: &str) -> Option<String> {
        let map = self.skills.read().await;
        for (id, skill) in map.iter() {
            if let Some(running) = &skill.running {
                if constant_time_eq(running.secret.as_bytes(), token.as_bytes()) {
                    return Some(id.clone());
                }
            }
        }
        None
    }

    /// Updates a running skill's dynamic keywords & regexes (reported via `/internal/v1/triggers`)
    /// and notifies `run_trigger_sync_loop` so online speakers update edge preemption rules immediately.
    pub async fn update_dynamic_triggers(
        &self,
        skill_id: &str,
        triggers: CoreDynamicTriggersRequest,
    ) -> Result<()> {
        let (clean, compiled) = sanitize_and_compile_dynamic_triggers(skill_id, triggers);
        {
            let mut map = self.skills.write().await;
            let Some(skill) = map.get_mut(skill_id) else {
                bail!("skill `{skill_id}` not found");
            };
            skill.dynamic_triggers = clean;
            skill.compiled_dynamic_regex = compiled;
        }
        let _ = self.sse_tx.send(SseEvent::SkillStatus {
            skill_id: skill_id.to_string(),
            status: "triggers_updated".to_string(),
            error: None,
        });
        Ok(())
    }

    /// Collects all concrete keywords and non-catch-all regex patterns from enabled & running
    /// skills so `xa-agent` can perform <1ms local pre-suppression on the speaker.
    pub async fn collect_specific_preempt_triggers(&self) -> (Vec<String>, Vec<String>) {
        let map = self.skills.read().await;
        let mut kw_seen = HashSet::new();
        let mut re_seen = HashSet::new();
        let mut keywords = Vec::new();
        let mut regex = Vec::new();

        // Always include core global quiet/stop regex for <1ms edge preemption
        re_seen.insert(GLOBAL_QUIET_REGEX.to_string());
        regex.push(GLOBAL_QUIET_REGEX.to_string());

        for skill in map.values() {
            if !skill.enabled || skill.status != SkillRunStatus::Running || skill.running.is_none()
            {
                continue;
            }
            for kw in skill
                .effective_triggers
                .keywords
                .iter()
                .chain(skill.dynamic_triggers.keywords.iter())
            {
                let k = kw.trim();
                if !k.is_empty() && kw_seen.insert(k.to_string()) {
                    keywords.push(k.to_string());
                }
            }
            for pat in skill
                .effective_triggers
                .regex
                .iter()
                .chain(skill.dynamic_triggers.regex.iter())
            {
                let p = pat.trim();
                if p.is_empty() || matches!(p, ".+" | ".*" | "^.+$" | "^.*$") {
                    continue;
                }
                if re_seen.insert(p.to_string()) {
                    regex.push(p.to_string());
                }
            }
        }
        (keywords, regex)
    }

    /// Collects custom per-skill wake words from all enabled & running skills for `xa-voice`.
    pub async fn collect_wake_word_routes(&self) -> Vec<crate::voice_engine::SkillWakeWords> {
        let map = self.skills.read().await;
        let mut out = Vec::new();
        for skill in map.values() {
            if !skill.enabled || skill.status != SkillRunStatus::Running || skill.running.is_none()
            {
                continue;
            }
            let words: Vec<String> = skill
                .effective_triggers
                .wake_words
                .iter()
                .map(|w| w.trim().to_string())
                .filter(|w| !w.is_empty())
                .collect();
            if !words.is_empty() {
                out.push(crate::voice_engine::SkillWakeWords {
                    skill_id: skill.manifest.id.clone(),
                    wake_words: words,
                });
            }
        }
        out.sort_by(|a, b| a.skill_id.cmp(&b.skill_id));
        out
    }

    /// Returns true if any enabled & running skill matches `text` via a concrete keyword
    /// or a non-catch-all regex (used for immediate preemptive speaker interrupt).
    pub async fn has_specific_voice_match(&self, text: &str) -> bool {
        self.has_specific_voice_match_excluding(text, None).await
    }

    /// Like `has_specific_voice_match`, optionally excluding a skill ID (used to let an
    /// explicit command for another skill preempt an active multi-turn voice session).
    pub async fn has_specific_voice_match_excluding(
        &self,
        text: &str,
        exclude_skill_id: Option<&str>,
    ) -> bool {
        let map = self.skills.read().await;
        for skill in map.values() {
            if !skill.enabled || skill.status != SkillRunStatus::Running || skill.running.is_none()
            {
                continue;
            }
            if exclude_skill_id == Some(skill.manifest.id.as_str()) {
                continue;
            }
            for kw in skill
                .effective_triggers
                .keywords
                .iter()
                .chain(skill.dynamic_triggers.keywords.iter())
            {
                if !kw.is_empty() && text.contains(kw) {
                    return true;
                }
            }
            for (pat, re) in skill
                .effective_triggers
                .regex
                .iter()
                .zip(skill.compiled_regex.iter())
                .chain(
                    skill
                        .dynamic_triggers
                        .regex
                        .iter()
                        .zip(skill.compiled_dynamic_regex.iter()),
                )
            {
                let trimmed = pat.trim();
                if matches!(trimmed, ".+" | ".*" | "^.+$" | "^.*$") {
                    continue;
                }
                if re.is_match(text) {
                    return true;
                }
            }
        }
        false
    }

    /// Routes a `VoiceCommand` across enabled & running skills ordered by `triggers.priority DESC`.
    /// When `target_skill` is specified (e.g. via a dedicated custom wake word in `xa_voice` mode),
    /// dispatches directly to that skill without keyword/regex matching.
    pub async fn dispatch_voice(
        &self,
        req: VoiceInvokeRequest,
        target_skill: Option<&str>,
    ) -> Option<(String, VoiceInvokeResponse)> {
        let candidates: Vec<(i32, String, String, String)> = {
            let map = self.skills.read().await;
            let mut list = Vec::new();
            if let Some(target_id) = target_skill.filter(|s| !s.trim().is_empty()) {
                if let Some(skill) = map.get(target_id) {
                    if skill.enabled && skill.status == SkillRunStatus::Running {
                        if let Some(running) = &skill.running {
                            list.push((
                                skill.effective_triggers.priority,
                                skill.manifest.id.clone(),
                                running.listen_addr.clone(),
                                running.secret.clone(),
                            ));
                        }
                    }
                }
            } else {
                for skill in map.values() {
                    if !skill.enabled || skill.status != SkillRunStatus::Running {
                        continue;
                    }
                    let Some(running) = &skill.running else {
                        continue;
                    };
                    if matches_voice_trigger(skill, &req.text) {
                        list.push((
                            skill.effective_triggers.priority,
                            skill.manifest.id.clone(),
                            running.listen_addr.clone(),
                            running.secret.clone(),
                        ));
                    }
                }
                list.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            }
            list
        };

        for (_prio, skill_id, addr, secret) in candidates {
            let url = format!("http://{addr}/invoke/voice");
            match self
                .http
                .post(&url)
                .header("authorization", format!("Bearer {secret}"))
                .json(&req)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    match resp.json::<VoiceInvokeResponse>().await {
                        Ok(result) if result.handled => {
                            return Some((skill_id, result));
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!(%skill_id, error = %err, "failed to decode voice invoke response");
                        }
                    }
                }
                Ok(resp) => {
                    warn!(%skill_id, status = %resp.status(), "skill voice invoke returned error status");
                }
                Err(err) => {
                    warn!(%skill_id, error = %err, "skill voice invoke request failed");
                }
            }
        }

        None
    }

    /// Dispatches a speaker playback event (e.g., `playback_finished`) to subscribed running skills.
    /// Targeted media event callback (`POST /invoke/media`) delivered ONLY to the skill that
    /// currently owns (or just lost) media focus.
    pub async fn dispatch_media_event(&self, skill_id: &str, req: MediaEventRequest) {
        let target = {
            let map = self.skills.read().await;
            map.get(skill_id).and_then(|s| {
                if s.enabled && s.status == SkillRunStatus::Running {
                    s.running
                        .as_ref()
                        .map(|r| (r.listen_addr.clone(), r.secret.clone()))
                } else {
                    None
                }
            })
        };

        let Some((addr, secret)) = target else {
            debug!(%skill_id, "skipping media event delivery because skill is not running");
            return;
        };

        let url = format!("http://{addr}/invoke/media");
        if let Err(err) = self
            .http
            .post(&url)
            .header("authorization", format!("Bearer {secret}"))
            .json(&req)
            .send()
            .await
        {
            warn!(%skill_id, error = %err, "skill media event dispatch failed");
        }
    }

    pub async fn dispatch_event(&self, req: EventInvokeRequest) {
        let event_key = match req.event {
            PlaybackEvent::Finished => "playback_finished",
            PlaybackEvent::StateChanged => "playback_state_changed",
        };

        let targets: Vec<(String, String, String)> = {
            let map = self.skills.read().await;
            map.values()
                .filter(|s| {
                    s.enabled
                        && s.status == SkillRunStatus::Running
                        && s.effective_triggers
                            .events
                            .iter()
                            .any(|e| e == event_key)
                })
                .filter_map(|s| {
                    s.running.as_ref().map(|r| {
                        (
                            s.manifest.id.clone(),
                            r.listen_addr.clone(),
                            r.secret.clone(),
                        )
                    })
                })
                .collect()
        };

        for (skill_id, addr, secret) in targets {
            let url = format!("http://{addr}/invoke/event");
            if let Err(err) = self
                .http
                .post(&url)
                .header("authorization", format!("Bearer {secret}"))
                .json(&req)
                .send()
                .await
            {
                warn!(%skill_id, error = %err, "skill event dispatch failed");
            }
        }
    }

    /// Reverse-proxies `/skills/{id}/api/*` to the running skill subprocess with streaming body
    /// and redirects disabled.
    pub async fn proxy_api(
        &self,
        skill_id: &str,
        method: Method,
        tail_path: &str,
        query: Option<&str>,
        headers: &HeaderMap,
        body: Bytes,
    ) -> Result<(StatusCode, HeaderMap, Body), (StatusCode, String)> {
        let listen_addr = {
            let map = self.skills.read().await;
            let Some(skill) = map.get(skill_id) else {
                return Err((StatusCode::NOT_FOUND, format!("skill `{skill_id}` not found")));
            };
            if !skill.enabled || skill.status != SkillRunStatus::Running {
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("skill `{skill_id}` is not running"),
                ));
            }
            let Some(running) = &skill.running else {
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("skill `{skill_id}` is not running"),
                ));
            };
            running.listen_addr.clone()
        };

        let clean_tail = tail_path.trim_start_matches('/');
        let mut target_url = if clean_tail.is_empty() {
            format!("http://{listen_addr}/api")
        } else {
            format!("http://{listen_addr}/api/{clean_tail}")
        };
        if let Some(q) = query.filter(|q| !q.is_empty()) {
            target_url.push('?');
            target_url.push_str(q);
        }

        let mut req_builder = self.proxy_http.request(method, &target_url).body(body);
        for (name, value) in headers.iter() {
            let lower = name.as_str().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "host" | "connection" | "keep-alive" | "transfer-encoding" | "upgrade" | "content-length"
            ) {
                continue;
            }
            req_builder = req_builder.header(name, value);
        }

        let resp = req_builder.send().await.map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                format!("proxy to skill `{skill_id}` failed: {e}"),
            )
        })?;

        let status = resp.status();
        let mut resp_headers = HeaderMap::new();
        for (name, value) in resp.headers().iter() {
            let lower = name.as_str().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "connection" | "keep-alive" | "transfer-encoding" | "upgrade"
            ) {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(name.as_str().as_bytes()),
                HeaderValue::from_bytes(value.as_bytes()),
            ) {
                resp_headers.insert(hn, hv);
            }
        }
        let body_stream = Body::from_stream(resp.bytes_stream());
        Ok((status, resp_headers, body_stream))
    }

    /// Serves static files from `<skill_dir>/<ui_dir>/` with strict path containment.
    pub async fn serve_ui_file(
        &self,
        skill_id: &str,
        rel_path: &str,
    ) -> Result<(Vec<u8>, &'static str), (StatusCode, String)> {
        let ui_root = {
            let map = self.skills.read().await;
            let Some(skill) = map.get(skill_id) else {
                return Err((StatusCode::NOT_FOUND, format!("skill `{skill_id}` not found")));
            };
            let Some(ui_dir) = &skill.manifest.ui_dir else {
                return Err((StatusCode::NOT_FOUND, "skill has no ui_dir".to_string()));
            };
            skill.dir.join(ui_dir)
        };

        let canonical_root = std::fs::canonicalize(&ui_root)
            .map_err(|_| (StatusCode::NOT_FOUND, "skill ui directory missing".to_string()))?;

        let rel_clean = rel_path.trim_start_matches('/');
        let rel = if rel_clean.is_empty() {
            "index.html"
        } else {
            rel_clean
        };

        let rel_pb = Path::new(rel);
        for comp in rel_pb.components() {
            if !matches!(comp, Component::Normal(_)) {
                return Err((StatusCode::BAD_REQUEST, "invalid ui path".to_string()));
            }
        }

        let candidate = canonical_root.join(rel_pb);
        let canonical_file = std::fs::canonicalize(&candidate)
            .map_err(|_| (StatusCode::NOT_FOUND, "ui asset not found".to_string()))?;
        if !canonical_file.starts_with(&canonical_root) || !canonical_file.is_file() {
            return Err((StatusCode::FORBIDDEN, "access denied".to_string()));
        }

        let bytes = tokio::fs::read(&canonical_file).await.map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to read ui asset".to_string(),
            )
        })?;
        let mime = guess_mime(&canonical_file);
        Ok((bytes, mime))
    }

    pub async fn serve_icon_file(
        &self,
        skill_id: &str,
    ) -> Result<(Vec<u8>, &'static str), (StatusCode, String)> {
        let (skill_dir, icon_rel) = {
            let map = self.skills.read().await;
            let Some(skill) = map.get(skill_id) else {
                return Err((StatusCode::NOT_FOUND, format!("skill `{skill_id}` not found")));
            };
            let Some(icon) = skill.manifest.icon.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err((StatusCode::NOT_FOUND, "skill has no icon".to_string()));
            };
            if !is_relative_icon_path(icon) {
                return Err((StatusCode::NOT_FOUND, "skill icon is not a local file".to_string()));
            }
            (skill.dir.clone(), icon.to_string())
        };

        let canonical_root = std::fs::canonicalize(&skill_dir)
            .map_err(|_| (StatusCode::NOT_FOUND, "skill directory missing".to_string()))?;
        let rel_pb = Path::new(icon_rel.trim_start_matches("./"));
        for comp in rel_pb.components() {
            if !matches!(comp, Component::Normal(_)) {
                return Err((StatusCode::BAD_REQUEST, "invalid icon path".to_string()));
            }
        }
        let candidate = canonical_root.join(rel_pb);
        let canonical_file = std::fs::canonicalize(&candidate)
            .map_err(|_| (StatusCode::NOT_FOUND, "icon file not found".to_string()))?;
        if !canonical_file.starts_with(&canonical_root) || !canonical_file.is_file() {
            return Err((StatusCode::FORBIDDEN, "access denied".to_string()));
        }
        let bytes = tokio::fs::read(&canonical_file).await.map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to read icon file".to_string(),
            )
        })?;
        Ok((bytes, guess_mime(&canonical_file)))
    }

    pub fn list_sources(&self) -> Result<Vec<SkillSourceRecord>> {
        self.store.load_skill_sources()
    }

    #[allow(dead_code)]
    pub fn upsert_source(
        &self,
        id: Option<String>,
        name: Option<String>,
        url: String,
    ) -> Result<SkillSourceRecord> {
        let clean_url = url.trim().to_string();
        if !(clean_url.starts_with("http://") || clean_url.starts_with("https://")) {
            bail!("源地址必须以 http:// 或 https:// 开头");
        }
        let derived_name = name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                reqwest::Url::parse(&clean_url)
                    .ok()
                    .and_then(|u| u.host_str().map(|h| h.to_string()))
                    .unwrap_or_else(|| "第三方技能源".to_string())
            });
        let mut sources = self.store.load_skill_sources()?;
        let target_id = id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("src-{}", &Uuid::new_v4().to_string()[..8]));
        let record = SkillSourceRecord {
            id: target_id.clone(),
            name: derived_name,
            url: clean_url,
            enabled: true,
            builtin: false,
            download_proxy: None,
        };
        if let Some(existing) = sources.iter_mut().find(|s| s.id == target_id) {
            *existing = record.clone();
        } else {
            sources.push(record.clone());
        }
        self.store.save_skill_sources(&sources)?;
        Ok(record)
    }

    #[allow(dead_code)]
    pub fn delete_source(&self, id: &str) -> Result<bool> {
        let mut sources = self.store.load_skill_sources()?;
        let before = sources.len();
        sources.retain(|s| s.id != id);
        if sources.len() == before {
            return Ok(false);
        }
        self.store.save_skill_sources(&sources)?;
        Ok(true)
    }

    pub async fn fetch_remote_catalog(&self) -> Result<Vec<RemoteSourceCatalog>> {
        let sources = self.store.load_skill_sources()?;
        let deploy_info = self.deploy_info();
        let installed_versions: HashMap<String, String> = {
            let map = self.skills.read().await;
            map.iter()
                .map(|(id, sk)| (id.clone(), sk.manifest.version.clone()))
                .collect()
        };

        let mut results = Vec::with_capacity(sources.len());
        for src in sources {
            if !src.enabled {
                results.push(RemoteSourceCatalog {
                    id: src.id,
                    name: src.name,
                    url: src.url,
                    enabled: false,
                    builtin: src.builtin,
                    ok: true,
                    error: None,
                    description: None,
                    updated_at: None,
                    skills: Vec::new(),
                });
                continue;
            }

            let fetch_res = self
                .http
                .get(&src.url)
                .timeout(Duration::from_secs(12))
                .send()
                .await;

            match fetch_res {
                Err(err) => {
                    results.push(RemoteSourceCatalog {
                        id: src.id,
                        name: src.name,
                        url: src.url,
                        enabled: true,
                        builtin: src.builtin,
                        ok: false,
                        error: Some(format!("请求失败: {err}")),
                        description: None,
                        updated_at: None,
                        skills: Vec::new(),
                    });
                }
                Ok(resp) if !resp.status().is_success() => {
                    let status = resp.status();
                    results.push(RemoteSourceCatalog {
                        id: src.id,
                        name: src.name,
                        url: src.url,
                        enabled: true,
                        builtin: src.builtin,
                        ok: false,
                        error: Some(format!("HTTP {status}")),
                        description: None,
                        updated_at: None,
                        skills: Vec::new(),
                    });
                }
                Ok(resp) => match resp.json::<RemoteSourceIndex>().await {
                    Err(err) => {
                        results.push(RemoteSourceCatalog {
                            id: src.id,
                            name: src.name,
                            url: src.url,
                            enabled: true,
                            builtin: src.builtin,
                            ok: false,
                            error: Some(format!("索引 JSON 解析失败: {err}")),
                            description: None,
                            updated_at: None,
                            skills: Vec::new(),
                        });
                    }
                    Ok(index) => {
                        let base_url = reqwest::Url::parse(&src.url).ok();
                        let display_name = if src.name.is_empty() {
                            index.name.clone().unwrap_or_else(|| src.url.clone())
                        } else {
                            src.name.clone()
                        };
                        let skills = index
                            .skills
                            .into_iter()
                            .map(|entry| {
                                let matched = select_compatible_asset(
                                    &deploy_info.os,
                                    &deploy_info.arch,
                                    &deploy_info.libc,
                                    &entry,
                                    base_url.as_ref(),
                                );
                                let icon = entry.icon.map(|ic| {
                                    if is_relative_icon_path(&ic) {
                                        resolve_maybe_relative_url(base_url.as_ref(), &ic)
                                    } else {
                                        ic
                                    }
                                });
                                let installed_ver = installed_versions.get(&entry.id).cloned();
                                let installed = installed_ver.is_some();
                                let has_update = installed_ver
                                    .as_deref()
                                    .map(|v| v != entry.version.as_str())
                                    .unwrap_or(false);
                                RemoteCatalogSkill {
                                    id: entry.id,
                                    name: entry.name,
                                    version: entry.version,
                                    description: entry.description,
                                    author: entry.author,
                                    icon,
                                    download_url: matched.download_url,
                                    sha256: matched.sha256,
                                    size: matched.size,
                                    compatible: matched.compatible,
                                    matched_platform: matched.matched_platform,
                                    supported_platforms: matched.supported_platforms,
                                    min_server_version: entry.min_server_version,
                                    homepage: entry.homepage,
                                    keywords: entry.keywords,
                                    source_id: src.id.clone(),
                                    source_name: display_name.clone(),
                                    installed,
                                    installed_version: installed_ver,
                                    has_update,
                                }
                            })
                            .collect();
                        results.push(RemoteSourceCatalog {
                            id: src.id,
                            name: display_name,
                            url: src.url,
                            enabled: true,
                            builtin: src.builtin,
                            ok: true,
                            error: None,
                            description: index.description,
                            updated_at: index.updated_at,
                            skills,
                        });
                    }
                },
            }
        }
        Ok(results)
    }

    pub async fn install_from_url(
        self: &Arc<Self>,
        download_url: &str,
        expected_sha256: Option<&str>,
    ) -> Result<Vec<SkillSummary>> {
        let url = download_url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("download_url must start with http:// or https://");
        }
        let resp = self
            .http
            .get(url)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .with_context(|| format!("failed to download skill archive from {url}"))?;
        if !resp.status().is_success() {
            bail!("download failed with HTTP {}", resp.status());
        }
        if let Some(len) = resp.content_length() {
            if len > 64 * 1024 * 1024 {
                bail!("skill archive exceeds 64 MiB limit");
            }
        }
        let bytes = resp
            .bytes()
            .await
            .context("failed to read downloaded skill archive")?;
        if bytes.len() > 64 * 1024 * 1024 {
            bail!("skill archive exceeds 64 MiB limit");
        }
        if let Some(expected) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
            verify_sha256_hex(&bytes, expected)?;
        }
        self.install_zip_package(&bytes).await
    }

    pub async fn shutdown_all(&self) {
        let _guard = self.lifecycle_lock.lock().await;
        let running_list: Vec<(String, RunningSkill)> = {
            let mut map = self.skills.write().await;
            let mut out = Vec::new();
            for (id, skill) in map.iter_mut() {
                if let Some(cancel) = skill.setup_cancel.take() {
                    let _ = cancel.send(true);
                }
                if let Some(r) = skill.running.take() {
                    skill.status = SkillRunStatus::Stopped;
                    out.push((id.clone(), r));
                }
            }
            out
        };

        for (id, proc_handle) in running_list {
            stop_child_gracefully(&id, proc_handle).await;
        }
    }

    async fn start_skill_process_locked(self: &Arc<Self>, skill_id: &str) -> Result<()> {
        let (skill_dir, entrypoint, setup_cmd, version) = {
            let map = self.skills.read().await;
            let Some(skill) = map.get(skill_id) else {
                bail!("skill `{skill_id}` not found");
            };
            if !skill.enabled {
                return Ok(());
            }
            (
                skill.dir.clone(),
                skill.manifest.entrypoint.clone(),
                skill
                    .manifest
                    .setup
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned),
                skill.manifest.version.clone(),
            )
        };

        let data_dir = self.store.skill_data_dir(skill_id);
        let config_path = self.store.skill_config_path(skill_id);
        std::fs::create_dir_all(&data_dir)?;

        // If the manifest declares a one-time `setup` command (e.g. `uv sync`) and it has not
        // yet completed for this `(version, setup)` fingerprint, run it asynchronously in the
        // background (`Installing` state, 300s timeout) and start `entrypoint` once it exits 0.
        if let Some(cmd) = setup_cmd {
            let stamp = compute_setup_stamp(&version, &cmd);
            let stamp_path = data_dir.join(".setup_stamp");
            let already_done = std::fs::read_to_string(&stamp_path)
                .map(|s| s.trim() == stamp)
                .unwrap_or(false);
            if !already_done {
                let (cancel_tx, cancel_rx) = watch::channel(false);
                {
                    let mut map = self.skills.write().await;
                    if let Some(skill) = map.get_mut(skill_id) {
                        if let Some(prev) = skill.setup_cancel.replace(cancel_tx) {
                            let _ = prev.send(true);
                        }
                        skill.status = SkillRunStatus::Installing;
                        skill.last_error = None;
                    }
                }
                let _ = self.sse_tx.send(SseEvent::SkillStatus {
                    skill_id: skill_id.to_string(),
                    status: "installing".to_string(),
                    error: None,
                });
                info!(%skill_id, setup = %cmd, "starting async skill setup");
                self.append_log(skill_id, "system", format!("running setup: {cmd}"));

                let mgr = Arc::clone(self);
                let id_owned = skill_id.to_string();
                tokio::spawn(async move {
                    run_skill_setup_then_start(
                        mgr,
                        id_owned,
                        skill_dir,
                        data_dir,
                        config_path,
                        cmd,
                        stamp,
                        stamp_path,
                        cancel_rx,
                    )
                    .await;
                });
                return Ok(());
            }
        }

        self.spawn_skill_entrypoint_locked(skill_id, skill_dir, entrypoint, data_dir, config_path)
            .await
    }

    async fn spawn_skill_entrypoint_locked(
        self: &Arc<Self>,
        skill_id: &str,
        skill_dir: PathBuf,
        entrypoint: String,
        data_dir: PathBuf,
        config_path: PathBuf,
    ) -> Result<()> {
        let bin_path = resolve_entrypoint(&skill_dir, &entrypoint)?;
        let port = allocate_loopback_port()?;
        let listen_addr = format!("127.0.0.1:{port}");
        let secret = Uuid::new_v4().to_string();

        info!(
            %skill_id,
            bin = ?bin_path,
            %listen_addr,
            "spawning skill subprocess"
        );
        self.append_log(
            skill_id,
            "system",
            format!("spawning {:?} on {}", bin_path, listen_addr),
        );

        let mut child = Command::new(&bin_path)
            .current_dir(&skill_dir)
            .env(env_vars::SKILL_ID, skill_id)
            .env(env_vars::SKILL_LISTEN_ADDR, &listen_addr)
            .env(env_vars::CORE_API_URL, &self.core_api_url)
            .env(env_vars::SKILL_SECRET, &secret)
            .env(env_vars::DATA_DIR, &data_dir)
            .env(env_vars::CONFIG_PATH, &config_path)
            .env("NO_COLOR", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("failed to spawn skill `{skill_id}` at {bin_path:?}"))?;

        if let Some(stdout) = child.stdout.take() {
            spawn_log_pipe(self.logs.clone(), skill_id.to_string(), "stdout", stdout);
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_log_pipe(self.logs.clone(), skill_id.to_string(), "stderr", stderr);
        }

        let child = Arc::new(Mutex::new(child));
        let (stop_tx, stop_rx) = watch::channel(false);
        let gen = self
            .next_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let health_url = format!("http://{listen_addr}/health");
        let ready =
            wait_for_skill_health(&self.http, &health_url, &child, Duration::from_secs(6)).await;

        let initial_dynamic = match ready {
            Ok(dyn_trigs) => dyn_trigs,
            Err(err) => {
                stop_child_gracefully(
                    skill_id,
                    RunningSkill {
                        gen,
                        listen_addr,
                        secret,
                        child,
                        stop_tx,
                    },
                )
                .await;
                self.mark_error(skill_id, err.to_string()).await;
                return Err(err);
            }
        };
        let (clean_dyn, compiled_dyn) =
            sanitize_and_compile_dynamic_triggers(skill_id, initial_dynamic.unwrap_or_default());

        let superseded = {
            let mut map = self.skills.write().await;
            if let Some(skill) = map.get_mut(skill_id) {
                skill.status = SkillRunStatus::Running;
                skill.last_error = None;
                skill.dynamic_triggers = clean_dyn;
                skill.compiled_dynamic_regex = compiled_dyn;
                skill.running.replace(RunningSkill {
                    gen,
                    listen_addr: listen_addr.clone(),
                    secret,
                    child: child.clone(),
                    stop_tx,
                })
            } else {
                None
            }
        };
        if let Some(old) = superseded {
            stop_child_gracefully(skill_id, old).await;
        }

        let _ = self.sse_tx.send(SseEvent::SkillStatus {
            skill_id: skill_id.to_string(),
            status: "running".to_string(),
            error: None,
        });
        self.append_log(skill_id, "system", format!("skill healthy on {listen_addr}"));

        let mgr = self.clone();
        let id_owned = skill_id.to_string();
        tokio::spawn(async move {
            monitor_skill_process(mgr, id_owned, gen, listen_addr, child, stop_rx).await;
        });

        Ok(())
    }

    async fn mark_error(&self, skill_id: &str, err_msg: String) {
        self.append_log(skill_id, "system", format!("error: {err_msg}"));
        let running = {
            let mut map = self.skills.write().await;
            if let Some(skill) = map.get_mut(skill_id) {
                skill.status = SkillRunStatus::Error;
                skill.last_error = Some(err_msg.clone());
                skill.setup_cancel = None;
                skill.running.take()
            } else {
                None
            }
        };
        if let Some(proc_handle) = running {
            stop_child_gracefully(skill_id, proc_handle).await;
        }
        let _ = self.sse_tx.send(SseEvent::SkillStatus {
            skill_id: skill_id.to_string(),
            status: "error".to_string(),
            error: Some(err_msg),
        });
    }

    /// Generation-checked error transition used by watchdogs so an obsolete monitor
    /// can never stop or clobber a replacement process.
    async fn mark_error_if_gen(&self, skill_id: &str, expected_gen: u64, err_msg: String) {
        self.append_log(skill_id, "system", format!("error: {err_msg}"));
        let running = {
            let mut map = self.skills.write().await;
            if let Some(skill) = map.get_mut(skill_id) {
                if skill.running.as_ref().map(|r| r.gen) != Some(expected_gen) {
                    return;
                }
                skill.status = SkillRunStatus::Error;
                skill.last_error = Some(err_msg.clone());
                skill.running.take()
            } else {
                return;
            }
        };
        if let Some(proc_handle) = running {
            stop_child_gracefully(skill_id, proc_handle).await;
        }
        let _ = self.sse_tx.send(SseEvent::SkillStatus {
            skill_id: skill_id.to_string(),
            status: "error".to_string(),
            error: Some(err_msg),
        });
    }

    async fn persist_state(&self) -> Result<()> {
        let mut record = SkillsStateRecord::default();
        {
            let map = self.skills.read().await;
            for (id, skill) in map.iter() {
                record.enabled.insert(id.clone(), skill.enabled);
            }
        }
        {
            let tombstones = self.uninstalled.read().await;
            record.uninstalled = tombstones.clone();
        }
        {
            let overrides = self.trigger_overrides.read().await;
            record.trigger_overrides = overrides.clone();
        }
        self.store.save_skills_state(&record)
    }
}

#[async_trait::async_trait]
impl crate::playback::MediaEventSink for SkillManager {
    async fn send_media_event(&self, skill_id: &str, event: MediaEventRequest) {
        self.dispatch_media_event(skill_id, event).await;
    }
}

async fn monitor_skill_process(
    mgr: Arc<SkillManager>,
    skill_id: String,
    gen: u64,
    listen_addr: String,
    child: Arc<Mutex<Child>>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let health_url = format!("http://{listen_addr}/health");
    let mut ticker = tokio::time::interval(Duration::from_secs(10));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut consecutive_failures: u32 = 0;

    loop {
        tokio::select! {
            changed = stop_rx.changed() => {
                match changed {
                    Ok(()) => {
                        if *stop_rx.borrow() {
                            return;
                        }
                    }
                    Err(_) => {
                        // Sender dropped; exit immediately to avoid CPU spin.
                        return;
                    }
                }
            }
            _ = ticker.tick() => {
                let exited = {
                    let mut guard = child.lock().await;
                    guard.try_wait().ok().flatten()
                };
                if let Some(status) = exited {
                    let msg = format!("skill process exited unexpectedly: {status}");
                    warn!(%skill_id, %msg);
                    mgr.mark_error_if_gen(&skill_id, gen, msg).await;
                    return;
                }

                let ok = mgr
                    .http
                    .get(&health_url)
                    .timeout(Duration::from_secs(3))
                    .send()
                    .await
                    .map(|r| r.status().is_success())
                    .unwrap_or(false);
                if ok {
                    consecutive_failures = 0;
                } else {
                    consecutive_failures += 1;
                    warn!(%skill_id, consecutive_failures, "skill health check failed");
                    if consecutive_failures >= MAX_CONSECUTIVE_HEALTH_FAILURES {
                        let msg = format!(
                            "skill unresponsive after {consecutive_failures} consecutive health failures"
                        );
                        mgr.mark_error_if_gen(&skill_id, gen, msg).await;
                        return;
                    }
                }
            }
        }
    }
}

async fn wait_for_skill_health(
    http: &reqwest::Client,
    health_url: &str,
    child: &Arc<Mutex<Child>>,
    timeout: Duration,
) -> Result<Option<CoreDynamicTriggersRequest>> {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        {
            let mut guard = child.lock().await;
            if let Some(status) = guard.try_wait()? {
                bail!("skill exited before becoming healthy: {status}");
            }
        }
        if let Ok(resp) = http
            .get(health_url)
            .timeout(Duration::from_millis(500))
            .send()
            .await
        {
            if resp.status().is_success() {
                let dynamic = resp
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("dynamic_triggers").cloned())
                    .and_then(|v| serde_json::from_value::<CoreDynamicTriggersRequest>(v).ok());
                return Ok(dynamic);
            }
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    bail!("timed out waiting for skill health endpoint {health_url}")
}

fn sanitize_and_compile_dynamic_triggers(
    skill_id: &str,
    raw: CoreDynamicTriggersRequest,
) -> (CoreDynamicTriggersRequest, Vec<Regex>) {
    let keywords: Vec<String> = raw
        .keywords
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut regex = Vec::new();
    let mut compiled = Vec::new();
    for pat in raw.regex {
        let trimmed = pat.trim();
        if trimmed.is_empty() {
            continue;
        }
        match Regex::new(trimmed) {
            Ok(re) => {
                regex.push(trimmed.to_string());
                compiled.push(re);
            }
            Err(err) => {
                warn!(%skill_id, pattern = %trimmed, error = %err, "ignoring invalid dynamic trigger regex");
            }
        }
    }
    (CoreDynamicTriggersRequest { keywords, regex }, compiled)
}

async fn stop_child_gracefully(skill_id: &str, running: RunningSkill) {
    let _ = running.stop_tx.send(true);
    let mut child = running.child.lock().await;

    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: sending SIGTERM to our own child PID.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }

    match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
        Ok(Ok(status)) => {
            info!(%skill_id, ?status, "skill subprocess stopped gracefully");
        }
        _ => {
            warn!(%skill_id, "skill did not exit on SIGTERM, sending SIGKILL");
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

fn compile_trigger_regexes(skill_id: &str, patterns: &[String]) -> Result<Vec<Regex>> {
    let mut compiled = Vec::with_capacity(patterns.len());
    for pattern in patterns {
        compiled.push(
            Regex::new(pattern)
                .with_context(|| format!("invalid trigger regex `{pattern}` in {skill_id}"))?,
        );
    }
    Ok(compiled)
}

fn load_manifest(path: &Path) -> Result<(SkillManifest, Vec<Regex>)> {
    let raw = std::fs::read_to_string(path)?;
    let manifest: SkillManifest = toml::from_str(&raw)?;
    if !is_valid_skill_id(&manifest.id) {
        bail!("invalid skill id `{}`", manifest.id);
    }
    let compiled = compile_trigger_regexes(&manifest.id, &manifest.triggers.regex)?;
    Ok((manifest, compiled))
}

fn is_valid_skill_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn resolve_entrypoint(skill_dir: &Path, entrypoint: &str) -> Result<PathBuf> {
    let ep = Path::new(entrypoint);
    for comp in ep.components() {
        if !matches!(comp, Component::Normal(_)) {
            bail!("invalid skill entrypoint path `{entrypoint}`");
        }
    }

    let check_file = |p: PathBuf| -> Option<PathBuf> {
        if p.is_file() {
            return Some(p);
        }
        #[cfg(windows)]
        if p.extension().is_none() {
            let exe = p.with_extension("exe");
            if exe.is_file() {
                return Some(exe);
            }
        }
        None
    };

    if let Some(found) = check_file(skill_dir.join(ep)) {
        return Ok(found);
    }

    if let Some(bin_name) = ep.file_name() {
        for profile in ["debug", "release"] {
            if let Some(found) = check_file(Path::new("target").join(profile).join(bin_name)) {
                return Ok(found);
            }
        }
    }

    bail!("skill entrypoint `{entrypoint}` not found in {skill_dir:?} or target/{{debug,release}}")
}

fn allocate_loopback_port() -> Result<u16> {
    let listener = StdTcpListener::bind("127.0.0.1:0")
        .context("failed to allocate ephemeral loopback port")?;
    Ok(listener.local_addr()?.port())
}

fn matches_voice_trigger(skill: &ManagedSkill, text: &str) -> bool {
    for kw in skill
        .effective_triggers
        .keywords
        .iter()
        .chain(skill.dynamic_triggers.keywords.iter())
    {
        if !kw.is_empty() && text.contains(kw) {
            return true;
        }
    }
    for re in skill
        .compiled_regex
        .iter()
        .chain(skill.compiled_dynamic_regex.iter())
    {
        if re.is_match(text) {
            return true;
        }
    }
    false
}

fn is_relative_icon_path(icon: &str) -> bool {
    let s = icon.trim();
    if s.is_empty()
        || s.starts_with("http://")
        || s.starts_with("https://")
        || s.starts_with("data:")
        || s.starts_with('/')
    {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    [".svg", ".png", ".jpg", ".jpeg", ".webp", ".ico", ".gif"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn resolve_maybe_relative_url(base: Option<&reqwest::Url>, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("data:")
    {
        return trimmed.to_string();
    }
    if let Some(b) = base {
        if let Ok(joined) = b.join(trimmed) {
            return joined.to_string();
        }
    }
    trimmed.to_string()
}

struct MatchedRemoteAsset {
    compatible: bool,
    matched_platform: Option<String>,
    supported_platforms: Vec<String>,
    download_url: Option<String>,
    sha256: Option<String>,
    size: Option<u64>,
}

fn format_platform_key(os: &str, arch: &str, libc: &str) -> String {
    match os {
        "linux" => format!("linux-{arch}-{libc}"),
        "macos" => format!("darwin-{arch}"),
        other => format!("{other}-{arch}"),
    }
}

fn select_compatible_asset(
    os: &str,
    arch: &str,
    libc: &str,
    entry: &RemoteSkillEntry,
    base_url: Option<&reqwest::Url>,
) -> MatchedRemoteAsset {
    let mut supported: Vec<String> = entry.assets.keys().cloned().collect();
    supported.sort();

    let mut candidates = Vec::with_capacity(3);
    candidates.push(format_platform_key(os, arch, libc));
    if os == "linux" && libc == "gnu" {
        // Static musl binaries run seamlessly on glibc Linux hosts.
        candidates.push(format!("linux-{arch}-musl"));
    }
    candidates.push("any".to_string());

    for key in candidates {
        if let Some(asset) = entry.assets.get(&key) {
            if !asset.url.trim().is_empty() {
                return MatchedRemoteAsset {
                    compatible: true,
                    matched_platform: Some(key),
                    supported_platforms: supported,
                    download_url: Some(resolve_maybe_relative_url(base_url, &asset.url)),
                    sha256: asset
                        .sha256
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_ascii_lowercase()),
                    size: asset.size,
                };
            }
        }
    }

    if let Some(legacy_url) = entry
        .download_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if supported.is_empty() {
            supported.push("any".to_string());
        }
        return MatchedRemoteAsset {
            compatible: true,
            matched_platform: Some("any".to_string()),
            supported_platforms: supported,
            download_url: Some(resolve_maybe_relative_url(base_url, legacy_url)),
            sha256: None,
            size: None,
        };
    }

    MatchedRemoteAsset {
        compatible: false,
        matched_platform: None,
        supported_platforms: supported,
        download_url: None,
        sha256: None,
        size: None,
    }
}

fn verify_sha256_hex(bytes: &[u8], expected: &str) -> Result<()> {
    let clean = expected.trim().to_ascii_lowercase();
    if clean.len() != 64 || !clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid expected sha256 digest: must be 64 hex characters");
    }
    let actual = xa_protocol::sha256_hex(bytes);
    if actual != clean {
        bail!("SHA-256 校验失败: 期望 {clean}, 实际 {actual}");
    }
    Ok(())
}

fn to_summary(skill: &ManagedSkill) -> SkillSummary {
    let ui_mount = skill
        .manifest
        .ui_dir
        .as_ref()
        .map(|_| format!("/skills/{}/ui/", skill.manifest.id));
    let icon = skill
        .manifest
        .icon
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if is_relative_icon_path(s) {
                format!("/skills/{}/icon", skill.manifest.id)
            } else {
                s.to_string()
            }
        });
    SkillSummary {
        id: skill.manifest.id.clone(),
        name: skill.manifest.name.clone(),
        version: skill.manifest.version.clone(),
        description: skill.manifest.description.clone(),
        icon,
        source: skill.source.clone(),
        enabled: skill.enabled,
        status: skill.status.clone(),
        error: skill.last_error.clone(),
        ui_mount,
        api_mount: format!("/skills/{}/api/", skill.manifest.id),
        triggers: skill.effective_triggers.clone(),
        triggers_customized: skill.triggers_customized,
        config_schema: skill.manifest.config_schema.clone(),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_path)?;
        } else if ty.is_file() {
            std::fs::copy(entry.path(), &dst_path)?;
        }
    }
    Ok(())
}

fn append_log_entry(
    logs: &Arc<StdRwLock<HashMap<String, VecDeque<SkillLogEntry>>>>,
    skill_id: &str,
    stream: &str,
    line: String,
) {
    let mut guard = logs.write().unwrap_or_else(|e| e.into_inner());
    let buf = guard
        .entry(skill_id.to_string())
        .or_insert_with(|| VecDeque::with_capacity(64));
    buf.push_back(SkillLogEntry {
        ts_ms: xa_protocol::now_ms(),
        stream: stream.to_string(),
        line,
    });
    while buf.len() > MAX_SKILL_LOG_LINES {
        buf.pop_front();
    }
}

fn strip_ansi_codes(input: &str) -> String {
    if !input.contains('\x1b') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // CSI sequence: ESC [ ... <final byte 0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                // OSC sequence: ESC ] ... (BEL or ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Other 2-byte escape sequence
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn spawn_log_pipe<R>(
    logs: Arc<StdRwLock<HashMap<String, VecDeque<SkillLogEntry>>>>,
    skill_id: String,
    stream: &'static str,
    reader: R,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(raw_line)) = lines.next_line().await {
            let line = strip_ansi_codes(&raw_line);
            if line.trim().is_empty() {
                continue;
            }
            if stream == "stderr" {
                warn!(skill = %skill_id, "{line}");
            } else {
                info!(skill = %skill_id, "{line}");
            }
            append_log_entry(&logs, &skill_id, stream, line);
        }
    });
}

fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn compute_setup_stamp(version: &str, setup_cmd: &str) -> String {
    xa_protocol::sha256_hex(format!("{version}\n{setup_cmd}").as_bytes())
}

#[allow(clippy::too_many_arguments)]
async fn run_skill_setup_then_start(
    mgr: Arc<SkillManager>,
    skill_id: String,
    skill_dir: PathBuf,
    data_dir: PathBuf,
    config_path: PathBuf,
    setup_cmd: String,
    stamp: String,
    stamp_path: PathBuf,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let mut cmd = {
        #[cfg(windows)]
        {
            let mut c = Command::new("cmd");
            c.args(["/C", &setup_cmd]);
            c
        }
        #[cfg(not(windows))]
        {
            let mut c = Command::new("sh");
            c.args(["-c", &setup_cmd]);
            c
        }
    };
    cmd.current_dir(&skill_dir)
        .env(env_vars::SKILL_ID, &skill_id)
        .env(env_vars::DATA_DIR, &data_dir)
        .env(env_vars::CONFIG_PATH, &config_path)
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            mgr.mark_error(&skill_id, format!("failed to spawn setup command: {err}"))
                .await;
            return;
        }
    };
    if let Some(stdout) = child.stdout.take() {
        spawn_log_pipe(mgr.logs.clone(), skill_id.clone(), "stdout", stdout);
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_log_pipe(mgr.logs.clone(), skill_id.clone(), "stderr", stderr);
    }

    let timeout_fut = tokio::time::sleep(SETUP_TIMEOUT);
    tokio::pin!(timeout_fut);

    let outcome: Result<(), Option<String>> = tokio::select! {
        _ = cancel_rx.changed() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            mgr.append_log(&skill_id, "system", "setup cancelled".to_string());
            Err(None)
        }
        _ = &mut timeout_fut => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(Some(format!("setup timed out after {}s", SETUP_TIMEOUT.as_secs())))
        }
        res = child.wait() => {
            match res {
                Ok(status) if status.success() => Ok(()),
                Ok(status) => Err(Some(format!("setup exited with {status}"))),
                Err(err) => Err(Some(format!("setup wait failed: {err}"))),
            }
        }
    };

    match outcome {
        Ok(()) => {
            if let Err(err) = std::fs::write(&stamp_path, format!("{stamp}\n")) {
                warn!(%skill_id, error = %err, "failed to write skill .setup_stamp");
            }
            info!(%skill_id, "skill setup completed successfully; launching entrypoint");
            mgr.append_log(
                &skill_id,
                "system",
                "setup completed successfully, starting skill...".to_string(),
            );

            let _guard = mgr.lifecycle_lock.lock().await;
            let launch_info = {
                let mut map = mgr.skills.write().await;
                if let Some(skill) = map.get_mut(&skill_id) {
                    skill.setup_cancel = None;
                    if skill.enabled && skill.status == SkillRunStatus::Installing {
                        Some((skill.dir.clone(), skill.manifest.entrypoint.clone()))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some((dir, entrypoint)) = launch_info {
                if let Err(err) = mgr
                    .spawn_skill_entrypoint_locked(&skill_id, dir, entrypoint, data_dir, config_path)
                    .await
                {
                    warn!(%skill_id, error = %err, "failed to start skill after setup");
                }
            }
        }
        Err(Some(err_msg)) => {
            warn!(%skill_id, error = %err_msg, "skill setup failed");
            mgr.mark_error(&skill_id, err_msg).await;
        }
        Err(None) => {
            // Cancelled intentionally by disable / restart / shutdown
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tracing_ansi_escape_sequences() {
        let raw = "\x1b[2m2026-12-09T00:41:53Z\x1b[0m \x1b[32m INFO\x1b[0m \x1b[2mxa_skill_schedule\x1b[0m: loaded \x1b[3msubs\x1b[0m=1";
        assert_eq!(
            strip_ansi_codes(raw),
            "2026-12-09T00:41:53Z  INFO xa_skill_schedule: loaded subs=1"
        );
    }

    #[test]
    fn selects_compatible_registry_asset_with_musl_and_any_fallbacks() {
        let mut assets = HashMap::new();
        assets.insert(
            "linux-aarch64-musl".to_string(),
            RemoteSkillAsset {
                url: "https://example.com/skill-arm64.zip".to_string(),
                sha256: Some("A".repeat(64)),
                size: Some(1024),
            },
        );
        let entry = RemoteSkillEntry {
            id: "demo".to_string(),
            name: "Demo".to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
            author: None,
            icon: None,
            download_url: None,
            assets,
            homepage: None,
            keywords: Vec::new(),
            min_server_version: None,
        };

        // Exact musl match
        let m1 = select_compatible_asset("linux", "aarch64", "musl", &entry, None);
        assert!(m1.compatible);
        assert_eq!(m1.matched_platform.as_deref(), Some("linux-aarch64-musl"));
        assert_eq!(m1.sha256.as_deref(), Some("a".repeat(64).as_str()));

        // Linux glibc falls back to static musl
        let m2 = select_compatible_asset("linux", "aarch64", "gnu", &entry, None);
        assert!(m2.compatible);
        assert_eq!(m2.matched_platform.as_deref(), Some("linux-aarch64-musl"));

        // Different arch is incompatible
        let m3 = select_compatible_asset("linux", "x86_64", "musl", &entry, None);
        assert!(!m3.compatible);
        assert!(m3.download_url.is_none());

        // Legacy download_url falls back to `any`
        let mut legacy = entry.clone();
        legacy.assets.clear();
        legacy.download_url = Some("skills/demo.zip".to_string());
        let base = reqwest::Url::parse("https://lanx-x.github.io/xa-buddy-registry/index.json").ok();
        let m4 = select_compatible_asset("macos", "aarch64", "darwin", &legacy, base.as_ref());
        assert!(m4.compatible);
        assert_eq!(m4.matched_platform.as_deref(), Some("any"));
        assert_eq!(
            m4.download_url.as_deref(),
            Some("https://lanx-x.github.io/xa-buddy-registry/skills/demo.zip")
        );
    }

    #[test]
    fn verifies_sha256_hex_strictly() {
        let data = b"hello xa-buddy registry";
        let digest = xa_protocol::sha256_hex(data);
        assert!(verify_sha256_hex(data, &digest).is_ok());
        assert!(verify_sha256_hex(data, &digest.to_ascii_uppercase()).is_ok());
        assert!(verify_sha256_hex(data, &"0".repeat(64)).is_err());
        assert!(verify_sha256_hex(data, "not-a-valid-hash").is_err());
    }

    #[test]
    fn matches_voice_trigger_includes_dynamic_triggers() {
        let skill = ManagedSkill {
            dir: PathBuf::new(),
            source: "builtin".into(),
            manifest: SkillManifest {
                id: "radio".into(),
                name: "网络电台".into(),
                version: "0.1.0".into(),
                description: String::new(),
                icon: None,
                entrypoint: "bin/xa-skill-radio".into(),
                setup: None,
                ui_dir: None,
                triggers: SkillTriggers::default(),
                crons: Vec::new(),
                config_schema: None,
            },
            effective_triggers: SkillTriggers {
                priority: 65,
                keywords: vec!["打开电台".into()],
                regex: Vec::new(),
                events: Vec::new(),
                wake_words: Vec::new(),
            },
            triggers_customized: false,
            compiled_regex: Vec::new(),
            dynamic_triggers: CoreDynamicTriggersRequest {
                keywords: vec!["播放中国之声".into()],
                regex: vec!["^听.*之声$".into()],
            },
            compiled_dynamic_regex: vec![Regex::new("^听.*之声$").unwrap()],
            enabled: true,
            status: SkillRunStatus::Running,
            last_error: None,
            running: None,
            setup_cancel: None,
        };

        assert!(matches_voice_trigger(&skill, "打开电台"));
        assert!(matches_voice_trigger(&skill, "播放中国之声"));
        assert!(matches_voice_trigger(&skill, "听音乐之声"));
        assert!(!matches_voice_trigger(&skill, "今天天气怎么样"));
    }

    #[test]
    fn validates_uploaded_binary_format_and_arch_against_host() {
        let linux_x64 = SkillDeployInfo {
            server_version: "0.1.0".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            libc: "musl".into(),
            in_docker: true,
            rust_target: "x86_64-unknown-linux-musl".into(),
            go_os: "linux".into(),
            go_arch: "amd64".into(),
            static_binary_required: true,
            custom_skills_dir: "data/custom-skills".into(),
            deploy_endpoint: "/api/v1/skills/deploy".into(),
            binary_deploy_endpoint: "/api/v1/skills/{id}/binary".into(),
        };

        let macho = [0xCF, 0xFA, 0xED, 0xFE, 0, 0, 0, 0];
        let err = validate_binary_for_host(&macho, &linux_x64).unwrap_err();
        assert!(err.to_string().contains("x86_64-unknown-linux-musl"));

        let mut elf_x64 = [0u8; 24];
        elf_x64[..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
        elf_x64[18] = 0x3E;
        assert!(validate_binary_for_host(&elf_x64, &linux_x64).is_ok());

        let mut elf_arm64 = [0u8; 24];
        elf_arm64[..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
        elf_arm64[18] = 0xB7;
        assert!(validate_binary_for_host(&elf_arm64, &linux_x64).is_err());

        assert!(validate_binary_for_host(b"#!/bin/sh\necho hi\n", &linux_x64).is_ok());
    }
}

fn detect_host_libc(os: &str) -> &'static str {
    if os == "macos" {
        return "darwin";
    }
    if os == "windows" {
        return "msvc";
    }
    if cfg!(target_env = "musl")
        || Path::new("/etc/alpine-release").exists()
        || Path::new("/lib/ld-musl-x86_64.so.1").exists()
        || Path::new("/lib/ld-musl-aarch64.so.1").exists()
    {
        "musl"
    } else {
        "gnu"
    }
}

fn recommend_rust_target(os: &str, arch: &str, libc: &str) -> String {
    match (os, arch, libc) {
        ("linux", "x86_64", "musl") => "x86_64-unknown-linux-musl".to_string(),
        ("linux", "aarch64", "musl") => "aarch64-unknown-linux-musl".to_string(),
        ("linux", "arm", "musl") => "armv7-unknown-linux-musleabihf".to_string(),
        ("linux", "x86_64", _) => "x86_64-unknown-linux-gnu".to_string(),
        ("linux", "aarch64", _) => "aarch64-unknown-linux-gnu".to_string(),
        ("macos", "aarch64", _) => "aarch64-apple-darwin".to_string(),
        ("macos", "x86_64", _) => "x86_64-apple-darwin".to_string(),
        ("windows", "x86_64", _) => "x86_64-pc-windows-msvc".to_string(),
        _ => format!("{arch}-unknown-{os}-{libc}"),
    }
}

fn read_file_head(path: &Path, max_len: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut buf = vec![0u8; max_len];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

fn validate_binary_for_host(bytes: &[u8], info: &SkillDeployInfo) -> Result<()> {
    if bytes.len() < 4 || bytes.starts_with(b"#!") {
        return Ok(());
    }
    let magic = &bytes[..4];
    let is_elf = magic == [0x7F, b'E', b'L', b'F'];
    let is_macho = matches!(
        magic,
        [0xCF, 0xFA, 0xED, 0xFE]
            | [0xFE, 0xED, 0xFA, 0xCF]
            | [0xCE, 0xFA, 0xED, 0xFE]
            | [0xFE, 0xED, 0xFA, 0xCE]
            | [0xCA, 0xFE, 0xBA, 0xBE]
            | [0xBE, 0xBA, 0xFE, 0xCA]
    );
    let is_pe = bytes.starts_with(b"MZ");

    match info.os.as_str() {
        "linux" => {
            if is_macho {
                bail!(
                    "binary format mismatch: uploaded Mach-O (macOS) binary, but server runs linux/{} ({}); compile for rust_target=`{}` or GOOS={} GOARCH={}",
                    info.arch,
                    info.libc,
                    info.rust_target,
                    info.go_os,
                    info.go_arch
                );
            }
            if is_pe {
                bail!(
                    "binary format mismatch: uploaded Windows PE binary, but server runs linux/{} ({}); compile for rust_target=`{}`",
                    info.arch,
                    info.libc,
                    info.rust_target
                );
            }
            if is_elf && bytes.len() >= 20 {
                let e_machine = u16::from_le_bytes([bytes[18], bytes[19]]);
                let bin_arch = match e_machine {
                    0x3E => Some("x86_64"),
                    0xB7 => Some("aarch64"),
                    0x28 => Some("arm"),
                    _ => None,
                };
                if let Some(ba) = bin_arch {
                    if ba != info.arch {
                        bail!(
                            "binary architecture mismatch: uploaded linux/{ba}, but server runs linux/{} (rust_target=`{}`)",
                            info.arch,
                            info.rust_target
                        );
                    }
                }
            }
        }
        "macos" => {
            if is_elf {
                bail!(
                    "binary format mismatch: uploaded Linux ELF binary, but server runs macos/{} (rust_target=`{}`)",
                    info.arch,
                    info.rust_target
                );
            }
            if is_pe {
                bail!(
                    "binary format mismatch: uploaded Windows PE binary, but server runs macos/{}",
                    info.arch
                );
            }
        }
        "windows" => {
            if is_elf || is_macho {
                bail!(
                    "binary format mismatch: uploaded Unix binary, but server runs windows/{}",
                    info.arch
                );
            }
        }
        _ => {}
    }
    Ok(())
}

// ============================================================================
// Generic Per-Device Multi-Turn Voice Session Manager (Zero Business Coupling)
// ============================================================================

#[derive(Debug, Clone)]
struct ActiveVoiceSession {
    skill_id: String,
    generation: u64,
    expires_at: tokio::time::Instant,
}

/// Manages active per-device multi-turn voice sessions requested by skills via
/// `VoiceInvokeResponse::continue_session`. Completely business-agnostic.
pub struct VoiceSessionManager {
    sessions: std::sync::RwLock<HashMap<String, ActiveVoiceSession>>,
    next_gen: std::sync::atomic::AtomicU64,
}

impl Default for VoiceSessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceSessionManager {
    pub fn new() -> Self {
        Self {
            sessions: std::sync::RwLock::new(HashMap::new()),
            next_gen: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// Returns the skill ID owning an unexpired voice session on `device_id`.
    pub fn active_skill(&self, device_id: &str) -> Option<String> {
        let now = tokio::time::Instant::now();
        let guard = self.sessions.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(device_id)
            .filter(|s| s.expires_at > now)
            .map(|s| s.skill_id.clone())
    }

    /// Checks whether `generation` is still the current unexpired session on `device_id`.
    pub fn is_generation_current(&self, device_id: &str, generation: u64) -> bool {
        let now = tokio::time::Instant::now();
        let guard = self.sessions.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(device_id)
            .map(|s| s.generation == generation && s.expires_at > now)
            .unwrap_or(false)
    }

    /// Activates or renews a multi-turn voice session for `(device_id, skill_id)` and
    /// enables edge voice capture on `driver`. Returns the session generation token.
    pub async fn activate(
        self: &Arc<Self>,
        device_id: String,
        skill_id: String,
        timeout: Duration,
        driver: Option<Arc<dyn xa_driver::SpeakerDriver>>,
    ) -> u64 {
        let generation = self
            .next_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let expires_at = tokio::time::Instant::now() + timeout;
        {
            let mut guard = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            guard.insert(
                device_id.clone(),
                ActiveVoiceSession {
                    skill_id: skill_id.clone(),
                    generation,
                    expires_at,
                },
            );
        }
        info!(
            %device_id,
            %skill_id,
            timeout_secs = timeout.as_secs(),
            "activated multi-turn voice session"
        );
        if let Some(ref drv) = driver {
            if let Err(err) = drv.set_voice_capture(true).await {
                warn!(%device_id, error = %err, "failed to enable speaker voice capture");
            }
        }

        let me = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            let expired = {
                let mut guard = me.sessions.write().unwrap_or_else(|e| e.into_inner());
                if guard
                    .get(&device_id)
                    .map(|s| s.generation == generation)
                    .unwrap_or(false)
                {
                    guard.remove(&device_id);
                    true
                } else {
                    false
                }
            };
            if expired {
                info!(%device_id, %skill_id, "multi-turn voice session timed out");
                if let Some(ref drv) = driver {
                    let _ = drv.set_voice_capture(false).await;
                }
            }
        });

        generation
    }

    /// Clears any active voice session on `device_id` and disables edge voice capture.
    pub async fn clear(
        &self,
        device_id: &str,
        driver: Option<Arc<dyn xa_driver::SpeakerDriver>>,
    ) {
        let removed = {
            let mut guard = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            guard.remove(device_id)
        };
        if let Some(prev) = removed {
            info!(
                %device_id,
                skill_id = %prev.skill_id,
                "cleared multi-turn voice session"
            );
            if let Some(ref drv) = driver {
                let _ = drv.set_voice_capture(false).await;
            }
        }
    }

    /// Clears all active voice sessions owned by `skill_id` (e.g. when a skill stops).
    pub async fn clear_for_skill(&self, skill_id: &str, devices: &crate::devices::DeviceManager) {
        let affected: Vec<String> = {
            let mut guard = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<String> = guard
                .iter()
                .filter(|(_, s)| s.skill_id == skill_id)
                .map(|(dev, _)| dev.clone())
                .collect();
            for dev in &ids {
                guard.remove(dev);
            }
            ids
        };
        for dev_id in affected {
            info!(device_id = %dev_id, %skill_id, "cleared multi-turn voice session on skill stop");
            if let Some(drv) = devices.get_driver(&dev_id) {
                let _ = drv.set_voice_capture(false).await;
            }
        }
    }
}

#[cfg(test)]
mod voice_session_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn session_activates_renews_and_expires() {
        let mgr = Arc::new(VoiceSessionManager::new());
        let g1 = mgr
            .activate("dev-1".into(), "demo".into(), Duration::from_secs(30), None)
            .await;
        assert_eq!(mgr.active_skill("dev-1").as_deref(), Some("demo"));
        assert!(mgr.is_generation_current("dev-1", g1));

        tokio::time::advance(Duration::from_secs(20)).await;
        let g2 = mgr
            .activate("dev-1".into(), "demo".into(), Duration::from_secs(30), None)
            .await;
        assert!(!mgr.is_generation_current("dev-1", g1));
        assert!(mgr.is_generation_current("dev-1", g2));

        // Original timer fires at t=30s — must NOT clear renewed session g2
        tokio::time::advance(Duration::from_secs(15)).await;
        tokio::task::yield_now().await;
        assert_eq!(mgr.active_skill("dev-1").as_deref(), Some("demo"));

        // Renewed timer fires at t=50s
        tokio::time::advance(Duration::from_secs(20)).await;
        tokio::task::yield_now().await;
        assert_eq!(mgr.active_skill("dev-1"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn session_clear_removes_immediately() {
        let mgr = Arc::new(VoiceSessionManager::new());
        let g1 = mgr
            .activate("dev-1".into(), "demo".into(), Duration::from_secs(60), None)
            .await;
        mgr.clear("dev-1", None).await;
        assert_eq!(mgr.active_skill("dev-1"), None);
        assert!(!mgr.is_generation_current("dev-1", g1));
    }
}
