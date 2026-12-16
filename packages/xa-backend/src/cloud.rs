use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};
use uuid::Uuid;
use xa_agent_protocol::{
    DeviceInfo, InputKind, InputProviderDesc, InterruptMode, OutputCapability, PlaybackAction,
    PlaybackEvent, PlaybackStatus, SpeakerCapabilities,
};
use xa_speaker_types::BackendKind;

use crate::{
    BackendError, BackendEvent, BackendResult, PcmStreamHandle, PcmStreamParams, PlayUrlCmd,
    SpeakCmd, SpeakerBackend,
};

const USER_AGENT: &str = "MiHome/6.0.103 (com.xiaomi.mihome; build:6.0.103.1; iOS 14.4.0) Alamofire/6.0.103 MICO/iOSApp/appStore/6.0.103";
const SID_MICOAPI: &str = "micoapi";

const XIAOMI_CLOUD_POLL_SVG: &str = r##"<svg viewBox="0 0 284 74" width="100%" height="100%" aria-hidden="true">
  <rect x="4" y="18" width="60" height="38" rx="9" fill="var(--sd-box-fill)" stroke="var(--sd-box-stroke)"/>
  <text x="34" y="34" text-anchor="middle" font-size="9" font-weight="700" fill="var(--sd-text)">原厂拾音</text>
  <text x="34" y="46" text-anchor="middle" font-size="7.5" fill="var(--sd-sub)">+ 原厂识别</text>
  <!-- Top path: 原厂识别直接触发官方响应 -->
  <path d="M64 26 L94 18 L192 18" fill="none" stroke="var(--sd-amber)" stroke-width="1.6"/>
  <circle r="2.8" fill="var(--sd-amber)">
    <animate attributeName="cx" values="66;94;190" keyTimes="0;0.24;1" dur="1.4s" repeatCount="indefinite"/>
    <animate attributeName="cy" values="26;18;18" keyTimes="0;0.24;1" dur="1.4s" repeatCount="indefinite"/>
  </circle>
  <text x="142" y="13" text-anchor="middle" font-size="7.5" fill="var(--sd-amber)">直接播报</text>
  <!-- Bottom path: 云端对话记录 -> 轮询接口 -> 本地技能 -->
  <path d="M64 48 L90 52" fill="none" stroke="var(--sd-muted)" stroke-width="1.5" stroke-dasharray="3 2"/>
  <rect x="90" y="34" width="68" height="34" rx="11" fill="var(--sd-box-fill)" stroke="var(--sd-stroke)" stroke-width="1.4"/>
  <text x="124" y="49" text-anchor="middle" font-size="8.5" font-weight="700" fill="var(--sd-text)">小米云端</text>
  <text x="124" y="61" text-anchor="middle" font-size="7.2" fill="var(--sd-accent)">轮询接口</text>
  <line x1="158" y1="52" x2="192" y2="52" stroke="var(--sd-accent)" stroke-width="1.5" stroke-dasharray="3 2"/>
  <circle r="2.8" cy="52" fill="var(--sd-accent)"><animate attributeName="cx" values="161;189" dur="1.5s" repeatCount="indefinite"/></circle>
  <!-- Right side: 官方响应 vs 本地响应 抢答 -->
  <rect x="192" y="6" width="88" height="24" rx="7" fill="var(--sd-box-fill)" stroke="var(--sd-amber)" stroke-width="1.3"/>
  <text x="236" y="21" text-anchor="middle" font-size="8.5" font-weight="600" fill="var(--sd-amber)">官方响应</text>
  <rect x="192" y="40" width="88" height="24" rx="7" fill="var(--sd-box-fill)" stroke="var(--sd-accent)" stroke-width="1.3"/>
  <text x="236" y="55" text-anchor="middle" font-size="8.5" font-weight="700" fill="var(--sd-text)">本地技能响应</text>
  <text x="236" y="37.5" text-anchor="middle" font-size="7.2" font-weight="700" fill="var(--sd-warn)">⇅ 两者抢答</text>
</svg>"##;
const POLL_INTERVAL: Duration = Duration::from_millis(1800);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XiaomiCloudCredentials {
    pub user_id: String,
    pub pass_token: String,
    pub service_token: String,
    pub ssecurity: String,
    pub client_device_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct XiaomiCloudDevice {
    pub mina_device_id: String,
    pub serial_number: String,
    pub name: String,
    pub hardware: String,
    #[serde(default)]
    pub miot_did: Option<String>,
    #[serde(default)]
    pub mac: Option<String>,
    #[serde(default)]
    pub rom_version: Option<String>,
    #[serde(default)]
    pub presence: Option<String>,
}

impl XiaomiCloudDevice {
    /// Generates the canonical `device_id` matching `xa-agent` (`{hardware}-{sn_suffix}`).
    pub fn canonical_device_id(&self) -> String {
        let model = if self.hardware.trim().is_empty() {
            "xiaoai"
        } else {
            self.hardware.trim()
        };
        let suffix = self
            .serial_number
            .trim()
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.mina_device_id.trim());
        format!("{}-{}", model.to_lowercase(), suffix.to_lowercase())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QrLoginSession {
    pub qr_url: String,
    pub login_url: String,
    pub lp_url: String,
    pub timeout_sec: u64,
    pub client_device_id: String,
}

#[derive(Debug, Clone)]
pub enum QrPollOutcome {
    Pending,
    Expired,
    Approved(XiaomiCloudCredentials),
}

/// Stateless HTTP client for Xiaomi Passport QR authentication and MiNA speaker cloud APIs.
#[derive(Clone)]
pub struct XiaomiCloudClient {
    http: Client,
    http_no_redirect: Client,
}

impl XiaomiCloudClient {
    pub fn new() -> BackendResult<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| BackendError::Transport(format!("build http client: {e}")))?;
        let http_no_redirect = Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| BackendError::Transport(format!("build no-redirect client: {e}")))?;
        Ok(Self {
            http,
            http_no_redirect,
        })
    }

    /// Initiates a Xiaomi Passport QR code login session scoped to `sid=micoapi`.
    pub async fn start_qr_login(&self) -> BackendResult<QrLoginSession> {
        let client_device_id = random_client_device_id();
        let dc = xa_agent_protocol::now_ms().to_string();
        let url = "https://account.xiaomi.com/longPolling/loginUrl";
        let resp = self
            .http
            .get(url)
            .header("Cookie", format!("deviceId={client_device_id}"))
            .query(&[
                ("_group", "DEFAULT"),
                ("_qrsize", "240"),
                ("qs", "?sid=micoapi"),
                ("bizDeviceType", ""),
                ("callback", "https://api2.mina.mi.com/sts"),
                ("_hasLogo", "false"),
                ("theme", ""),
                ("sid", SID_MICOAPI),
                ("needTheme", "false"),
                ("showActiveX", "false"),
                (
                    "serviceParam",
                    r#"{"checkSafePhone":false,"checkSafeAddress":false,"lsrp_score":0.0}"#,
                ),
                ("_locale", "zh_CN"),
                ("_dc", &dc),
            ])
            .send()
            .await
            .map_err(|e| BackendError::Transport(format!("qr loginUrl request failed: {e}")))?;

        let raw = resp
            .text()
            .await
            .map_err(|e| BackendError::Transport(format!("read qr loginUrl body: {e}")))?;
        let json: serde_json::Value = parse_xiaomi_json(&raw)?;
        let code = json.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if code != 0 {
            let desc = json
                .get("desc")
                .or_else(|| json.get("description"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown error");
            return Err(BackendError::CommandFailed(format!(
                "xiaomi loginUrl failed (code={code}): {desc}"
            )));
        }

        let qr_url = json
            .get("qr")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let login_url = json
            .get("loginUrl")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let lp_url = json
            .get("lp")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let timeout_sec = json.get("timeout").and_then(|v| v.as_u64()).unwrap_or(300);

        if qr_url.is_empty() || lp_url.is_empty() {
            return Err(BackendError::CommandFailed(
                "xiaomi loginUrl response missing qr or lp url".into(),
            ));
        }

        Ok(QrLoginSession {
            qr_url,
            login_url,
            lp_url,
            timeout_sec,
            client_device_id,
        })
    }

    /// Performs one long-polling check against `session.lp_url`.
    pub async fn poll_qr_once(&self, session: &QrLoginSession) -> BackendResult<QrPollOutcome> {
        let lp_client = Client::builder()
            .timeout(Duration::from_secs(35))
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| BackendError::Transport(e.to_string()))?;

        let resp = match lp_client
            .get(&session.lp_url)
            .header("Cookie", format!("deviceId={}", session.client_device_id))
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) if err.is_timeout() => return Ok(QrPollOutcome::Pending),
            Err(err) => {
                return Err(BackendError::Transport(format!(
                    "qr long-poll failed: {err}"
                )));
            }
        };

        let raw = resp
            .text()
            .await
            .map_err(|e| BackendError::Transport(format!("read qr long-poll body: {e}")))?;
        let json: serde_json::Value = match parse_xiaomi_json(&raw) {
            Ok(v) => v,
            Err(_) => return Ok(QrPollOutcome::Pending),
        };
        let code = json.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if code == 70016 {
            // Long-poll wait timed out without scan yet
            return Ok(QrPollOutcome::Pending);
        }
        if code == 70022 || code == 70017 {
            return Ok(QrPollOutcome::Expired);
        }
        if code != 0 {
            let desc = json
                .get("desc")
                .or_else(|| json.get("description"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            return Err(BackendError::CommandFailed(format!(
                "qr poll error code={code}: {desc}"
            )));
        }

        let user_id = json_value_to_string(json.get("userId"))
            .ok_or_else(|| BackendError::CommandFailed("qr response missing userId".into()))?;
        let pass_token = json
            .get("passToken")
            .and_then(|v| v.as_str())
            .ok_or_else(|| BackendError::CommandFailed("qr response missing passToken".into()))?
            .to_string();
        let ssecurity = json
            .get("ssecurity")
            .and_then(|v| v.as_str())
            .ok_or_else(|| BackendError::CommandFailed("qr response missing ssecurity".into()))?
            .to_string();
        let nonce = json_value_to_string(json.get("nonce"))
            .ok_or_else(|| BackendError::CommandFailed("qr response missing nonce".into()))?;
        let location = json
            .get("location")
            .and_then(|v| v.as_str())
            .ok_or_else(|| BackendError::CommandFailed("qr response missing location".into()))?;

        let service_token = self
            .exchange_location_for_service_token(location, &nonce, &ssecurity)
            .await?;

        Ok(QrPollOutcome::Approved(XiaomiCloudCredentials {
            user_id,
            pass_token,
            service_token,
            ssecurity,
            client_device_id: session.client_device_id.clone(),
        }))
    }

    /// Refreshes `serviceToken` using the persisted `passToken` without requiring a new QR scan.
    pub async fn refresh_service_token(
        &self,
        creds: &XiaomiCloudCredentials,
    ) -> BackendResult<XiaomiCloudCredentials> {
        let cookie = format!(
            "userId={}; passToken={}; deviceId={}",
            creds.user_id, creds.pass_token, creds.client_device_id
        );
        let resp = self
            .http
            .get("https://account.xiaomi.com/pass/serviceLogin")
            .query(&[("sid", SID_MICOAPI), ("_json", "true")])
            .header("Cookie", cookie)
            .send()
            .await
            .map_err(|e| BackendError::Transport(format!("serviceLogin refresh failed: {e}")))?;
        let raw = resp
            .text()
            .await
            .map_err(|e| BackendError::Transport(format!("read serviceLogin body: {e}")))?;
        let json = parse_xiaomi_json(&raw)?;
        let code = json.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if code != 0 {
            return Err(BackendError::CommandFailed(format!(
                "serviceLogin refresh rejected (code={code}); please re-scan QR code"
            )));
        }

        let ssecurity = json
            .get("ssecurity")
            .and_then(|v| v.as_str())
            .unwrap_or(&creds.ssecurity)
            .to_string();
        let nonce = json_value_to_string(json.get("nonce"))
            .ok_or_else(|| BackendError::CommandFailed("serviceLogin missing nonce".into()))?;
        let location = json
            .get("location")
            .and_then(|v| v.as_str())
            .ok_or_else(|| BackendError::CommandFailed("serviceLogin missing location".into()))?;
        let pass_token = json
            .get("passToken")
            .and_then(|v| v.as_str())
            .unwrap_or(&creds.pass_token)
            .to_string();

        let service_token = self
            .exchange_location_for_service_token(location, &nonce, &ssecurity)
            .await?;

        Ok(XiaomiCloudCredentials {
            user_id: creds.user_id.clone(),
            pass_token,
            service_token,
            ssecurity,
            client_device_id: creds.client_device_id.clone(),
        })
    }

    async fn exchange_location_for_service_token(
        &self,
        location: &str,
        nonce: &str,
        ssecurity: &str,
    ) -> BackendResult<String> {
        let sign = compute_client_sign(nonce, ssecurity);
        let sep = if location.contains('?') { '&' } else { '?' };
        let url = format!("{location}{sep}clientSign={}", url_encode(&sign));

        let resp = self
            .http_no_redirect
            .get(&url)
            .send()
            .await
            .map_err(|e| BackendError::Transport(format!("sts token exchange failed: {e}")))?;

        for val in resp.headers().get_all(reqwest::header::SET_COOKIE) {
            if let Ok(s) = val.to_str() {
                if let Some(tok) = extract_cookie_value(s, "serviceToken") {
                    return Ok(tok);
                }
            }
        }
        Err(BackendError::CommandFailed(
            "sts response did not include serviceToken cookie".into(),
        ))
    }

    /// Fetches all XiaoAi speakers bound to the authenticated Xiaomi account.
    pub async fn list_devices(
        &self,
        creds: &XiaomiCloudCredentials,
    ) -> BackendResult<Vec<XiaomiCloudDevice>> {
        let req_id = random_request_id();
        let resp = self
            .http
            .get("https://api2.mina.mi.com/admin/v2/device_list")
            .query(&[("master", "0"), ("requestId", req_id.as_str())])
            .header("Cookie", mina_cookie(creds, None))
            .send()
            .await
            .map_err(|e| BackendError::Transport(format!("mina device_list failed: {e}")))?;

        if resp.status().as_u16() == 401 {
            return Err(BackendError::CommandFailed("401 unauthorized".into()));
        }
        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| BackendError::Transport(format!("decode device_list json: {e}")))?;
        let code = json.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if code != 0 {
            let msg = json
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            return Err(BackendError::CommandFailed(format!(
                "mina device_list error code={code}: {msg}"
            )));
        }

        let mut out = Vec::new();
        if let Some(items) = json.get("data").and_then(|v| v.as_array()) {
            for item in items {
                let mina_device_id = item
                    .get("deviceID")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let serial_number = item
                    .get("serialNumber")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if mina_device_id.is_empty() {
                    continue;
                }
                let name = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("小爱音箱")
                    .to_string();
                let hardware = item
                    .get("hardware")
                    .and_then(|v| v.as_str())
                    .unwrap_or("XIAOAI")
                    .to_string();
                let miot_did = json_value_to_string(item.get("miotDID"));
                let mac = item
                    .get("mac")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let rom_version = item
                    .get("romVersion")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let presence = item
                    .get("presence")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                out.push(XiaomiCloudDevice {
                    mina_device_id,
                    serial_number,
                    name,
                    hardware,
                    miot_did,
                    mac,
                    rom_version,
                    presence,
                });
            }
        }
        Ok(out)
    }

    /// Calls `https://api2.mina.mi.com/remote/ubus` to control a cloud-bound speaker.
    pub async fn ubus_call(
        &self,
        creds: &XiaomiCloudCredentials,
        mina_device_id: &str,
        path: &str,
        method: &str,
        message: &serde_json::Value,
    ) -> BackendResult<serde_json::Value> {
        let req_id = random_request_id();
        // Xiaomi MiNA / speaker `messagingagent` sanitizes raw `&` characters in `message`
        // into spaces (corrupting URL query strings like `?static=true&api_key=...` into HTTP 400).
        // Escaping `&` as `\u0026` keeps valid JSON while avoiding raw `&` on the wire.
        let message_str = serde_json::to_string(message)
            .map_err(|e| BackendError::CommandFailed(e.to_string()))?
            .replace('&', "\\u0026");
        let resp = self
            .http
            .post("https://api2.mina.mi.com/remote/ubus")
            .header("Cookie", mina_cookie(creds, Some(mina_device_id)))
            .form(&[
                ("deviceId", mina_device_id),
                ("message", message_str.as_str()),
                ("method", method),
                ("path", path),
                ("requestId", req_id.as_str()),
            ])
            .send()
            .await
            .map_err(|e| {
                BackendError::Transport(format!("mina ubus {path}.{method} failed: {e}"))
            })?;

        if resp.status().as_u16() == 401 {
            return Err(BackendError::CommandFailed("401 unauthorized".into()));
        }
        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| BackendError::Transport(format!("decode ubus response: {e}")))?;
        let code = json.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if code != 0 {
            let msg = json
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            return Err(BackendError::CommandFailed(format!(
                "mina ubus {path}.{method} failed (code={code}): {msg}"
            )));
        }
        Ok(json)
    }

    /// Fetches the most recent voice conversation records from Xiaomi cloud for a speaker.
    pub async fn fetch_recent_conversations(
        &self,
        creds: &XiaomiCloudCredentials,
        mina_device_id: &str,
        hardware: &str,
        limit: usize,
    ) -> BackendResult<Vec<(u64, String)>> {
        let ts = xa_agent_protocol::now_ms().to_string();
        let lim = limit.max(1).to_string();
        let resp = self
            .http
            .get("https://userprofile.mina.mi.com/device_profile/v2/conversation")
            .query(&[
                ("source", "dialogu"),
                ("hardware", hardware),
                ("timestamp", ts.as_str()),
                ("limit", lim.as_str()),
            ])
            .header("Cookie", mina_cookie(creds, Some(mina_device_id)))
            .send()
            .await
            .map_err(|e| BackendError::Transport(format!("mina conversation poll failed: {e}")))?;

        if resp.status().as_u16() == 401 {
            return Err(BackendError::CommandFailed("401 unauthorized".into()));
        }
        let json: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| BackendError::Transport(format!("decode conversation json: {e}")))?;
        let data_str = match json.get("data").and_then(|v| v.as_str()) {
            Some(s) if !s.is_empty() => s,
            _ => return Ok(Vec::new()),
        };
        let inner: serde_json::Value = serde_json::from_str(data_str)
            .map_err(|e| BackendError::Transport(format!("decode inner conversation json: {e}")))?;
        let mut records = Vec::new();
        if let Some(arr) = inner.get("records").and_then(|v| v.as_array()) {
            for rec in arr {
                let t = rec.get("time").and_then(|v| v.as_u64()).unwrap_or(0);
                let q = rec
                    .get("query")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if t > 0 && !q.is_empty() {
                    records.push((t, q));
                }
            }
        }
        // Sort ascending by timestamp so callers process older -> newer
        records.sort_by_key(|(t, _)| *t);
        Ok(records)
    }
}

/// Cloud-only `SpeakerBackend` communicating with Xiaomi MiNA official APIs (no SSH required).
pub struct XiaomiCloudBackend {
    device_id: String,
    cloud_dev: XiaomiCloudDevice,
    client: Arc<XiaomiCloudClient>,
    creds: Arc<RwLock<XiaomiCloudCredentials>>,
    online: Arc<AtomicBool>,
    playback_status: Arc<RwLock<PlaybackStatus>>,
    volume: Arc<RwLock<Option<u8>>>,
    playback_id: RwLock<Option<String>>,
    last_play_started_at: Arc<RwLock<Option<std::time::Instant>>>,
    shutdown_tx: watch::Sender<bool>,
}

impl XiaomiCloudBackend {
    pub fn spawn(
        device_id: String,
        cloud_dev: XiaomiCloudDevice,
        client: Arc<XiaomiCloudClient>,
        creds: Arc<RwLock<XiaomiCloudCredentials>>,
        event_tx: broadcast::Sender<BackendEvent>,
    ) -> Arc<Self> {
        let initial_online = cloud_dev
            .presence
            .as_deref()
            .map(|p| p.eq_ignore_ascii_case("online"))
            .unwrap_or(false);
        let online = Arc::new(AtomicBool::new(initial_online));
        let playback_status = Arc::new(RwLock::new(PlaybackStatus::Idle));
        let volume = Arc::new(RwLock::new(None));
        let last_play_started_at = Arc::new(RwLock::new(None));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let drv = Arc::new(Self {
            device_id: device_id.clone(),
            cloud_dev: cloud_dev.clone(),
            client: client.clone(),
            creds: creds.clone(),
            online: online.clone(),
            playback_status,
            volume,
            playback_id: RwLock::new(None),
            last_play_started_at,
            shutdown_tx,
        });

        // Emit initial Connected event with cloud speaker capabilities
        let info = drv.build_device_info();
        let _ = event_tx.send(BackendEvent::Connected {
            source: BackendKind::Cloud,
            device_id: device_id.clone(),
            info,
        });
        let _ = event_tx.send(BackendEvent::InputProviderStatus {
            device_id: device_id.clone(),
            requested: "xiaomi_cloud_poll".to_string(),
            active: "xiaomi_cloud_poll".to_string(),
            detail: "Xiaomi MiNA cloud conversation poller".to_string(),
        });

        // Background playback status monitor (active only while Playing so playlists auto-advance)
        {
            let monitor_drv = Arc::clone(&drv);
            let monitor_event_tx = event_tx.clone();
            let mut monitor_shutdown = shutdown_rx.clone();
            tokio::spawn(async move {
                // Initial best-effort status fetch so Web UI displays current speaker volume immediately
                let _ = monitor_drv.playback_ctrl(PlaybackAction::GetStatus).await;
                const PLAYBACK_POLL_INTERVAL: Duration = Duration::from_secs(3);
                const STARTUP_GRACE: Duration = Duration::from_secs(5);
                loop {
                    tokio::select! {
                        _ = monitor_shutdown.changed() => {
                            if *monitor_shutdown.borrow() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(PLAYBACK_POLL_INTERVAL) => {}
                    }
                    if *monitor_shutdown.borrow() {
                        break;
                    }
                    if monitor_drv.playback_status() != PlaybackStatus::Playing {
                        continue;
                    }
                    let within_grace = monitor_drv
                        .last_play_started_at
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .map(|t| t.elapsed() < STARTUP_GRACE)
                        .unwrap_or(false);
                    if within_grace {
                        continue;
                    }

                    let playback_id = monitor_drv.playback_id.read().unwrap().clone();
                    if let Err(err) = monitor_drv.playback_ctrl(PlaybackAction::GetStatus).await {
                        debug!(
                            device_id = %monitor_drv.device_id,
                            error = %err,
                            "cloud playback status poll failed"
                        );
                        continue;
                    }
                    let cur = monitor_drv.playback_status();
                    if cur != PlaybackStatus::Playing {
                        let event = if cur == PlaybackStatus::Idle {
                            PlaybackEvent::Finished
                        } else {
                            PlaybackEvent::StateChanged
                        };
                        info!(
                            device_id = %monitor_drv.device_id,
                            status = ?cur,
                            event = ?event,
                            "cloud playback status transition detected"
                        );
                        let _ = monitor_event_tx.send(BackendEvent::PlaybackState {
                            playback_id,
                            device_id: monitor_drv.device_id.clone(),
                            status: cur,
                            event,
                            position_ms: None,
                            duration_ms: None,
                        });
                    }
                }
            });
        }

        // Background conversation polling loop
        tokio::spawn(async move {
            let mut last_ts_ms = xa_agent_protocol::now_ms();
            let mut consecutive_errors = 0u32;
            let mut poll_ticks = 0u64;
            info!(
                %device_id,
                hardware = %cloud_dev.hardware,
                interval_ms = POLL_INTERVAL.as_millis() as u64,
                "xiaomi cloud conversation poller started"
            );
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                }
                if *shutdown_rx.borrow() {
                    break;
                }

                poll_ticks = poll_ticks.wrapping_add(1);
                let poll_started = std::time::Instant::now();
                let cur_creds = creds.read().unwrap_or_else(|e| e.into_inner()).clone();
                let res = client
                    .fetch_recent_conversations(
                        &cur_creds,
                        &cloud_dev.mina_device_id,
                        &cloud_dev.hardware,
                        2,
                    )
                    .await;

                match res {
                    Ok(records) => {
                        let elapsed_ms = poll_started.elapsed().as_millis() as u64;
                        let rec_count = records.len();
                        let latest_ts = records.last().map(|(ts, _)| *ts).unwrap_or(0);
                        let records_preview = if records.is_empty() {
                            "[]".to_string()
                        } else {
                            let parts: Vec<String> = records
                                .iter()
                                .map(|(ts, q)| {
                                    format!("{ts}:\"{}\"", q.chars().take(40).collect::<String>())
                                })
                                .collect();
                            format!("[{}]", parts.join(", "))
                        };
                        consecutive_errors = 0;
                        let mut new_count = 0usize;
                        for (ts, query) in records {
                            if ts > last_ts_ms {
                                last_ts_ms = ts;
                                new_count += 1;
                                info!(%device_id, hardware = %cloud_dev.hardware, ts, %query, "xiaomi cloud conversation captured");
                                let _ = event_tx.send(BackendEvent::VoiceCommand {
                                    device_id: device_id.clone(),
                                    dialog_id: format!("cloud-{ts}"),
                                    text: query,
                                    voiceprint_name: String::new(),
                                    wake_word: None,
                                    target_skill: None,
                                });
                            }
                        }
                        if new_count == 0 && (poll_ticks == 1 || poll_ticks % 5 == 0) {
                            debug!(
                                %device_id,
                                hardware = %cloud_dev.hardware,
                                records = rec_count,
                                cursor_ts = last_ts_ms,
                                latest_ts,
                                elapsed_ms,
                                content = %records_preview,
                                "xiaomi cloud poll heartbeat (no new utterance)"
                            );
                        }
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if msg.contains("401") {
                            warn!(%device_id, "xiaomi cloud serviceToken expired; refreshing");
                            if let Ok(fresh) = client.refresh_service_token(&cur_creds).await {
                                *creds.write().unwrap_or_else(|e| e.into_inner()) = fresh;
                                continue;
                            }
                        }
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        if consecutive_errors == 1 || consecutive_errors % 5 == 0 {
                            warn!(%device_id, consecutive_errors, error = %err, "xiaomi cloud poll failed");
                        }
                    }
                }
            }
            info!(%device_id, "xiaomi cloud poller stopped");
        });

        drv
    }

    fn build_device_info(&self) -> DeviceInfo {
        DeviceInfo {
            device_id: self.device_id.clone(),
            vendor: "xiaomi".to_string(),
            model: self.cloud_dev.hardware.clone(),
            hostname: self.cloud_dev.name.clone(),

            agent_version: "cloud-api".to_string(),
            speaker_caps: SpeakerCapabilities {
                reopen_mic: false,
                capture_all: false,
                send_udp: false,
                inputs: vec![InputProviderDesc {
                    id: "xiaomi_cloud_poll".to_string(),
                    label: "小米云端识别".to_string(),
                    description: "从小米云端获取语音指令，小爱可能先于技能回答。".to_string(),
                    kind: InputKind::Transcript,
                    diagram_svg: Some(XIAOMI_CLOUD_POLL_SVG.to_string()),
                }],
                outputs: vec![OutputCapability::NativeTts, OutputCapability::MediaUrl],
            },
            sn: if self.cloud_dev.serial_number.is_empty() {
                None
            } else {
                Some(self.cloud_dev.serial_number.clone())
            },
            firmware_version: self.cloud_dev.rom_version.clone(),
            mic_muted: None,
        }
    }

    async fn ubus_with_refresh(
        &self,
        path: &str,
        method: &str,
        message: serde_json::Value,
    ) -> BackendResult<serde_json::Value> {
        let cur = self.creds.read().unwrap_or_else(|e| e.into_inner()).clone();
        match self
            .client
            .ubus_call(&cur, &self.cloud_dev.mina_device_id, path, method, &message)
            .await
        {
            Ok(v) => Ok(v),
            Err(err) if err.to_string().contains("401") => {
                let fresh = self.client.refresh_service_token(&cur).await?;
                *self.creds.write().unwrap_or_else(|e| e.into_inner()) = fresh.clone();
                self.client
                    .ubus_call(
                        &fresh,
                        &self.cloud_dev.mina_device_id,
                        path,
                        method,
                        &message,
                    )
                    .await
            }
            Err(err) => Err(err),
        }
    }
}

#[async_trait]
impl SpeakerBackend for XiaomiCloudBackend {
    fn device_id(&self) -> &str {
        &self.device_id
    }

    fn mode(&self) -> BackendKind {
        BackendKind::Cloud
    }

    fn is_online(&self) -> bool {
        self.online.load(Ordering::Acquire)
    }

    fn device_info(&self) -> Option<DeviceInfo> {
        Some(self.build_device_info())
    }

    fn playback_status(&self) -> PlaybackStatus {
        *self
            .playback_status
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn volume(&self) -> Option<u8> {
        *self.volume.read().unwrap_or_else(|e| e.into_inner())
    }

    async fn speak(&self, cmd: SpeakCmd) -> BackendResult<()> {
        let preview: String = cmd.text.chars().take(80).collect();
        info!(
            device_id = %self.device_id,
            hardware = %self.cloud_dev.hardware,
            interrupt_first = cmd.interrupt_first,
            text = %preview,
            "cloud backend sending speak via MiNA"
        );
        if cmd.interrupt_first {
            let _ = self
                .ubus_with_refresh(
                    "mediaplayer",
                    "player_play_operation",
                    serde_json::json!({ "action": "stop", "media": "app_ios" }),
                )
                .await;
            *self
                .playback_status
                .write()
                .unwrap_or_else(|e| e.into_inner()) = PlaybackStatus::Idle;
        }
        let resp = self
            .ubus_with_refresh(
                "mibrain",
                "text_to_speech",
                serde_json::json!({ "text": cmd.text }),
            )
            .await?;
        let resp_data = resp.get("data").cloned().unwrap_or(serde_json::Value::Null);
        info!(
            device_id = %self.device_id,
            hardware = %self.cloud_dev.hardware,
            mina_data = %resp_data,
            "cloud backend MiNA speak response"
        );
        Ok(())
    }

    async fn play_url(&self, cmd: PlayUrlCmd) -> BackendResult<()> {
        *self.playback_id.write().unwrap() = cmd.meta.playback_id.clone();
        if let Some(seek_ms) = cmd.seek_ms.filter(|&ms| ms > 0) {
            debug!(
                device_id = %self.device_id,
                seek_ms,
                "cloud backend does not support remote seek_position; playing from start"
            );
        }
        const USE_PLAY_MUSIC_API: &[&str] = &[
            "LX04", "LX05", "L05B", "L05C", "L06", "L06A", "X08A", "X10A", "X08C", "X08E", "X8F",
            "X4B", "OH2", "OH2P", "X6A",
        ];
        let hw = self.cloud_dev.hardware.to_ascii_uppercase();
        let use_music_api = USE_PLAY_MUSIC_API.contains(&hw.as_str());
        let safe_url = redact_cloud_url(&cmd.url);

        let resp = if use_music_api {
            let audio_id = "1582971365183456177";
            let music = serde_json::json!({
                "payload": {
                    "audio_type": "",
                    "audio_items": [{
                        "item_id": {
                            "audio_id": audio_id,
                            "cp": {
                                "album_id": "-1",
                                "episode_index": 0,
                                "id": "355454500",
                                "name": "xiaowei",
                            },
                        },
                        "stream": { "url": cmd.url },
                    }],
                    "list_params": {
                        "listId": "-1",
                        "loadmore_offset": 0,
                        "origin": "xiaowei",
                        "type": "MUSIC",
                    },
                },
                "play_behavior": "REPLACE_ALL",
            });
            let music_str = serde_json::to_string(&music)
                .map_err(|e| BackendError::CommandFailed(e.to_string()))?;
            info!(
                device_id = %self.device_id,
                hardware = %hw,
                method = "player_play_music",
                url = %safe_url,
                "cloud backend sending play_url via MiNA"
            );
            self.ubus_with_refresh(
                "mediaplayer",
                "player_play_music",
                serde_json::json!({
                    "startaudioid": audio_id,
                    "music": music_str,
                }),
            )
            .await?
        } else {
            info!(
                device_id = %self.device_id,
                hardware = %hw,
                method = "player_play_url",
                url = %safe_url,
                "cloud backend sending play_url via MiNA"
            );
            self.ubus_with_refresh(
                "mediaplayer",
                "player_play_url",
                serde_json::json!({
                    "url": cmd.url,
                    "type": 2,
                    "media": "app_ios",
                }),
            )
            .await?
        };

        let resp_data = resp.get("data").cloned().unwrap_or(serde_json::Value::Null);
        info!(
            device_id = %self.device_id,
            hardware = %hw,
            mina_data = %resp_data,
            "cloud backend MiNA play_url response"
        );
        *self
            .playback_status
            .write()
            .unwrap_or_else(|e| e.into_inner()) = PlaybackStatus::Playing;
        *self
            .last_play_started_at
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
        Ok(())
    }

    async fn interrupt(
        &self,
        _dialog_id: Option<String>,
        _mode: InterruptMode,
    ) -> BackendResult<()> {
        self.ubus_with_refresh(
            "mediaplayer",
            "player_play_operation",
            serde_json::json!({ "action": "stop", "media": "app_ios" }),
        )
        .await?;
        *self
            .playback_status
            .write()
            .unwrap_or_else(|e| e.into_inner()) = PlaybackStatus::Idle;
        Ok(())
    }

    async fn playback_ctrl(&self, action: PlaybackAction) -> BackendResult<()> {
        match action {
            PlaybackAction::Play => {
                self.ubus_with_refresh(
                    "mediaplayer",
                    "player_play_operation",
                    serde_json::json!({ "action": "play", "media": "app_ios" }),
                )
                .await?;
                *self
                    .playback_status
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = PlaybackStatus::Playing;
                *self
                    .last_play_started_at
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
            }
            PlaybackAction::Pause => {
                self.ubus_with_refresh(
                    "mediaplayer",
                    "player_play_operation",
                    serde_json::json!({ "action": "pause", "media": "app_ios" }),
                )
                .await?;
                *self
                    .playback_status
                    .write()
                    .unwrap_or_else(|e| e.into_inner()) = PlaybackStatus::Paused;
            }
            PlaybackAction::GetStatus => {
                let res = self
                    .ubus_with_refresh(
                        "mediaplayer",
                        "player_get_play_status",
                        serde_json::json!({}),
                    )
                    .await?;
                if let Some(info_str) = res
                    .get("data")
                    .and_then(|d| d.get("info"))
                    .and_then(|v| v.as_str())
                {
                    if let Ok(info) = serde_json::from_str::<serde_json::Value>(info_str) {
                        let st = match info.get("status").and_then(|v| v.as_i64()).unwrap_or(0) {
                            1 => PlaybackStatus::Playing,
                            2 => PlaybackStatus::Paused,
                            _ => PlaybackStatus::Idle,
                        };
                        *self
                            .playback_status
                            .write()
                            .unwrap_or_else(|e| e.into_inner()) = st;
                        if let Some(vol) = info
                            .get("volume")
                            .and_then(|v| v.as_u64())
                            .map(|v| v.min(100) as u8)
                        {
                            *self.volume.write().unwrap_or_else(|e| e.into_inner()) = Some(vol);
                        }
                    }
                }
            }
            PlaybackAction::SetVolume { volume } => {
                let vol = volume.min(100);
                self.ubus_with_refresh(
                    "mediaplayer",
                    "player_set_volume",
                    serde_json::json!({ "volume": vol, "media": "app_ios" }),
                )
                .await?;
                *self.volume.write().unwrap_or_else(|e| e.into_inner()) = Some(vol);
                info!(device_id = %self.device_id, volume = vol, "cloud backend set speaker volume");
            }
        }
        Ok(())
    }

    async fn open_pcm_stream(&self, _params: PcmStreamParams) -> BackendResult<PcmStreamHandle> {
        Err(BackendError::Unsupported(
            "real-time PCM stream is only supported in agent mode".into(),
        ))
    }

    fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        self.online.store(false, Ordering::Release);
    }
}

// ============================================================================
// Helpers: Xiaomi JSON prefix, Cookie extraction, URL encoding, SHA-1 & Base64
// ============================================================================

fn parse_xiaomi_json(raw: &str) -> BackendResult<serde_json::Value> {
    let trimmed = raw.trim();
    let body = trimmed.strip_prefix("&&&START&&&").unwrap_or(trimmed);
    serde_json::from_str(body)
        .map_err(|e| BackendError::Transport(format!("parse xiaomi json failed: {e}")))
}

fn json_value_to_string(v: Option<&serde_json::Value>) -> Option<String> {
    match v? {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn mina_cookie(creds: &XiaomiCloudCredentials, mina_device_id: Option<&str>) -> String {
    match mina_device_id {
        Some(did) => format!(
            "userId={}; serviceToken={}; deviceId={}",
            creds.user_id, creds.service_token, did
        ),
        None => format!(
            "userId={}; serviceToken={}",
            creds.user_id, creds.service_token
        ),
    }
}

fn extract_cookie_value(set_cookie_header: &str, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    let first = set_cookie_header.split(';').next()?.trim();
    first.strip_prefix(&prefix).map(|v| v.to_string())
}

fn redact_cloud_url(url: &str) -> String {
    if url.contains("/audio/reply/") {
        return "[audio relay]".into();
    }
    let Some((base, query)) = url.split_once('?') else {
        return url.to_string();
    };
    let masked: Vec<String> = query
        .split('&')
        .map(|pair| {
            if let Some((k, _)) = pair.split_once('=') {
                let kl = k.to_ascii_lowercase();
                if matches!(
                    kl.as_str(),
                    "api_key" | "x-plex-token" | "p" | "token" | "t"
                ) {
                    return format!("{k}=***");
                }
            }
            pair.to_string()
        })
        .collect();
    format!("{base}?{}", masked.join("&"))
}

fn random_request_id() -> String {
    let id = Uuid::new_v4().simple().to_string();
    format!("app_ios_{}", &id[..20])
}

fn random_client_device_id() -> String {
    let id = Uuid::new_v4().simple().to_string().to_uppercase();
    id[..16].to_string()
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}

pub(crate) fn compute_client_sign(nonce: &str, ssecurity: &str) -> String {
    let payload = format!("nonce={nonce}&{ssecurity}");
    let digest = sha1_bytes(payload.as_bytes());
    base64_encode(&digest)
}

fn sha1_bytes(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_rfc3174_sha1_and_client_sign() {
        // Known SHA-1("abc") = a9993e364706816aba3e25717850c26c9cd0d89d
        let digest = sha1_bytes(b"abc");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "a9993e364706816aba3e25717850c26c9cd0d89d");

        let sign = compute_client_sign("12345", "secret==");
        assert!(!sign.is_empty());
        assert_eq!(sign.len(), 28); // 20 bytes base64 = 28 chars
    }

    #[test]
    fn canonical_device_id_matches_xa_agent_format() {
        let dev = XiaomiCloudDevice {
            mina_device_id: "uuid-123".into(),
            serial_number: "25951/A9ZH56770".into(),
            name: "客厅小爱".into(),
            hardware: "LX06".into(),
            miot_did: Some("123456".into()),
            mac: None,
            rom_version: Some("1.94.13".into()),
            presence: Some("online".into()),
        };
        assert_eq!(dev.canonical_device_id(), "lx06-a9zh56770");
    }

    #[test]
    fn parses_xiaomi_prefixed_json_and_cookie() {
        let v = parse_xiaomi_json("&&&START&&&{\"code\":0,\"userId\":12345}").unwrap();
        assert_eq!(v["code"].as_i64(), Some(0));
        assert_eq!(json_value_to_string(v.get("userId")), Some("12345".into()));

        let tok = extract_cookie_value("serviceToken=abc+123==; Path=/; HttpOnly", "serviceToken");
        assert_eq!(tok.as_deref(), Some("abc+123=="));
    }
}
