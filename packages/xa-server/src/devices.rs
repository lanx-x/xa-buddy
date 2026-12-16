use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result, bail};
use axum::extract::ws::WebSocket;
use tokio::net::UdpSocket;
use tokio::sync::broadcast;
use tracing::{info, warn};
use xa_driver::{
    DriverEvent, EnhancedConfig, EnhancedDriver, SpeakerDriver, XiaomiCloudClient,
    XiaomiCloudCredentials, XiaomiCloudDevice, XiaomiCloudDriver,
};
use xa_protocol::skill::{CoreDeviceSummary, DriverMode};
use xa_protocol::wol::{build_magic_packet, parse_mac};

use crate::store::{DeviceRecord, PersistentStore};

struct ManagedDevice {
    record: DeviceRecord,
    driver: Arc<dyn SpeakerDriver>,
    enhanced: Option<Arc<EnhancedDriver>>,
    input_provider_active: Option<String>,
    input_provider_detail: Option<String>,
}

pub struct DeviceManager {
    server_id: String,
    store: PersistentStore,
    driver_event_tx: broadcast::Sender<DriverEvent>,
    cloud_client: Arc<XiaomiCloudClient>,
    cloud_creds: RwLock<HashMap<String, Arc<RwLock<XiaomiCloudCredentials>>>>,
    devices: RwLock<HashMap<String, ManagedDevice>>,
    mutate_lock: Mutex<()>,
}

impl DeviceManager {
    pub fn new(
        server_id: String,
        store: PersistentStore,
        driver_event_tx: broadcast::Sender<DriverEvent>,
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
            server_id,
            store,
            driver_event_tx,
            cloud_client,
            cloud_creds,
            devices: RwLock::new(HashMap::new()),
            mutate_lock: Mutex::new(()),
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

    fn build_driver(&self, record: &DeviceRecord) -> (Arc<dyn SpeakerDriver>, Option<Arc<EnhancedDriver>>) {
        match record.mode {
            DriverMode::EnhancedLan => {
                let drv = EnhancedDriver::spawn_lan(
                    EnhancedConfig {
                        device_id: record.device_id.clone(),
                        server_id: self.server_id.clone(),
                        host: record.host.clone(),
                        ws_port: record.ws_port,
                        secret: record.secret.clone(),
                        mode: DriverMode::EnhancedLan,
                        reconnect_initial_ms: 1000,
                        reconnect_max_ms: 30_000,
                    },
                    self.driver_event_tx.clone(),
                );
                (drv.clone() as Arc<dyn SpeakerDriver>, Some(drv))
            }
            DriverMode::Cloud => {
                let maybe_creds = self.resolve_cloud_creds(record.cloud_account_id.as_deref());
                if !record.hidden {
                    if let (Some(cloud_dev), Some(creds)) = (record.cloud_device.clone(), maybe_creds)
                    {
                        let drv = XiaomiCloudDriver::spawn(
                            record.device_id.clone(),
                            cloud_dev,
                            self.cloud_client.clone(),
                            creds,
                            self.driver_event_tx.clone(),
                        );
                        return (drv as Arc<dyn SpeakerDriver>, None);
                    }
                }
                let drv = EnhancedDriver::new_reverse(
                    record.device_id.clone(),
                    self.server_id.clone(),
                    self.driver_event_tx.clone(),
                );
                (drv.clone() as Arc<dyn SpeakerDriver>, Some(drv))
            }
            DriverMode::EnhancedReverse => {
                let drv = EnhancedDriver::new_reverse(
                    record.device_id.clone(),
                    self.server_id.clone(),
                    self.driver_event_tx.clone(),
                );
                (drv.clone() as Arc<dyn SpeakerDriver>, Some(drv))
            }
        }
    }

    fn insert_and_start(&self, record: DeviceRecord) {
        let new_is_cloud = record.mode == DriverMode::Cloud;
        let (driver, enhanced) = self.build_driver(&record);

        let old = {
            let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());
            guard.insert(
                record.device_id.clone(),
                ManagedDevice {
                    record,
                    driver,
                    enhanced,
                    input_provider_active: None,
                    input_provider_detail: None,
                },
            )
        };
        if let Some(prev) = old {
            if new_is_cloud && prev.record.mode != DriverMode::Cloud {
                let dev_id = prev.record.device_id.clone();
                tokio::spawn(async move {
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        prev.driver.enter_standby(),
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            info!(device_id = %dev_id, "speaker xa-agent entered standby mode");
                        }
                        Ok(Err(err)) => {
                            warn!(device_id = %dev_id, error = %err, "failed to send EnterStandby to xa-agent");
                        }
                        Err(_) => {
                            warn!(device_id = %dev_id, "timed out waiting for xa-agent EnterStandby ack");
                        }
                    }
                    prev.driver.shutdown();
                });
            } else {
                prev.driver.shutdown();
            }
        }
    }

    pub fn bind_device(&self, record: DeviceRecord) -> Result<CoreDeviceSummary> {
        if record.device_id.trim().is_empty() {
            bail!("device_id must not be empty");
        }
        if record.mode == DriverMode::EnhancedLan
            && record
                .host
                .as_deref()
                .map(|s| s.trim().is_empty())
                .unwrap_or(true)
        {
            bail!("host is required for enhanced_lan mode");
        }

        let _mutate_guard = self.mutate_lock.lock().unwrap_or_else(|e| e.into_inner());
        let device_id = record.device_id.clone();
        self.insert_and_start(record);
        self.persist()?;
        self.get_summary(&device_id)
            .ok_or_else(|| anyhow::anyhow!("device `{device_id}` disappeared after bind"))
    }

    pub fn unbind_device(&self, device_id: &str) -> Result<bool> {
        let _mutate_guard = self.mutate_lock.lock().unwrap_or_else(|e| e.into_inner());
        let removed = {
            let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());
            guard.remove(device_id)
        };
        if let Some(entry) = removed {
            entry.driver.shutdown();
            self.persist()?;
            info!(%device_id, "unbound device");
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn get_driver(&self, device_id: &str) -> Option<Arc<dyn SpeakerDriver>> {
        let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
        guard.get(device_id).map(|e| e.driver.clone())
    }

    pub fn first_online_device_id(&self) -> Option<String> {
        let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
        guard
            .values()
            .find(|e| e.driver.is_online())
            .map(|e| e.record.device_id.clone())
    }

    pub fn online_drivers(&self) -> Vec<Arc<dyn SpeakerDriver>> {
        let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
        guard
            .values()
            .filter(|e| e.driver.is_online())
            .map(|e| e.driver.clone())
            .collect()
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

    pub fn has_device(&self, device_id: &str) -> bool {
        let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
        guard.contains_key(device_id)
    }

    pub fn get_input_provider(&self, device_id: &str) -> Option<(String, serde_json::Value)> {
        let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
        guard.get(device_id).and_then(|e| {
            e.record
                .input_provider_id
                .clone()
                .map(|id| (id, e.record.input_provider_params.clone()))
        })
    }

    pub fn update_input_provider(
        &self,
        device_id: &str,
        provider_id: String,
        params: serde_json::Value,
    ) -> Result<CoreDeviceSummary> {
        let _mutate_guard = self.mutate_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = guard.get_mut(device_id) else {
                bail!("device `{device_id}` not found");
            };
            entry.record.input_provider_id = Some(provider_id);
            entry.record.input_provider_params = params;
        }
        self.persist()?;
        self.get_summary(device_id)
            .ok_or_else(|| anyhow::anyhow!("device `{device_id}` disappeared after update"))
    }

    pub fn set_live_input_provider(&self, device_id: &str, active: String, detail: String) {
        let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(device_id) {
            entry.input_provider_active = Some(active);
            entry.input_provider_detail = Some(detail);
        }
    }

    /// Atomically validates reverse-connection credentials and binds/resolves the exact
    /// `EnhancedDriver` instance for `device_id`, preventing check-then-attach races.
    pub fn authorize_and_prepare_reverse(
        &self,
        device_id: &str,
        bearer_token: Option<&str>,
        global_reverse_secret: Option<&str>,
        admin_token_configured: bool,
    ) -> Result<Arc<EnhancedDriver>, (axum::http::StatusCode, &'static str)> {
        if device_id.trim().is_empty() {
            return Err((
                axum::http::StatusCode::BAD_REQUEST,
                "X-Device-Id header is required",
            ));
        }

        let _mutate_guard = self.mutate_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut guard = self.devices.write().unwrap_or_else(|e| e.into_inner());

        if let Some(existing) = guard.get(device_id) {
            if let Some(expected) = existing
                .record
                .secret
                .as_deref()
                .filter(|s| !s.is_empty())
            {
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

            if existing.record.mode == DriverMode::EnhancedReverse {
                let drv = existing.enhanced.clone().ok_or((
                    axum::http::StatusCode::FORBIDDEN,
                    "reverse driver unavailable",
                ))?;
                if !existing.record.has_reverse {
                    if let Some(entry) = guard.get_mut(device_id) {
                        entry.record.has_reverse = true;
                    }
                    drop(guard);
                    let _ = self.persist();
                }
                return Ok(drv);
            }

            if existing.record.mode == DriverMode::Cloud && existing.record.has_reverse {
                // User explicitly switched this reverse-connected speaker to Cloud mode;
                // keep it in Cloud mode and let xa-agent remain in zero-footprint standby.
                return Err((
                    axum::http::StatusCode::CONFLICT,
                    "device is in cloud mode; reverse agent kept in standby",
                ));
            }

            // Gracefully upgrade a first-time Cloud device or a LAN device to EnhancedReverse while preserving metadata
            let mut upgraded = existing.record.clone();
            upgraded.mode = DriverMode::EnhancedReverse;
            upgraded.has_reverse = true;
            let (driver, enhanced) = self.build_driver(&upgraded);
            if let Some(old) = guard.insert(
                device_id.to_string(),
                ManagedDevice {
                    record: upgraded,
                    driver,
                    enhanced: enhanced.clone(),
                    input_provider_active: None,
                    input_provider_detail: None,
                },
            ) {
                old.driver.shutdown();
            }
            drop(guard);
            let _ = self.persist();
            return enhanced.ok_or((
                axum::http::StatusCode::FORBIDDEN,
                "reverse driver unavailable",
            ));
        }

        // New reverse device: validate global secret / fail-closed before inserting
        validate_global_reverse_secret(bearer_token, global_reverse_secret, admin_token_configured)?;

        let record = DeviceRecord {
            device_id: device_id.to_string(),
            name: device_id.to_string(),
            mode: DriverMode::EnhancedReverse,
            host: None,
            ws_port: xa_protocol::AGENT_DEFAULT_WS_PORT,
            secret: None,
            model: String::new(),
            input_provider_id: None,
            input_provider_params: serde_json::Value::Null,
            sn: None,
            cloud_device: None,
            cloud_account_id: None,
            has_reverse: true,
            hidden: false,
        };
        let drv = EnhancedDriver::new_reverse(
            device_id.to_string(),
            self.server_id.clone(),
            self.driver_event_tx.clone(),
        );
        guard.insert(
            device_id.to_string(),
            ManagedDevice {
                record,
                driver: drv.clone() as Arc<dyn SpeakerDriver>,
                enhanced: Some(drv.clone()),
                input_provider_active: None,
                input_provider_detail: None,
            },
        );
        let snapshot: Vec<DeviceRecord> = guard.values().map(|e| e.record.clone()).collect();
        drop(guard);
        if let Err(err) = self.store.save_devices(&snapshot) {
            warn!(%device_id, error = %err, "failed to persist reverse device");
        }
        Ok(drv)
    }

    /// Attaches an upgraded WebSocket to an already-authorized reverse driver only if that
    /// exact driver instance is still the current registered driver for `device_id`.
    pub async fn run_authorized_reverse_connection(
        &self,
        device_id: String,
        authorized_driver: Arc<EnhancedDriver>,
        socket: WebSocket,
    ) {
        let still_current = {
            let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
            guard
                .get(&device_id)
                .and_then(|e| e.enhanced.as_ref())
                .map(|e| Arc::ptr_eq(e, &authorized_driver))
                .unwrap_or(false)
        };
        if !still_current {
            warn!(%device_id, "reverse driver was replaced before WebSocket upgrade completed; closing");
            return;
        }
        info!(%device_id, "remote xa-agent connected via reverse WebSocket");
        authorized_driver.run_reverse_socket(socket).await;
        info!(%device_id, "remote xa-agent reverse WebSocket closed");
    }

    /// Sends a Wake-on-LAN magic packet. If `via_device_id` (or `device_id`) refers to an online
    /// enhanced speaker, delegates to the speaker's built-in WoL sender; otherwise sends directly
    /// from the server's LAN interface.
    pub async fn send_wol(
        &self,
        device_id: &str,
        mac: &str,
        broadcast: &str,
        port: u16,
        via_device_id: Option<&str>,
    ) -> Result<String> {
        // Validate MAC upfront
        let mac_bytes = parse_mac(mac).map_err(|e| anyhow::anyhow!("{e}"))?;

        let delegate_id = via_device_id
            .filter(|s| !s.is_empty() && *s != "server")
            .or_else(|| {
                if !device_id.is_empty() && device_id != "server" && device_id != "auto" {
                    Some(device_id)
                } else {
                    None
                }
            });

        if let Some(target_dev) = delegate_id {
            if let Some(driver) = self.get_driver(target_dev) {
                if driver.is_online() {
                    driver
                        .send_wol(mac, broadcast, port)
                        .await
                        .with_context(|| format!("speaker `{target_dev}` failed to send WoL"))?;
                    return Ok(format!("agent:{target_dev}"));
                }
            }
        }

        // Direct server-side UDP magic packet
        let packet = build_magic_packet(mac_bytes);
        let socket = UdpSocket::bind("0.0.0.0:0")
            .await
            .context("failed to bind UDP socket for server-side WoL")?;
        socket
            .set_broadcast(true)
            .context("failed to enable UDP broadcast for server-side WoL")?;
        let target = format!("{broadcast}:{port}");
        socket
            .send_to(&packet, &target)
            .await
            .with_context(|| format!("failed to send WoL magic packet to {target}"))?;
        info!(%mac, %target, "sent Wake-on-LAN magic packet directly from xa-server");
        Ok("server".to_string())
    }

    pub fn sync_cloud_devices(
        &self,
        user_id: &str,
        cloud_devices: Vec<XiaomiCloudDevice>,
    ) -> Result<Vec<CoreDeviceSummary>> {
        let _mutate_guard = self.mutate_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut to_restart: Vec<DeviceRecord> = Vec::new();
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
                                    entry
                                        .record
                                        .cloud_device
                                        .as_ref()
                                        .map(|c| c.serial_number.as_str())
                                })
                                .map(|s| s.trim().to_ascii_lowercase());
                            if rec_sn.as_deref() == Some(sn_norm.as_str()) {
                                return true;
                            }
                            if let Some(live_sn) = entry
                                .driver
                                .device_info()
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
                        let prev_cloud = entry.record.cloud_device.clone();
                        let prev_acct = entry.record.cloud_account_id.clone();
                        entry.record.cloud_device = Some(cdev.clone());
                        entry.record.cloud_account_id = Some(user_id.to_string());
                        if !cdev.serial_number.is_empty() {
                            entry.record.sn = Some(cdev.serial_number.clone());
                        }
                        if entry.record.model.is_empty() {
                            entry.record.model = cdev.hardware.clone();
                        }
                        // Restart driver only if currently running in Cloud mode and metadata/creds changed
                        if entry.record.mode == DriverMode::Cloud
                            && (prev_cloud.as_ref() != Some(&cdev)
                                || prev_acct.as_deref() != Some(user_id)
                                || !entry.driver.is_online())
                        {
                            to_restart.push(entry.record.clone());
                        }
                    }
                } else {
                    let record = DeviceRecord {
                        device_id: canonical_id.clone(),
                        name: cdev.name.clone(),
                        mode: DriverMode::Cloud,
                        host: None,
                        ws_port: xa_protocol::AGENT_DEFAULT_WS_PORT,
                        secret: None,
                        model: cdev.hardware.clone(),
                        input_provider_id: Some("xiaomi_cloud_poll".to_string()),
                        input_provider_params: serde_json::Value::Null,
                        sn: if cdev.serial_number.is_empty() {
                            None
                        } else {
                            Some(cdev.serial_number.clone())
                        },
                        cloud_device: Some(cdev),
                        cloud_account_id: Some(user_id.to_string()),
                        has_reverse: false,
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

    pub fn switch_device_mode(
        &self,
        device_id: &str,
        target_mode: DriverMode,
    ) -> Result<CoreDeviceSummary> {
        let _mutate_guard = self.mutate_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut updated_record = {
            let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = guard.get(device_id) else {
                bail!("device `{device_id}` not found");
            };
            entry.record.clone()
        };

        let mut final_mode = target_mode.clone();
        match target_mode {
            DriverMode::Cloud => {
                if updated_record.cloud_device.is_none() {
                    bail!("device `{device_id}` is not linked to a Xiaomi cloud speaker");
                }
                if self
                    .resolve_cloud_creds(updated_record.cloud_account_id.as_deref())
                    .is_none()
                {
                    bail!("Xiaomi cloud account is not bound");
                }
                if updated_record.mode == DriverMode::EnhancedReverse {
                    updated_record.has_reverse = true;
                }
            }
            DriverMode::EnhancedLan => {
                if updated_record
                    .host
                    .as_deref()
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
                {
                    if updated_record.has_reverse {
                        final_mode = DriverMode::EnhancedReverse;
                    } else {
                        bail!("device `{device_id}` has no LAN host configured for enhanced mode");
                    }
                }
            }
            DriverMode::EnhancedReverse => {
                if !updated_record.has_reverse && updated_record.mode != DriverMode::EnhancedReverse
                {
                    bail!("device `{device_id}` is not linked to a reverse xa-agent");
                }
                updated_record.has_reverse = true;
            }
        }

        updated_record.mode = final_mode;
        self.insert_and_start(updated_record);
        self.persist()?;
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
        if updated_record.mode == DriverMode::Cloud {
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
                if entry.record.cloud_device.is_none() {
                    continue;
                }
                let matches_account = match user_id {
                    None => true,
                    Some(uid) => entry.record.cloud_account_id.as_deref() == Some(uid),
                };
                if !matches_account {
                    continue;
                }
                entry.record.cloud_device = None;
                entry.record.cloud_account_id = None;
                let has_reverse =
                    entry.record.has_reverse || entry.record.mode == DriverMode::EnhancedReverse;
                let has_lan = entry
                    .record
                    .host
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if entry.record.mode == DriverMode::Cloud {
                    if has_reverse {
                        entry.record.mode = DriverMode::EnhancedReverse;
                        to_restart.push(entry.record.clone());
                    } else if has_lan {
                        entry.record.mode = DriverMode::EnhancedLan;
                        to_restart.push(entry.record.clone());
                    } else {
                        to_remove.push(id.clone());
                    }
                }
            }
            for id in &to_remove {
                if let Some(removed) = guard.remove(id) {
                    removed.driver.shutdown();
                }
            }
        }
        for rec in to_restart {
            self.insert_and_start(rec);
        }
        self.persist()?;
        Ok(())
    }

    pub fn shutdown_all(&self) {
        let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
        for entry in guard.values() {
            entry.driver.shutdown();
        }
    }

    fn persist(&self) -> Result<()> {
        let records: Vec<DeviceRecord> = {
            let guard = self.devices.read().unwrap_or_else(|e| e.into_inner());
            guard.values().map(|e| e.record.clone()).collect()
        };
        self.store.save_devices(&records)
    }
}

fn to_summary(entry: &ManagedDevice) -> CoreDeviceSummary {
    let info = entry.driver.device_info();
    let model = info
        .as_ref()
        .map(|i| i.model.clone())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| entry.record.model.clone());
    let hostname = info
        .as_ref()
        .map(|i| i.hostname.clone())
        .filter(|h| !h.is_empty());
    let agent_version = info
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
    let ws_port = info
        .as_ref()
        .map(|i| i.ws_port)
        .filter(|p| *p > 0)
        .or(Some(entry.record.ws_port));
    let capabilities = info.as_ref().map(|i| i.capabilities.clone()).unwrap_or_default();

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
        online: entry.driver.is_online(),
        mode: entry.driver.mode(),
        playback_status: entry.driver.playback_status(),
        volume: entry.driver.volume(),
        capabilities,
        host: entry.record.host.clone(),
        ws_port,
        hostname,
        agent_version,
        firmware_version,
        mic_muted,
        sn,
        mac: None,
        vendor: info.as_ref().map(|i| i.vendor.clone()).unwrap_or_default(),
        speaker_caps: info
            .as_ref()
            .map(|i| i.speaker_caps.clone())
            .unwrap_or_default(),
        input_provider_id: entry.record.input_provider_id.clone(),
        input_provider_active: entry.input_provider_active.clone(),
        input_provider_detail: entry.input_provider_detail.clone(),
        has_lan: entry
            .record
            .host
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false),
        has_reverse: entry.record.has_reverse || entry.record.mode == DriverMode::EnhancedReverse,
        has_cloud: entry.record.cloud_device.is_some(),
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
