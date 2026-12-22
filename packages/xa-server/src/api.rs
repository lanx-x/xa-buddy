pub(crate) mod updates;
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
use xa_agent_protocol::{PlaybackAction, PlaybackStatus, RoutingMeta};
use xa_backend::{PcmStreamParams, SpeakerBackend};
use xa_skill_protocol::{
    priority, ActionRequest, ActionResult, BackendKind, CoreDynamicTriggersRequest, SkillTriggers,
    VoiceAction,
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
    pub agent_dist: Arc<crate::agent_dist::Distribution>,
    pub updates: Arc<updates::Updates>,
    pub audio_proxy: crate::audio_proxy::AudioProxy,
    pub config: Arc<ServerConfig>,
    pub store: Arc<PersistentStore>,
    pub devices: Arc<SpeakerRegistry>,
    pub speaker_runtime: Arc<SpeakerRuntime>,

    pub skills: Arc<SkillManager>,

    pub voice_engine: Arc<crate::voice_engine::VoiceEngineBridge>,
    pub audio_bus: Arc<crate::audio_bus::AudioBus>,
    pub xiaomi_cloud: Arc<crate::xiaomi_cloud::XiaomiCloudManager>,
    pub log_hub: crate::log_hub::ServerLogHub,
    pub backend_event_tx: broadcast::Sender<xa_backend::BackendEvent>,
    pub sse_tx: broadcast::Sender<SseEvent>,
    pub shutdown_rx: watch::Receiver<bool>,
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route(
            "/api/v1/updates",
            get(updates::get_status).put(updates::configure),
        )
        .route("/api/v1/updates/check", post(updates::check))
        .route("/api/v1/skills/{id}/update", post(updates::one))
        .route("/api/v1/skills/update-all", post(updates::batch))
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
            "/api/v1/devices/{id}/tts-voice",
            put(api_put_device_tts_voice),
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
        .route("/api/v1/agent/binary", get(api_download_agent_binary))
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
        .route(
            "/api/v1/skills/{id}/permissions",
            put(api_put_skill_permissions),
        )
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
        .route(
            "/api/v1/voice/config",
            get(api_get_voice_engine).put(api_put_voice_engine),
        )
        .route("/api/v1/voice/probe", post(api_voice_probe))
        .route("/api/v1/voice/tts/preview", post(api_voice_tts_preview))
        .route("/api/v1/voice/wake-test/start", post(api_voice_wake_test_start))
        .route("/api/v1/voice/wake-test/stop", post(api_voice_wake_test_stop))
        .route("/api/v1/voice/admin/{*path}", any(api_voice_admin_proxy))
        .route(
            "/api/v1/system/server",
            get(api_get_server_settings).put(api_put_server_settings),
        )
        .route("/api/v1/voice/inject", post(api_inject_voice))
        .route("/api/v1/events", get(api_sse_events))
        // Remote xa-agent Reverse WebSocket
        .route("/api/v1/agent/ws", get(api_agent_reverse_ws))
        // Internal Skill -> Core API
        .route("/internal/v1/devices", get(internal_list_devices))
        .route("/internal/v1/skills", get(internal_list_skills))
        .route("/internal/v1/triggers", put(internal_update_triggers))
        .route("/internal/v1/actions", post(internal_action))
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

        // Compute user-facing voice interaction state & audio upload status.
        // Priority: Muted > active Recording > independent recognition phases > Idle.
        // Cloud mode leaves these as None (do not fabricate mic/interaction state).
        if dev.online && dev.mode == xa_skill_protocol::BackendKind::Agent {
            use xa_skill_protocol::{VoiceInputMode, VoiceInteractionState};
            let is_custom = dev.voice_input_mode == Some(VoiceInputMode::AudioStream);
            let uploading = dev.mic_recording && dev.mic_muted != Some(true);
            dev.voice_audio_uploading = Some(uploading);
            dev.voice_interaction_state = Some(if dev.mic_muted == Some(true) {
                VoiceInteractionState::Muted
            } else if dev.mic_recording && !is_custom {
                VoiceInteractionState::Recording
            } else if is_custom {
                let ve_state = state.voice_engine.device_interaction_state(&dev.device_id);
                if ve_state == Some(VoiceInteractionState::Listening) {
                    VoiceInteractionState::Listening
                } else if ve_state == Some(VoiceInteractionState::Processing) || snapshot.processing
                {
                    VoiceInteractionState::Processing
                } else if snapshot.active {
                    VoiceInteractionState::Speaking
                } else if ve_state == Some(VoiceInteractionState::Unavailable) {
                    VoiceInteractionState::Unavailable
                } else if uploading {
                    VoiceInteractionState::Monitoring
                } else {
                    VoiceInteractionState::Unavailable
                }
            } else if dev.mic_muted == Some(false) {
                VoiceInteractionState::Idle
            } else {
                VoiceInteractionState::Unavailable
            });
        }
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
    if state.devices.get_summary(&id).is_none() {
        return json_error(StatusCode::NOT_FOUND, format!("device `{id}` not found"));
    }
    // Stop the device actor and release realtime hardware/foreground resources
    // while the backend is still registered, then unbind and shut it down.
    state.speaker_runtime.remove(&id).await;
    match state.devices.unbind_device(&id) {
        Ok(true) => Json(serde_json::json!({ "deleted": true })).into_response(),
        Ok(false) => json_error(StatusCode::NOT_FOUND, format!("device `{id}` not found")),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct SetTtsVoiceRequest {
    #[serde(default)]
    voice: Option<String>,
}

async fn api_put_device_tts_voice(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SetTtsVoiceRequest>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    if state.devices.get_summary(&id).is_none() {
        return json_error(StatusCode::NOT_FOUND, format!("device `{id}` not found"));
    }
    match state.devices.update_tts_voice(&id, req.voice) {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct TestTtsRequest {
    #[serde(default = "default_test_tts")]
    text: String,
    #[serde(default)]
    voice: Option<String>,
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
        voice: None,
        force: true,
    });
    let voice = state.devices.resolve_tts_voice(&id, req.voice);
    match state
        .speaker_runtime
        .submit(
            backend,
            AudioAction::Speak {
                text: req.text,
                voice,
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
    let skills = state.skills.clone();
    match state
        .speaker_runtime
        .run(
            backend.device_id(),
            TriggerSource::Voice,
            priority::VOICE,
            async move {
                let id = target.device_id();
                match req.action {
                    CoreControlAction::Play => {
                        let media = focus.active_media_summary(id);
                        anyhow::ensure!(
                            target.is_online()
                                && !focus.busy(id)
                                && media.as_ref().is_some_and(|m| {
                                    m.resumable
                                        && matches!(
                                            m.state.as_str(),
                                            "paused_by_user" | "suspended"
                                        )
                                        && (m.owner_kind == "skill"
                                            || target.playback_status() == PlaybackStatus::Paused)
                                }),
                            "没有可恢复的媒体"
                        );
                        if let Some(skill) = media.as_ref().filter(|m| m.owner_kind == "skill") {
                            let owner = skill.owner_id.as_deref().unwrap_or_default();
                            anyhow::ensure!(skills.access(owner).await.is_some(), "媒体技能未运行");
                            anyhow::ensure!(focus.request_skill_resume(id).await, "媒体会话已变更");
                        } else {
                            target.playback_ctrl(action).await?;
                            focus.user_resume(id);
                        }
                    }
                    CoreControlAction::Pause => {
                        anyhow::ensure!(
                            target.is_online()
                                && !focus.busy(id)
                                && target.playback_status() == PlaybackStatus::Playing
                                && focus
                                    .active_media_summary(id)
                                    .is_none_or(|m| m.state == "playing"),
                            "当前没有正在播放的媒体"
                        );
                        let untracked = focus.active_media_summary(id).is_none();
                        target.playback_ctrl(action).await?;
                        if untracked {
                            focus.user_pause_untracked_native(id);
                        } else {
                            focus.user_pause(id);
                        }
                    }
                    _ => target.playback_ctrl(action).await?,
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
    arch: String,
}

#[derive(Debug, Deserialize, Default)]
struct UpdateAgentRequest {
    #[serde(default)]
    server_url: Option<String>,
}

fn configured_speaker_server_url(state: &AppState) -> Option<String> {
    let value = state.store.load_server_settings().ok()?.speaker_server_url;
    (!value.trim().is_empty()).then(|| value.trim().trim_end_matches('/').to_string())
}

async fn api_get_server_settings(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state.store.load_server_settings() {
        Ok(value) => Json(value).into_response(),
        Err(err) => json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn api_put_server_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(mut value): Json<crate::store::ServerSettings>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    value.speaker_server_url = value
        .speaker_server_url
        .trim()
        .trim_end_matches('/')
        .to_string();
    if !value.speaker_server_url.is_empty() {
        match reqwest::Url::parse(&value.speaker_server_url) {
            Ok(url)
                if matches!(url.scheme(), "http" | "https")
                    && url.has_host()
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none() => {}
            _ => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "音箱访问服务器地址必须是纯 HTTP(S) 根地址",
                )
            }
        }
    }
    if let Err(err) = state.store.save_server_settings(&value) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }
    if let Err(err) = state
        .audio_proxy
        .set_base((!value.speaker_server_url.is_empty()).then(|| value.speaker_server_url.clone()))
    {
        return json_error(StatusCode::BAD_REQUEST, err.to_string());
    }
    Json(value).into_response()
}

async fn api_agent_install_script(
    State(state): State<AppState>,
    Query(q): Query<AgentInstallQuery>,
) -> Response {
    let base = q
        .server_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| configured_speaker_server_url(&state));
    let Some(base) = base else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "请先在系统设置中填写“音箱访问服务器地址”",
        );
    };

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

async fn api_download_agent_binary(
    State(state): State<AppState>,
    Query(q): Query<AgentBinaryQuery>,
) -> Response {
    let Some(arch) = crate::agent_dist::Arch::parse(&q.arch) else {
        return json_error(StatusCode::BAD_REQUEST, "不支持的音箱架构");
    };
    match state.agent_dist.get(arch).await {
        Ok(binary) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CONTENT_DISPOSITION, "attachment; filename=xa-agent"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            binary.bytes,
        )
            .into_response(),
        Err(err) => {
            warn!(event_name="agent.download",arch=arch.name(),error=%err,"获取音箱助手失败");
            json_error(StatusCode::BAD_GATEWAY, format!("获取音箱助手失败：{err}"))
        }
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
    let base = req
        .server_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| configured_speaker_server_url(&state));
    let Some(base) = base else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "请先在系统设置中填写“音箱访问服务器地址”",
        );
    };
    updates::agent(state, id, base).await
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

async fn install_local(
    manager: Arc<SkillManager>,
    body: Bytes,
) -> anyhow::Result<Vec<crate::skills::SkillSummary>> {
    tokio::spawn(async move { manager.install_zip_package(&body).await }).await?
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
    match install_local(state.skills, body).await {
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
        return match install_local(state.skills, body).await {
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

#[derive(Deserialize)]
struct SkillPermissionsRequest {
    version: String,
    pending_version: Option<String>,
    permissions: std::collections::HashSet<String>,
}

async fn api_put_skill_permissions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<SkillPermissionsRequest>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    match state
        .skills
        .update_permissions(
            &id,
            &req.version,
            req.pending_version.as_deref(),
            req.permissions,
        )
        .await
    {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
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
    voice: Option<String>,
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
    let voice = state
        .devices
        .resolve_tts_voice(&resolved_device_id, req.voice);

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
                    voice,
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
                    clip: crate::speaker::Clip::Direct(url),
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
        Ok(snap) => {
            let voice_engine = state.voice_engine.clone();
            tokio::spawn(async move {
                voice_engine.sync_input_modes().await;
            });
            Json(snap).into_response()
        }
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

#[derive(Deserialize)]
struct VoiceProbeRequest {
    /// "wyoming" | "openai"
    provider: String,
    endpoint: String,
    #[serde(default)]
    api_key: Option<String>,
}

async fn api_voice_probe(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<VoiceProbeRequest>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let provider = req.provider.trim().to_ascii_lowercase();
    let timeout = std::time::Duration::from_secs(6);
    match provider.as_str() {
        "wyoming" => match crate::wyoming::describe(&req.endpoint, timeout).await {
            Ok(info) => Json(serde_json::json!({
                "ok": true,
                "provider": "wyoming",
                "info": info,
            }))
            .into_response(),
            Err(err) => json_error(StatusCode::BAD_GATEWAY, format!("{err:#}")),
        },
        "openai" => {
            // If user sent masked secret, substitute stored ASR/TTS key
            let raw_cfg = state.voice_engine.raw_settings();
            let key = match req.api_key.as_deref() {
                Some(crate::store::SECRET_MASK) => raw_cfg
                    .asr
                    .api_key
                    .as_deref()
                    .or(raw_cfg.tts.api_key.as_deref()),
                other => other,
            };
            match crate::tts::probe_openai_models(
                state.voice_engine.http_client(),
                &req.endpoint,
                key,
                timeout,
            )
            .await
            {
                Ok(models) => Json(serde_json::json!({
                    "ok": true,
                    "provider": "openai",
                    "models": models,
                }))
                .into_response(),
                Err(err) => json_error(StatusCode::BAD_GATEWAY, format!("{err:#}")),
            }
        }
        _ => json_error(StatusCode::BAD_REQUEST, "unsupported probe provider"),
    }
}

#[derive(Deserialize)]
struct VoiceTtsPreviewRequest {
    device_id: String,
    text: String,
    #[serde(default)]
    tts: Option<crate::store::TtsServiceConfig>,
}

async fn api_voice_tts_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<VoiceTtsPreviewRequest>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let text = req.text.trim();
    if text.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "试听文本不能为空");
    }
    let Some(backend) = state.devices.get_backend(&req.device_id) else {
        return json_error(StatusCode::NOT_FOUND, "未找到目标音箱");
    };
    if !backend.is_online() {
        return json_error(StatusCode::BAD_REQUEST, "目标音箱当前离线");
    }
    let saved = state.voice_engine.raw_settings();
    let mut tts_cfg = req.tts.unwrap_or_else(|| saved.tts.clone());
    if tts_cfg.api_key.as_deref() == Some(crate::store::SECRET_MASK) {
        tts_cfg.api_key = saved.tts.api_key.clone();
    }
    let meta = xa_agent_protocol::RoutingMeta {
        dialog_id: None,
        playback_id: None,
        priority: xa_skill_protocol::priority::VOICE,
    };
    match crate::tts::speak_with_provider(
        state.voice_engine.http_client(),
        &state.audio_proxy,
        backend.as_ref(),
        &tts_cfg,
        text,
        None,
        meta,
        true,
    )
    .await
    {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(err) => json_error(StatusCode::BAD_GATEWAY, format!("{err:#}")),
    }
}

#[derive(Deserialize)]
struct WakeTestStartRequest {
    device_id: String,
    wake_words: Vec<String>,
    #[serde(default = "default_wake_test_sec")]
    duration_sec: u64,
}

fn default_wake_test_sec() -> u64 {
    30
}

async fn api_voice_wake_test_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<WakeTestStartRequest>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let Some(backend) = state.devices.get_backend(&req.device_id) else {
        return json_error(StatusCode::NOT_FOUND, "未找到测试音箱");
    };
    if !backend.is_online() || !backend.backend_capabilities().input_mode_control {
        return json_error(StatusCode::BAD_REQUEST, "该音箱不支持自定义语音采集测试");
    }
    match state
        .voice_engine
        .start_wake_test(req.device_id.clone(), req.wake_words, req.duration_sec)
    {
        Ok(active) => {
            let ve = state.voice_engine.clone();
            tokio::spawn(async move {
                ve.apply_input_mode(backend.as_ref(), false).await;
            });
            Json(serde_json::json!({ "ok": true, "wake_test": active })).into_response()
        }
        Err(err) => json_error(StatusCode::BAD_REQUEST, err.to_string()),
    }
}

async fn api_voice_wake_test_stop(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    state.voice_engine.stop_wake_test();
    let ve = state.voice_engine.clone();
    tokio::spawn(async move {
        ve.sync_input_modes().await;
    });
    Json(serde_json::json!({ "ok": true })).into_response()
}

/// Auth-gated reverse proxy to the optional `xa-voice` HTTP management server (`37900`),
/// injecting `XA_VOICE_TOKEN` server-side so credentials never reach the browser.
async fn api_voice_admin_proxy(
    State(state): State<AppState>,
    Path(subpath): Path<String>,
    method: Method,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let admin = state.voice_engine.raw_settings().xa_voice_admin;
    let base = admin.url.trim().trim_end_matches('/');
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return json_error(StatusCode::BAD_REQUEST, "未配置有效的 xa-voice 管理地址");
    }
    let clean_sub = subpath.trim_start_matches('/');
    if clean_sub.contains("..") {
        return json_error(StatusCode::BAD_REQUEST, "invalid proxy path");
    }
    let query_suffix = req
        .uri()
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let target_url = format!("{base}/api/{clean_sub}{query_suffix}");

    const MAX_PROXY_BODY: usize = 64 * 1024 * 1024; // 64 MiB
    let body_bytes = match axum::body::to_bytes(req.into_body(), MAX_PROXY_BODY).await {
        Ok(b) => b,
        Err(_) => return json_error(StatusCode::PAYLOAD_TOO_LARGE, "上传内容超过 64 MiB 限制"),
    };

    let mut out_req = state
        .voice_engine
        .http_client()
        .request(method, &target_url)
        .timeout(std::time::Duration::from_secs(120))
        .body(body_bytes);

    for hdr in ["content-type", "x-filename", "x-display-name", "x-version", "x-sha256"] {
        if let Some(val) = headers.get(hdr) {
            out_req = out_req.header(hdr, val);
        }
    }
    if let Some(tok) = admin.token.as_deref().filter(|s| !s.is_empty()) {
        out_req = out_req.bearer_auth(tok);
    }

    match out_req.send().await {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
            let ct = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/json")
                .to_string();
            let bytes = resp.bytes().await.unwrap_or_default();
            Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, ct)
                .body(axum::body::Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(err) => json_error(
            StatusCode::BAD_GATEWAY,
            format!("无法连接到 xa-voice 管理服务 ({base}): {err}"),
        ),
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

async fn internal_list_skills(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_internal_skill_auth(&state.skills, &headers).await {
        return resp;
    }
    Json(state.skills.list_internal_skills().await).into_response()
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

async fn internal_action(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ActionRequest>,
) -> Response {
    let id = match check_internal_skill_auth(&state.skills, &headers).await {
        Ok(id) => id,
        Err(e) => return e,
    };
    let Some(access) = state
        .skills
        .access(&id)
        .await
        .filter(|a| extract_bearer(&headers) == Some(a.secret.as_str()))
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !access.allows("proactive") {
        return json_error(StatusCode::FORBIDDEN, "proactive permission required");
    }
    if req.device_id.trim().is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "device_id required");
    }
    if let Err(e) = VoiceAction::validate_non_voice(&req.actions) {
        return json_error(StatusCode::BAD_REQUEST, e);
    }
    for action in &req.actions {
        if let Err(e) = access.check(action) {
            return json_error(StatusCode::FORBIDDEN, e.to_string());
        }
    }
    if state.speaker_runtime.queue_snapshot().dnd_active_now {
        return json_error(StatusCode::CONFLICT, "dnd_active");
    }
    // Server-only datagrams do not require a connected speaker.
    if req
        .actions
        .iter()
        .all(|a| matches!(a, VoiceAction::SendUdp{via:Some(via),..} if via=="server"))
    {
        for (index, action) in req.actions.iter().enumerate() {
            if let VoiceAction::SendUdp { packet, .. } = action {
                if !access.allows("proactive") || !access.allows("send_udp") {
                    return json_error(StatusCode::FORBIDDEN, "skill permission revoked");
                }
                if let Err(e) = crate::speaker::server_udp(packet).await {
                    return json_error(
                        StatusCode::BAD_GATEWAY,
                        format!("action {}: {e}", index + 1),
                    );
                }
            }
        }
        return Json(ActionResult::default()).into_response();
    }
    let backend = match resolve_device_backend(&state.devices, &req.device_id) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let media = matches!(req.actions.last(), Some(VoiceAction::PlayMedia { .. }));
    let mut ids = xa_log::Fields::new();
    ids.insert("skill_id".into(), id.into());
    ids.insert("device_id".into(), backend.device_id().into());
    ids.insert("backend".into(), backend.mode().as_str().into());
    match xa_log::scope(
        ids,
        state.speaker_runtime.deliver_sequence(
            &state.devices,
            backend,
            crate::speaker::Invocation::Proactive,
            req.actions,
            &state.audio_proxy,
            &access,
        ),
    )
    .await
    {
        Ok(()) => Json(ActionResult {
            media_session_id: media.then_some(access.media_id),
        })
        .into_response(),
        Err(e) => json_error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StreamStartFrame {
    sample_rate: u32,
    channels: u8,
    #[serde(default = "default_pcm_format")]
    format: String,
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
    let id = match check_internal_skill_auth(&state.skills, &headers).await {
        Ok(id) => id,
        Err(e) => return e,
    };
    if !state
        .skills
        .access(&id)
        .await
        .is_some_and(|a| a.allows("pcm_stream") && a.allows("proactive"))
    {
        return StatusCode::FORBIDDEN.into_response();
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

    let source = TriggerSource::Proactive;
    let prio = priority::REMINDER;
    // Enforce DND and exclusive device arbitration for the entire stream lifetime.
    let mut lease = match speaker_runtime
        .acquire_stream_lease(backend.device_id(), source, false)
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

    let mut handle = match backend
        .open_pcm_stream(PcmStreamParams {
            sample_rate: start.sample_rate,
            channels: start.channels,
            format: start.format,
            meta: RoutingMeta {
                dialog_id: None,
                playback_id: None,
                priority: prio,
            },
            interrupt_first: false,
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
    id: String,
    version: String,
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
        "当前版本仅支持内置技能集市，暂不支持新增或修改技能源",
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
        "当前版本仅支持内置技能集市，暂不支持删除或禁用技能源",
    )
}

#[derive(Deserialize)]
struct CatalogQuery {
    #[serde(default)]
    refresh: bool,
}
async fn api_skill_sources_catalog(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<CatalogQuery>,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
    }
    let host_platform = state.skills.host_platform_key();
    match updates::catalog_for_ui(&state, q.refresh).await {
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
    let Some(item) = updates::catalog(&state)
        .await
        .into_iter()
        .flat_map(|s| s.skills)
        .find(|s| s.id == req.id && s.version == req.version && !s.installed)
    else {
        return json_error(StatusCode::CONFLICT, "请刷新集市并选择未安装的技能");
    };
    match tokio::spawn(async move { state.skills.install_catalog(&item, false).await })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|v| v)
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

async fn proxy_inner(
    state: &AppState,
    id: &str,
    path: &str,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_admin_auth(&state.config, &headers) {
        return resp;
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
    // The transaction runs in its own task so an HTTP client cancellation
    // cannot drop the future midway through BeginModeSwitch/EndModeSwitch or
    // leave the device permanently in switching state. Concurrent switches
    // for the same device are serialized by the registry's binding lock.
    match state.switch_device_mode_transaction(&id, req.mode).await {
        Ok(summary) => Json(summary).into_response(),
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

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CoreControlAction {
    Play,
    Pause,
    Volume,
    GetStatus,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct CoreControlRequest {
    pub action: CoreControlAction,
    #[serde(default)]
    pub value: Option<u8>,
}
