use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{bail, Result};
use axum::extract::ws::WebSocket;

use tokio::sync::broadcast;
use tracing::{info, warn};

use xa_backend::{
    AgentBackend, BackendEvent, SpeakerBackend, XiaomiCloudBackend, XiaomiCloudClient,
    XiaomiCloudCredentials, XiaomiCloudDevice,
};
use xa_skill_protocol::{BackendKind, CoreDeviceSummary, VoiceInputMode};

use crate::store::{BackendBinding, PersistentStore, SpeakerConfig};

// Provider-specific construction stays out of the actor and its scheduler.
trait BackendProvider: Send + Sync {
    fn kind(&self) -> BackendKind;
    fn create(
        &self,
        cfg: &SpeakerConfig,
        agent: Option<Arc<AgentBackend>>,
        registry: &SpeakerRegistry,
    ) -> Option<Arc<dyn SpeakerBackend>>;
}
struct AgentProvider;
impl BackendProvider for AgentProvider {
    fn kind(&self) -> BackendKind {
        BackendKind::Agent
    }
    fn create(
        &self,
        _: &SpeakerConfig,
        agent: Option<Arc<AgentBackend>>,
        _: &SpeakerRegistry,
    ) -> Option<Arc<dyn SpeakerBackend>> {
        Some(agent?)
    }
}
struct XiaomiCloudProvider;
impl BackendProvider for XiaomiCloudProvider {
    fn kind(&self) -> BackendKind {
        BackendKind::Cloud
    }
    fn create(
        &self,
        cfg: &SpeakerConfig,
        _: Option<Arc<AgentBackend>>,
        registry: &SpeakerRegistry,
    ) -> Option<Arc<dyn SpeakerBackend>> {
        if cfg.hidden {
            return None;
        }
        let (account, dev) = cfg.cloud()?;
        let creds = registry.resolve_cloud_creds(Some(account))?;
        Some(XiaomiCloudBackend::spawn(
            cfg.device_id.clone(),
            dev.clone(),
            registry.cloud_client.clone(),
            creds,
            registry.backend_event_tx.clone(),
        ))
    }
}
struct BackendRegistry(Vec<Box<dyn BackendProvider>>);
impl BackendRegistry {
    fn builtin() -> Self {
        Self(vec![Box::new(AgentProvider), Box::new(XiaomiCloudProvider)])
    }
    fn create(
        &self,
        cfg: &SpeakerConfig,
        agent: Option<Arc<AgentBackend>>,
        registry: &SpeakerRegistry,
    ) -> Option<Arc<dyn SpeakerBackend>> {
        self.0
            .iter()
            .find(|p| p.kind() == cfg.mode)?
            .create(cfg, agent, registry)
    }
}
struct RegisteredSpeaker {
    record: SpeakerConfig,
    backend: Option<Arc<dyn SpeakerBackend>>,
    agent: Option<Arc<AgentBackend>>,
    voice_input_mode: Option<VoiceInputMode>,
}

pub struct SpeakerRegistry {
    providers: BackendRegistry,

    store: PersistentStore,
    backend_event_tx: broadcast::Sender<BackendEvent>,
    cloud_client: Arc<XiaomiCloudClient>,
    cloud_creds: RwLock<HashMap<String, Arc<RwLock<XiaomiCloudCredentials>>>>,
    devices: RwLock<HashMap<String, RegisteredSpeaker>>,
    mutate_lock: Mutex<()>,
    binding_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl SpeakerRegistry {
    pub fn new(
        store: PersistentStore,
        backend_event_tx: broadcast::Sender<BackendEvent>,
    ) -> Result<Self> {
        let cloud_client = Arc::new(
            XiaomiCloudClient::new().map_err(|e| anyhow::anyhow!("init cloud client: {e}"))?,
        );
        let saved_accounts = store.load_xiaomi_cloud_accounts().unwrap_or_default();
        let mut creds_map = HashMap::new();
        for c in saved_accounts {
            creds_map.insert(c.user_id.clone(), Arc::new(RwLock::new(c)));
        }
        let cloud_creds = RwLock::new(creds_map);
        let mgr = Self {
            providers: BackendRegistry::builtin(),

            store,
            backend_event_tx,
            cloud_client,
            cloud_creds,
            devices: RwLock::new(HashMap::new()),
            mutate_lock: Mutex::new(()),
            binding_locks: Mutex::new(HashMap::new()),
        };
        let saved = mgr.store.load_devices()?;
        for record in saved {
            mgr.insert_and_start(record);
        }
        Ok(mgr)
    }

    pub fn cloud_client(&self) -> Arc<XiaomiCloudClient> {
        self.cloud_client.clone()
    }

    /// Per-device lifecycle mutex. Binding synchronization, Agent activation
    /// and mode switches for the same device must be serialized with this
    /// lock, while different devices remain independent.
    pub fn binding_lock(&self, device_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .binding_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        locks
            .entry(device_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn upsert_cloud_credentials(
        &self,
        user_id: String,
        creds: Arc<RwLock<XiaomiCloudCredentials>>,
    ) {
        self.cloud_creds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(user_id, creds);
    }

    pub fn remove_cloud_credentials(&self, user_id: &str) {
        self.cloud_creds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(user_id);
    }

    pub fn clear_all_cloud_credentials(&self) {
        self.cloud_creds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn resolve_cloud_creds(
        &self,
        account_id: Option<&str>,
    ) -> Option<Arc<RwLock<XiaomiCloudCredentials>>> {
        let guard = self.cloud_creds.read().unwrap_or_else(|e| e.into_inner());
        if let Some(uid) = account_id {
            guard.get(uid).cloned()
        } else {
            guard.values().next().cloned()
        }
    }

    fn agent(&self, id: &str) -> Arc<AgentBackend> {
        AgentBackend::new_reverse(id.to_owned(), self.backend_event_tx.clone())
    }

    fn insert_and_start(&self, record: SpeakerConfig) {
        let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());
        let old = guard.remove(&record.device_id);
        let agent = old.as_ref().and_then(|v| v.agent.clone()).or_else(|| {
            (record.has_agent() || record.mode == BackendKind::Agent)
                .then(|| self.agent(&record.device_id))
        });
        if let Some(prev) = old {
            if prev.record.mode == BackendKind::Cloud {
                if let Some(cloud) = prev.backend {
                    cloud.shutdown();
                }
            }
        }
        let backend = self.providers.create(&record, agent.clone(), self);
        guard.insert(
            record.device_id.clone(),
            RegisteredSpeaker {
                record,
                backend,
                agent,
                voice_input_mode: None,
            },
        );
    }

    pub fn get_agent(&self, id: &str) -> Option<Arc<AgentBackend>> {
        self.devices
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)?
            .agent
            .clone()
    }

    pub fn unbind_device(&self, device_id: &str) -> Result<bool> {
        let _mutate_guard = self.mutate_lock.lock().unwrap_or_else(|e| e.into_inner());
        let removed = {
            let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());
            guard.remove(device_id)
        };
        if let Some(entry) = removed {
            if let Some(d) = &entry.backend {
                d.shutdown();
            }
            if let Some(a) = &entry.agent {
                a.shutdown();
            }
            self.persist()?;
            info!(%device_id, "unbound device");
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn get_backend(&self, device_id: &str) -> Option<Arc<dyn SpeakerBackend>> {
        let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
        guard.get(device_id).and_then(|e| e.backend.clone())
    }

    pub fn first_online_device_id(&self) -> Option<String> {
        let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
        guard
            .values()
            .find(|e| e.backend.as_ref().is_some_and(|d| d.is_online()))
            .map(|e| e.record.device_id.clone())
    }

    pub fn get_summary(&self, device_id: &str) -> Option<CoreDeviceSummary> {
        let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
        guard.get(device_id).map(to_summary)
    }

    pub fn list_devices(&self) -> Vec<CoreDeviceSummary> {
        let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
        let mut items: Vec<CoreDeviceSummary> = guard.values().map(to_summary).collect();
        items.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        items
    }

    /// Resolves the native TTS voice for a speak request: an explicit per-call voice
    /// wins, otherwise the device-level preference applies. None uses the speaker default.
    pub fn resolve_tts_voice(&self, device_id: &str, explicit: Option<String>) -> Option<String> {
        if let Some(voice) = explicit
            .map(|voice| voice.trim().to_string())
            .filter(|voice| !voice.is_empty())
        {
            return Some(voice);
        }
        let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(device_id)
            .and_then(|entry| entry.record.tts_voice.clone())
            .map(|voice| voice.trim().to_string())
            .filter(|voice| !voice.is_empty())
    }

    pub fn update_tts_voice(
        &self,
        device_id: &str,
        voice: Option<String>,
    ) -> Result<CoreDeviceSummary> {
        let voice = voice
            .map(|voice| voice.trim().to_string())
            .filter(|voice| !voice.is_empty());
        if voice.as_ref().is_some_and(|voice| voice.len() > 128) {
            bail!("tts voice id is too long");
        }
        let _mutate_guard = self.mutate_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = guard.get_mut(device_id) else {
                bail!("device `{device_id}` not found");
            };
            entry.record.tts_voice = voice;
        }
        self.persist()?;
        self.get_summary(device_id)
            .ok_or_else(|| anyhow::anyhow!("device `{device_id}` disappeared after update"))
    }

    pub fn set_live_input_mode(&self, device_id: &str, mode: VoiceInputMode) {
        let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(device_id) {
            entry.voice_input_mode = Some(mode);
        }
    }

    /// Atomically validates reverse-connection credentials and binds/resolves the exact
    /// `AgentBackend` instance for `device_id`, preventing check-then-attach races.
    pub fn authorize_and_prepare_reverse(
        &self,
        device_id: &str,
        bearer_token: Option<&str>,
        global_reverse_secret: Option<&str>,
        admin_token_configured: bool,
    ) -> Result<Arc<AgentBackend>, (axum::http::StatusCode, &'static str)> {
        if device_id.trim().is_empty() {
            return Err((
                axum::http::StatusCode::BAD_REQUEST,
                "X-Device-Id header is required",
            ));
        }

        let _mutate_guard = self.mutate_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());

        if let Some(existing) = guard.get(device_id) {
            if let Some(expected) = existing.record.agent_secret().filter(|s| !s.is_empty()) {
                let provided = bearer_token.ok_or((
                    axum::http::StatusCode::UNAUTHORIZED,
                    "missing device bearer token",
                ))?;
                if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                    return Err((
                        axum::http::StatusCode::UNAUTHORIZED,
                        "invalid device bearer token",
                    ));
                }
            } else {
                // Existing device without per-device secret: validate global secret / fail-closed
                validate_global_reverse_secret(
                    bearer_token,
                    global_reverse_secret,
                    admin_token_configured,
                )?;
            }

            if let Some(agent) = existing.agent.clone() {
                return Ok(agent);
            }
            let agent = self.agent(device_id);
            let entry = guard.get_mut(device_id).unwrap();
            entry.agent = Some(agent.clone());
            entry.record.bindings.push(BackendBinding::Agent {
                external_id: device_id.into(),
                secret: None,
            });
            drop(guard);
            self.persist().map_err(|_| {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    "cannot save binding",
                )
            })?;
            return Ok(agent);
        }

        // New reverse device: validate global secret / fail-closed before inserting
        validate_global_reverse_secret(
            bearer_token,
            global_reverse_secret,
            admin_token_configured,
        )?;

        let record = SpeakerConfig {
            device_id: device_id.to_string(),
            name: device_id.to_string(),
            mode: BackendKind::Agent,

            model: String::new(),
            tts_voice: None,
            sn: None,
            bindings: vec![BackendBinding::Agent {
                external_id: device_id.into(),
                secret: None,
            }],
            hidden: false,
        };
        let drv = AgentBackend::new_reverse(device_id.to_string(), self.backend_event_tx.clone());
        guard.insert(
            device_id.to_string(),
            RegisteredSpeaker {
                record,
                backend: Some(drv.clone() as Arc<dyn SpeakerBackend>),
                agent: Some(drv.clone()),
                voice_input_mode: None,
            },
        );
        let snapshot: Vec<SpeakerConfig> = guard.values().map(|e| e.record.clone()).collect();
        drop(guard);
        if let Err(err) = self.store.save_devices(&snapshot) {
            warn!(%device_id, error = %err, "failed to persist reverse device");
        }
        Ok(drv)
    }

    /// Attaches an upgraded WebSocket to an already-authorized reverse backend only if that
    /// exact backend instance is still the current registered backend for `device_id`.
    pub async fn run_authorized_reverse_connection(
        &self,
        device_id: String,
        authorized_backend: Arc<AgentBackend>,
        socket: WebSocket,
    ) {
        let still_current = {
            let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
            guard
                .get(&device_id)
                .and_then(|e| e.agent.as_ref())
                .map(|e| Arc::ptr_eq(e, &authorized_backend))
                .unwrap_or(false)
        };
        if !still_current {
            warn!(%device_id, "reverse backend was replaced before WebSocket upgrade completed; closing");
            return;
        }
        info!(%device_id,backend="agent", "remote xa-agent connected via reverse WebSocket");
        authorized_backend.run_reverse_socket(socket).await;
        info!(%device_id,backend="agent", "remote xa-agent reverse WebSocket closed");
    }

    pub fn sync_cloud_devices(
        &self,
        user_id: &str,
        cloud_devices: Vec<XiaomiCloudDevice>,
    ) -> Result<Vec<CoreDeviceSummary>> {
        let _mutate_guard = self.mutate_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut to_restart: Vec<SpeakerConfig> = Vec::new();
        {
            let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());
            for cdev in cloud_devices {
                let canonical_id = cdev.canonical_device_id();
                let sn_norm = cdev.serial_number.trim().to_ascii_lowercase();

                // Match existing physical speaker by SN first, then by canonical device_id
                let matched_id = guard
                    .iter()
                    .find(|(id, entry)| {
                        if !sn_norm.is_empty() {
                            let rec_sn = entry
                                .record
                                .sn
                                .as_deref()
                                .or_else(|| {
                                    entry.record.cloud().map(|(_, c)| c.serial_number.as_str())
                                })
                                .map(|s| s.trim().to_ascii_lowercase());
                            if rec_sn.as_deref() == Some(sn_norm.as_str()) {
                                return true;
                            }
                            if let Some(live_sn) = entry
                                .backend
                                .as_ref()
                                .and_then(|d| d.device_info())
                                .and_then(|i| i.sn)
                                .map(|s| s.trim().to_ascii_lowercase())
                            {
                                if live_sn == sn_norm {
                                    return true;
                                }
                            }
                        }
                        id.eq_ignore_ascii_case(&canonical_id)
                    })
                    .map(|(id, _)| id.clone());

                if let Some(existing_id) = matched_id {
                    if let Some(entry) = guard.get_mut(&existing_id) {
                        let changed = entry.record.cloud() != Some((user_id, &cdev));
                        entry
                            .record
                            .bindings
                            .retain(|b| !matches!(b, BackendBinding::XiaomiCloud { .. }));
                        entry.record.bindings.push(BackendBinding::XiaomiCloud {
                            account_id: user_id.into(),
                            device: cdev.clone(),
                        });
                        if !cdev.serial_number.is_empty() {
                            entry.record.sn = Some(cdev.serial_number.clone());
                        }
                        if entry.record.model.is_empty() {
                            entry.record.model = cdev.hardware.clone();
                        }
                        // Restart backend only if currently running in Cloud mode and metadata/creds changed
                        if entry.record.mode == BackendKind::Cloud
                            && (changed || !entry.backend.as_ref().is_some_and(|d| d.is_online()))
                        {
                            to_restart.push(entry.record.clone());
                        }
                    }
                } else {
                    let record = SpeakerConfig {
                        device_id: canonical_id.clone(),
                        name: cdev.name.clone(),
                        mode: BackendKind::Cloud,

                        model: cdev.hardware.clone(),
                                                tts_voice: None,
                        sn: if cdev.serial_number.is_empty() {
                            None
                        } else {
                            Some(cdev.serial_number.clone())
                        },
                        bindings: vec![BackendBinding::XiaomiCloud {
                            account_id: user_id.into(),
                            device: cdev,
                        }],
                        hidden: false,
                    };
                    to_restart.push(record);
                }
            }
        }
        for rec in to_restart {
            self.insert_and_start(rec);
        }
        self.persist()?;
        Ok(self.list_devices())
    }

    /// Validates mode-switch preconditions without mutating runtime state or
    /// interrupting active speaker activity. API handlers use this before
    /// draining realtime sessions on the speaker actor.
    pub fn validate_mode_switch(&self, device_id: &str, target_mode: BackendKind) -> Result<()> {
        let record = self
            .devices
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .ok_or_else(|| anyhow::anyhow!("音箱不存在"))?
            .record
            .clone();
        if record.mode == target_mode {
            return Ok(());
        }
        let agent = self
            .get_agent(device_id)
            .ok_or_else(|| anyhow::anyhow!("音箱助手尚未关联"))?;
        match target_mode {
            BackendKind::Cloud => {
                if record
                    .cloud()
                    .and_then(|(uid, _)| self.resolve_cloud_creds(Some(uid)))
                    .is_none()
                {
                    bail!("请先绑定小米账号")
                }
            }
            BackendKind::Agent => {
                if !agent.is_online() {
                    bail!("音箱助手暂未连接，请检查电源和网络连接")
                }
            }
        }
        Ok(())
    }

    pub async fn switch_device_mode(
        &self,
        device_id: &str,
        target_mode: BackendKind,
    ) -> Result<CoreDeviceSummary> {
        let mut updated_record = self
            .devices
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .ok_or_else(|| anyhow::anyhow!("音箱不存在"))?
            .record
            .clone();
        if updated_record.mode == target_mode {
            return self
                .get_summary(device_id)
                .ok_or_else(|| anyhow::anyhow!("音箱不存在"));
        }
        let agent = self
            .get_agent(device_id)
            .ok_or_else(|| anyhow::anyhow!("音箱助手尚未关联"))?;
        let mut hardware_touched = false;
        match target_mode {
            BackendKind::Cloud => {
                if updated_record
                    .cloud()
                    .and_then(|(uid, _)| self.resolve_cloud_creds(Some(uid)))
                    .is_none()
                {
                    bail!("请先绑定小米账号")
                }
                if agent.is_online() {
                    agent.enter_standby().await?;
                    hardware_touched = true;
                }
            }
            BackendKind::Agent => {
                if !agent.is_online() {
                    bail!("音箱助手暂未连接，请检查电源和网络连接")
                }
                agent.activate().await?;
                hardware_touched = true;
            }
        }
        let mode = target_mode.as_str();
        updated_record.mode = target_mode.clone();
        // Persist a candidate snapshot without mutating the running record.
        // `insert_and_start` must still observe the previous mode so it closes
        // the old Cloud backend when moving to Agent and keeps the Agent
        // management backend alive when moving to Cloud. On persistence failure
        // roll back the hardware transition symmetrically.
        let persist_result = (|| -> Result<()> {
            let _guard = self
                .mutate_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !self
                .get_agent(device_id)
                .is_some_and(|a| Arc::ptr_eq(&a, &agent))
            {
                bail!("接入方式已变更，请重试");
            }
            let snapshot: Vec<SpeakerConfig> = {
                let guard = self
                    .devices
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                if !guard.contains_key(device_id) {
                    bail!("音箱不存在");
                }
                guard
                    .values()
                    .map(|entry| {
                        if entry.record.device_id == device_id {
                            updated_record.clone()
                        } else {
                            entry.record.clone()
                        }
                    })
                    .collect()
            };
            self.store.save_devices(&snapshot)?;
            self.insert_and_start(updated_record.clone());
            Ok(())
        })();
        if let Err(err) = persist_result {
            if hardware_touched {
                let rollback = match target_mode {
                    BackendKind::Agent => agent.enter_standby().await,
                    BackendKind::Cloud => agent.activate().await,
                };
                if let Err(rollback_err) = rollback {
                    bail!(
                        "切换接入方式持久化失败（{err}），且回滚硬件失败：{rollback_err}"
                    );
                }
            }
            return Err(err);
        }
        info!(event_name="speaker.switched",%device_id,backend=mode,"已切换音箱连接方式");
        self.get_summary(device_id)
            .ok_or_else(|| anyhow::anyhow!("device `{device_id}` disappeared after mode switch"))
    }

    pub fn set_device_hidden(&self, device_id: &str, hidden: bool) -> Result<CoreDeviceSummary> {
        let _mutate_guard = self.mutate_lock.lock().unwrap_or_else(|e| e.into_inner());
        let updated_record = {
            let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = guard.get_mut(device_id) else {
                bail!("device `{device_id}` not found");
            };
            entry.record.hidden = hidden;
            entry.record.clone()
        };
        if updated_record.mode == BackendKind::Cloud {
            self.insert_and_start(updated_record);
        }
        self.persist()?;
        self.get_summary(device_id)
            .ok_or_else(|| anyhow::anyhow!("device `{device_id}` disappeared after hide toggle"))
    }

    pub fn detach_cloud_devices_for_account(&self, user_id: Option<&str>) -> Result<()> {
        let _mutate_guard = self.mutate_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut to_remove = Vec::new();
        let mut to_restart = Vec::new();
        {
            let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());
            for (id, entry) in guard.iter_mut() {
                if entry.record.cloud().is_none() {
                    continue;
                }
                let matches_account = match user_id {
                    None => true,
                    Some(uid) => entry.record.cloud().map(|(uid, _)| uid) == Some(uid),
                };
                if !matches_account {
                    continue;
                }
                entry
                    .record
                    .bindings
                    .retain(|b| !matches!(b, BackendBinding::XiaomiCloud { .. }));
                let has_agent = entry.record.has_agent() || entry.record.mode == BackendKind::Agent;
                if entry.record.mode == BackendKind::Cloud {
                    if has_agent {
                        entry.record.mode = BackendKind::Agent;
                        to_restart.push(entry.record.clone());
                    } else {
                        to_remove.push(id.clone());
                    }
                }
            }
            for id in &to_remove {
                if let Some(removed) = guard.remove(id) {
                    if let Some(d) = removed.backend {
                        d.shutdown();
                    }
                }
            }
        }
        for rec in to_restart {
            let id = rec.device_id.clone();
            self.insert_and_start(rec);
            if let Some(agent) = self.get_agent(&id).filter(|a| a.is_online()) {
                if let Some(info) = agent.device_info() {
                    let _ = self.backend_event_tx.send(BackendEvent::Connected {
                        source: BackendKind::Agent,
                        device_id: id,
                        info,
                        connection_generation: agent.connection_id(),
                    });
                }
            }
        }
        self.persist()?;
        Ok(())
    }

    pub fn shutdown_all(&self) {
        let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
        for entry in guard.values() {
            if let Some(d) = &entry.backend {
                d.shutdown();
            }
            if let Some(a) = &entry.agent {
                a.shutdown();
            }
        }
    }

    fn persist(&self) -> Result<()> {
        let records: Vec<SpeakerConfig> = {
            let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
            guard.values().map(|e| e.record.clone()).collect()
        };
        self.store.save_devices(&records)
    }
}

fn to_summary(entry: &RegisteredSpeaker) -> CoreDeviceSummary {
    let info = entry.backend.as_ref().and_then(|d| d.device_info());
    let model = info
        .as_ref()
        .map(|i| i.model.clone())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| entry.record.model.clone());
    let hostname = info
        .as_ref()
        .map(|i| i.hostname.clone())
        .filter(|h| !h.is_empty());
    let agent_version = entry
        .agent
        .as_ref()
        .and_then(|a| a.device_info())
        .as_ref()
        .map(|i| i.agent_version.clone())
        .filter(|v| !v.is_empty());
    let firmware_version = info
        .as_ref()
        .and_then(|i| i.firmware_version.clone())
        .filter(|v| !v.is_empty());
    let mic_muted = info.as_ref().and_then(|i| i.mic_muted);
    let info_sn = info
        .as_ref()
        .and_then(|i| i.sn.clone())
        .filter(|s| !s.is_empty());

    // Prefer real SN reported by xa-agent; fallback to `<model>-<sn>` suffix
    let sn = info_sn.or_else(|| {
        entry
            .record
            .device_id
            .split_once('-')
            .map(|(_, rest)| rest.to_string())
            .filter(|s| !s.is_empty())
    });

    CoreDeviceSummary {
        device_id: entry.record.device_id.clone(),
        name: entry.record.name.clone(),
        model,
        online: entry.backend.as_ref().is_some_and(|d| d.is_online()),
        mode: entry.record.mode.clone(),
        playback_status: entry
            .backend
            .as_ref()
            .map_or(xa_agent_protocol::PlaybackStatus::Idle, |d| {
                d.playback_status()
            }),
        volume: entry.backend.as_ref().and_then(|d| d.volume()),
        activity: None,
        turn_id: 0,
        connection: if entry.backend.as_ref().is_some_and(|d| d.is_online()) {
            "online"
        } else if entry.record.mode == BackendKind::Cloud
            && entry
                .record
                .cloud()
                .and_then(|(_, c)| c.presence.as_deref())
                != Some("offline")
        {
            "unknown"
        } else {
            "offline"
        }
        .into(),

        hostname,
        agent_version,
        firmware_version,
        mic_muted,
        mic_recording: entry.backend.as_ref().is_some_and(|d| d.current_uplink().is_some()),
        voice_interaction_state: None,
        voice_audio_uploading: None,
        sn,
        mac: None,
        vendor: info.as_ref().map(|i| i.vendor.clone()).unwrap_or_default(),
        speaker_caps: info
            .as_ref()
            .map(|i| i.speaker_caps.clone())
            .unwrap_or_default(),
        voice_input_mode: entry.voice_input_mode,
        tts_voice: entry.record.tts_voice.clone(),
        agent_connected: entry.agent.as_ref().is_some_and(|d| d.is_online()),
        has_agent: entry.record.has_agent() || entry.record.mode == BackendKind::Agent,
        has_cloud: entry.record.cloud().is_some(),
        hidden: entry.record.hidden,
        active_media: None,
    }
}

fn validate_global_reverse_secret(
    bearer_token: Option<&str>,
    global_reverse_secret: Option<&str>,
    admin_token_configured: bool,
) -> Result<(), (axum::http::StatusCode, &'static str)> {
    if let Some(expected) = global_reverse_secret.filter(|s| !s.is_empty()) {
        let provided = bearer_token.ok_or((
            axum::http::StatusCode::UNAUTHORIZED,
            "missing agent bearer token",
        ))?;
        if !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
            return Err((
                axum::http::StatusCode::UNAUTHORIZED,
                "invalid agent bearer token",
            ));
        }
        return Ok(());
    }
    if admin_token_configured {
        return Err((
            axum::http::StatusCode::FORBIDDEN,
            "reverse agent connections require agent_reverse_secret when admin_token is set",
        ));
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use xa_backend::{
        BackendError, BackendResult, ConnectionId, PcmStreamHandle, PcmStreamParams, PlayUrlCmd,
        SpeakCmd, UplinkStreamState,
    };
    use xa_agent_protocol::{DeviceInfo, InterruptMode, PlaybackAction, PlaybackStatus};

    struct FakeBackend {
        mode: BackendKind,
        shutdown: Arc<AtomicBool>,
    }

    #[async_trait]
    impl SpeakerBackend for FakeBackend {
        fn device_id(&self) -> &str {
            "dev"
        }
        fn mode(&self) -> BackendKind {
            self.mode.clone()
        }
        fn is_online(&self) -> bool {
            false
        }
        fn connection_id(&self) -> ConnectionId {
            ConnectionId::NONE
        }
        fn current_uplink(&self) -> Option<UplinkStreamState> {
            None
        }
        fn device_info(&self) -> Option<DeviceInfo> {
            None
        }
        fn playback_status(&self) -> PlaybackStatus {
            PlaybackStatus::Idle
        }
        async fn speak(&self, _cmd: SpeakCmd) -> BackendResult<()> {
            Err(BackendError::Unsupported("speak".into()))
        }
        async fn play_url(&self, _cmd: PlayUrlCmd) -> BackendResult<()> {
            Err(BackendError::Unsupported("play_url".into()))
        }
        async fn interrupt(
            &self,
            _dialog_id: Option<String>,
            _mode: InterruptMode,
        ) -> BackendResult<()> {
            Ok(())
        }
        async fn playback_ctrl(&self, _action: PlaybackAction) -> BackendResult<()> {
            Ok(())
        }
        async fn open_pcm_stream(
            &self,
            _params: PcmStreamParams,
        ) -> BackendResult<PcmStreamHandle> {
            Err(BackendError::Unsupported("pcm".into()))
        }
        fn shutdown(&self) {
            self.shutdown.store(true, Ordering::SeqCst);
        }
    }

    struct FakeProvider {
        mode: BackendKind,
    }

    impl BackendProvider for FakeProvider {
        fn kind(&self) -> BackendKind {
            self.mode.clone()
        }
        fn create(
            &self,
            cfg: &SpeakerConfig,
            _agent: Option<Arc<AgentBackend>>,
            _registry: &SpeakerRegistry,
        ) -> Option<Arc<dyn SpeakerBackend>> {
            if cfg.mode != self.mode {
                return None;
            }
            Some(Arc::new(FakeBackend {
                mode: self.mode.clone(),
                shutdown: Arc::new(AtomicBool::new(false)),
            }))
        }
    }

    fn test_record(mode: BackendKind) -> SpeakerConfig {
        SpeakerConfig {
            device_id: "dev".into(),
            name: "dev".into(),
            mode,
            bindings: vec![
                BackendBinding::Agent {
                    external_id: "dev".into(),
                    secret: None,
                },
                BackendBinding::XiaomiCloud {
                    account_id: "uid".into(),
                    device: XiaomiCloudDevice {
                        mina_device_id: "mina".into(),
                        serial_number: "sn".into(),
                        name: "speaker".into(),
                        hardware: "LX06".into(),
                        miot_did: None,
                        mac: None,
                        rom_version: None,
                        presence: None,
                    },
                },
            ],
            model: String::new(),
            tts_voice: None,
            sn: None,
            hidden: false,
        }
    }

    fn test_registry(
        root: std::path::PathBuf,
        record: SpeakerConfig,
        fake_backend: Arc<FakeBackend>,
    ) -> (SpeakerRegistry, Arc<AgentBackend>) {
        let store = PersistentStore::new(root.clone()).unwrap();
        store.save_devices(&[record.clone()]).unwrap();
        store
            .save_xiaomi_cloud_accounts(&[XiaomiCloudCredentials {
                user_id: "uid".into(),
                pass_token: "pass".into(),
                service_token: "service".into(),
                ssecurity: "security".into(),
                client_device_id: "client".into(),
            }])
            .unwrap();
        let (backend_event_tx, _) = broadcast::channel(8);
        let agent = AgentBackend::new_reverse("dev".into(), backend_event_tx.clone());
        let mut devices = HashMap::new();
        devices.insert(
            "dev".into(),
            RegisteredSpeaker {
                record,
                backend: Some(fake_backend),
                agent: Some(agent.clone()),
                voice_input_mode: None,
            },
        );
        let mut cloud_creds = HashMap::new();
        cloud_creds.insert(
            "uid".into(),
            Arc::new(RwLock::new(XiaomiCloudCredentials {
                user_id: "uid".into(),
                pass_token: "pass".into(),
                service_token: "service".into(),
                ssecurity: "security".into(),
                client_device_id: "client".into(),
            })),
        );
        let registry = SpeakerRegistry {
            providers: BackendRegistry(vec![
                Box::new(FakeProvider {
                    mode: BackendKind::Agent,
                }),
                Box::new(FakeProvider {
                    mode: BackendKind::Cloud,
                }),
            ]),
            store,
            backend_event_tx,
            cloud_client: Arc::new(XiaomiCloudClient::new().unwrap()),
            cloud_creds: RwLock::new(cloud_creds),
            devices: RwLock::new(devices),
            mutate_lock: Mutex::new(()),
            binding_locks: Mutex::new(HashMap::new()),
        };
        (registry, agent)
    }

    #[tokio::test]
    async fn switching_agent_to_cloud_keeps_agent_backend_alive() {
        let root = std::env::temp_dir().join(format!("xa-devices-test-{}", uuid::Uuid::new_v4()));
        let fake_agent = Arc::new(FakeBackend {
            mode: BackendKind::Agent,
            shutdown: Arc::new(AtomicBool::new(false)),
        });
        let (registry, agent) = test_registry(root.clone(), test_record(BackendKind::Agent), fake_agent.clone());
        let summary = registry
            .switch_device_mode("dev", BackendKind::Cloud)
            .await
            .unwrap();
        assert_eq!(summary.mode, BackendKind::Cloud);
        assert!(
            !fake_agent.shutdown.load(Ordering::SeqCst),
            "switching to Cloud must keep the Agent management connection alive"
        );
        assert!(
            registry
                .get_agent("dev")
                .is_some_and(|current| Arc::ptr_eq(&current, &agent)),
            "agent identity must be preserved across mode switch"
        );
        let persisted = registry.store.load_devices().unwrap();
        assert_eq!(persisted[0].mode, BackendKind::Cloud);
        assert_eq!(
            registry.devices.read().unwrap().get("dev").unwrap().record.mode,
            BackendKind::Cloud
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn failed_mode_persistence_leaves_running_binding_unchanged() {
        let root = std::env::temp_dir().join(format!("xa-devices-test-{}", uuid::Uuid::new_v4()));
        let fake_agent = Arc::new(FakeBackend {
            mode: BackendKind::Agent,
            shutdown: Arc::new(AtomicBool::new(false)),
        });
        let (registry, _agent) = test_registry(root.clone(), test_record(BackendKind::Agent), fake_agent.clone());
        let devices_path = root.join("devices.json");
        std::fs::remove_file(&devices_path).unwrap();
        std::fs::create_dir_all(&devices_path).unwrap();

        let err = registry
            .switch_device_mode("dev", BackendKind::Cloud)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("failed to rename") || err.to_string().contains("devices"), "{err}");
        let guard = registry.devices.read().unwrap();
        let entry = guard.get("dev").unwrap();
        assert_eq!(entry.record.mode, BackendKind::Agent);
        assert_eq!(entry.backend.as_ref().unwrap().mode(), BackendKind::Agent);
        assert!(!fake_agent.shutdown.load(Ordering::SeqCst));
        drop(guard);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn replacing_cloud_binding_with_agent_shuts_down_old_cloud_backend() {
        let root = std::env::temp_dir().join(format!("xa-devices-test-{}", uuid::Uuid::new_v4()));
        let fake_cloud = Arc::new(FakeBackend {
            mode: BackendKind::Cloud,
            shutdown: Arc::new(AtomicBool::new(false)),
        });
        let (registry, _agent) = test_registry(root.clone(), test_record(BackendKind::Cloud), fake_cloud.clone());
        let mut record = registry.devices.read().unwrap().get("dev").unwrap().record.clone();
        record.mode = BackendKind::Agent;
        registry.insert_and_start(record);
        assert!(
            fake_cloud.shutdown.load(Ordering::SeqCst),
            "leaving Cloud mode must shut down the old Cloud backend"
        );
        let guard = registry.devices.read().unwrap();
        let entry = guard.get("dev").unwrap();
        assert_eq!(entry.record.mode, BackendKind::Agent);
        assert_eq!(entry.backend.as_ref().unwrap().mode(), BackendKind::Agent);
        drop(guard);
        let _ = std::fs::remove_dir_all(root);
    }
}
