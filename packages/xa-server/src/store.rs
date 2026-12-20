use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use xa_skill_protocol::{BackendKind, SkillTriggers};

/// Durable bindings. Credentials belong to their account, never to a public snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
pub enum BackendBinding {
    Agent {
        external_id: String,
        secret: Option<String>,
    },
    XiaomiCloud {
        account_id: String,
        device: xa_backend::XiaomiCloudDevice,
    },
}
impl SpeakerConfig {
    pub fn cloud(&self) -> Option<(&str, &xa_backend::XiaomiCloudDevice)> {
        self.bindings.iter().find_map(|b| match b {
            BackendBinding::XiaomiCloud { account_id, device } => {
                Some((account_id.as_str(), device))
            }
            _ => None,
        })
    }
    pub fn has_agent(&self) -> bool {
        self.bindings
            .iter()
            .any(|b| matches!(b, BackendBinding::Agent { .. }))
    }
    pub fn agent_secret(&self) -> Option<&str> {
        self.bindings.iter().find_map(|b| match b {
            BackendBinding::Agent { secret, .. } => secret.as_deref(),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakerConfig {
    pub device_id: String,
    pub name: String,
    pub mode: BackendKind,
    pub bindings: Vec<BackendBinding>,
    #[serde(default)]
    pub model: String,
    /// Per-device native TTS voice override; None means use the speaker's own default voice.
    #[serde(default)]
    pub tts_voice: Option<String>,
    #[serde(default)]
    pub sn: Option<String>,
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HttpApiConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub default_device_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ServerSettings {
    pub speaker_server_url: String,
}

impl Default for HttpApiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            token: String::new(),
            default_device_id: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DndDaySlot {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Local wall-clock start time in "HH:MM" (24-hour), e.g., "23:00"
    #[serde(default = "default_dnd_start")]
    pub start_time: String,
    /// Local wall-clock end time in "HH:MM" (24-hour), e.g., "07:30"
    #[serde(default = "default_dnd_end")]
    pub end_time: String,
}

impl Default for DndDaySlot {
    fn default() -> Self {
        Self {
            enabled: true,
            start_time: default_dnd_start(),
            end_time: default_dnd_end(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DndPolicy {
    pub enabled: bool,
    /// Legacy/default start time in "HH:MM" (24-hour), used as fallback for older configs.
    #[serde(default = "default_dnd_start")]
    pub start_time: String,
    /// Legacy/default end time in "HH:MM" (24-hour), used as fallback for older configs.
    #[serde(default = "default_dnd_end")]
    pub end_time: String,
    /// Per-weekday (1 = Mon .. 7 = Sun) quiet window configuration.
    #[serde(default)]
    pub schedule: BTreeMap<u8, DndDaySlot>,
    /// Pause playing music before high-priority TTS and resume afterward
    #[serde(default = "default_true")]
    pub resume_music_after_interrupt: bool,
}

impl Default for DndPolicy {
    fn default() -> Self {
        let start = default_dnd_start();
        let end = default_dnd_end();
        Self {
            enabled: false,
            schedule: default_dnd_schedule(&start, &end),
            start_time: start,
            end_time: end,
            resume_music_after_interrupt: true,
        }
    }
}

pub fn default_dnd_schedule(start: &str, end: &str) -> BTreeMap<u8, DndDaySlot> {
    (1u8..=7)
        .map(|d| {
            (
                d,
                DndDaySlot {
                    enabled: true,
                    start_time: start.to_string(),
                    end_time: end.to_string(),
                },
            )
        })
        .collect()
}

fn default_dnd_start() -> String {
    "23:00".to_string()
}

fn default_dnd_end() -> String {
    "07:30".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VoiceEngineSettings {
    pub enabled: bool,
    pub url: String,
    pub token: Option<String>,
    /// "custom" (Sherpa KWS + SenseVoice) | "pretrained" (openWakeWord ONNX)
    pub wake_mode: String,
    pub global_wake_words: Vec<String>,
    pub oww_models: Vec<String>,
    pub oww_threshold: f32,
    /// "local_hotwords" (Zipformer-zh + Skill hotwords) | "local_sensevoice" (FP32) | "remote" (OpenAI-compatible HTTP ASR)
    pub asr_mode: String,
    pub asr_extra_hotwords: Vec<String>,
    pub asr_remote_url: String,
    pub asr_remote_api_key: Option<String>,
    pub asr_remote_model: String,
    pub default_tts_voice: String,
    pub default_tts_speed: f32,
}

impl Default for VoiceEngineSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            url: "ws://xa-voice:37900/ws".to_string(),
            token: None,
            wake_mode: "pretrained".to_string(),
            global_wake_words: vec!["贾维斯".to_string()],
            oww_models: vec!["hey_jarvis".to_string()],
            oww_threshold: 0.50,
            asr_mode: "local_hotwords".to_string(),
            asr_extra_hotwords: Vec::new(),
            asr_remote_url: String::new(),
            asr_remote_api_key: None,
            asr_remote_model: "FunAudioLLM/SenseVoiceSmall".to_string(),
            default_tts_voice: String::new(),
            default_tts_speed: 1.0,
        }
    }
}

pub const OFFICIAL_REGISTRY_ID: &str = "official";
pub const OFFICIAL_REGISTRY_NAME: &str = "技能集市";
pub const OFFICIAL_REGISTRY_URL: &str = "https://lanx-x.github.io/xa-buddy-registry/index.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillSourceRecord {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Built-in official registry source (currently locked from user modification).
    #[serde(default)]
    pub builtin: bool,
    /// Reserved for future download proxy / mirror prefix support.
    #[serde(default)]
    pub download_proxy: Option<String>,
}

impl SkillSourceRecord {
    pub fn official_default() -> Self {
        let url = std::env::var("XA_DEFAULT_REGISTRY_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| OFFICIAL_REGISTRY_URL.to_string());
        Self {
            id: OFFICIAL_REGISTRY_ID.to_string(),
            name: OFFICIAL_REGISTRY_NAME.to_string(),
            url,
            enabled: true,
            builtin: true,
            download_proxy: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SkillsStateRecord {
    /// Map of `skill_id -> enabled`
    #[serde(default)]
    pub enabled: HashMap<String, bool>,
    /// Tombstones for uninstalled skills so rescans/restarts do not re-enable them automatically.
    #[serde(default)]
    pub uninstalled: HashSet<String>,
    /// User-customized voice/event triggers overriding `skill.toml` defaults per `skill_id`.
    #[serde(default)]
    pub trigger_overrides: HashMap<String, SkillTriggers>,
    /// Explicit skill permissions granted by the administrator.
    #[serde(default)]
    pub grants: HashMap<String, HashSet<String>>,
    #[serde(default)]
    pub pending_permissions: HashMap<String, crate::skills::PendingPermissions>,
}

#[derive(Debug, Clone)]
pub struct PersistentStore {
    root: PathBuf,
    write_lock: Arc<Mutex<()>>,
}

impl PersistentStore {
    pub fn new(root: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&root)
            .with_context(|| format!("failed to create data directory {root:?}"))?;
        std::fs::create_dir_all(root.join("skills"))
            .with_context(|| format!("failed to create skills data directory"))?;
        Ok(Self {
            root,
            write_lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn skill_data_dir(&self, skill_id: &str) -> PathBuf {
        self.root.join("skills").join(skill_id)
    }

    pub fn skill_config_path(&self, skill_id: &str) -> PathBuf {
        self.skill_data_dir(skill_id).join("config.json")
    }

    pub fn load_devices(&self) -> Result<Vec<SpeakerConfig>> {
        self.load_json_or_default(&self.root.join("devices.json"))
    }

    pub fn save_devices(&self, devices: &[SpeakerConfig]) -> Result<()> {
        self.save_json_atomic(&self.root.join("devices.json"), &devices)
    }

    pub fn load_xiaomi_cloud_accounts(&self) -> Result<Vec<xa_backend::XiaomiCloudCredentials>> {
        let path = self.root.join("xiaomi_cloud.json");
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw =
            std::fs::read_to_string(&path).with_context(|| format!("failed to read {path:?}"))?;
        if raw.trim().is_empty() {
            return Ok(Vec::new());
        }
        let accounts =
            serde_json::from_str(&raw).with_context(|| format!("failed to parse {path:?}"))?;
        Ok(accounts)
    }

    pub fn save_xiaomi_cloud_accounts(
        &self,
        accounts: &[xa_backend::XiaomiCloudCredentials],
    ) -> Result<()> {
        let path = self.root.join("xiaomi_cloud.json");
        if accounts.is_empty() {
            if path.exists() {
                std::fs::remove_file(&path)
                    .with_context(|| format!("failed to remove {path:?}"))?;
            }
            return Ok(());
        }
        self.save_json_atomic(&path, &accounts)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    pub fn load_dnd(&self) -> Result<DndPolicy> {
        self.load_json_or_default(&self.root.join("dnd.json"))
    }

    pub fn save_dnd(&self, policy: &DndPolicy) -> Result<()> {
        self.save_json_atomic(&self.root.join("dnd.json"), policy)
    }

    pub fn load_http_api(&self) -> Result<HttpApiConfig> {
        self.load_json_or_default(&self.root.join("http_api.json"))
    }

    pub fn save_http_api(&self, cfg: &HttpApiConfig) -> Result<()> {
        let path = self.root.join("http_api.json");
        self.save_json_atomic(&path, cfg)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    pub fn load_voice_engine(&self) -> Result<VoiceEngineSettings> {
        self.load_json_or_default(&self.root.join("voice_engine.json"))
    }

    pub fn load_server_settings(&self) -> Result<ServerSettings> {
        self.load_json_or_default(&self.root.join("server_settings.json"))
    }

    pub fn save_server_settings(&self, settings: &ServerSettings) -> Result<()> {
        self.save_json_atomic(&self.root.join("server_settings.json"), settings)
    }

    pub fn save_voice_engine(&self, settings: &VoiceEngineSettings) -> Result<()> {
        self.save_json_atomic(&self.root.join("voice_engine.json"), settings)
    }

    pub fn load_skills_state(&self) -> Result<SkillsStateRecord> {
        self.load_json_or_default(&self.root.join("skills_state.json"))
    }

    pub fn save_skills_state(&self, state: &SkillsStateRecord) -> Result<()> {
        self.save_json_atomic(&self.root.join("skills_state.json"), state)
    }

    pub fn load_skill_sources(&self) -> Result<Vec<SkillSourceRecord>> {
        let mut sources: Vec<SkillSourceRecord> =
            self.load_json_or_default(&self.root.join("skill_sources.json"))?;
        let official = SkillSourceRecord::official_default();
        if let Some(existing) = sources.iter_mut().find(|s| s.id == OFFICIAL_REGISTRY_ID) {
            existing.name = official.name;
            existing.url = official.url;
            existing.enabled = true;
            existing.builtin = true;
        } else {
            sources.insert(0, official);
        }
        Ok(sources)
    }

    pub fn save_skill_sources(&self, sources: &[SkillSourceRecord]) -> Result<()> {
        self.save_json_atomic(&self.root.join("skill_sources.json"), &sources)
    }

    pub fn save_skill_config(&self, skill_id: &str, value: &serde_json::Value) -> Result<()> {
        let path = self.skill_config_path(skill_id);
        self.save_json_atomic(&path, value)
    }

    pub(crate) fn load_json_or_default<T: DeserializeOwned + Default>(
        &self,
        path: &Path,
    ) -> Result<T> {
        if !path.exists() {
            return Ok(T::default());
        }
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("failed to read {path:?}"))?;
        if raw.trim().is_empty() {
            return Ok(T::default());
        }
        serde_json::from_str(&raw).with_context(|| format!("failed to parse {path:?}"))
    }

    pub(crate) fn save_json_atomic<T: Serialize>(&self, path: &Path, value: &T) -> Result<()> {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(value)?;
        let tmp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
        std::fs::write(&tmp, json).with_context(|| format!("failed to write {tmp:?}"))?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("failed to rename {tmp:?} to {path:?}"))?;
        Ok(())
    }
}
