use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message as WsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::Deserialize;
use tokio::sync::{broadcast, watch};
use tokio_stream::wrappers::BroadcastStream;
use tracing::{info, warn};
use xa_agent_protocol::{PlaybackAction, RoutingMeta};
use xa_backend::{PcmStreamParams, SpeakerBackend};
use xa_skill_protocol::{
    priority, BackendKind, CoreControlAction, CoreControlRequest, CoreDynamicTriggersRequest,
    CoreMediaPlayRequest, CoreMediaStopRequest, CorePlayUrlRequest, CoreSpeakRequest,
    SkillTriggers, UdpDatagram,
};

use crate::config::ServerConfig;
use crate::devices::SpeakerRegistry;
use crate::events::SseEvent;
use crate::playback::PlaybackCoordinator;
use crate::skills::SkillManager;
use crate::speaker::{AudioAction, SpeakerRuntime, TriggerSource};
use crate::store::{DndPolicy, HttpApiConfig, PersistentStore};

#[derive(Clone)]
pub struct AppState {
    pub audio_proxy: crate::audio_proxy::AudioProxy,
    pub config: Arc<ServerConfig>,
    pub store: Arc<PersistentStore>,
    pub devices: Arc<SpeakerRegistry>,
    pub speaker_runtime: Arc<SpeakerRuntime>,

    pub skills: Arc<SkillManager>,

    pub voice_engine: Arc<crate::voice_engine::VoiceEngineBridge>,
    pub xiaomi_cloud: Arc<crate::xiaomi_cloud::XiaomiCloudManager>,
    pub log_hub: crate::log_hub::ServerLogHub,
    pub backend_event_tx: broadcast::Sender<xa_backend::BackendEvent>,
    pub sse_tx: broadcast::Sender<SseEvent>,
    pub shutdown_rx: watch::Receiver<bool>,
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/audio/reply/{token}", get(crate::audio_proxy::relay))
        // Health & Public Management REST API
        .route("/api/v1/health", get(api_health))
        .route(
            "/api/v1/logs",
            get(api_get_server_logs).delete(api_clear_server_logs),
        )
        .route("/api/v1/devices", get(api_list_devices))
        .route("/api/v1/devices/{id}", delete(api_unbind_device))
        .route("/api/v1/devices/{id}/test-tts", post(api_test_tts))
        .route("/api/v1/devices/{id}/control", post(api_device_control))
        .route(
            "/api/v1/devices/{id}/input-provider",
            put(api_put_device_input_provider),
        )
        .route("/api/v1/devices/{id}/mode", put(api_put_device_mode))
        .route("/api/v1/devices/{id}/hidden", put(api_put_device_hidden))
        .route(
            "/api/v1/devices/{id}/update-agent",
            post(api_update_device_agent),
        )
        // Xiaomi Cloud (QR login & MiNA API)
        .route("/api/v1/cloud/xiaomi/status", get(api_xiaomi_cloud_status))
        .route(
            "/api/v1/cloud/xiaomi/qr/start",
            post(api_xiaomi_cloud_qr_start),
        )
        .route(
            "/api/v1/cloud/xiaomi/qr/status",
            get(api_xiaomi_cloud_qr_status),
        )
        .route("/api/v1/cloud/xiaomi/sync", post(api_xiaomi_cloud_sync))
        .route(
            "/api/v1/cloud/xiaomi/unbind",
            delete(api_xiaomi_cloud_unbind),
        )
        // Agent distribution & one-line install script
        .route("/api/v1/agent/install.sh", get(api_agent_install_script))
        .route("/api/v1/agent/info", get(api_agent_info))
        .route(
            "/api/v1/agent/binary",
            get(api_download_agent_binary).post(api_upload_agent_binary),
        )
        .route("/api/v1/skills", get(api_list_skills))
        .route("/api/v1/skills/meta", get(api_skills_meta))
        .route("/api/v1/skills/deploy/info", get(api_skills_deploy_info))
        .route(
            "/api/v1/skills/deploy",
            post(api_deploy_skill_zip).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/api/v1/skills/install",
            post(api_install_skills).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/api/v1/skills/rescan", post(api_rescan_skills))
        .route(
            "/api/v1/skills/{id}/binary",
            put(api_deploy_skill_binary).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/api/v1/skills/{id}/enable", post(api_enable_skill))
        .route("/api/v1/skills/{id}/disable", post(api_disable_skill))
        .route("/api/v1/skills/{id}/restart", post(api_restart_skill))
        .route(
            "/api/v1/skills/{id}/logs",
            get(api_get_skill_logs).delete(api_clear_skill_logs),
        )
        .route(
            "/api/v1/skills/{id}/config",
            get(api_get_skill_config).put(api_put_skill_config),
        )
        .route(
            "/api/v1/skills/{id}/triggers",
            put(api_put_skill_triggers).delete(api_reset_skill_triggers),
        )
        .route("/api/v1/skills/{id}", delete(api_uninstall_skill))
        .route(
            "/api/v1/skill-sources",
            get(api_list_skill_sources).post(api_upsert_skill_source),
        )
        .route(
            "/api/v1/skill-sources/{id}",
            delete(api_delete_skill_source),
        )
        .route(
            "/api/v1/skill-sources/catalog",
            get(api_skill_sources_catalog),
        )
        .route(
            "/api/v1/skill-sources/install",
            post(api_install_remote_skill),
        )
        .route("/api/v1/system/dnd", get(api_get_dnd).put(api_put_dnd))
        .route(
            "/api/v1/system/http-api",
            get(api_get_http_api).put(api_put_http_api),
        )
        .route("/api/v1/push", post(api_http_push))
        .route("/api/v1/speak", post(api_http_push))
        .route("/api/v1/play_url", post(api_http_push))
        .route("/api/v1/system/queue", get(api_get_queue))
        .route(
            "/api/v1/system/voice-engine",
            get(api_get_voice_engine).put(api_put_voice_engine),
        )
        .route("/api/v1/voice/inject", post(api_inject_voice))
        .route("/api/v1/events", get(api_sse_events))
        // Remote xa-agent Reverse WebSocket
        .route("/api/v1/agent/ws", get(api_agent_reverse_ws))
        // Internal Skill -> Core API
        .route("/internal/v1/devices", get(internal_list_devices))
        .route("/internal/v1/triggers", put(internal_update_triggers))
        .route("/internal/v1/media/play", post(internal_media_play))
        .route("/internal/v1/media/stop", post(internal_media_stop))
        .route(
            "/internal/v1/speaker/{device_id}/speak",
            post(internal_speak),
        )
        .route(
            "/internal/v1/speaker/{device_id}/play_url",
            post(internal_play_url),
        )
        .route(
            "/internal/v1/speaker/{device_id}/control",
            post(internal_control),
        )
        .route("/internal/v1/speaker/{device_id}/udp", post(internal_udp))
        .route(
            "/internal/v1/speaker/{device_id}/stream",
            get(internal_pcm_stream),
        )
        // Skill UI static mount, icon asset & API reverse proxy
        .route("/skills/{id}/icon", get(skill_icon_asset))
        .route("/skills/{id}/ui", get(skill_ui_root))
        .route("/skills/{id}/ui/", get(skill_ui_root))
        .route("/skills/{id}/ui/{*path}", get(skill_ui_asset))
        .route("/skills/{id}/api", any(skill_api_proxy_root))
        .route("/skills/{id}/api/{*path}", any(skill_api_proxy))
        .fallback(crate::web::serve_spa)
        .with_state(state)
}

// ============================================================================
// Auth Helpers
// ============================================================================

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

fn extract_admin_cookie(headers: &HeaderMap) -> Option<&str> {
    let cookie_hdr = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookie_hdr.split(';') {
        let trimmed = part.trim();
        if let Some(val) = trimmed.strip_prefix("xa_admin_token=") {
            let v = val.trim();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

fn check_admin_auth(config: &ServerConfig, headers: &HeaderMap) -> Result<(), Response> {
    let Some(expected) = config.admin_token.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let Some(token) = extract_bearer(headers).or_else(|| extract_admin_cookie(headers)) else {
        return Err(json_error(StatusCode::UNAUTHORIZED, "missing admin token"));
    };
    if !constant_time_eq(token.as_bytes(), expected.as_bytes()) {
        return Err(json_error(StatusCode::UNAUTHORIZED, "invalid admin token"));
    }
    Ok(())
}

async fn check_internal_skill_auth(
    skills: &SkillManager,
    headers: &HeaderMap,
) -> Result<String, Response> {
    let Some(token) = extract_bearer(headers) else {
        return Err(json_error(StatusCode::UNAUTHORIZED, "missing skill secret"));
    };
    skills
        .verify_skill_secret(token)
        .await
        .ok_or_else(|| json_error(StatusCode::UNAUTHORIZED, "invalid skill secret"))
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

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": msg.into() }))).into_response()
}

// ============================================================================
// Public REST Handlers
// ============================================================================

async fn api_health(State(state): State<AppState>) -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "ok",
        "server_id": state.config.server_id,
    }))
}

fn speaker_snapshots(state: &AppState) -> Vec<xa_skill_protocol::CoreDeviceSummary> {
    let mut list = state.devices.list_devices();
    for dev in &mut list {
        let h = state.speaker_runtime.speaker(&dev.device_id);
        let snapshot = h.snapshot.borrow();
        dev.turn_id = snapshot.turn_id;
        dev.active_media = h
            .focus
            .as_ref()
            .and_then(|f| f.active_media_summary(&dev.device_id));
        dev.activity = if !dev.online {
            None
        } else if snapshot.active && snapshot.processing {
            Some("answering".into())
        } else if snapshot.processing {
            Some("processing".into())
        } else if h.conversation.active_skill(&dev.device_id).is_some() {
            Some("awaiting_follow_up".into())
        } else if snapshot.active {
            Some("announcing".into())
        } else {
            None
        };
    }
    list
}

async fn api_list_devices(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let list = speaker_snapshots(&state);
    Json(list).into_response()
}

async fn api_unbind_device(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.devices.unbind_device(&id) {
        Ok(true) => {
            state.speaker_runtime.remove(&id).await;
            Json(serde_json::json!({ "deleted": true })).into_response()
        }
        Ok(false) => json_error(StatusCode::NOT_FOUND, format!("device `{id}` not found")),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Deserialize)]
struct SetInputProviderRequest {
    provider_id: String,
    #[serde(default)]
    params: serde_json::Value,
}

async fn api_put_device_input_provider(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SetInputProviderRequest>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let provider_id = req.provider_id.trim().to_string();
    if provider_id.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "provider_id must not be empty");
    }
    if let Err(err) =
        state
            .devices
            .update_input_provider(&id, provider_id.clone(), req.params.clone())
    {
        return json_error(StatusCode::NOT_FOUND, err.to_string());
    }
    if let Some(backend) = state.devices.get_backend(&id) {
        if backend.is_online() {
            if let Err(err) = backend.set_input_provider(provider_id, req.params).await {
                warn!(device_id = %id, error = %err, "failed to push SetInputProvider to online speaker");
            }
            let (keywords, regex) = state.skills.collect_specific_preempt_triggers().await;
            let _ = backend.sync_voice_triggers(keywords, regex).await;
        }
    }
    match state.devices.get_summary(&id) {
        Some(summary) => Json(summary).into_response(),
        None => json_error(StatusCode::NOT_FOUND, format!("device `{id}` not found")),
    }
}

#[derive(Debug, Deserialize)]
struct TestTtsRequest {
    #[serde(default = "default_test_tts")]
    text: String,
    #[serde(default = "default_true")]
    force: bool,
}

fn default_test_tts() -> String {
    "小爱搭子测试语音播报正常".to_string()
}

fn default_true() -> bool {
    true
}

async fn api_test_tts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<TestTtsRequest>>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let Some(backend) = state.devices.get_backend(&id) else {
        return json_error(StatusCode::NOT_FOUND, format!("device `{id}` not found"));
    };
    let req = body.map(|b| b.0).unwrap_or(TestTtsRequest {
        text: default_test_tts(),
        force: true,
    });
    match state
        .speaker_runtime
        .submit(
            backend,
            AudioAction::Speak {
                text: req.text,
                dialog_id: None,
                interrupt_first: false,
            },
            priority::VOICE,
            TriggerSource::Proactive,
            req.force,
        )
        .await
    {
        Ok(outcome) => Json(outcome).into_response(),
        Err(err) => json_error(StatusCode::BAD_GATEWAY, err.to_string()),
    }
}

async fn api_device_control(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<CoreControlRequest>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let Some(backend) = state.devices.get_backend(&id) else {
        return json_error(StatusCode::NOT_FOUND, format!("device `{id}` not found"));
    };
    control_speaker(&state, backend, req).await
}

async fn control_speaker(
    state: &AppState,
    backend: Arc<dyn xa_backend::SpeakerBackend>,
    req: CoreControlRequest,
) -> Response {
    let action = match req.action {
        CoreControlAction::Play => PlaybackAction::Play,
        CoreControlAction::Pause => PlaybackAction::Pause,
        CoreControlAction::GetStatus => PlaybackAction::GetStatus,
        CoreControlAction::Volume => {
            let Some(v) = req.value else {
                return json_error(StatusCode::BAD_REQUEST, "volume value (0-100) is required");
            };
            PlaybackAction::SetVolume { volume: v.min(100) }
        }
    };
    let target = backend.clone();
    let focus = state.speaker_runtime.focus(backend.device_id());
    match state
        .speaker_runtime
        .run(
            backend.device_id(),
            TriggerSource::Voice,
            priority::VOICE,
            async move {
                target
                    .playback_ctrl(action)
                    .await
                    .map_err(anyhow::Error::from)?;
                match req.action {
                    CoreControlAction::Pause => focus.user_pause(target.device_id()),
                    CoreControlAction::Play => focus.user_resume(target.device_id()),
                    _ => {}
                }
                Ok::<_, anyhow::Error>(())
            },
        )
        .await
        .and_then(|r| r)
    {
        Ok(()) => {
            Json(serde_json::json!({ "ok": true, "volume": backend.volume() })).into_response()
        }
        Err(err) => json_error(StatusCode::BAD_GATEWAY, err.to_string()),
    }
}

// ============================================================================
// Agent Distribution, One-Line Install Script & Remote OTA Update
// ============================================================================

#[derive(Debug, Deserialize, Default)]
struct AgentInstallQuery {
    #[serde(default)]
    server_url: Option<String>,
    #[serde(default)]
    device_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct AgentBinaryQuery {
    #[serde(default)]
    arch: Option<String>,
    #[serde(default)]
    version: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct UpdateAgentRequest {
    #[serde(default)]
    server_url: Option<String>,
    #[serde(default)]
    arch: Option<String>,
}

fn infer_server_base_url(headers: &HeaderMap, explicit: Option<&str>) -> String {
    if let Some(u) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return u.trim_end_matches('/').to_string();
    }
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("http");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1:37890");
    format!("{proto}://{host}")
}

async fn api_agent_install_script(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<AgentInstallQuery>,
) -> Response {
    let base = infer_server_base_url(&headers, q.server_url.as_deref());

    let requires_secret = state
        .config
        .agent_reverse_secret
        .as_deref()
        .is_some_and(|v| !v.is_empty());
    let script =
        crate::agent_dist::render_install_script(&base, requires_secret, q.device_id.as_deref());
    let mut resp = Response::new(axum::body::Body::from(script));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/x-shellscript; charset=utf-8"),
    );
    resp
}

async fn api_agent_info(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<AgentBinaryQuery>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let info = crate::agent_dist::inspect_hosted_agent(&state.config.data_dir, q.arch.as_deref());
    Json(info).into_response()
}

async fn api_download_agent_binary(
    State(state): State<AppState>,
    Query(q): Query<AgentBinaryQuery>,
) -> Response {
    let Some((path, _arch, _source)) =
        crate::agent_dist::resolve_agent_binary(&state.config.data_dir, q.arch.as_deref())
    else {
        return json_error(
            StatusCode::NOT_FOUND,
            "服务端尚未托管 xa-agent 二进制文件，请先交叉编译或通过控制台上传 xa-agent",
        );
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let mut resp = Response::new(axum::body::Body::from(bytes));
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            resp.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"xa-agent\""),
            );
            resp
        }
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to read hosted xa-agent binary: {err}"),
        ),
    }
}

async fn api_upload_agent_binary(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<AgentBinaryQuery>,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match crate::agent_dist::save_uploaded_binary(
        &state.config.data_dir,
        q.arch.as_deref(),
        q.version.as_deref(),
        &body,
    ) {
        Ok(info) => (StatusCode::CREATED, Json(info)).into_response(),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn api_update_device_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<UpdateAgentRequest>>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let Some(backend) = state.devices.get_agent(&id) else {
        return json_error(StatusCode::NOT_FOUND, format!("device `{id}` not found"));
    };
    if !backend.is_online() {
        return json_error(StatusCode::BAD_REQUEST, format!("device `{id}` is offline"));
    }

    let info = crate::agent_dist::inspect_hosted_agent(&state.config.data_dir, req.arch.as_deref());
    if !info.available {
        return json_error(
            StatusCode::BAD_REQUEST,
            "服务端尚未托管 xa-agent 二进制文件，请先在设备中心上传或编译 xa-agent",
        );
    }

    let base = infer_server_base_url(&headers, req.server_url.as_deref());
    let download_url = format!("{base}/api/v1/agent/binary?arch={}", info.arch);
    match backend
        .self_update(
            download_url.clone(),
            info.sha256.clone(),
            Some(info.version.clone()),
        )
        .await
    {
        Ok(()) => Json(serde_json::json!({
            "ok": true,
            "device_id": id,
            "version": info.version,
            "sha256": info.sha256,
            "download_url": download_url,
        }))
        .into_response(),
        Err(err) => json_error(StatusCode::BAD_GATEWAY, err.to_string()),
    }
}

async fn api_list_skills(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    Json(state.skills.list_skills().await).into_response()
}

async fn api_skills_meta(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    Json(state.skills.paths_meta()).into_response()
}

async fn api_skills_deploy_info(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    Json(state.skills.deploy_info()).into_response()
}

async fn api_deploy_skill_zip(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    if body.is_empty() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "request body must be a .zip skill package",
        );
    }
    match state.skills.install_zip_package(&body).await {
        Ok(list) => Json(serde_json::json!({
            "ok": true,
            "skills": list,
        }))
        .into_response(),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn api_deploy_skill_binary(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.skills.deploy_skill_binary(&id, &body).await {
        Ok(summary) => {
            info!(category="skill",skill_id = %id, bytes = body.len(), "deployed custom skill binary via HTTP API");
            Json(serde_json::json!({
                "ok": true,
                "skill": summary,
            }))
            .into_response()
        }
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn api_restart_skill(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.skills.restart_skill(&id).await {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

#[derive(Debug, Default, Deserialize)]
struct SkillLogsQuery {
    #[serde(default)]
    tail: Option<usize>,
}

async fn api_get_skill_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<SkillLogsQuery>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let tail = q.tail.unwrap_or(200);
    let logs = state.log_hub.query(&crate::log_hub::LogQuery {
        skill_id: Some(id.clone()),
        tail: Some(tail),
        ..Default::default()
    });
    Json(serde_json::json!({
        "skill_id": id,
        "logs": logs,
    }))
    .into_response()
}

async fn api_clear_skill_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    state.log_hub.clear(Some(&id));
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[derive(Debug, Deserialize, Default)]
struct InstallSkillRequest {
    #[serde(default)]
    skill_id: Option<String>,
}

async fn api_install_skills(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if content_type.contains("application/zip") || content_type.contains("application/octet-stream")
    {
        return match state.skills.install_zip_package(&body).await {
            Ok(list) => Json(list).into_response(),
            Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
        };
    }

    let skill_id = if body.is_empty() {
        None
    } else {
        serde_json::from_slice::<InstallSkillRequest>(&body)
            .ok()
            .and_then(|r| r.skill_id)
    };
    match state.skills.install_rescan(skill_id.as_deref()).await {
        Ok(list) => Json(list).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_rescan_skills(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.skills.scan_and_start().await {
        Ok(list) => Json(list).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_enable_skill(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.skills.enable_skill(&id).await {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn api_disable_skill(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.skills.disable_skill(&id).await {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn api_get_skill_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.skills.get_config(&id).await {
        Ok(val) => Json(val).into_response(),
        Err(err) => json_error(StatusCode::NOT_FOUND, err.to_string()),
    }
}

async fn api_put_skill_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(val): Json<serde_json::Value>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.skills.update_config(&id, val).await {
        Ok(saved) => Json(saved).into_response(),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn api_put_skill_triggers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(triggers): Json<SkillTriggers>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.skills.update_triggers(&id, triggers).await {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn api_reset_skill_triggers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.skills.reset_triggers(&id).await {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct UninstallQuery {
    #[serde(default = "default_true")]
    purge_data: bool,
}

async fn api_uninstall_skill(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<UninstallQuery>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.skills.uninstall_skill(&id, q.purge_data).await {
        Ok(true) => Json(serde_json::json!({ "deleted": true })).into_response(),
        Ok(false) => json_error(StatusCode::NOT_FOUND, format!("skill `{id}` not found")),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn api_get_dnd(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    Json(state.speaker_runtime.get_dnd()).into_response()
}

async fn api_put_dnd(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(policy): Json<DndPolicy>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.speaker_runtime.set_dnd(policy) {
        Ok(saved) => Json(saved).into_response(),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn api_get_http_api(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.store.load_http_api() {
        Ok(cfg) => Json(cfg).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_put_http_api(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut cfg): Json<HttpApiConfig>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    cfg.token = cfg.token.trim().to_string();
    cfg.default_device_id = cfg
        .default_device_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match state.store.save_http_api(&cfg) {
        Ok(()) => Json(cfg).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct HttpPushRequest {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    device_id: Option<String>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    priority: Option<i32>,
    #[serde(default)]
    token: Option<String>,
}

async fn api_http_push(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<HttpPushRequest>,
) -> Response {
    let cfg = match state.store.load_http_api() {
        Ok(c) => c,
        Err(err) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    if !cfg.enabled {
        return json_error(StatusCode::FORBIDDEN, "HTTP 接口已禁用");
    }

    if !cfg.token.is_empty() {
        let provided = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .or_else(|| headers.get("x-api-token").and_then(|v| v.to_str().ok()))
            .or_else(|| headers.get("x-webhook-token").and_then(|v| v.to_str().ok()))
            .or(req.token.as_deref());

        let Some(token) = provided else {
            return json_error(StatusCode::UNAUTHORIZED, "missing HTTP API token");
        };

        if !constant_time_eq(token.as_bytes(), cfg.token.as_bytes()) {
            return json_error(StatusCode::UNAUTHORIZED, "invalid HTTP API token");
        }
    }

    let target_id = req
        .device_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or(cfg.default_device_id)
        .unwrap_or_else(|| "default".to_string());

    let backend = match resolve_device_backend(&state.devices, &target_id) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let resolved_device_id = backend.device_id().to_string();

    if let Some(text) = req.text.filter(|s| !s.trim().is_empty()) {
        let prio = req.priority.unwrap_or(if req.force {
            priority::EMERGENCY
        } else {
            priority::REMINDER
        });
        info!(category="playback",device_id = %resolved_device_id, force = req.force, prio, "http api speak request");
        return match state
            .speaker_runtime
            .submit(
                backend,
                AudioAction::Speak {
                    text,
                    dialog_id: None,
                    interrupt_first: false,
                },
                prio,
                TriggerSource::Proactive,
                req.force,
            )
            .await
        {
            Ok(outcome) => Json(serde_json::json!({
                "ok": true,
                "action": "speak",
                "device_id": resolved_device_id,
                "accepted": outcome.accepted,
                "skipped_reason": outcome.skipped_reason,
            }))
            .into_response(),
            Err(err) => json_error(StatusCode::BAD_GATEWAY, err.to_string()),
        };
    }

    if let Some(url) = req.url.filter(|s| !s.trim().is_empty()) {
        let prio = req.priority.unwrap_or(if req.force {
            priority::EMERGENCY
        } else {
            priority::MUSIC
        });
        info!(category="playback",device_id = %resolved_device_id, force = req.force, prio, "http api play_url request");
        return match state
            .speaker_runtime
            .submit(
                backend,
                AudioAction::PlayUrl {
                    relay: None,
                    url,
                    dialog_id: None,
                    interrupt_first: false,
                },
                prio,
                TriggerSource::Proactive,
                req.force,
            )
            .await
        {
            Ok(outcome) => Json(serde_json::json!({
                "ok": true,
                "action": "play_url",
                "device_id": resolved_device_id,
                "accepted": outcome.accepted,
                "skipped_reason": outcome.skipped_reason,
            }))
            .into_response(),
            Err(err) => json_error(StatusCode::BAD_GATEWAY, err.to_string()),
        };
    }

    json_error(
        StatusCode::BAD_REQUEST,
        "either `text` or `url` must be provided",
    )
}

async fn api_get_queue(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    Json(state.speaker_runtime.queue_snapshot()).into_response()
}

async fn api_get_voice_engine(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    Json(state.voice_engine.snapshot()).into_response()
}

async fn api_put_voice_engine(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(settings): Json<crate::store::VoiceEngineSettings>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.voice_engine.update_settings(settings) {
        Ok(snap) => Json(snap).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Deserialize)]
struct InjectVoiceRequest {
    device_id: String,
    text: String,
    #[serde(default)]
    dialog_id: Option<String>,
    #[serde(default)]
    wake_word: Option<String>,
    #[serde(default)]
    target_skill: Option<String>,
}

async fn api_inject_voice(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<InjectVoiceRequest>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let text = req.text.trim().to_string();
    if text.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "text must not be empty");
    }
    let dialog_id = req
        .dialog_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("inject-{}", uuid::Uuid::new_v4()));
    let _ = state
        .backend_event_tx
        .send(xa_backend::BackendEvent::VoiceCommand {
            device_id: req.device_id,
            dialog_id: dialog_id.clone(),
            text,
            voiceprint_name: String::new(),
            wake_word: req.wake_word,
            target_skill: req.target_skill,
        });
    Json(serde_json::json!({ "accepted": true, "dialog_id": dialog_id })).into_response()
}

async fn api_sse_events(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>>, Response> {
    check_admin_auth(&state.config, &headers)?;
    let rx = state.sse_tx.subscribe();
    let mut shutdown_rx = state.shutdown_rx.clone();
    let stream = BroadcastStream::new(rx)
        .take_until(async move {
            while !*shutdown_rx.borrow() {
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .filter_map(|msg| async move {
            match msg {
                Ok(ev) => {
                    let name = ev.event_name();
                    let data = serde_json::to_string(&ev).ok()?;
                    Some(Ok(Event::default().event(name).data(data)))
                }
                Err(_) => None,
            }
        });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

async fn api_agent_reverse_ws(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let device_id = headers
        .get("x-device-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let admin_configured = state
        .config
        .admin_token
        .as_deref()
        .map(|s| !s.is_empty())
        .unwrap_or(false);

    let authorized_backend = match state.devices.authorize_and_prepare_reverse(
        &device_id,
        extract_bearer(&headers),
        state.config.agent_reverse_secret.as_deref(),
        admin_configured,
    ) {
        Ok(drv) => drv,
        Err((status, msg)) => return json_error(status, msg),
    };

    let devices = state.devices.clone();
    ws.on_upgrade(move |socket| async move {
        devices
            .run_authorized_reverse_connection(device_id, authorized_backend, socket)
            .await;
    })
}

// ============================================================================
// Internal Skill -> Core API Handlers (`/internal/v1/*`)
// ============================================================================

async fn internal_list_devices(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_internal_skill_auth(&state.skills, &headers).await {
        return resp;
    }
    Json(speaker_snapshots(&state)).into_response()
}

async fn internal_update_triggers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CoreDynamicTriggersRequest>,
) -> Response {
    let skill_id = match check_internal_skill_auth(&state.skills, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let kw_count = req.keywords.len();
    let re_count = req.regex.len();
    match state.skills.update_dynamic_triggers(&skill_id, req).await {
        Ok(()) => {
            info!(
                %skill_id,
                category="skill",keywords = kw_count,
                regex = re_count,
                "synced dynamic skill triggers to core"
            );
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

fn resolve_device_backend(
    devices: &SpeakerRegistry,
    device_id: &str,
) -> Result<Arc<dyn xa_backend::SpeakerBackend>, Response> {
    let target_id = if device_id == "default" || device_id == "auto" {
        devices
            .first_online_device_id()
            .ok_or_else(|| json_error(StatusCode::SERVICE_UNAVAILABLE, "no online speaker found"))?
    } else {
        device_id.to_string()
    };

    devices.get_backend(&target_id).ok_or_else(|| {
        json_error(
            StatusCode::NOT_FOUND,
            format!("device `{target_id}` not found"),
        )
    })
}

async fn internal_speak(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
    Json(req): Json<CoreSpeakRequest>,
) -> Response {
    let skill_id = match check_internal_skill_auth(&state.skills, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let backend = match resolve_device_backend(&state.devices, &device_id) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let source = if req.dialog_id.is_some() {
        TriggerSource::Voice
    } else {
        TriggerSource::Proactive
    };
    let prio = req.priority.unwrap_or(if req.force {
        priority::EMERGENCY
    } else if source == TriggerSource::Voice {
        priority::VOICE
    } else {
        priority::REMINDER
    });

    let dev_id = backend.device_id().to_string();
    let mode = backend.mode();
    let text_preview: String = req.text.chars().take(120).collect();
    info!(category="playback",%skill_id, device_id = %dev_id, backend=mode.as_str(), force = req.force, prio, text = %text_preview, "internal speak request");

    let ids = state
        .skills
        .callback_log_fields(&dev_id, &skill_id, req.dialog_id.as_deref());
    match xa_log::scope(
        ids,
        state.speaker_runtime.submit(
            backend,
            AudioAction::Speak {
                text: req.text,
                dialog_id: req.dialog_id,
                interrupt_first: req.interrupt_first.unwrap_or(false),
            },
            prio,
            source,
            req.force,
        ),
    )
    .await
    {
        Ok(outcome) => {
            info!(category="playback",%skill_id, device_id = %dev_id, backend=mode.as_str(), accepted = outcome.accepted, skipped = ?outcome.skipped_reason, "internal speak completed");
            let _ = state.sse_tx.send(SseEvent::AudioDispatch {
                skill_id: skill_id.clone(),
                device_id: dev_id,
                action: "speak".to_string(),
                detail: text_preview,
                accepted: outcome.accepted,
                skipped_reason: outcome.skipped_reason.clone(),
            });
            Json(outcome).into_response()
        }
        Err(err) => {
            warn!(category="playback",%skill_id, device_id = %dev_id, backend=mode.as_str(), error = %err, "internal speak failed");
            let _ = state.sse_tx.send(SseEvent::AudioDispatch {
                skill_id: skill_id.clone(),
                device_id: dev_id,
                action: "speak".to_string(),
                detail: text_preview,
                accepted: false,
                skipped_reason: Some(err.to_string()),
            });
            json_error(StatusCode::BAD_GATEWAY, err.to_string())
        }
    }
}

async fn api_get_server_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<crate::log_hub::LogQuery>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let logs = state.log_hub.query(&query);
    Json(serde_json::json!({ "logs": logs })).into_response()
}

async fn api_clear_server_logs(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    state.log_hub.clear(None);
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn internal_play_url(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
    Json(req): Json<CorePlayUrlRequest>,
) -> Response {
    let skill_id = match check_internal_skill_auth(&state.skills, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let backend = match resolve_device_backend(&state.devices, &device_id) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let source = if req.dialog_id.is_some() {
        TriggerSource::Voice
    } else {
        TriggerSource::Proactive
    };
    let prio = req.priority.unwrap_or(if req.force {
        priority::EMERGENCY
    } else {
        priority::MUSIC
    });

    let url = req.url.clone();
    let dev_id = backend.device_id().to_string();
    let mode = backend.mode();
    info!(category="playback",%skill_id, device_id = %dev_id, backend=mode.as_str(), force = req.force, prio, direct = req.direct, "internal play_url request");

    let ids = state
        .skills
        .callback_log_fields(&dev_id, &skill_id, req.dialog_id.as_deref());
    match xa_log::scope(
        ids,
        state.speaker_runtime.submit(
            backend,
            AudioAction::PlayUrl {
                relay: (!req.direct).then(|| state.audio_proxy.clone()),
                url: req.url,
                dialog_id: req.dialog_id,
                interrupt_first: req.interrupt_first.unwrap_or(false),
            },
            prio,
            source,
            req.force,
        ),
    )
    .await
    {
        Ok(outcome) => {
            info!(category="playback",%skill_id, device_id = %dev_id, backend=mode.as_str(), accepted = outcome.accepted, skipped = ?outcome.skipped_reason, "internal play_url completed");
            let _ = state.sse_tx.send(SseEvent::AudioDispatch {
                skill_id: skill_id.clone(),
                device_id: dev_id,
                action: "play_url".to_string(),
                detail: url,
                accepted: outcome.accepted,
                skipped_reason: outcome.skipped_reason.clone(),
            });
            Json(outcome).into_response()
        }
        Err(err) => {
            warn!(category="playback",%skill_id, device_id = %dev_id, backend=mode.as_str(), error = %err, "internal play_url failed");
            let _ = state.sse_tx.send(SseEvent::AudioDispatch {
                skill_id: skill_id.clone(),
                device_id: dev_id,
                action: "play_url".to_string(),
                detail: url,
                accepted: false,
                skipped_reason: Some(err.to_string()),
            });
            json_error(StatusCode::BAD_GATEWAY, err.to_string())
        }
    }
}

async fn internal_media_play(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CoreMediaPlayRequest>,
) -> Response {
    let skill_id = match check_internal_skill_auth(&state.skills, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let backend = match resolve_device_backend(&state.devices, &req.device_id) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let dev_id = backend.device_id().to_string();
    let mut fields = state
        .skills
        .callback_log_fields(&dev_id, &skill_id, req.dialog_id.as_deref());
    fields.insert("backend".into(), backend.mode().as_str().into());
    xa_log::scope(fields, async move {
        let url = req.url.clone();
        let coord = state.speaker_runtime.focus(&dev_id);
        let owner = skill_id.clone();
        let source = if req.dialog_id.is_some() {
            TriggerSource::Voice
        } else {
            TriggerSource::Proactive
        };
        if source == TriggerSource::Proactive
            && !req.force
            && state.speaker_runtime.queue_snapshot().dnd_active_now
        {
            info!(category="playback",event_name="media.rejected",reason="dnd_active",title=%req.title,"勿扰时段，未播放媒体");
            return Json(xa_skill_protocol::CoreMediaPlayOutcome {
                accepted: false,
                session_id: req.session_id,
                skipped_reason: Some("dnd_active".into()),
            })
            .into_response();
        }
        match state
            .speaker_runtime
            .run(&dev_id, source, priority::MUSIC, async move {
                coord.play_media(&owner, backend, req).await
            })
            .await
            .map_err(|err| err.to_string())
            .and_then(|r| r)
        {
            Ok(outcome) => {
                let _ = state.sse_tx.send(SseEvent::AudioDispatch {
                    skill_id: skill_id.clone(),
                    device_id: dev_id,
                    action: "media_play".to_string(),
                    detail: url,
                    accepted: outcome.accepted,
                    skipped_reason: outcome.skipped_reason.clone(),
                });
                Json(outcome).into_response()
            }
            Err(err) => {
                warn!(category="playback",event_name="media.failed",error=%err,"媒体播放请求失败");
                json_error(StatusCode::BAD_GATEWAY, err)
            }
        }
    }).await
}

async fn internal_media_stop(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CoreMediaStopRequest>,
) -> Response {
    if let Err(resp) = check_internal_skill_auth(&state.skills, &headers).await {
        return resp;
    }
    let backend = resolve_device_backend(&state.devices, &req.device_id).ok();
    let dev_id = backend
        .as_ref()
        .map(|d| d.device_id().to_string())
        .unwrap_or_else(|| req.device_id.clone());
    let coord = state.speaker_runtime.focus(&dev_id);
    let id = dev_id.clone();
    if let Err(e) = state
        .speaker_runtime
        .run(&dev_id, TriggerSource::Voice, priority::VOICE, async move {
            coord.stop_media(&id, req, backend).await
        })
        .await
    {
        return json_error(StatusCode::CONFLICT, e.to_string());
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn internal_control(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
    Json(req): Json<CoreControlRequest>,
) -> Response {
    if let Err(resp) = check_internal_skill_auth(&state.skills, &headers).await {
        return resp;
    }
    let backend = match resolve_device_backend(&state.devices, &device_id) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    control_speaker(&state, backend, req).await
}

async fn internal_udp(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
    Json(req): Json<UdpDatagram>,
) -> Response {
    let skill_id = match check_internal_skill_auth(&state.skills, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(message) = req.validate() {
        return json_error(StatusCode::BAD_REQUEST, message);
    }
    let Some(backend) = state.devices.get_backend(&device_id) else {
        return json_error(StatusCode::NOT_FOUND, "音箱不存在");
    };
    if !backend.is_online() {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "音箱未连接");
    }
    if !backend
        .device_info()
        .is_some_and(|d| d.speaker_caps.send_udp)
    {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "当前接入方式不支持局域网发包",
        );
    }
    let bytes = req.payload.len();
    match backend.send_udp(req).await {
        Ok(()) => {
            info!(%skill_id, %device_id, bytes, "sent UDP datagram");
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Err(err) => json_error(StatusCode::BAD_GATEWAY, err.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct StreamStartFrame {
    sample_rate: u32,
    channels: u8,
    #[serde(default = "default_pcm_format")]
    format: String,
    #[serde(default)]
    interrupt_first: bool,
    #[serde(default)]
    dialog_id: Option<String>,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    priority: Option<i32>,
}

fn default_pcm_format() -> String {
    "S16_LE".to_string()
}

async fn internal_pcm_stream(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(resp) = check_internal_skill_auth(&state.skills, &headers).await {
        return resp;
    }
    let backend = match resolve_device_backend(&state.devices, &device_id) {
        Ok(d) => d,
        Err(resp) => return resp,
    };
    let speaker_runtime = state.speaker_runtime.clone();
    let playback = state.speaker_runtime.focus(backend.device_id());
    ws.on_upgrade(move |socket| handle_internal_pcm_ws(speaker_runtime, playback, backend, socket))
}

async fn handle_internal_pcm_ws(
    speaker_runtime: Arc<SpeakerRuntime>,
    playback: Arc<PlaybackCoordinator>,
    backend: Arc<dyn xa_backend::SpeakerBackend>,
    mut socket: WebSocket,
) {
    // First message must be JSON StreamStartFrame
    let start = match socket.recv().await {
        Some(Ok(WsMsg::Text(t))) => match serde_json::from_str::<StreamStartFrame>(&t) {
            Ok(s) => s,
            Err(err) => {
                warn!(error = %err, "invalid internal PCM stream start frame");
                return;
            }
        },
        _ => return,
    };

    let source = if start.dialog_id.is_some() {
        TriggerSource::Voice
    } else {
        TriggerSource::Proactive
    };
    let prio = start.priority.unwrap_or(if start.force {
        priority::EMERGENCY
    } else if source == TriggerSource::Voice {
        priority::VOICE
    } else {
        priority::REMINDER
    });

    // Enforce DND and exclusive device arbitration for the entire stream lifetime.
    let mut lease = match speaker_runtime
        .acquire_stream_lease(backend.device_id(), source, start.force)
        .await
    {
        Ok(Some(lease)) => lease,
        Ok(None) => {
            let _ = socket
                .send(WsMsg::Text(
                    serde_json::json!({ "accepted": false, "skipped_reason": "dnd_active" })
                        .to_string()
                        .into(),
                ))
                .await;
            return;
        }
        Err(err) => {
            warn!(error = %err, "failed to acquire speaker lease for PCM stream");
            return;
        }
    };

    let handle = match backend
        .open_pcm_stream(PcmStreamParams {
            sample_rate: start.sample_rate,
            channels: start.channels,
            format: start.format,
            meta: RoutingMeta {
                dialog_id: start.dialog_id,
                playback_id: None,
                priority: prio,
            },
            interrupt_first: start.interrupt_first,
        })
        .await
    {
        Ok(h) => h,
        Err(err) => {
            warn!(error = %err, "failed to open speaker PCM stream");
            return;
        }
    };

    let stream_id = handle.stream_id();
    let dev_id = backend.device_id().to_string();
    playback
        .begin_pcm_stream(&dev_id, stream_id, Some(backend.clone()))
        .await;

    while let Some(msg) = tokio::select! {msg=socket.recv()=>msg,_=&mut lease.cancelled=>{let _=handle.cancel().await;playback.end_pcm_stream(&dev_id,stream_id,Some(backend.clone())).await;return}}
    {
        match msg {
            Ok(WsMsg::Binary(bytes)) => {
                if handle.write_chunk(bytes.to_vec()).await.is_err() {
                    playback
                        .end_pcm_stream(&dev_id, stream_id, Some(backend.clone()))
                        .await;
                    return;
                }
            }
            Ok(WsMsg::Close(_)) => {
                let _ = handle.finish().await;
                playback
                    .end_pcm_stream(&dev_id, stream_id, Some(backend.clone()))
                    .await;
                return;
            }
            Ok(_) => {}
            Err(_) => {
                let _ = handle.cancel().await;
                playback
                    .end_pcm_stream(&dev_id, stream_id, Some(backend.clone()))
                    .await;
                return;
            }
        }
    }
    let _ = handle.finish().await;
    playback
        .end_pcm_stream(&dev_id, stream_id, Some(backend.clone()))
        .await;
}

// ============================================================================
// Third-Party Skill Sources (Registry) Handlers
// ============================================================================

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct UpsertSkillSourceReq {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    url: String,
    #[serde(default)]
    download_proxy: Option<String>,
}

#[derive(Debug, Deserialize)]
struct InstallRemoteSkillReq {
    download_url: String,
    #[serde(default)]
    sha256: Option<String>,
}

async fn api_list_skill_sources(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.skills.list_sources() {
        Ok(sources) => Json(serde_json::json!({ "sources": sources })).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_upsert_skill_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(_req): Json<UpsertSkillSourceReq>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    json_error(
        StatusCode::FORBIDDEN,
        "当前版本仅支持内置官方技能仓库，暂不支持新增或修改技能源",
    )
}

async fn api_delete_skill_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(_id): Path<String>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    json_error(
        StatusCode::FORBIDDEN,
        "当前版本仅支持内置官方技能仓库，暂不支持删除或禁用技能源",
    )
}

async fn api_skill_sources_catalog(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let host_platform = state.skills.host_platform_key();
    match state.skills.fetch_remote_catalog().await {
        Ok(catalog) => Json(serde_json::json!({
            "host_platform": host_platform,
            "sources": catalog,
        }))
        .into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_install_remote_skill(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<InstallRemoteSkillReq>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state
        .skills
        .install_from_url(&req.download_url, req.sha256.as_deref())
        .await
    {
        Ok(skills) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "skills": skills })),
        )
            .into_response(),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

// ============================================================================
// Skill Static UI & API Reverse Proxy
// ============================================================================

async fn skill_icon_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.skills.serve_icon_file(&id).await {
        Ok((bytes, mime)) => {
            let mut resp = Response::new(axum::body::Body::from(bytes));
            if let Ok(hv) = HeaderValue::from_str(mime) {
                resp.headers_mut().insert(header::CONTENT_TYPE, hv);
            }
            resp
        }
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn skill_ui_root(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    serve_ui_inner(&state, &id, "").await
}

async fn skill_ui_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, path)): Path<(String, String)>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    serve_ui_inner(&state, &id, &path).await
}

async fn serve_ui_inner(state: &AppState, id: &str, rel_path: &str) -> Response {
    match state.skills.serve_ui_file(id, rel_path).await {
        Ok((bytes, mime)) => {
            let mut resp = Response::new(axum::body::Body::from(bytes));
            if let Ok(hv) = HeaderValue::from_str(mime) {
                resp.headers_mut().insert(header::CONTENT_TYPE, hv);
            }
            resp
        }
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn skill_api_proxy_root(
    State(state): State<AppState>,
    Path(id): Path<String>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    proxy_inner(&state, &id, "", method, uri, headers, body).await
}

async fn skill_api_proxy(
    State(state): State<AppState>,
    Path((id, path)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    proxy_inner(&state, &id, &path, method, uri, headers, body).await
}

fn is_public_skill_endpoint(skill_id: &str, path: &str) -> bool {
    let trimmed = path.trim_matches('/');
    matches!(skill_id, "webhook" | "music" | "jellyfin" | "radio") && trimmed.starts_with("stream/")
}

async fn proxy_inner(
    state: &AppState,
    id: &str,
    path: &str,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Inherit main-site admin authentication for all proxied skill APIs,
    // except explicitly public endpoints that enforce their own per-request token
    // (webhook inbound push & jellyfin short-lived signed audio stream).
    if !is_public_skill_endpoint(id, path) {
        if let Err(resp) = check_admin_auth(&state.config, &headers) {
            return resp;
        }
    }

    match state
        .skills
        .proxy_api(id, method, path, uri.query(), &headers, body)
        .await
    {
        Ok((status, resp_headers, resp_body)) => {
            let mut resp = Response::new(resp_body);
            *resp.status_mut() = status;
            *resp.headers_mut() = resp_headers;
            resp
        }
        Err((status, msg)) => json_error(status, msg),
    }
}

#[derive(Debug, Deserialize)]
struct SetDeviceModeRequest {
    mode: BackendKind,
}

async fn api_put_device_mode(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SetDeviceModeRequest>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    if let Some(current) = state
        .devices
        .get_summary(&id)
        .filter(|d| d.mode == req.mode)
    {
        return Json(current).into_response();
    }
    match state.devices.switch_device_mode(&id, req.mode).await {
        Ok(summary) => {
            state.speaker_runtime.remove(&id).await;
            if summary.mode == BackendKind::Agent {
                if let Some(d) = state.devices.get_agent(&id) {
                    if let Some((name, params)) = state.devices.get_input_provider(&id) {
                        let _ = d.set_input_provider(name, params).await;
                    }
                    let (kw, re) = state.skills.collect_specific_preempt_triggers().await;
                    let _ = d.sync_voice_triggers(kw, re).await;
                }
            }
            Json(summary).into_response()
        }
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct SetDeviceHiddenRequest {
    hidden: bool,
}

async fn api_put_device_hidden(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SetDeviceHiddenRequest>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.devices.set_device_hidden(&id, req.hidden) {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn api_xiaomi_cloud_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    Json(state.xiaomi_cloud.status()).into_response()
}

async fn api_xiaomi_cloud_qr_start(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.xiaomi_cloud.start_qr_login().await {
        Ok(resp) => Json(resp).into_response(),
        Err(err) => json_error(StatusCode::BAD_GATEWAY, err.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct QrStatusQuery {
    session_id: String,
}

async fn api_xiaomi_cloud_qr_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<QrStatusQuery>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    Json(state.xiaomi_cloud.qr_status(&q.session_id)).into_response()
}

#[derive(Debug, Default, Deserialize)]
struct XiaomiAccountQuery {
    #[serde(default)]
    user_id: Option<String>,
}

async fn api_xiaomi_cloud_sync(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<XiaomiAccountQuery>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let uid = q
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match state.xiaomi_cloud.sync_devices(uid).await {
        Ok(count) => Json(serde_json::json!({
            "synced": count,
            "devices": speaker_snapshots(&state),
        }))
        .into_response(),
        Err(err) => json_error(StatusCode::BAD_GATEWAY, err.to_string()),
    }
}

async fn api_xiaomi_cloud_unbind(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<XiaomiAccountQuery>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let uid = q
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match state.xiaomi_cloud.unbind(uid) {
        Ok(()) => Json(serde_json::json!({ "unbound": true })).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}
