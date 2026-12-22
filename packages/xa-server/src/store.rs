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

pub const VOICE_SETTINGS_SCHEMA_VERSION: u32 = 2;
pub const SECRET_MASK: &str = "••••••••";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VoiceInputModeConfig {
    #[default]
    Factory,
    Custom,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VadProviderConfig {
    #[default]
    XaVoice,
    AsrBuiltin,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AsrProviderConfig {
    #[default]
    Wyoming,
    OpenAi,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum TtsProviderConfig {
    #[default]
    Factory,
    Wyoming,
    OpenAi,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct KwsServiceConfig {
    pub endpoint: String,
    pub enabled_wake_words: Vec<String>,
    /// Optional explicit mapping `wake_word_id -> skill_id` overriding global routing.
    pub wake_word_skills: HashMap<String, String>,
}

impl Default for KwsServiceConfig {
    fn default() -> Self {
        Self {
            endpoint: "tcp://xa-voice:10400".to_string(),
            enabled_wake_words: Vec::new(),
            wake_word_skills: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct VadServiceConfig {
    pub provider: VadProviderConfig,
    pub endpoint: String,
    pub wait_speech_timeout_sec: u32,
    pub max_record_sec: u32,
}

impl Default for VadServiceConfig {
    fn default() -> Self {
        Self {
            provider: VadProviderConfig::XaVoice,
            endpoint: "tcp://xa-voice:10700".to_string(),
            wait_speech_timeout_sec: 5,
            max_record_sec: 30,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AsrServiceConfig {
    pub provider: AsrProviderConfig,
    pub endpoint: String,
    pub api_key: Option<String>,
    pub model: String,
    pub language: String,
    /// Conservative default `true`: file-based / offline ASR requires external `xa-voice` VAD.
    #[serde(default = "default_true")]
    pub requires_external_vad: bool,
}

impl Default for AsrServiceConfig {
    fn default() -> Self {
        Self {
            provider: AsrProviderConfig::Wyoming,
            endpoint: "tcp://xa-voice:10300".to_string(),
            api_key: None,
            model: "asr-sensevoice-small".to_string(),
            language: "zh".to_string(),
            requires_external_vad: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TtsServiceConfig {
    pub provider: TtsProviderConfig,
    pub endpoint: String,
    pub api_key: Option<String>,
    pub model: String,
    pub voice: String,
    pub speaker: Option<String>,
    pub speed: f32,
    pub fallback_to_factory: bool,
    /// Only sent to `xa-voice` (non-standard Wyoming `context.speed` extension).
    pub send_speed_extension: bool,
}

impl Default for TtsServiceConfig {
    fn default() -> Self {
        Self {
            provider: TtsProviderConfig::Factory,
            endpoint: "tcp://xa-voice:10200".to_string(),
            api_key: None,
            model: "tts-1".to_string(),
            voice: "tts-vits-zh-aishell3".to_string(),
            speaker: Some("0".to_string()),
            speed: 1.0,
            fallback_to_factory: true,
            send_speed_extension: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct XaVoiceAdminConfig {
    pub url: String,
    pub token: Option<String>,
}

impl Default for XaVoiceAdminConfig {
    fn default() -> Self {
        Self {
            url: "http://xa-voice:37900".to_string(),
            token: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct VoiceInteractionConfig {
    pub wake_sound: bool,
    pub wake_reply: bool,
    pub wake_reply_text: String,
    pub wake_led: bool,
    pub continuous_dialog: bool,
    pub allow_barge_in: bool,
}

impl Default for VoiceInteractionConfig {
    fn default() -> Self {
        Self {
            wake_sound: true,
            wake_reply: false,
            wake_reply_text: "我在".to_string(),
            wake_led: true,
            continuous_dialog: false,
            allow_barge_in: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VoiceEngineSettings {
    pub schema_version: u32,
    pub input_mode: VoiceInputModeConfig,
    pub kws: KwsServiceConfig,
    pub vad: VadServiceConfig,
    pub asr: AsrServiceConfig,
    pub tts: TtsServiceConfig,
    pub xa_voice_admin: XaVoiceAdminConfig,
    pub interaction: VoiceInteractionConfig,
}

impl Default for VoiceEngineSettings {
    fn default() -> Self {
        Self {
            schema_version: VOICE_SETTINGS_SCHEMA_VERSION,
            input_mode: VoiceInputModeConfig::Factory,
            kws: KwsServiceConfig::default(),
            vad: VadServiceConfig::default(),
            asr: AsrServiceConfig::default(),
            tts: TtsServiceConfig::default(),
            xa_voice_admin: XaVoiceAdminConfig::default(),
            interaction: VoiceInteractionConfig::default(),
        }
    }
}

impl VoiceEngineSettings {
    pub fn custom_input_enabled(&self) -> bool {
        self.input_mode == VoiceInputModeConfig::Custom
    }

    pub fn normalize_and_validate(&mut self) -> Result<()> {
        self.schema_version = VOICE_SETTINGS_SCHEMA_VERSION;
        self.kws.endpoint = self.kws.endpoint.trim().to_string();
        self.kws.enabled_wake_words = self
            .kws
            .enabled_wake_words
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self.vad.endpoint = self.vad.endpoint.trim().to_string();
        self.vad.wait_speech_timeout_sec = self.vad.wait_speech_timeout_sec.clamp(2, 30);
        self.vad.max_record_sec = self.vad.max_record_sec.clamp(5, 60);
        self.asr.endpoint = self.asr.endpoint.trim().to_string();
        self.asr.model = self.asr.model.trim().to_string();
        self.asr.language = self.asr.language.trim().to_string();
        self.tts.endpoint = self.tts.endpoint.trim().to_string();
        self.tts.model = self.tts.model.trim().to_string();
        self.tts.voice = self.tts.voice.trim().to_string();
        self.tts.speed = if self.tts.speed.is_finite() {
            self.tts.speed.clamp(0.5, 2.0)
        } else {
            1.0
        };
        self.xa_voice_admin.url = self.xa_voice_admin.url.trim().trim_end_matches('/').to_string();

        if self.input_mode == VoiceInputModeConfig::Custom {
            crate::wyoming::parse_wyoming_addr(&self.kws.endpoint)
                .context("唤醒词服务地址无效")?;
            anyhow::ensure!(
                !self.kws.enabled_wake_words.is_empty(),
                "自定义语音输入至少需要勾选一个已安装的唤醒词"
            );

            // Hard rule (P0/P3): file-based ASR (OpenAI or Wyoming with requires_external_vad)
            // MUST have `xa-voice` VAD enabled with a valid endpoint.
            let needs_external_vad = self.asr.provider == AsrProviderConfig::OpenAi
                || (self.asr.provider == AsrProviderConfig::Wyoming
                    && self.asr.requires_external_vad);
            if needs_external_vad {
                anyhow::ensure!(
                    self.vad.provider == VadProviderConfig::XaVoice,
                    "当前所选 ASR 不支持自行断句，必须启用 xa-voice VAD"
                );
                crate::wyoming::parse_wyoming_addr(&self.vad.endpoint)
                    .context("xa-voice VAD 服务地址无效")?;
            } else if self.vad.provider == VadProviderConfig::XaVoice {
                crate::wyoming::parse_wyoming_addr(&self.vad.endpoint)
                    .context("xa-voice VAD 服务地址无效")?;
            }

            match self.asr.provider {
                AsrProviderConfig::Wyoming => {
                    crate::wyoming::parse_wyoming_addr(&self.asr.endpoint)
                        .context("Wyoming ASR 服务地址无效")?;
                }
                AsrProviderConfig::OpenAi => {
                    anyhow::ensure!(
                        self.asr.endpoint.starts_with("http://")
                            || self.asr.endpoint.starts_with("https://"),
                        "OpenAI 兼容 ASR 地址必须以 http:// 或 https:// 开头"
                    );
                    anyhow::ensure!(!self.asr.model.is_empty(), "请填写 OpenAI 兼容 ASR 模型名称");
                }
            }
        }

        match self.tts.provider {
            TtsProviderConfig::Factory => {}
            TtsProviderConfig::Wyoming => {
                crate::wyoming::parse_wyoming_addr(&self.tts.endpoint)
                    .context("Wyoming TTS 服务地址无效")?;
            }
            TtsProviderConfig::OpenAi => {
                anyhow::ensure!(
                    self.tts.endpoint.starts_with("http://")
                        || self.tts.endpoint.starts_with("https://"),
                    "OpenAI 兼容 TTS 地址必须以 http:// 或 https:// 开头"
                );
            }
        }
        Ok(())
    }

    /// Preserves stored secrets when the client echoes `SECRET_MASK` or omits a previously set key.
    pub fn merge_secrets_from(&mut self, previous: &Self) {
        if self.asr.api_key.as_deref() == Some(SECRET_MASK) {
            self.asr.api_key = previous.asr.api_key.clone();
        }
        if self.tts.api_key.as_deref() == Some(SECRET_MASK) {
            self.tts.api_key = previous.tts.api_key.clone();
        }
        if self.xa_voice_admin.token.as_deref() == Some(SECRET_MASK) {
            self.xa_voice_admin.token = previous.xa_voice_admin.token.clone();
        }
    }

    /// Returns a copy safe for API responses (never leaks API keys or admin tokens).
    pub fn masked(&self) -> Self {
        let mut out = self.clone();
        if out.asr.api_key.as_deref().is_some_and(|s| !s.is_empty()) {
            out.asr.api_key = Some(SECRET_MASK.to_string());
        }
        if out.tts.api_key.as_deref().is_some_and(|s| !s.is_empty()) {
            out.tts.api_key = Some(SECRET_MASK.to_string());
        }
        if out.xa_voice_admin.token.as_deref().is_some_and(|s| !s.is_empty()) {
            out.xa_voice_admin.token = Some(SECRET_MASK.to_string());
        }
        out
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

    /// Loads v2 voice services settings. If an incompatible legacy v1 `voice_engine.json`
    /// is encountered, safely falls back to default factory settings and returns `legacy_reset = true`.
    pub fn load_voice_engine(&self) -> Result<(VoiceEngineSettings, bool)> {
        let path = self.root.join("voice_engine.json");
        if !path.exists() {
            return Ok((VoiceEngineSettings::default(), false));
        }
        let raw =
            std::fs::read_to_string(&path).with_context(|| format!("failed to read {path:?}"))?;
        if raw.trim().is_empty() {
            return Ok((VoiceEngineSettings::default(), false));
        }
        let parsed_val: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(error = %err, "voice_engine.json parse error, resetting to factory defaults");
                return Ok((VoiceEngineSettings::default(), true));
            }
        };
        let ver = parsed_val
            .get("schema_version")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if ver != u64::from(VOICE_SETTINGS_SCHEMA_VERSION) {
            tracing::warn!(
                found_version = ver,
                "detected legacy incompatible voice_engine.json; falling back to default factory voice settings"
            );
            return Ok((VoiceEngineSettings::default(), true));
        }
        match serde_json::from_value::<VoiceEngineSettings>(parsed_val) {
            Ok(mut settings) => {
                if let Err(err) = settings.normalize_and_validate() {
                    tracing::warn!(error = %err, "stored voice_engine.json failed validation; resetting to factory input");
                    settings.input_mode = VoiceInputModeConfig::Factory;
                }
                Ok((settings, false))
            }
            Err(err) => {
                tracing::warn!(error = %err, "voice_engine.json schema mismatch; falling back to defaults");
                Ok((VoiceEngineSettings::default(), true))
            }
        }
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
