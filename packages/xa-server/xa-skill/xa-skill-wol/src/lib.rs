use std::sync::{Arc, RwLock};

use anyhow::Result;
use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tracing::info;
use xa_protocol::skill::{CoreWolRequest, VoiceInvokeRequest, VoiceInvokeResponse};
use xa_skill_sdk::{SkillContext, SkillHandler, SkillRuntime};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct WolConfig {
    #[serde(default)]
    hosts: Vec<WolHost>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WolHost {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub mac: String,
    #[serde(default = "default_broadcast")]
    pub broadcast: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Optional explicit speaker device_id to delegate WoL through, or `"server"` for direct send.
    #[serde(default)]
    pub via_device_id: Option<String>,
    /// If true and `via_device_id` is unset, delegate WoL to the speaker that heard the voice command.
    #[serde(default)]
    pub use_source_speaker: bool,
}

fn default_broadcast() -> String {
    "255.255.255.255".to_string()
}

fn default_port() -> u16 {
    9
}

struct WolSkill {
    config: Arc<RwLock<WolConfig>>,
}

impl WolSkill {
    fn new() -> Self {
        Self {
            config: Arc::new(RwLock::new(WolConfig::default())),
        }
    }

    fn find_matching_host(&self, text: &str) -> Option<WolHost> {
        let lower = text.to_lowercase();
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        for host in &cfg.hosts {
            if !host.name.is_empty() && lower.contains(&host.name.to_lowercase()) {
                return Some(host.clone());
            }
            for alias in &host.aliases {
                if !alias.is_empty() && lower.contains(&alias.to_lowercase()) {
                    return Some(host.clone());
                }
            }
        }
        None
    }
}

#[async_trait]
impl SkillHandler for WolSkill {
    async fn on_config_reload(&self, ctx: &SkillContext) -> Result<()> {
        let loaded: WolConfig = ctx.load_config()?;
        let count = loaded.hosts.len();
        {
            let mut guard = self.config.write().unwrap_or_else(|e| e.into_inner());
            *guard = loaded;
        }
        info!(hosts = count, "wol skill config loaded");
        Ok(())
    }

    async fn on_voice(
        &self,
        ctx: &SkillContext,
        req: VoiceInvokeRequest,
    ) -> Result<VoiceInvokeResponse> {
        let Some(host) = self.find_matching_host(&req.text) else {
            return Ok(VoiceInvokeResponse {
                handled: false,
                reply: None,
            });
        };

        let via = host.via_device_id.clone().or_else(|| {
            if host.use_source_speaker {
                Some(req.device_id.clone())
            } else {
                Some("server".to_string())
            }
        });
        let path_dev = via.as_deref().unwrap_or("server");

        ctx.core
            .send_wol(
                path_dev,
                &CoreWolRequest {
                    mac: host.mac.clone(),
                    broadcast: host.broadcast.clone(),
                    port: host.port,
                    via_device_id: via.clone(),
                },
            )
            .await?;

        info!(
            host = %host.name,
            mac = %host.mac,
            via = ?via,
            "woke host via voice command"
        );

        Ok(VoiceInvokeResponse {
            handled: true,
            reply: Some(format!("已向{}发送唤醒信号", host.name)),
        })
    }

    fn api_router(&self, ctx: SkillContext) -> Option<Router> {
        let state = ApiState {
            config: self.config.clone(),
            ctx,
        };
        Some(
            Router::new()
                .route("/hosts", get(api_list_hosts))
                .route("/config", get(api_get_config).put(api_put_config))
                .route("/wake/{name}", post(api_wake_host))
                .with_state(state),
        )
    }
}

#[derive(Clone)]
struct ApiState {
    config: Arc<RwLock<WolConfig>>,
    ctx: SkillContext,
}

async fn api_list_hosts(State(state): State<ApiState>) -> impl IntoResponse {
    let hosts = state
        .config
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .hosts
        .clone();
    Json(serde_json::json!({ "hosts": hosts }))
}

async fn api_get_config(State(state): State<ApiState>) -> impl IntoResponse {
    let cfg = state
        .config
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    Json(cfg)
}

async fn api_put_config(
    State(state): State<ApiState>,
    Json(cfg): Json<WolConfig>,
) -> impl IntoResponse {
    if let Err(err) = state.ctx.save_config(&cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    let count = cfg.hosts.len();
    {
        let mut guard = state.config.write().unwrap_or_else(|e| e.into_inner());
        *guard = cfg.clone();
    }
    info!(hosts = count, "wol skill config updated via panel");
    Json(cfg).into_response()
}

#[derive(Debug, Deserialize, Default)]
struct WakeBody {
    #[serde(default)]
    via_device_id: Option<String>,
}

async fn api_wake_host(
    State(state): State<ApiState>,
    Path(name): Path<String>,
    body: Option<Json<WakeBody>>,
) -> impl IntoResponse {
    let lower = name.to_lowercase();
    let host = {
        let cfg = state.config.read().unwrap_or_else(|e| e.into_inner());
        cfg.hosts
            .iter()
            .find(|h| {
                h.name.to_lowercase() == lower
                    || h.aliases.iter().any(|a| a.to_lowercase() == lower)
            })
            .cloned()
    };

    let Some(host) = host else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("host `{name}` not found") })),
        )
            .into_response();
    };

    let via = body
        .and_then(|b| b.0.via_device_id)
        .or_else(|| host.via_device_id.clone())
        .or_else(|| Some("server".to_string()));
    let path_dev = via.as_deref().unwrap_or("server");

    match state
        .ctx
        .core
        .send_wol(
            path_dev,
            &CoreWolRequest {
                mac: host.mac.clone(),
                broadcast: host.broadcast.clone(),
                port: host.port,
                via_device_id: via.clone(),
            },
        )
        .await
    {
        Ok(()) => Json(serde_json::json!({
            "ok": true,
            "host": host.name,
            "mac": host.mac,
            "via": via,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

pub async fn run() -> Result<()> {
    SkillRuntime::run(WolSkill::new()).await
}
