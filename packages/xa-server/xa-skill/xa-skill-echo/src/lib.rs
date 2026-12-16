use std::collections::HashSet;
use std::sync::{Arc, RwLock};

use anyhow::Result;
use async_trait::async_trait;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;
use xa_protocol::skill::{CoreDynamicTriggersRequest, VoiceInvokeRequest, VoiceInvokeResponse};
use xa_skill_sdk::{SkillContext, SkillHandler, SkillRuntime};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct EchoConfig {
    #[serde(default)]
    items: Vec<EchoItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EchoItem {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub reply: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Default)]
struct EchoState {
    config: RwLock<EchoConfig>,
}

impl EchoState {
    fn normalize(mut cfg: EchoConfig) -> EchoConfig {
        for item in &mut cfg.items {
            if item.id.trim().is_empty() {
                item.id = format!("echo-{}", &Uuid::new_v4().to_string()[..8]);
            } else {
                item.id = item.id.trim().to_string();
            }
            item.name = item.name.trim().to_string();
            item.reply = item.reply.trim().to_string();
            item.keywords = item
                .keywords
                .iter()
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
                .collect();
        }
        cfg
    }

    fn collect_dynamic_triggers(&self) -> CoreDynamicTriggersRequest {
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        let mut seen = HashSet::new();
        let mut keywords = Vec::new();
        for item in &cfg.items {
            if !item.enabled || item.reply.trim().is_empty() {
                continue;
            }
            for kw in &item.keywords {
                let clean = kw.trim();
                if !clean.is_empty() && seen.insert(clean.to_lowercase()) {
                    keywords.push(clean.to_string());
                }
            }
        }
        CoreDynamicTriggersRequest {
            keywords,
            regex: Vec::new(),
        }
    }

    fn match_item(&self, text: &str) -> Option<EchoItem> {
        let clean = text.trim();
        if clean.is_empty() {
            return None;
        }
        let lower = clean.to_lowercase();
        let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
        for item in &cfg.items {
            if !item.enabled || item.reply.trim().is_empty() {
                continue;
            }
            if item
                .keywords
                .iter()
                .any(|kw| !kw.is_empty() && lower.contains(&kw.to_lowercase()))
            {
                return Some(item.clone());
            }
        }
        None
    }
}

struct EchoSkill {
    state: Arc<EchoState>,
}

#[derive(Clone)]
struct ApiState {
    ctx: SkillContext,
    state: Arc<EchoState>,
}

#[async_trait]
impl SkillHandler for EchoSkill {
    async fn on_config_reload(&self, ctx: &SkillContext) -> Result<()> {
        let loaded: EchoConfig = ctx.load_config()?;
        let cfg = EchoState::normalize(loaded);
        let count = cfg.items.len();
        *self.state.config.write().unwrap_or_else(|e| e.into_inner()) = cfg;
        let triggers = self.state.collect_dynamic_triggers();
        info!(
            items = count,
            dynamic_keywords = triggers.keywords.len(),
            "echo skill config loaded"
        );
        let _ = ctx.core.update_dynamic_triggers(&triggers).await;
        Ok(())
    }

    fn dynamic_triggers(&self) -> Option<CoreDynamicTriggersRequest> {
        Some(self.state.collect_dynamic_triggers())
    }

    async fn on_voice(
        &self,
        _ctx: &SkillContext,
        req: VoiceInvokeRequest,
    ) -> Result<VoiceInvokeResponse> {
        if let Some(item) = self.state.match_item(&req.text) {
            info!(
                item_id = %item.id,
                item_name = %item.name,
                text = %req.text,
                "echo skill matched rule"
            );
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: Some(item.reply),
                ..Default::default()
            });
        }
        Ok(VoiceInvokeResponse {
            handled: false,
            reply: None,
            ..Default::default()
        })
    }

    fn api_router(&self, ctx: SkillContext) -> Option<Router> {
        let api_state = ApiState {
            ctx,
            state: Arc::clone(&self.state),
        };
        Some(
            Router::new()
                .route("/config", get(api_get_config).put(api_put_config))
                .route("/test", post(api_test_match))
                .with_state(api_state),
        )
    }
}

async fn api_get_config(State(api): State<ApiState>) -> impl IntoResponse {
    let cfg = api
        .state
        .config
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    Json(cfg)
}

async fn api_put_config(
    State(api): State<ApiState>,
    Json(raw): Json<EchoConfig>,
) -> impl IntoResponse {
    let cfg = EchoState::normalize(raw);
    for (idx, item) in cfg.items.iter().enumerate() {
        if item.keywords.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("第 {} 条规则至少需要一个关键词", idx + 1)
                })),
            )
                .into_response();
        }
        if item.reply.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("第 {} 条规则的固定回复内容不能为空", idx + 1)
                })),
            )
                .into_response();
        }
    }

    if let Err(err) = api.ctx.save_config(&cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("保存配置失败: {err}") })),
        )
            .into_response();
    }
    let count = cfg.items.len();
    *api.state.config.write().unwrap_or_else(|e| e.into_inner()) = cfg.clone();

    let triggers = api.state.collect_dynamic_triggers();
    if let Err(err) = api.ctx.core.update_dynamic_triggers(&triggers).await {
        warn!(error = %err, "failed to sync echo dynamic triggers to core");
    }
    info!(
        items = count,
        dynamic_keywords = triggers.keywords.len(),
        "echo config updated via panel"
    );
    Json(cfg).into_response()
}

#[derive(Debug, Deserialize)]
struct TestMatchReq {
    text: String,
}

async fn api_test_match(
    State(api): State<ApiState>,
    Json(req): Json<TestMatchReq>,
) -> impl IntoResponse {
    match api.state.match_item(&req.text) {
        Some(item) => Json(serde_json::json!({
            "matched": true,
            "item_id": item.id,
            "item_name": item.name,
            "reply": item.reply,
        })),
        None => Json(serde_json::json!({
            "matched": false,
            "reply": null,
        })),
    }
}

pub async fn run() -> Result<()> {
    let state = Arc::new(EchoState::default());
    SkillRuntime::run(EchoSkill { state }).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_enabled_items_and_collects_dynamic_triggers() {
        let state = EchoState::default();
        let cfg = EchoState::normalize(EchoConfig {
            items: vec![
                EchoItem {
                    id: String::new(),
                    name: "买瓜".into(),
                    keywords: vec!["这瓜保熟吗".into(), "保熟吗".into()],
                    reply: "我开水果摊的，能卖给你生瓜蛋子".into(),
                    enabled: true,
                },
                EchoItem {
                    id: "disabled-item".into(),
                    name: "停用项".into(),
                    keywords: vec!["测试停用".into()],
                    reply: "不应命中".into(),
                    enabled: false,
                },
            ],
        });
        assert!(!cfg.items[0].id.is_empty());
        *state.config.write().unwrap() = cfg;

        let matched = state.match_item("请问这瓜保熟吗").expect("should match");
        assert_eq!(matched.reply, "我开水果摊的，能卖给你生瓜蛋子");
        assert!(state.match_item("测试停用").is_none());

        let triggers = state.collect_dynamic_triggers();
        assert_eq!(triggers.keywords, vec!["这瓜保熟吗", "保熟吗"]);
    }
}
