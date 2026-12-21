use std::collections::{HashMap, HashSet};
use std::net::TcpListener as StdTcpListener;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, watch, Mutex, RwLock};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};
use uuid::Uuid;
use xa_skill_protocol::{
    env_vars, CoreDynamicTriggersRequest, CoreSkillSummary, MediaEventRequest, SkillManifest,
    SkillTriggers, VoiceAction, VoiceInvokeRequest, VoiceInvokeResponse,
};

mod callbacks;
use crate::events::SseEvent;
use crate::store::{PersistentStore, SkillSourceRecord, SkillsStateRecord};
use callbacks::CronJob;

const MAX_CONSECUTIVE_HEALTH_FAILURES: u32 = 3;
const SETUP_TIMEOUT: Duration = Duration::from_secs(300);

/// Regex matching universal quiet/stop voice commands handled directly by `xa-server` core.
pub const GLOBAL_QUIET_REGEX: &str = r"^(?:请)?(?:帮我)?(?:安静(?:一下|点)?|闭嘴|别说了?|别放了?|别唱了?|停下?来?|停止(?:播放)?|暂停(?:播放)?|退下|关闭音乐|关掉音乐|不要(?:播放|放了?))[吧呀啊了。！!，,\s]*$";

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
    pub runtime: Option<String>,
    pub runtime_error: Option<String>,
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
    pub permissions: Vec<String>,
    pub granted_permissions: Vec<String>,
    pub pending_permissions: Option<PendingPermissions>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingPermissions {
    pub installed_version: String,
    pub version: String,
    pub permissions: Vec<String>,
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
    pub runtime: Option<String>,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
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
    schema_version: u32,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    skills: Vec<RemoteSkillEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteCatalogSkill {
    pub blocked_reason: Option<String>,
    pub runtime: Option<String>,
    pub runtime_error: Option<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    crons: Vec<CronJob>,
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
    pending_permissions: Option<PendingPermissions>,
}

/// Authority is derived from the running process, never from a skill response.
#[derive(Clone, Debug)]
pub struct SkillAccess {
    generation: u64,
    pub id: String,
    pub addr: String,
    pub secret: String,
    pub dir: PathBuf,
    pub media_id: String,
    permissions: HashSet<String>,
    grants: Arc<std::sync::RwLock<HashMap<String, HashSet<String>>>>,
    builtin: bool,
}
impl SkillAccess {
    #[cfg(test)]
    pub(crate) fn for_test(id: &str, dir: PathBuf) -> Self {
        Self {
            generation: 1,
            id: id.into(),
            addr: String::new(),
            secret: String::new(),
            dir,
            media_id: format!("ms-test-{id}"),
            permissions: ["compose".to_string()].into_iter().collect(),
            grants: Default::default(),
            builtin: true,
        }
    }
    pub fn allows(&self, name: &str) -> bool {
        self.permissions.contains(name)
            && self
                .grants
                .read()
                .unwrap()
                .get(&self.id)
                .map_or(self.builtin, |allowed| allowed.contains(name))
    }
    pub fn check(&self, step: &xa_skill_protocol::VoiceAction) -> Result<()> {
        if let Some(name) = step.permission() {
            anyhow::ensure!(
                self.allows(name),
                "skill {} lacks permission {name}",
                self.id
            );
        }
        Ok(())
    }

    /// Opens the authenticated realtime audio WebSocket for this skill instance.
    /// Endpoint resolution and bearer credentials stay inside the skill boundary.
    pub(crate) async fn connect_audio_socket(&self) -> Result<SkillAudioSocket> {
        let base = self
            .addr
            .trim()
            .trim_end_matches('/')
            .trim_start_matches("http://")
            .trim_start_matches("https://");
        let url = if base.starts_with("ws://") || base.starts_with("wss://") {
            format!("{base}/invoke/audio")
        } else {
            format!("ws://{base}/invoke/audio")
        };
        let mut request = url
            .into_client_request()
            .context("技能实时音频地址无效")?;
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {}", self.secret).parse()?);
        let (ws, _) = tokio::time::timeout(Duration::from_secs(5), connect_async_socket(request))
            .await
            .context("连接技能实时音频接口超时")??;
        Ok(ws)
    }

    #[cfg(test)]
    pub(crate) fn for_audio_test(id: &str, addr: &str, dir: PathBuf) -> Self {
        let mut access = Self::for_test(id, dir);
        access.addr = addr.to_string();
        access.secret = "test-secret".to_string();
        access
    }
}

pub(crate) type SkillAudioSocket = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

async fn connect_async_socket(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Result<(
    SkillAudioSocket,
    tokio_tungstenite::tungstenite::handshake::client::Response,
)> {
    tokio_tungstenite::connect_async(request)
        .await
        .map_err(Into::into)
}
pub struct SkillManager {
    pub app: std::sync::OnceLock<std::sync::Weak<crate::api::AppState>>,
    grants: Arc<std::sync::RwLock<HashMap<String, HashSet<String>>>>,
    skills_dir: PathBuf,
    custom_skills_dir: PathBuf,
    core_api_url: String,
    store: PersistentStore,
    sse_tx: broadcast::Sender<SseEvent>,
    http: reqwest::Client,
    local_http: reqwest::Client,
    skills: Arc<RwLock<HashMap<String, ManagedSkill>>>,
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
        let local_http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("failed to build SkillManager proxy HTTP client")?;

        std::fs::create_dir_all(&custom_skills_dir)?;
        install::recover(&custom_skills_dir)?;
        let saved = store.load_skills_state()?;

        Ok(Arc::new(Self {
            app: Default::default(),
            grants: Arc::new(std::sync::RwLock::new(saved.grants)),
            skills_dir,
            custom_skills_dir,
            core_api_url: core_api_url.trim_end_matches('/').to_string(),
            store,
            sse_tx,
            http,
            local_http,
            skills: Arc::new(RwLock::new(HashMap::new())),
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

    fn append_log(&self, skill_id: &str, stream: &str, line: String) {
        info!(event_name="skill.lifecycle", %skill_id, %stream, "{line}");
    }

    /// Scans `skills_dir` for `*/skill.toml`, reconciles persisted enablement state
    /// (skipping tombstoned uninstalled skills), and starts enabled skills.
    pub async fn scan_and_start(self: &Arc<Self>) -> Result<Vec<SkillSummary>> {
        let _guard = self.lifecycle_lock.lock().await;
        self.scan_and_start_locked(false, None).await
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
        let res = self.scan_and_start_locked(false, None).await?;
        self.persist_state().await?;
        Ok(res)
    }

    /// Safely installs a `.zip` Skill package into `skills_dir/<skill_id>` with Zip Slip protection,
    /// validates `skill.toml`, and starts the newly installed Skill without restarting `xa-server`.
    pub async fn install_zip_package(
        self: &Arc<Self>,
        zip_bytes: &[u8],
    ) -> Result<Vec<SkillSummary>> {
        self.apply_package(zip_bytes, None, false).await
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
        let (manifest, _, _) = load_manifest(&manifest_path)?;
        check_runtime(&manifest)?;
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
        install::clear_receipt(&skill_dir)?;
        std::fs::rename(&tmp_path, &target_ep)?;

        {
            let mut tombstones = self.uninstalled.write().await;
            tombstones.remove(skill_id);
        }

        let list = self.scan_and_start_locked(false, None).await?;
        self.persist_state().await?;
        list.into_iter()
            .find(|s| s.id == skill_id)
            .ok_or_else(|| anyhow::anyhow!("skill `{skill_id}` did not appear after binary deploy"))
    }

    async fn scan_and_start_locked(
        self: &Arc<Self>,
        ignore_tombstones: bool,
        only: Option<&str>,
    ) -> Result<Vec<SkillSummary>> {
        let saved_state = self.store.load_skills_state().unwrap_or_default();
        let tombstones = self.uninstalled.read().await.clone();
        // Scan built-in skills first, then custom/mounted skills (custom overrides built-in on same ID)
        let mut discovered_map = HashMap::new();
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
                if !path.is_dir() || entry.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                let manifest_path = path.join("skill.toml");
                if !manifest_path.is_file() {
                    continue;
                }
                match load_manifest(&manifest_path) {
                    Ok((manifest, compiled_regex, crons)) => {
                        if !ignore_tombstones && tombstones.contains(&manifest.id) {
                            debug!(skill_id = %manifest.id, "skipping uninstalled skill tombstone");
                            continue;
                        }
                        if only.is_some_and(|id| {
                            id != manifest.id || path != self.custom_skills_dir.join(id)
                        }) {
                            continue;
                        }
                        let source = if source == "custom"
                            && path == self.custom_skills_dir.join(&manifest.id)
                            && install::is_registry(&path, &manifest)
                        {
                            "registry"
                        } else {
                            source
                        };
                        discovered_map.insert(
                            manifest.id.clone(),
                            (path, source.to_string(), manifest, compiled_regex, crons),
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
            for (dir, source, manifest, default_regex, crons) in discovered {
                let id = manifest.id.clone();
                let (effective_triggers, triggers_customized, compiled_regex) = if let Some(
                    custom,
                ) =
                    overrides.get(&id)
                {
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
                    if existing.manifest.version != manifest.version || existing.source != source {
                        existing.pending_permissions = None;
                    }
                    existing.dir = dir;
                    existing.source = source;
                    existing.manifest = manifest;
                    existing.crons = crons;
                    existing.effective_triggers = effective_triggers;
                    existing.triggers_customized = triggers_customized;
                    existing.compiled_regex = compiled_regex;
                    if existing.enabled && existing.running.is_none() {
                        to_start.push(id);
                    }
                } else {
                    let enabled = *saved_state.enabled.get(&id).unwrap_or(&true);
                    let pending_permissions = saved_state
                        .pending_permissions
                        .get(&id)
                        .filter(|p| p.installed_version == manifest.version && source == "registry")
                        .cloned();
                    map.insert(
                        id.clone(),
                        ManagedSkill {
                            dir,
                            source,
                            manifest,
                            crons,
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
                            pending_permissions,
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
                if let Some(skill) = self.skills.write().await.get_mut(&id) {
                    skill.status = SkillRunStatus::Error;
                    skill.last_error = Some(err.to_string());
                }
                warn!(skill_id = %id, error = %format!("{err:#}"), "failed to start skill on scan");
            }
        }

        Ok(self.list_skills().await)
    }

    pub async fn list_skills(&self) -> Vec<SkillSummary> {
        let map = self.skills.read().await;
        let mut list: Vec<SkillSummary> =
            map.values().map(|skill| self.to_summary(skill)).collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    /// Minimal installed-skill list for skill panels and orchestration pickers.
    pub async fn list_internal_skills(&self) -> Vec<CoreSkillSummary> {
        let map = self.skills.read().await;
        let mut list: Vec<CoreSkillSummary> = map
            .values()
            .map(|skill| CoreSkillSummary {
                id: skill.manifest.id.clone(),
                name: skill.manifest.name.clone(),
                version: skill.manifest.version.clone(),
                description: skill.manifest.description.clone(),
                enabled: skill.enabled,
                running: skill.enabled
                    && skill.status == SkillRunStatus::Running
                    && skill.running.is_some(),
            })
            .collect();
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
            check_runtime(&skill.manifest)?;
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
            .map(|skill| self.to_summary(skill))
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
            .map(|skill| self.to_summary(skill))
            .ok_or_else(|| anyhow::anyhow!("skill `{skill_id}` not found"))
    }

    /// Stops and relaunches a skill subprocess (re-reading its `skill.toml` from disk)
    /// for fast local development iteration.
    pub async fn restart_skill(self: &Arc<Self>, skill_id: &str) -> Result<SkillSummary> {
        let _guard = self.lifecycle_lock.lock().await;
        // Validate the replacement before stopping a healthy instance.
        let path = self
            .skills
            .read()
            .await
            .get(skill_id)
            .with_context(|| format!("skill `{skill_id}` not found"))?
            .dir
            .join("skill.toml");
        let (manifest, default_regex, crons) = load_manifest(&path)?;
        check_runtime(&manifest)?;
        anyhow::ensure!(manifest.id == skill_id, "skill id changed during restart");
        let customized = self.trigger_overrides.read().await.contains_key(skill_id);
        let running = {
            let mut map = self.skills.write().await;
            let skill = map.get_mut(skill_id).context("skill removed")?;
            if !customized {
                skill.effective_triggers = manifest.triggers.clone();
                skill.compiled_regex = default_regex;
            }
            if skill.manifest.version != manifest.version {
                skill.pending_permissions = None;
            }
            skill.manifest = manifest;
            skill.crons = crons;
            skill.enabled = true;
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
        self.append_log(
            skill_id,
            "system",
            "restarting skill subprocess...".to_string(),
        );
        self.start_skill_process_locked(skill_id).await?;
        self.persist_state().await?;

        let map = self.skills.read().await;
        map.get(skill_id)
            .map(|skill| self.to_summary(skill))
            .ok_or_else(|| anyhow::anyhow!("skill `{skill_id}` not found"))
    }

    pub async fn uninstall_skill(&self, skill_id: &str, purge_data: bool) -> Result<bool> {
        let _guard = self.lifecycle_lock.lock().await;
        {
            let map = self.skills.read().await;
            let Some(skill) = map.get(skill_id) else {
                return Ok(false);
            };
            if skill.source == "builtin" {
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
                    format!(
                        "failed to remove skill config/data directory {}",
                        data_dir.display()
                    )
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
        let mut grants = self.grants.read().unwrap().clone();
        grants.remove(skill_id);
        self.persist_grants(grants).await?;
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
            self.to_summary(skill)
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
            self.to_summary(skill)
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
                .local_http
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

    pub async fn access(&self, id: &str) -> Option<SkillAccess> {
        let skills = self.skills.read().await;
        let skill = skills.get(id)?;
        let running = skill.running.as_ref()?;
        if !skill.enabled || skill.status != SkillRunStatus::Running {
            return None;
        }
        let permissions = self.effective_permissions(skill).into_iter().collect();
        Some(SkillAccess {
            generation: running.gen,
            id: id.into(),
            addr: running.listen_addr.clone(),
            secret: running.secret.clone(),
            dir: skill.dir.clone(),
            media_id: format!("ms-{}", Uuid::new_v4()),
            permissions,
            grants: self.grants.clone(),
            builtin: skill.source == "builtin",
        })
    }

    /// Expands `invoke_skill` entries in a voice response into executable leaf actions,
    /// each paired with its owning skill access. All invocations are resolved and the
    /// flattened sequence is validated before any action is executed.
    pub async fn expand_voice_actions(
        &self,
        caller: &SkillAccess,
        actions: Vec<VoiceAction>,
        req: &VoiceInvokeRequest,
    ) -> Result<Vec<crate::speaker::OwnedAction>> {
        if actions
            .iter()
            .any(|action| matches!(action, VoiceAction::InvokeSkill { .. }))
        {
            let placeholder = VoiceAction::InvokeSkill {
                skill_id: "placeholder".into(),
                text: "placeholder".into(),
            };
            caller.check(&placeholder).with_context(|| {
                format!("skill `{}` is not allowed to compose actions", caller.id)
            })?;
            // Fail on missing/stopped targets before invoking any earlier target skill.
            for action in &actions {
                if let VoiceAction::InvokeSkill { skill_id, .. } = action {
                    anyhow::ensure!(
                        self.access(skill_id).await.is_some(),
                        "目标技能 `{skill_id}` 不存在或未运行"
                    );
                }
            }
        }
        let mut expanded = Vec::new();
        for (index, action) in actions.into_iter().enumerate() {
            match action {
                VoiceAction::InvokeSkill { skill_id, text } => {
                    let invoke_action = VoiceAction::InvokeSkill {
                        skill_id: skill_id.clone(),
                        text: text.clone(),
                    };
                    caller.check(&invoke_action).with_context(|| {
                        format!("skill `{}` is not allowed to compose actions", caller.id)
                    })?;
                    let target = self
                        .access(&skill_id)
                        .await
                        .with_context(|| format!("目标技能 `{skill_id}` 不存在或未运行"))?;
                    let target_req = VoiceInvokeRequest {
                        backend: req.backend.clone(),
                        session_id: req.session_id.clone(),
                        device_id: req.device_id.clone(),
                        dialog_id: req.dialog_id.clone(),
                        text,
                        voiceprint_name: req.voiceprint_name.clone(),
                        in_session: false,
                    };
                    let response = self
                        .invoke_voice_target(&target, &target_req, &caller.id, index + 1)
                        .await
                        .with_context(|| format!("调用目标技能 `{skill_id}` 失败"))?;
                    if !response.handled {
                        bail!("目标技能 `{skill_id}` 未接管指令");
                    }
                    if response
                        .actions
                        .iter()
                        .any(|action| matches!(action, VoiceAction::InvokeSkill { .. }))
                    {
                        bail!("目标技能 `{skill_id}` 不允许嵌套调用其他技能");
                    }
                    for leaf in response.actions {
                        target
                            .check(&leaf)
                            .with_context(|| format!("目标技能 `{skill_id}` 权限校验失败"))?;
                        expanded.push(crate::speaker::OwnedAction {
                            access: target.clone(),
                            action: leaf,
                        });
                        if expanded.len() > 32 {
                            bail!("组合动作数量超出限制");
                        }
                    }
                }
                other => {
                    caller.check(&other)?;
                    expanded.push(crate::speaker::OwnedAction {
                        access: caller.clone(),
                        action: other,
                    });
                }
            }
        }
        if !expanded.is_empty() {
            let flattened: Vec<VoiceAction> =
                expanded.iter().map(|step| step.action.clone()).collect();
            VoiceAction::validate_expanded_sequence(&flattened).map_err(anyhow::Error::msg)?;
        }
        Ok(expanded)
    }

    async fn invoke_voice_target(
        &self,
        target: &SkillAccess,
        req: &VoiceInvokeRequest,
        invoked_by: &str,
        step: usize,
    ) -> Result<VoiceInvokeResponse> {
        let mut fields = xa_log::current();
        fields.insert("skill_id".into(), target.id.clone().into());
        fields.insert("invoked_by".into(), invoked_by.to_string().into());
        fields.insert("step".into(), serde_json::json!(step));
        let target_id = target.id.clone();
        let addr = target.addr.clone();
        let secret = target.secret.clone();
        let media_id = target.media_id.clone();
        let request = req.clone();
        let caller = invoked_by.to_string();
        let local_http = self.local_http.clone();
        xa_log::scope(fields, async move {
            info!(
                event_name = "skill.invoke",
                %caller,
                step,
                text = %request.text,
                "调用目标技能"
            );
            let started = std::time::Instant::now();
            let url = format!("http://{addr}/invoke/voice");
            let resp = local_http
                .post(&url)
                .header("authorization", format!("Bearer {secret}"))
                .header("x-xa-media-session", &media_id)
                .json(&request)
                .send()
                .await
                .with_context(|| format!("target skill `{target_id}` request failed"))?;
            if !resp.status().is_success() {
                bail!(
                    "target skill `{target_id}` returned error status {}",
                    resp.status()
                );
            }
            let result = resp
                .json::<VoiceInvokeResponse>()
                .await
                .with_context(|| format!("decode target skill `{target_id}` response failed"))?;
            if !result.actions.is_empty() {
                VoiceAction::validate_sequence(&result.actions).map_err(anyhow::Error::msg)?;
            }
            let mut log_fields = xa_log::current();
            log_fields.insert("response".into(), serde_json::json!(&result));
            let transcript = result.transcript();
            xa_log::with_fields(log_fields, || {
                info!(
                    category = "skill",
                    event_name = "skill.responded",
                    %target_id,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    handled = result.handled,
                    actions = result.actions.len(),
                    reply = %transcript,
                    expect_reply = result.reply_options().is_some(),
                    "{}",
                    if result.handled { "目标技能已响应" } else { "目标技能未接管" }
                )
            });
            Ok(result)
        })
        .await
    }

    /// Routes a `VoiceCommand` across enabled & running skills ordered by `triggers.priority DESC`.
    /// When `target_skill` is specified (e.g. via a dedicated custom wake word in `xa_voice` mode),
    /// dispatches directly to that skill without keyword/regex matching.
    pub async fn dispatch_voice(
        &self,
        req: VoiceInvokeRequest,
        target_skill: Option<&str>,
    ) -> Option<(SkillAccess, VoiceInvokeResponse)> {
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
            let Some(access) = self.access(&skill_id).await.filter(|a| a.secret == secret) else {
                continue;
            };
            info!(event_name="skill.invoke",%skill_id,"调用技能");
            let started = std::time::Instant::now();
            let url = format!("http://{addr}/invoke/voice");
            match self
                .local_http
                .post(&url)
                .header("authorization", format!("Bearer {secret}"))
                .header("x-xa-media-session", &access.media_id)
                .json(&req)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    match resp.json::<VoiceInvokeResponse>().await {
                        Ok(result) => {
                            if !result.actions.is_empty() {
                                if let Err(error) =
                                    xa_skill_protocol::VoiceAction::validate_sequence(
                                        &result.actions,
                                    )
                                {
                                    warn!(%skill_id, %error, "invalid voice actions");
                                    continue;
                                }
                            }
                            let mut fields = xa_log::current();
                            fields.insert("response".into(), serde_json::json!(&result));
                            let transcript = result.transcript();
                            xa_log::with_fields(fields, || {
                                info!(category="skill",event_name="skill.responded",%skill_id,elapsed_ms=started.elapsed().as_millis() as u64,
                                handled=result.handled,actions=result.actions.len(),reply=%transcript,expect_reply=result.reply_options().is_some(),
                                "{}",if result.handled {"技能已响应"}else{"技能未接管"})
                            });
                            if result.handled {
                                if let Some(mut current) =
                                    self.access(&skill_id).await.filter(|a| a.secret == secret)
                                {
                                    current.media_id = access.media_id;
                                    return Some((current, result));
                                }
                            }
                        }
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
        let Some(access) = self.access(skill_id).await else {
            return;
        };
        let Some(app) = self.app.get().and_then(|weak| weak.upgrade()) else {
            return;
        };
        let client = self.local_http.clone();
        let focus = app.speaker_runtime.focus(&req.device_id);
        let ticket = focus.media_ticket();
        tokio::spawn(async move {
            let mut fields = xa_log::Fields::new();
            fields.insert("device_id".into(), req.device_id.clone().into());
            fields.insert("skill_id".into(), access.id.clone().into());
            fields.insert("media_session_id".into(), req.session_id.clone().into());
            xa_log::scope(fields, async move {
                let result = async {
                    let response = client
                        .post(format!("http://{}/invoke/media", access.addr))
                        .bearer_auth(&access.secret)
                        .json(&req)
                        .send()
                        .await?
                        .error_for_status()?
                        .json::<xa_skill_protocol::MediaResponse>()
                        .await?;
                    anyhow::ensure!(
                        app.skills
                            .access(&access.id)
                            .await
                            .is_some_and(|a| a.secret == access.secret),
                        "skill changed"
                    );
                    let mut response_fields = xa_log::current();
                    response_fields.insert("response".into(), serde_json::json!(&response));
                    xa_log::with_fields(response_fields, || {
                        info!(
                            event_name = "media.responded",
                            actions = response.actions.len(),
                            "技能返回媒体动作"
                        )
                    });
                    if matches!(
                        req.kind,
                        xa_skill_protocol::MediaEventKind::FocusLost { .. }
                    ) {
                        anyhow::ensure!(
                            response.actions.is_empty(),
                            "focus_lost cannot return actions"
                        );
                        return Ok::<_, anyhow::Error>(());
                    }
                    let Some(backend) = app.devices.get_backend(&req.device_id) else {
                        bail!("speaker disconnected")
                    };
                    if response.actions.is_empty() {
                        focus.release_if_current(&access.id, &req.session_id, ticket);
                    } else {
                        anyhow::ensure!(
                            matches!(
                                response.actions.as_slice(),
                                [xa_skill_protocol::VoiceAction::PlayMedia { .. }]
                            ),
                            "media callback only accepts one play_media"
                        );
                        app.speaker_runtime
                            .deliver_sequence(
                                &app.devices,
                                backend,
                                crate::speaker::Invocation::Media(&req.session_id, ticket),
                                response.actions,
                                &app.audio_proxy,
                                &access,
                            )
                            .await?;
                    }
                    Ok(())
                }
                .await;
                if let Err(err) = result {
                    if !matches!(
                        req.kind,
                        xa_skill_protocol::MediaEventKind::FocusLost { .. }
                    ) {
                        focus.release_if_current(&access.id, &req.session_id, ticket);
                    }
                    warn!(event_name="media.callback_failed",error=%err,"媒体回调失败");
                }
            })
            .await;
        });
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
        let (listen_addr, secret) = {
            let map = self.skills.read().await;
            let Some(skill) = map.get(skill_id) else {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("skill `{skill_id}` not found"),
                ));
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
            (running.listen_addr.clone(), running.secret.clone())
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

        // Do not let a proxy path escape into the authenticated callback namespace.
        let target = reqwest::Url::parse(&target_url)
            .map_err(|_| (StatusCode::BAD_REQUEST, "invalid skill API path".into()))?;
        if target.path() != "/api" && !target.path().starts_with("/api/") {
            return Err((StatusCode::BAD_REQUEST, "invalid skill API path".into()));
        }
        let mut req_builder = self.local_http.request(method, target).body(body);
        for (name, value) in headers.iter() {
            let lower = name.as_str().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "host"
                    | "x-xa-panel"
                    | "authorization"
                    | "cookie"
                    | "connection"
                    | "keep-alive"
                    | "transfer-encoding"
                    | "upgrade"
                    | "content-length"
            ) {
                continue;
            }
            req_builder = req_builder.header(name, value);
        }

        req_builder = req_builder.bearer_auth(secret);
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
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("skill `{skill_id}` not found"),
                ));
            };
            let Some(ui_dir) = &skill.manifest.ui_dir else {
                return Err((StatusCode::NOT_FOUND, "skill has no ui_dir".to_string()));
            };
            skill.dir.join(ui_dir)
        };

        let canonical_root = std::fs::canonicalize(&ui_root).map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                "skill ui directory missing".to_string(),
            )
        })?;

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
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("skill `{skill_id}` not found"),
                ));
            };
            let Some(icon) = skill
                .manifest
                .icon
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err((StatusCode::NOT_FOUND, "skill has no icon".to_string()));
            };
            if !is_relative_icon_path(icon) {
                return Err((
                    StatusCode::NOT_FOUND,
                    "skill icon is not a local file".to_string(),
                ));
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
        let mut results = Vec::with_capacity(sources.len());
        for src in sources
            .into_iter()
            .filter(|s| s.id == crate::store::OFFICIAL_REGISTRY_ID)
        {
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
                .timeout(Duration::from_secs(10))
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
                        let mut ids = std::collections::HashSet::new();
                        if index.schema_version != 1
                            || index
                                .skills
                                .iter()
                                .any(|s| !is_valid_skill_id(&s.id) || !ids.insert(&s.id))
                        {
                            bail!("无效的技能集市索引")
                        }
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
                                RemoteCatalogSkill {
                                    blocked_reason: None,
                                    runtime_error: runtime_error(entry.runtime.as_deref()),
                                    runtime: entry.runtime,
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
                                    installed: false,
                                    installed_version: None,
                                    has_update: false,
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
            check_runtime(&skill.manifest)?;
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

        // Setup and the skill run in the package directory, not the server's cwd.
        // config.json may not exist until the skill is configured for the first time.
        let data_dir = std::path::absolute(self.store.skill_data_dir(skill_id))?;
        let config_path = std::path::absolute(self.store.skill_config_path(skill_id))?;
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
                info!(event_name="skill.setup",%skill_id,stream="system","正在安装技能依赖");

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
        let result = self
            .launch_skill(skill_id, &skill_dir, &entrypoint, &data_dir, &config_path)
            .await;
        if let Err(err) = &result {
            self.mark_error(skill_id, format!("{err:#}")).await;
        }
        result
    }

    async fn launch_skill(
        self: &Arc<Self>,
        skill_id: &str,
        skill_dir: &Path,
        entrypoint: &str,
        data_dir: &Path,
        config_path: &Path,
    ) -> Result<()> {
        // Resolve both package scripts and target/{debug,release} before changing cwd.
        let bin_path = std::path::absolute(resolve_entrypoint(skill_dir, entrypoint)?)?;
        let port = allocate_loopback_port()?;
        let listen_addr = format!("127.0.0.1:{port}");
        let secret = Uuid::new_v4().to_string();

        info!(
            %skill_id,
            bin = ?bin_path,
            %listen_addr,
            "spawning skill subprocess"
        );

        let mut child = Command::new(&bin_path)
            .current_dir(skill_dir)
            .env(env_vars::SKILL_ID, skill_id)
            .env(env_vars::SKILL_LISTEN_ADDR, &listen_addr)
            .env(env_vars::CORE_API_URL, &self.core_api_url)
            .env(env_vars::SKILL_SECRET, &secret)
            .env(env_vars::DATA_DIR, data_dir)
            .env(env_vars::CONFIG_PATH, config_path)
            .env("NO_COLOR", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("failed to spawn skill `{skill_id}` at {bin_path:?}"))?;

        if let Some(stdout) = child.stdout.take() {
            spawn_log_pipe(skill_id.to_string(), "stdout", stdout);
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_log_pipe(skill_id.to_string(), "stderr", stderr);
        }

        let child = Arc::new(Mutex::new(child));
        let (stop_tx, stop_rx) = watch::channel(false);
        let gen = self
            .next_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        let health_url = format!("http://{listen_addr}/health");
        let ready = wait_for_skill_health(
            &self.local_http,
            &health_url,
            &child,
            Duration::from_secs(6),
        )
        .await;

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
        info!(event_name="skill.ready",%skill_id,stream="system","技能已就绪");

        let mgr = self.clone();
        let id_owned = skill_id.to_string();
        tokio::spawn(async move {
            monitor_skill_process(mgr, id_owned, gen, listen_addr, child, stop_rx).await;
        });

        Ok(())
    }

    async fn mark_error(&self, skill_id: &str, err_msg: String) {
        tracing::error!(event_name="skill.failed",%skill_id,stream="system",error=%err_msg,"技能运行失败");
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
        tracing::error!(event_name="skill.failed",%skill_id,stream="system",error=%err_msg,"技能运行失败");
        if let Some(proc_handle) = running {
            stop_child_gracefully(skill_id, proc_handle).await;
        }
        let _ = self.sse_tx.send(SseEvent::SkillStatus {
            skill_id: skill_id.to_string(),
            status: "error".to_string(),
            error: Some(err_msg),
        });
    }

    fn effective_permissions(&self, skill: &ManagedSkill) -> Vec<String> {
        let grants = self.grants.read().unwrap();
        let mut permissions: Vec<_> = skill
            .manifest
            .permissions
            .iter()
            .filter(|name| {
                grants
                    .get(&skill.manifest.id)
                    .map_or(skill.source == "builtin", |allowed| allowed.contains(*name))
            })
            .cloned()
            .collect();
        permissions.sort();
        permissions.dedup();
        permissions
    }

    fn to_summary(&self, skill: &ManagedSkill) -> SkillSummary {
        let mut summary = to_summary(skill);
        summary.granted_permissions = self.effective_permissions(skill);
        // An approved pending permission is visible, but is not effective until
        // the installed manifest declares it.
        if let Some(pending) = &skill.pending_permissions {
            if let Some(grants) = self.grants.read().unwrap().get(&skill.manifest.id) {
                summary.granted_permissions.extend(
                    pending
                        .permissions
                        .iter()
                        .filter(|p| grants.contains(*p))
                        .cloned(),
                );
            }
            summary.granted_permissions.sort();
            summary.granted_permissions.dedup();
        }
        summary
    }

    pub async fn update_permissions(
        &self,
        id: &str,
        version: &str,
        pending_version: Option<&str>,
        permissions: HashSet<String>,
    ) -> Result<SkillSummary> {
        let _guard = self.lifecycle_lock.lock().await;
        {
            let skills = self.skills.read().await;
            let skill = skills.get(id).context("技能不存在")?;
            anyhow::ensure!(
                skill.manifest.version == version,
                "技能版本已变化，请刷新后重试"
            );
            let pending = skill.pending_permissions.as_ref();
            anyhow::ensure!(
                pending.map(|p| p.version.as_str()) == pending_version,
                "待授权的更新已变化，请刷新后重试"
            );
            anyhow::ensure!(
                permissions
                    .iter()
                    .all(|p| skill.manifest.permissions.contains(p)
                        || pending.is_some_and(|v| v.permissions.contains(p))),
                "不能授权未声明的权限"
            );
        }
        let mut grants = self.grants.read().unwrap().clone();
        grants.insert(id.to_owned(), permissions);
        self.persist_grants(grants).await?;
        let skills = self.skills.read().await;
        let summary = self.to_summary(skills.get(id).context("技能不存在")?);
        let _ = self.sse_tx.send(SseEvent::SkillStatus {
            skill_id: id.to_owned(),
            status: "permissions_updated".into(),
            error: None,
        });
        Ok(summary)
    }

    async fn persist_grants(&self, grants: HashMap<String, HashSet<String>>) -> Result<()> {
        let mut record = self.state_record().await;
        record.grants = grants.clone();
        self.store.save_skills_state(&record)?;
        *self.grants.write().unwrap() = grants;
        Ok(())
    }

    async fn persist_state(&self) -> Result<()> {
        let record = self.state_record().await;
        self.store.save_skills_state(&record)
    }

    async fn state_record(&self) -> SkillsStateRecord {
        let mut record = SkillsStateRecord::default();
        {
            let map = self.skills.read().await;
            for (id, skill) in map.iter() {
                record.enabled.insert(id.clone(), skill.enabled);
                if let Some(pending) = &skill.pending_permissions {
                    record
                        .pending_permissions
                        .insert(id.clone(), pending.clone());
                }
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
        record.grants = self.grants.read().unwrap().clone();
        record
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
                    mgr.mark_error_if_gen(&skill_id, gen, msg).await;
                    return;
                }

                let ok = mgr
                    .local_http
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

fn executable_on_path(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let file = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        let Ok(meta) = file.metadata() else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 {
                return false;
            }
        }
        meta.is_file()
    })
}

pub(crate) fn runtime_error(runtime: Option<&str>) -> Option<String> {
    let runtime = runtime?;
    missing_runtime(
        runtime,
        executable_on_path,
        Path::new("/.dockerenv").exists(),
    )
}

fn missing_runtime(
    runtime: &str,
    available: impl Fn(&str) -> bool,
    docker: bool,
) -> Option<String> {
    if runtime != "python" {
        return Some("当前服务端不支持此技能所需的运行环境。".into());
    }
    if available("python3") && available("uv") {
        return None;
    }
    let hint = if docker {
        "请在部署目录的 .env 中设置 XA_RUNTIME=python，然后运行 docker compose pull && docker compose up -d。"
    } else {
        "请按技能开发指南配置完整的 Python 运行环境，然后重启服务。"
    };
    Some(format!("此技能需要 Python。{hint}"))
}

fn check_runtime(manifest: &SkillManifest) -> Result<()> {
    if let Some(message) = runtime_error(manifest.runtime.as_deref()) {
        bail!("{message}");
    }
    Ok(())
}

fn load_manifest(path: &Path) -> Result<(SkillManifest, Vec<Regex>, Vec<CronJob>)> {
    let raw = std::fs::read_to_string(path)?;
    let manifest: SkillManifest = toml::from_str(&raw)?;
    if !is_valid_skill_id(&manifest.id) {
        bail!("invalid skill id `{}`", manifest.id);
    }
    if let Some(min) = &manifest.min_server_version {
        if semver::Version::parse(min)?
            .cmp_precedence(&semver::Version::parse(env!("CARGO_PKG_VERSION"))?)
            .is_gt()
        {
            bail!("需要服务端 {min} 或更高版本")
        }
    }
    let compiled = compile_trigger_regexes(&manifest.id, &manifest.triggers.regex)?;
    let crons = callbacks::compile_crons(&manifest.crons)?;
    Ok((manifest, compiled, crons))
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
    let actual = xa_agent_protocol::sha256_hex(bytes);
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
        runtime_error: runtime_error(skill.manifest.runtime.as_deref()),
        runtime: skill.manifest.runtime.clone(),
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
        permissions: {
            let mut permissions = skill.manifest.permissions.clone();
            permissions.sort();
            permissions.dedup();
            permissions
        },
        granted_permissions: Vec::new(),
        pending_permissions: skill.pending_permissions.clone(),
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

fn spawn_log_pipe<R>(skill_id: String, stream: &'static str, reader: R)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(raw_line)) = lines.next_line().await {
            let line = strip_ansi_codes(&raw_line);
            if line.trim().is_empty() {
                continue;
            }
            let level = serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .and_then(|v| v.get("level")?.as_str()?.parse::<tracing::Level>().ok())
                .unwrap_or(tracing::Level::INFO);
            macro_rules! emit { ($lvl:expr) => {tracing::event!($lvl, event_name="skill.output", %skill_id, %stream, skill_line=%line)} }
            match level {
                tracing::Level::ERROR => emit!(tracing::Level::ERROR),
                tracing::Level::WARN => emit!(tracing::Level::WARN),
                tracing::Level::INFO => emit!(tracing::Level::INFO),
                tracing::Level::DEBUG => emit!(tracing::Level::DEBUG),
                tracing::Level::TRACE => emit!(tracing::Level::TRACE),
            }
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
    xa_agent_protocol::sha256_hex(format!("{version}\n{setup_cmd}").as_bytes())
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
    let mut cmd = setup_command(&skill_dir, &skill_id, &data_dir, &config_path, &setup_cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            mgr.mark_error(&skill_id, format!("failed to spawn setup command: {err}"))
                .await;
            return;
        }
    };
    if let Some(stdout) = child.stdout.take() {
        spawn_log_pipe(skill_id.clone(), "stdout", stdout);
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_log_pipe(skill_id.clone(), "stderr", stderr);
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
                    .spawn_skill_entrypoint_locked(
                        &skill_id,
                        dir,
                        entrypoint,
                        data_dir,
                        config_path,
                    )
                    .await
                {
                    warn!(%skill_id, error = %format!("{err:#}"), "failed to start skill after setup");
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
    fn audio_sources_stay_in_the_skill_package() {
        use crate::audio_proxy::Source;
        use xa_skill_protocol::AudioSource;
        let temp = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let dir = temp.join("skill");
        std::fs::create_dir_all(&dir).unwrap();
        for path in ["skill/test.mp3", "skill/config.json", "outside.mp3"] {
            std::fs::write(temp.join(path), b"test").unwrap();
        }
        let access = SkillAccess {
            generation: 1,
            id: "test".into(),
            addr: "127.0.0.1:7890".into(),
            secret: "secret".into(),
            dir: dir.clone(),
            media_id: "test".into(),
            permissions: Default::default(),
            grants: Default::default(),
            builtin: false,
        };
        let bind = |src| Source::bind(&src, &access);
        assert!(bind(AudioSource::file("test.mp3")).is_ok());
        assert!(bind(AudioSource::file(dir.join("test.mp3").to_string_lossy())).is_err());
        for path in ["../outside.mp3", "config.json", "missing.mp3"] {
            assert!(bind(AudioSource::file(path)).is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(temp.join("outside.mp3"), dir.join("link.mp3")).unwrap();
            assert!(bind(AudioSource::file("link.mp3")).is_err());
        }
        for key in ["", "../api", "abc?x=1", "%2f"] {
            assert!(bind(AudioSource::stream(key)).is_err());
        }
        assert!(bind(AudioSource::stream("clip-1_2")).is_ok());
        for key in ["", "../api", "abc?x=1", "%2f"] {
            assert!(bind(AudioSource::pcm_stream(key, 24_000, 1, "S16_LE")).is_err());
        }
        for (rate, channels, format) in [
            (44_100, 1, "S16_LE"),
            (24_000, 3, "S16_LE"),
            (24_000, 1, "FLOAT_LE"),
        ] {
            assert!(bind(AudioSource::pcm_stream("pcm-1", rate, channels, format)).is_err());
        }
        let bound = bind(AudioSource::pcm_stream("pcm-1_2", 24_000, 1, "S16_LE")).unwrap();
        assert!(matches!(
            bound,
            Source::PcmStream {
                sample_rate: 24_000,
                channels: 1,
                ref format,
                ..
            } if format == "S16_LE"
        ));
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn strips_tracing_ansi_escape_sequences() {
        let raw = "\x1b[2m2026-12-09T00:41:53Z\x1b[0m \x1b[32m INFO\x1b[0m \x1b[2mxa_skill_schedule\x1b[0m: loaded \x1b[3msubs\x1b[0m=1";
        assert_eq!(
            strip_ansi_codes(raw),
            "2026-12-09T00:41:53Z  INFO xa_skill_schedule: loaded subs=1"
        );
    }

    #[test]
    fn skill_runtime_requirements_are_independent_of_platform() {
        assert!(runtime_error(None).is_none());
        assert!(missing_runtime("python", |_| true, true).is_none());
        let base = missing_runtime("python", |_| false, true).unwrap();
        assert!(base.contains("XA_RUNTIME=python") && base.contains("docker compose up -d"));
        let native = missing_runtime("python", |name| name == "python3", false).unwrap();
        assert!(
            native.contains("Python") && !native.contains("uv") && !native.contains("XA_RUNTIME")
        );
        assert!(!base.contains("uv"));
        assert!(missing_runtime("python", |name| name == "uv", false).is_some());
        assert!(missing_runtime("unknown", |_| true, false).is_some());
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
            runtime: None,
            id: "demo".to_string(),
            name: "Demo".to_string(),
            version: "1.0.0".to_string(),
            description: String::new(),
            author: None,
            icon: None,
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

        let mut mac = entry.clone();
        for arch in ["aarch64", "x86_64"] {
            let key = format!("darwin-{arch}");
            mac.assets
                .insert(key, entry.assets["linux-aarch64-musl"].clone());
        }
        for arch in ["aarch64", "x86_64"] {
            let matched = select_compatible_asset("macos", arch, "darwin", &mac, None);
            assert_eq!(matched.matched_platform, Some(format!("darwin-{arch}")));
        }

        let mut portable = entry.clone();
        portable.assets.clear();
        portable.assets.insert(
            "any".into(),
            RemoteSkillAsset {
                url: "skills/demo.zip".into(),
                sha256: None,
                size: None,
            },
        );
        let base =
            reqwest::Url::parse("https://lanx-x.github.io/xa-buddy-registry/index.json").ok();
        let m4 = select_compatible_asset("macos", "aarch64", "darwin", &portable, base.as_ref());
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
        let digest = xa_agent_protocol::sha256_hex(data);
        assert!(verify_sha256_hex(data, &digest).is_ok());
        assert!(verify_sha256_hex(data, &digest.to_ascii_uppercase()).is_ok());
        assert!(verify_sha256_hex(data, &"0".repeat(64)).is_err());
        assert!(verify_sha256_hex(data, "not-a-valid-hash").is_err());
    }

    #[test]
    fn matches_voice_trigger_includes_dynamic_triggers() {
        let skill = ManagedSkill {
            crons: vec![],
            dir: PathBuf::new(),
            source: "builtin".into(),
            manifest: SkillManifest {
                min_server_version: None,
                runtime: None,
                permissions: vec![],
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
            pending_permissions: None,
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

    #[derive(Clone)]
    struct MockSkillState {
        records: Arc<std::sync::Mutex<Vec<(Option<String>, Option<String>, VoiceInvokeRequest)>>>,
    }

    async fn mock_skill_invoke(
        axum::extract::State(state): axum::extract::State<MockSkillState>,
        headers: axum::http::HeaderMap,
        axum::Json(req): axum::Json<VoiceInvokeRequest>,
    ) -> axum::Json<VoiceInvokeResponse> {
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let media = headers
            .get("x-xa-media-session")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        state
            .records
            .lock()
            .unwrap()
            .push((auth, media, req.clone()));
        let reply = |text: String, expect_reply: Option<xa_skill_protocol::ExpectReply>| {
            VoiceInvokeResponse {
                handled: true,
                actions: vec![VoiceAction::Speak {
                    text,
                    voice: None,
                    expect_reply,
                }],
            }
        };
        let response = match req.text.as_str() {
            "unhandled" => VoiceInvokeResponse::default(),
            "nested" => VoiceInvokeResponse {
                handled: true,
                actions: vec![VoiceAction::InvokeSkill {
                    skill_id: "target".into(),
                    text: "hello".into(),
                }],
            },
            "media" => VoiceInvokeResponse {
                handled: true,
                actions: vec![VoiceAction::PlayMedia {
                    source: xa_skill_protocol::AudioSource::stream("track"),
                    title: String::new(),
                    duration_sec: None,
                    seek_ms: None,
                    resumable: true,
                }],
            },
            "expect" => reply("请继续".into(), Some(Default::default())),
            "empty" => VoiceInvokeResponse {
                handled: true,
                actions: Vec::new(),
            },
            other => reply(format!("目标：{other}"), None),
        };
        axum::Json(response)
    }

    fn mock_skill(
        id: &str,
        permissions: Vec<&str>,
        addr: &str,
        secret: &str,
        dir: &Path,
    ) -> ManagedSkill {
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("60").kill_on_drop(true);
        let child = cmd.spawn().unwrap();
        ManagedSkill {
            dir: dir.to_path_buf(),
            source: "builtin".into(),
            manifest: SkillManifest {
                min_server_version: None,
                permissions: permissions.into_iter().map(str::to_owned).collect(),
                id: id.into(),
                name: id.into(),
                version: "0.1.0".into(),
                description: String::new(),
                icon: None,
                entrypoint: "bin/skill".into(),
                runtime: None,
                setup: None,
                ui_dir: None,
                triggers: SkillTriggers::default(),
                crons: Vec::new(),
                config_schema: None,
            },
            effective_triggers: SkillTriggers::default(),
            triggers_customized: false,
            compiled_regex: Vec::new(),
            dynamic_triggers: CoreDynamicTriggersRequest::default(),
            compiled_dynamic_regex: Vec::new(),
            enabled: true,
            status: SkillRunStatus::Running,
            last_error: None,
            running: Some(RunningSkill {
                gen: 1,
                listen_addr: addr.into(),
                secret: secret.into(),
                child: Arc::new(Mutex::new(child)),
                stop_tx: watch::channel(false).0,
            }),
            setup_cancel: None,
            pending_permissions: None,
            crons: Vec::new(),
        }
    }

    #[tokio::test]
    async fn expand_voice_actions_resolves_targets_and_enforces_rules() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let records = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = axum::Router::new()
            .route("/invoke/voice", axum::routing::post(mock_skill_invoke))
            .with_state(MockSkillState {
                records: records.clone(),
            });
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let root = std::env::temp_dir().join(format!("xa-expand-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let store = PersistentStore::new(root.join("data")).unwrap();
        let (sse_tx, _) = broadcast::channel(8);
        let mgr = SkillManager::new(
            root.join("skills"),
            root.join("custom"),
            "http://127.0.0.1:1/internal/v1".into(),
            store,
            sse_tx,
        )
        .unwrap();
        {
            let mut map = mgr.skills.write().await;
            for (id, perms, secret) in [
                ("caller", vec!["compose"], "caller-secret"),
                ("norole", vec![], "norole-secret"),
                ("target", vec!["play_media"], "target-secret"),
                ("target_noperm", vec![], "target-noperm-secret"),
            ] {
                map.insert(id.into(), mock_skill(id, perms, &addr, secret, &root));
            }
        }
        let req = VoiceInvokeRequest {
            backend: None,
            session_id: "session-1".into(),
            device_id: "speaker-1".into(),
            dialog_id: "dialog-1".into(),
            text: "触发".into(),
            voiceprint_name: String::new(),
            in_session: false,
        };
        let caller = mgr.access("caller").await.unwrap();
        let no_role = mgr.access("norole").await.unwrap();
        let invoke = |skill_id: &str, text: &str| VoiceAction::InvokeSkill {
            skill_id: skill_id.into(),
            text: text.into(),
        };
        let speak = |text: &str| VoiceAction::Speak {
            voice: None,
            text: text.into(),
            expect_reply: None,
        };

        // Successful expansion: caller action + target action with its own access.
        let steps = mgr
            .expand_voice_actions(
                &caller,
                vec![speak("开始"), invoke("target", "hello")],
                &req,
            )
            .await
            .unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].access.id, "caller");
        assert_eq!(steps[1].access.id, "target");
        assert_ne!(steps[0].access.media_id, steps[1].access.media_id);
        assert_eq!(
            steps[1].action,
            VoiceAction::Speak {
                voice: None,
                text: "目标：hello".into(),
                expect_reply: None
            }
        );
        {
            let recorded = records.lock().unwrap();
            let (auth, media, target_req) = recorded.last().unwrap();
            assert_eq!(auth.as_deref(), Some("Bearer target-secret"));
            assert_eq!(media.as_deref(), Some(steps[1].access.media_id.as_str()));
            assert_eq!(target_req.text, "hello");
            assert_eq!(target_req.device_id, "speaker-1");
            assert_eq!(target_req.session_id, "session-1");
            assert_eq!(target_req.dialog_id, "dialog-1");
            assert!(!target_req.in_session);
        }

        // Empty target plan is valid when handled is true.
        let empty = mgr
            .expand_voice_actions(&caller, vec![invoke("target", "empty")], &req)
            .await
            .unwrap();
        assert!(empty.is_empty());

        // Target failures, missing skills and unauthorized callers must fail.
        for (actions, needle) in [
            (vec![invoke("target", "unhandled")], "未接管"),
            (vec![invoke("missing-skill", "x")], "不存在或未运行"),
            (vec![invoke("target", "nested")], "嵌套"),
            (
                vec![invoke("target", "expect"), invoke("target", "hello")],
                "追问",
            ),
            (vec![invoke("target_noperm", "media")], "play_media"),
        ] {
            let err = mgr
                .expand_voice_actions(&caller, actions, &req)
                .await
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains(needle), "unexpected error: {err}");
        }
        let denied = mgr
            .expand_voice_actions(&no_role, vec![invoke("target", "hello")], &req)
            .await
            .unwrap_err();
        let denied = format!("{denied:#}");
        assert!(denied.contains("compose"), "unexpected error: {denied}");

        // Missing target later in the sequence must not invoke earlier targets.
        let before = records.lock().unwrap().len();
        let preflight = mgr
            .expand_voice_actions(
                &caller,
                vec![invoke("target", "hello"), invoke("missing-skill", "x")],
                &req,
            )
            .await
            .unwrap_err();
        assert!(format!("{preflight:#}").contains("不存在或未运行"));
        assert_eq!(records.lock().unwrap().len(), before);

        // A target follow-up is allowed only as the final leaf action.
        let final_followup = mgr
            .expand_voice_actions(&caller, vec![invoke("target", "expect")], &req)
            .await
            .unwrap();
        assert_eq!(
            final_followup
                .last()
                .and_then(|step| step.action.reply_options())
                .is_some(),
            true
        );

        // Internal skill listing includes enabled/running metadata.
        let listed = mgr.list_internal_skills().await;
        let target = listed.iter().find(|s| s.id == "target").unwrap();
        assert!(target.enabled && target.running);
        assert_eq!(target.name, "target");

        drop(mgr);
        server.abort();
        let _ = std::fs::remove_dir_all(root);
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

mod install;
fn setup_command(
    skill_dir: &Path,
    skill_id: &str,
    data_dir: &Path,
    config_path: &Path,
    setup_cmd: &str,
) -> Command {
    let mut cmd = {
        #[cfg(windows)]
        {
            let mut c = Command::new("cmd");
            c.args(["/C", setup_cmd]);
            c
        }
        #[cfg(not(windows))]
        {
            let mut c = Command::new("sh");
            c.args(["-c", setup_cmd]);
            c
        }
    };
    cmd.current_dir(skill_dir)
        .env(env_vars::SKILL_ID, skill_id)
        .env(env_vars::DATA_DIR, data_dir)
        .env(env_vars::CONFIG_PATH, config_path)
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    cmd
}
