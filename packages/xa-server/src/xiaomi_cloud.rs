use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;
use tracing::{info, warn};
use uuid::Uuid;
use xa_backend::{QrLoginSession, QrPollOutcome, XiaomiCloudClient, XiaomiCloudCredentials};

use crate::devices::SpeakerRegistry;
use crate::store::PersistentStore;

#[derive(Debug, Clone, Serialize)]
pub struct XiaomiCloudAccountStatus {
    pub user_id: String,
    pub cloud_devices_count: usize,
    pub last_sync_ms: Option<u64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct XiaomiCloudStatus {
    pub accounts: Vec<XiaomiCloudAccountStatus>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QrStartResponse {
    pub session_id: String,
    pub qr_url: String,
    pub login_url: String,
    pub timeout_sec: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct QrStatusResponse {
    pub session_id: String,
    /// "pending" | "approved" | "expired" | "error"
    pub status: String,
    pub user_id: Option<String>,
    pub error: Option<String>,
}

struct QrSessionState {
    status: String,
    user_id: Option<String>,
    error: Option<String>,
    created_at: Instant,
}

struct AccountEntry {
    creds: Arc<RwLock<XiaomiCloudCredentials>>,
    cloud_devices_count: usize,
    last_sync_ms: Option<u64>,
    last_error: Option<String>,
}

/// Manages multi-account Xiaomi Cloud QR authentication sessions, credential persistence,
/// and per-account SN-merged device sync.
pub struct XiaomiCloudManager {
    store: PersistentStore,
    devices: Arc<SpeakerRegistry>,
    client: Arc<XiaomiCloudClient>,
    accounts: RwLock<BTreeMap<String, AccountEntry>>,
    qr_sessions: RwLock<HashMap<String, QrSessionState>>,
}

impl XiaomiCloudManager {
    pub fn new(store: PersistentStore, devices: Arc<SpeakerRegistry>) -> Result<Arc<Self>> {
        let client = devices.cloud_client();
        let saved = store.load_xiaomi_cloud_accounts()?;
        let mut map = BTreeMap::new();
        for c in saved {
            let uid = c.user_id.clone();
            let shared = Arc::new(RwLock::new(c));
            devices.upsert_cloud_credentials(uid.clone(), shared.clone());
            map.insert(
                uid,
                AccountEntry {
                    creds: shared,
                    cloud_devices_count: 0,
                    last_sync_ms: None,
                    last_error: None,
                },
            );
        }

        let has_accounts = !map.is_empty();
        let mgr = Arc::new(Self {
            store,
            devices,
            client,
            accounts: RwLock::new(map),
            qr_sessions: RwLock::new(HashMap::new()),
        });

        // If already bound from previous run, sync all bound accounts asynchronously on startup
        if has_accounts {
            let bg = Arc::clone(&mgr);
            tokio::spawn(async move {
                if let Err(err) = bg.sync_devices(None).await {
                    warn!(error = %err, "initial xiaomi cloud device sync failed");
                }
            });
        }

        Ok(mgr)
    }

    pub fn status(&self) -> XiaomiCloudStatus {
        let guard = self.accounts.read().unwrap_or_else(|e| e.into_inner());
        let accounts = guard
            .iter()
            .map(|(uid, entry)| XiaomiCloudAccountStatus {
                user_id: uid.clone(),
                cloud_devices_count: entry.cloud_devices_count,
                last_sync_ms: entry.last_sync_ms,
                last_error: entry.last_error.clone(),
            })
            .collect();
        XiaomiCloudStatus { accounts }
    }

    fn persist_accounts(&self) -> Result<()> {
        let list: Vec<XiaomiCloudCredentials> = {
            let guard = self.accounts.read().unwrap_or_else(|e| e.into_inner());
            guard
                .values()
                .map(|entry| entry.creds.read().unwrap_or_else(|e| e.into_inner()).clone())
                .collect()
        };
        self.store.save_xiaomi_cloud_accounts(&list)
    }

    pub async fn start_qr_login(self: &Arc<Self>) -> Result<QrStartResponse> {
        let session: QrLoginSession = self
            .client
            .start_qr_login()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let session_id = Uuid::new_v4().to_string();

        {
            let mut guard = self.qr_sessions.write().unwrap_or_else(|e| e.into_inner());
            // Prune stale sessions older than 10 minutes
            guard.retain(|_, s| s.created_at.elapsed() < Duration::from_secs(600));
            guard.insert(
                session_id.clone(),
                QrSessionState {
                    status: "pending".to_string(),
                    user_id: None,
                    error: None,
                    created_at: Instant::now(),
                },
            );
        }

        let resp = QrStartResponse {
            session_id: session_id.clone(),
            qr_url: session.qr_url.clone(),
            login_url: session.login_url.clone(),
            timeout_sec: session.timeout_sec,
        };

        // Background long-polling task waiting for user to scan & approve on phone
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(session.timeout_sec.clamp(60, 300));
            loop {
                if Instant::now() >= deadline {
                    me.update_qr_session(
                        &session_id,
                        "expired",
                        None,
                        Some("二维码已过期，请重新获取".into()),
                    );
                    break;
                }
                match me.client.poll_qr_once(&session).await {
                    Ok(QrPollOutcome::Pending) => {
                        tokio::time::sleep(Duration::from_millis(400)).await;
                    }
                    Ok(QrPollOutcome::Expired) => {
                        me.update_qr_session(
                            &session_id,
                            "expired",
                            None,
                            Some("二维码已过期，请重新获取".into()),
                        );
                        break;
                    }
                    Ok(QrPollOutcome::Approved(creds)) => {
                        let uid = creds.user_id.clone();
                        let shared = Arc::new(RwLock::new(creds));
                        {
                            let mut guard = me.accounts.write().unwrap_or_else(|e| e.into_inner());
                            guard.insert(
                                uid.clone(),
                                AccountEntry {
                                    creds: shared.clone(),
                                    cloud_devices_count: 0,
                                    last_sync_ms: None,
                                    last_error: None,
                                },
                            );
                        }
                        if let Err(err) = me.persist_accounts() {
                            warn!(error = %err, "failed to save xiaomi cloud credentials");
                            me.update_qr_session(&session_id, "error", None, Some(err.to_string()));
                            break;
                        }
                        me.devices.upsert_cloud_credentials(uid.clone(), shared);
                        info!(user_id = %uid, "xiaomi cloud account bound via QR code");
                        me.update_qr_session(&session_id, "approved", Some(uid.clone()), None);

                        if let Err(err) = me.sync_devices(Some(&uid)).await {
                            warn!(user_id = %uid, error = %err, "post-login xiaomi cloud device sync failed");
                        }
                        break;
                    }
                    Err(err) => {
                        warn!(error = %err, "xiaomi qr long-poll error");
                        me.update_qr_session(&session_id, "error", None, Some(err.to_string()));
                        break;
                    }
                }
            }
        });

        Ok(resp)
    }

    pub fn qr_status(&self, session_id: &str) -> QrStatusResponse {
        let guard = self.qr_sessions.read().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = guard.get(session_id) {
            QrStatusResponse {
                session_id: session_id.to_string(),
                status: s.status.clone(),
                user_id: s.user_id.clone(),
                error: s.error.clone(),
            }
        } else {
            QrStatusResponse {
                session_id: session_id.to_string(),
                status: "expired".to_string(),
                user_id: None,
                error: Some("二维码会话不存在或已过期".into()),
            }
        }
    }

    pub async fn sync_devices(&self, user_id: Option<&str>) -> Result<usize> {
        let targets: Vec<(String, Arc<RwLock<XiaomiCloudCredentials>>)> = {
            let guard = self.accounts.read().unwrap_or_else(|e| e.into_inner());
            if let Some(uid) = user_id {
                let entry = guard
                    .get(uid)
                    .with_context(|| format!("小米账号 `{uid}` 尚未绑定"))?;
                vec![(uid.to_string(), entry.creds.clone())]
            } else {
                if guard.is_empty() {
                    anyhow::bail!("尚未绑定任何小米账号");
                }
                guard
                    .iter()
                    .map(|(uid, entry)| (uid.clone(), entry.creds.clone()))
                    .collect()
            }
        };

        let mut total_synced = 0usize;
        let mut last_err: Option<anyhow::Error> = None;

        for (uid, shared) in targets {
            match self.sync_single_account(&uid, &shared).await {
                Ok(count) => total_synced += count,
                Err(err) => {
                    warn!(user_id = %uid, error = %err, "failed to sync xiaomi cloud account");
                    last_err = Some(err);
                }
            }
        }

        if total_synced == 0 {
            if let Some(err) = last_err {
                return Err(err);
            }
        }
        Ok(total_synced)
    }

    async fn sync_single_account(
        &self,
        uid: &str,
        shared: &Arc<RwLock<XiaomiCloudCredentials>>,
    ) -> Result<usize> {
        let cur = shared.read().unwrap_or_else(|e| e.into_inner()).clone();
        let list = match self.client.list_devices(&cur).await {
            Ok(v) => v,
            Err(err) if err.to_string().contains("401") => {
                let fresh = self
                    .client
                    .refresh_service_token(&cur)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                *shared.write().unwrap_or_else(|e| e.into_inner()) = fresh.clone();
                let _ = self.persist_accounts();
                self.client
                    .list_devices(&fresh)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?
            }
            Err(err) => {
                let msg = err.to_string();
                if let Some(entry) = self
                    .accounts
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(uid)
                {
                    entry.last_error = Some(msg.clone());
                }
                return Err(anyhow::anyhow!("{msg}"));
            }
        };

        let count = list.len();
        self.devices.sync_cloud_devices(uid, list)?;
        if let Some(entry) = self
            .accounts
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(uid)
        {
            entry.cloud_devices_count = count;
            entry.last_sync_ms = Some(xa_agent_protocol::now_ms());
            entry.last_error = None;
        }
        info!(user_id = %uid, count, "synced Xiaomi cloud speakers (merged by SN)");
        Ok(count)
    }

    pub fn unbind(&self, user_id: Option<&str>) -> Result<()> {
        if let Some(uid) = user_id {
            self.accounts
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(uid);
            self.devices.remove_cloud_credentials(uid);
            self.devices.detach_cloud_devices_for_account(Some(uid))?;
            self.persist_accounts()?;
            info!(user_id = %uid, "unbound Xiaomi cloud account");
        } else {
            self.accounts
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.devices.clear_all_cloud_credentials();
            self.devices.detach_cloud_devices_for_account(None)?;
            self.persist_accounts()?;
            info!("unbound all Xiaomi cloud accounts");
        }
        Ok(())
    }

    fn update_qr_session(
        &self,
        session_id: &str,
        status: &str,
        user_id: Option<String>,
        error: Option<String>,
    ) {
        let mut guard = self.qr_sessions.write().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = guard.get_mut(session_id) {
            s.status = status.to_string();
            s.user_id = user_id;
            s.error = error;
        }
    }
}
