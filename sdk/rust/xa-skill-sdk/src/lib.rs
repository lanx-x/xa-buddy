use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::net::TcpListener;
/// Use `xa_skill_sdk::tracing::info!(event_name = "my_skill.ready", "Ready")`.
pub use tracing;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
/// Propagate the current invocation's log fields into a separately spawned task.
pub use xa_log::inherit as with_log_context;
pub use xa_skill_protocol::*;

/// Environment configuration injected by `xa-server` into every Skill subprocess.
#[derive(Debug, Clone)]
pub struct SkillEnv {
    pub skill_id: String,
    pub listen_addr: String,
    pub core_api_url: String,
    pub skill_secret: String,
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
}

impl SkillEnv {
    pub fn from_env() -> Result<Self> {
        let skill_id = required_env(env_vars::SKILL_ID)?;
        let listen_addr = required_env(env_vars::SKILL_LISTEN_ADDR)?;
        let core_api_url = required_env(env_vars::CORE_API_URL)?
            .trim_end_matches('/')
            .to_string();
        let skill_secret = required_env(env_vars::SKILL_SECRET)?;
        let data_dir = PathBuf::from(required_env(env_vars::DATA_DIR)?);
        let config_path = PathBuf::from(required_env(env_vars::CONFIG_PATH)?);

        Ok(Self {
            skill_id,
            listen_addr,
            core_api_url,
            skill_secret,
            data_dir,
            config_path,
        })
    }
}

fn required_env(key: &str) -> Result<String> {
    std::env::var(key).with_context(|| format!("missing required environment variable `{key}`"))
}

/// Client for calling `xa-server` internal capability APIs (`/internal/v1/*`).
#[derive(Clone)]
pub struct CoreClient {
    base_url: String,
    secret: String,
    http: reqwest::Client,
}

#[derive(Debug)]
pub struct DndActive;
impl std::fmt::Display for DndActive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("dnd_active")
    }
}
impl std::error::Error for DndActive {}
impl CoreClient {
    pub fn new(base_url: impl Into<String>, secret: impl Into<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .context("failed to build CoreClient HTTP client")?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            secret: secret.into(),
            http,
        })
    }

    fn auth_header(&self) -> String {
        format!("Bearer {}", self.secret)
    }

    pub async fn list_devices(&self) -> Result<Vec<CoreDeviceSummary>> {
        let url = format!("{}/devices", self.base_url);
        let resp = self
            .http
            .get(&url)
            .header("authorization", self.auth_header())
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Core list_devices failed ({status}): {body}");
        }
        resp.json().await.context("decode list_devices response")
    }

    pub async fn submit(
        &self,
        device_id: &str,
        action: VoiceAction,
        panel: Option<String>,
    ) -> Result<ActionResult> {
        let mut request = self
            .http
            .post(format!("{}/actions", self.base_url))
            .header("authorization", self.auth_header())
            .json(&ActionRequest {
                device_id: device_id.into(),
                action,
            });
        if let Some(panel) = panel {
            request = request.header("x-xa-panel", panel);
        }
        let response = request.send().await?;
        if response.status() == StatusCode::CONFLICT {
            return Err(DndActive.into());
        }
        if !response.status().is_success() {
            bail!(
                "action rejected ({}): {}",
                response.status(),
                response.text().await?
            )
        }
        Ok(response.json().await?)
    }

    pub async fn update_dynamic_triggers(&self, req: &CoreDynamicTriggersRequest) -> Result<()> {
        let url = format!("{}/triggers", self.base_url);
        info!(
            keywords = req.keywords.len(),
            regex = req.regex.len(),
            "core.update_dynamic_triggers"
        );
        let resp = self
            .http
            .put(&url)
            .header("authorization", self.auth_header())
            .json(req)
            .send()
            .await
            .with_context(|| format!("PUT {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            warn!(%status, body = %body, "core.update_dynamic_triggers failed");
            bail!("Core update_dynamic_triggers failed ({status}): {body}");
        }
        Ok(())
    }
}

// Panel credentials are scoped to the incoming HTTP handler.
tokio::task_local! {static PANEL: String;}
struct Plan {
    device: std::sync::OnceLock<String>,
    media_session: String,
    steps: std::sync::Mutex<Vec<VoiceAction>>,
}
#[derive(Clone)]
pub struct SkillContext {
    plan: Option<Arc<Plan>>,
    pub env: SkillEnv,
    pub core: CoreClient,
}

impl SkillContext {
    fn for_call(&self, device: &str, session: &str) -> Self {
        self.callback(Some(device), session)
    }
    fn callback(&self, device: Option<&str>, session: &str) -> Self {
        Self {
            plan: Some(Arc::new(Plan {
                device: device
                    .map(|id| std::sync::OnceLock::from(id.to_owned()))
                    .unwrap_or_default(),
                media_session: session.into(),
                steps: Default::default(),
            })),
            ..self.clone()
        }
    }
    /// In /invoke callbacks this appends to the HTTP response. The first cron
    /// action selects the target for the whole response. Outside callbacks this submits directly.
    pub async fn action(&self, device: &str, action: VoiceAction) -> Result<ActionResult> {
        if let Some(plan) = &self.plan {
            anyhow::ensure!(
                !device.trim().is_empty()
                    && plan.device.get_or_init(|| device.to_owned()) == device,
                "cannot target another speaker during a callback"
            );
            let media = matches!(action, VoiceAction::PlayMedia { .. });
            let mut steps = plan.steps.lock().unwrap();
            anyhow::ensure!(steps.len() < 16, "too many actions");
            steps.push(action);
            Ok(ActionResult {
                media_session_id: media.then(|| plan.media_session.clone()),
            })
        } else {
            self.core
                .submit(device, action, PANEL.try_with(Clone::clone).ok())
                .await
        }
    }
    fn steps(&self) -> Vec<VoiceAction> {
        self.plan
            .as_ref()
            .map(|p| std::mem::take(&mut *p.steps.lock().unwrap()))
            .unwrap_or_default()
    }
    pub fn load_config<T: DeserializeOwned + Default>(&self) -> Result<T> {
        if !self.env.config_path.exists() {
            return Ok(T::default());
        }
        let raw = std::fs::read_to_string(&self.env.config_path)
            .with_context(|| format!("failed to read config {:?}", self.env.config_path))?;
        if raw.trim().is_empty() {
            return Ok(T::default());
        }
        serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse JSON config {:?}", self.env.config_path))
    }

    pub fn save_config<T: Serialize>(&self, cfg: &T) -> Result<()> {
        if let Some(parent) = self.env.config_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(cfg)?;
        let tmp = self
            .env
            .config_path
            .with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &self.env.config_path)?;
        Ok(())
    }
}

#[async_trait]
pub trait SkillHandler: Send + Sync + 'static {
    async fn on_voice(
        &self,
        _ctx: &SkillContext,
        _req: VoiceInvokeRequest,
    ) -> Result<VoiceInvokeResponse> {
        Ok(VoiceInvokeResponse {
            handled: false,
            ..Default::default()
        })
    }

    async fn on_event(&self, _ctx: &SkillContext, _req: EventInvokeRequest) -> Result<()> {
        Ok(())
    }

    /// Targeted Media Session v2 callback (`POST /invoke/media`) delivered ONLY when this skill
    /// holds (or just lost) global media focus on a device.
    async fn on_media_event(&self, _ctx: &SkillContext, _req: MediaEventRequest) -> Result<()> {
        Ok(())
    }

    async fn on_cron(&self, _ctx: &SkillContext, _req: CronInvokeRequest) -> Result<()> {
        Ok(())
    }

    async fn on_config_reload(&self, _ctx: &SkillContext) -> Result<()> {
        Ok(())
    }

    /// Optional dynamic keywords/regexes reported to Core for edge preemption & wake-word hotwords
    /// (e.g., outbound webhook rules configured at runtime outside `skill.toml`).
    fn dynamic_triggers(&self) -> Option<CoreDynamicTriggersRequest> {
        None
    }

    /// Local audio sources mounted under /audio, outside the public /api proxy.
    fn audio_router(&self, _ctx: SkillContext) -> Option<Router> {
        None
    }

    /// Optional skill-specific HTTP router mounted under `/api` (proxied from `/skills/<id>/api/*`).
    fn api_router(&self, _ctx: SkillContext) -> Option<Router> {
        None
    }
}

struct RuntimeState<H: SkillHandler> {
    handler: Arc<H>,
    ctx: SkillContext,
}

impl<H: SkillHandler> Clone for RuntimeState<H> {
    fn clone(&self) -> Self {
        Self {
            handler: Arc::clone(&self.handler),
            ctx: self.ctx.clone(),
        }
    }
}

pub struct SkillRuntime;

impl SkillRuntime {
    pub fn init_tracing() {
        use tracing_subscriber::prelude::*;
        let _ = tracing_subscriber::registry()
            .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
            .with(xa_log::LogLayer(|record: xa_log::Record| record.print()))
            .try_init();
    }

    pub async fn run<H: SkillHandler>(handler: H) -> Result<()> {
        Self::init_tracing();
        let env = SkillEnv::from_env()?;
        std::fs::create_dir_all(&env.data_dir)
            .with_context(|| format!("create skill data dir {:?}", env.data_dir))?;

        let core = CoreClient::new(&env.core_api_url, &env.skill_secret)?;
        let ctx = SkillContext {
            plan: None,
            env: env.clone(),
            core,
        };
        let handler = Arc::new(handler);

        // Trigger initial config load; fail startup if config is invalid so skills never fail open.
        handler
            .on_config_reload(&ctx)
            .await
            .with_context(|| format!("initial config load failed for skill `{}`", env.skill_id))?;

        let mut app = Router::new()
            .route("/health", get(handle_health::<H>))
            .route("/invoke/voice", post(handle_voice::<H>))
            .route("/invoke/event", post(handle_event::<H>))
            .route("/invoke/media", post(handle_media_event::<H>))
            .route("/invoke/cron", post(handle_cron::<H>))
            .route("/config/reload", post(handle_config_reload::<H>))
            .with_state(RuntimeState {
                handler: handler.clone(),
                ctx: ctx.clone(),
            });

        if let Some(audio) = handler.audio_router(ctx.clone()) {
            let secret = env.skill_secret.clone();
            app = app.nest(
                "/audio",
                audio.layer(axum::middleware::from_fn(
                    move |req: axum::extract::Request, next: axum::middleware::Next| {
                        let ok = check_core_auth(req.headers(), &secret);
                        async move {
                            if ok {
                                next.run(req).await
                            } else {
                                StatusCode::UNAUTHORIZED.into_response()
                            }
                        }
                    },
                )),
            );
        }
        if let Some(api) = handler.api_router(ctx.clone()) {
            app = app.nest("/api", api.layer(axum::middleware::from_fn(panel_context)));
        }

        let listener = TcpListener::bind(&env.listen_addr)
            .await
            .with_context(|| format!("failed to bind skill listener on {}", env.listen_addr))?;

        info!(
            skill_id = %env.skill_id,
            addr = %env.listen_addr,
            "skill subprocess started"
        );

        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await
            .context("skill HTTP server exited with error")?;

        info!(skill_id = %env.skill_id, "skill subprocess stopped cleanly");
        Ok(())
    }
}

async fn panel_context(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if let Some(token) = req.headers().get("x-xa-panel").cloned() {
        return PANEL
            .scope(token.to_str().unwrap_or_default().into(), next.run(req))
            .await;
    }
    next.run(req).await
}

fn check_core_auth(headers: &HeaderMap, expected_secret: &str) -> bool {
    let Some(val) = headers.get("authorization").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(token) = val.strip_prefix("Bearer ") else {
        return false;
    };
    constant_time_eq(token.as_bytes(), expected_secret.as_bytes())
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn handle_health<H: SkillHandler>(State(state): State<RuntimeState<H>>) -> impl IntoResponse {
    let mut body = serde_json::json!({
        "status": "ok",
        "skill_id": state.ctx.env.skill_id,
    });
    if let Some(dynamic) = state.handler.dynamic_triggers() {
        body["dynamic_triggers"] = serde_json::to_value(dynamic).unwrap_or_default();
    }
    Json(body)
}

async fn handle_voice<H: SkillHandler>(
    State(state): State<RuntimeState<H>>,
    headers: HeaderMap,
    Json(req): Json<VoiceInvokeRequest>,
) -> impl IntoResponse {
    if !check_core_auth(&headers, &state.ctx.env.skill_secret) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    let reservation = headers
        .get("x-xa-media-session")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let ctx = state.ctx.for_call(&req.device_id, reservation);
    let started = std::time::Instant::now();
    let device_id = req.device_id.clone();
    let dialog_id = req.dialog_id.clone();
    let mut ids = xa_log::Fields::new();
    if let Some(backend) = &req.backend {
        ids.insert("backend".into(), backend.as_str().into());
    }
    ids.insert("session_id".into(), req.session_id.clone().into());
    ids.insert("device_id".into(), device_id.clone().into());
    ids.insert("dialog_id".into(), dialog_id.into());
    xa_log::scope(ids, async move {
        tracing::debug!(event_name = "skill.voice.received", "收到语音请求");
        match state.handler.on_voice(&ctx, req).await {
            Ok(mut resp) => {
                let mut actions = ctx.steps();
                actions.append(&mut resp.actions);
                resp.actions = actions;
                let elapsed_ms = started.elapsed().as_millis() as u64;
                tracing::debug!(
                    event_name = "skill.voice.returned",
                    handled = resp.handled,
                    elapsed_ms,
                    "语音请求处理结束"
                );
                (StatusCode::OK, Json(resp)).into_response()
            }
            Err(err) => {
                warn!(skill = %state.ctx.env.skill_id, %device_id, error = %err, "on_voice failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": err.to_string()})),
                )
                    .into_response()
            }
        }
    })
    .await
}

async fn handle_event<H: SkillHandler>(
    State(state): State<RuntimeState<H>>,
    headers: HeaderMap,
    Json(req): Json<EventInvokeRequest>,
) -> impl IntoResponse {
    if !check_core_auth(&headers, &state.ctx.env.skill_secret) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    tracing::debug!(device_id = %req.device_id, event = ?req.event, status = ?req.status, "on_event received");
    let reservation = headers
        .get("x-xa-media-session")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let ctx = state.ctx.callback(Some(&req.device_id), reservation);
    match state.handler.on_event(&ctx, req).await {
        Ok(()) => Json(EventInvokeResponse {
            actions: ctx.steps(),
        })
        .into_response(),
        Err(err) => {
            warn!(skill = %state.ctx.env.skill_id, error = %err, "on_event failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn handle_media_event<H: SkillHandler>(
    State(state): State<RuntimeState<H>>,
    headers: HeaderMap,
    Json(req): Json<MediaEventRequest>,
) -> impl IntoResponse {
    if !check_core_auth(&headers, &state.ctx.env.skill_secret) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    info!(
        device_id = %req.device_id,
        media_session_id = %req.session_id,
        kind = ?req.kind,
        "on_media_event received"
    );
    let mut ids = xa_log::Fields::new();
    ids.insert("device_id".into(), req.device_id.clone().into());
    ids.insert("media_session_id".into(), req.session_id.clone().into());
    let ctx = state.ctx.for_call(&req.device_id, &req.session_id);
    match xa_log::scope(ids, state.handler.on_media_event(&ctx, req)).await {
        Ok(()) => Json(serde_json::json!({"actions":ctx.steps()})).into_response(),
        Err(err) => {
            warn!(skill = %state.ctx.env.skill_id, error = %err, "on_media_event failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn handle_cron<H: SkillHandler>(
    State(state): State<RuntimeState<H>>,
    headers: HeaderMap,
    Json(req): Json<CronInvokeRequest>,
) -> impl IntoResponse {
    if !check_core_auth(&headers, &state.ctx.env.skill_secret) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    info!(cron_id = %req.cron_id, triggered_at = %req.triggered_at, "on_cron received");
    let reservation = headers
        .get("x-xa-media-session")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let ctx = state.ctx.callback(None, reservation);
    match state.handler.on_cron(&ctx, req).await {
        Ok(()) => Json(CronInvokeResponse {
            device_id: ctx
                .plan
                .as_ref()
                .and_then(|plan| plan.device.get().cloned()),
            actions: ctx.steps(),
        })
        .into_response(),
        Err(err) => {
            warn!(skill = %state.ctx.env.skill_id, error = %err, "on_cron failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn handle_config_reload<H: SkillHandler>(
    State(state): State<RuntimeState<H>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !check_core_auth(&headers, &state.ctx.env.skill_secret) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthorized"})),
        )
            .into_response();
    }
    info!("on_config_reload triggered");
    let reload = async {
        state.handler.on_config_reload(&state.ctx).await?;
        if let Some(triggers) = state.handler.dynamic_triggers() {
            state.ctx.core.update_dynamic_triggers(&triggers).await?;
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    match reload {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({"ok": true}))).into_response(),
        Err(err) => {
            warn!(skill = %state.ctx.env.skill_id, error = %err, "on_config_reload failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": err.to_string()})),
            )
                .into_response()
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn callback_actions_are_returned_and_bound_to_one_device() {
        let ctx = SkillContext {
            env: SkillEnv {
                skill_id: "fixture".into(),
                skill_secret: "test".into(),
                listen_addr: String::new(),
                core_api_url: String::new(),
                data_dir: PathBuf::new(),
                config_path: PathBuf::new(),
            },
            core: CoreClient::new("http://127.0.0.1:1", "test").unwrap(),
            plan: None,
        };
        for target in [None, Some("speaker")] {
            let call = ctx.callback(target, "ms-test");
            if target.is_some() {
                assert!(call.action("other", VoiceAction::Pause {}).await.is_err());
            }
            call.action("speaker", VoiceAction::Pause {}).await.unwrap();
            assert!(call.action("other", VoiceAction::Stop {}).await.is_err());
            assert_eq!(call.steps(), vec![VoiceAction::Pause {}]);
        }
    }

    #[test]
    fn constant_time_compare() {
        assert!(constant_time_eq(b"secret-123", b"secret-123"));
        assert!(!constant_time_eq(b"secret-123", b"secret-124"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }
}
