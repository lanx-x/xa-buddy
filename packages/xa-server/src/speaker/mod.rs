use std::collections::HashMap;

use std::sync::{Arc, Mutex, RwLock};

use std::time::Duration;

use anyhow::{bail, Result};
use chrono::{Datelike, Local, NaiveTime, Weekday};
use futures_util::StreamExt;
use serde::Serialize;
use tokio::sync::oneshot;
use tracing::{info, warn};
use xa_agent_protocol::RoutingMeta;
use xa_backend::{PcmStreamParams, PlayUrlCmd, SpeakCmd, SpeakerBackend};
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ArbiterOutcome {
    pub accepted: bool,
    pub skipped_reason: Option<String>,
}

use crate::audio_session::RealtimeExit;
use crate::playback::PlaybackCoordinator;
use crate::store::{DndDaySlot, DndPolicy, PersistentStore};

const MAX_QUEUE_DEPTH: usize = 32;
const MAX_PCM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerSource {
    Voice,
    Proactive,
}

#[derive(Clone, Copy)]
pub enum Invocation<'a> {
    Voice(&'a str),
    Media(&'a str, u64),
    Proactive,
}

/// One leaf action paired with the skill instance that owns it.
#[derive(Clone, Debug)]
pub struct OwnedAction {
    pub access: crate::skills::SkillAccess,
    pub action: xa_skill_protocol::VoiceAction,
}

/// Outcome summary of an executed action sequence, including dynamically inserted
/// speech from HTTP response steps.
#[derive(Debug, Clone, Default)]
pub struct DeliverySummary {
    pub transcript: String,
    pub had_output: bool,
}

pub enum Clip {
    Direct(String),
    Skill(crate::audio_proxy::AudioProxy, crate::audio_proxy::Source),
}

enum PreparedClip {
    Url(String, Option<crate::audio_proxy::Lease>),
    Pcm(crate::audio_proxy::AudioProxy, crate::audio_proxy::Source),
}

pub enum AudioAction {
    Speak {
        text: String,
        voice: Option<String>,
        dialog_id: Option<String>,
        interrupt_first: bool,
    },
    DialogAudio {
        clip: Clip,
        dialog_id: String,
    },
    PlayUrl {
        clip: Clip,
        dialog_id: Option<String>,
        interrupt_first: bool,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct QueueDeviceSnapshot {
    pub device_id: String,
    pub active: bool,
    pub pending_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueueSnapshot {
    pub dnd: DndPolicy,
    pub dnd_active_now: bool,
    pub devices: Vec<QueueDeviceSnapshot>,
}

/// Exclusive lease held for the lifetime of an arbitrated real-time PCM stream.
pub struct StreamLease {
    _release: oneshot::Sender<()>,
    pub cancelled: oneshot::Receiver<()>,
}

struct QueuedItem {
    priority: i32,

    source: TriggerSource,
    force: bool,
    action: AudioAction,
    backend: Arc<dyn SpeakerBackend>,
    done_tx: oneshot::Sender<Result<ArbiterOutcome>>,
    eval_time_override: Option<NaiveTime>,
}

mod actor;
pub mod conversation;
pub(crate) use actor::SpeakerHandle;
use actor::Work;
fn estimate_tts_duration(text: &str) -> Duration {
    let chars = text.chars().filter(|c| !c.is_whitespace()).count() as u64;
    let ms = (chars.saturating_mul(260) + 2_500).clamp(3_000, 30_000);
    Duration::from_millis(ms)
}

const MAX_HTTP_TEXT_BYTES: usize = 256 * 1024;
const MAX_HTTP_JSON_BYTES: usize = 1024 * 1024;
const MAX_HTTP_AUDIO_BYTES: usize = 32 * 1024 * 1024;
const MAX_SEQUENCE_ACTIONS: usize = 32;
const MAX_HTTP_RESPONSE_ACTIONS: usize = 16;
const MAX_SEQUENCE_DURATION: Duration = Duration::from_secs(180);

fn parse_http_action_method(raw: &str) -> Result<reqwest::Method> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "GET" => Ok(reqwest::Method::GET),
        "POST" => Ok(reqwest::Method::POST),
        "PUT" => Ok(reqwest::Method::PUT),
        "PATCH" => Ok(reqwest::Method::PATCH),
        "DELETE" => Ok(reqwest::Method::DELETE),
        _ => bail!("不支持的 HTTP 请求方法"),
    }
}

fn validate_http_action(
    method: &str,
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    parse_http_action_method(method)?;
    let parsed =
        reqwest::Url::parse(url.trim()).map_err(|_| anyhow::anyhow!("HTTP 请求地址无效"))?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.has_host()
            && parsed.username().is_empty()
            && parsed.password().is_none(),
        "HTTP 请求地址无效"
    );
    for (key, value) in headers {
        reqwest::header::HeaderName::from_bytes(key.as_bytes())?;
        reqwest::header::HeaderValue::from_str(value)?;
    }
    Ok(())
}

fn http_action_source(url: &str) -> String {
    reqwest::Url::parse(url.trim())
        .ok()
        .and_then(|u| {
            u.host_str().map(|host| {
                u.port()
                    .map(|port| format!("{host}:{port}"))
                    .unwrap_or_else(|| host.to_string())
            })
        })
        .unwrap_or_else(|| "invalid-url".into())
}

enum HttpActionOutcome {
    Ignored,
    Empty,
    Text(String),
    Json(String),
    Audio {
        bytes: axum::body::Bytes,
        content_type: String,
    },
}

async fn read_limited_http_body(
    mut response: reqwest::Response,
    limit: usize,
    label: &str,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| anyhow::anyhow!("读取 HTTP 响应失败：{}", err.without_url()))?
    {
        anyhow::ensure!(
            out.len().saturating_add(chunk.len()) <= limit,
            "HTTP 响应体过大（{label} 上限 {limit} 字节）"
        );
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn http_retry_backoff(failed_attempt: u32) -> Duration {
    Duration::from_millis(200 * u64::from(failed_attempt))
}

async fn execute_http_request(
    http: reqwest::Client,
    method: String,
    url: String,
    headers: std::collections::BTreeMap<String, String>,
    body: String,
    timeout_ms: Option<u64>,
    retries: u8,
    response_mode: xa_skill_protocol::HttpRequestResponseMode,
) -> Result<HttpActionOutcome> {
    let method = parse_http_action_method(&method)?;
    let parsed_url =
        reqwest::Url::parse(url.trim()).map_err(|_| anyhow::anyhow!("HTTP 请求地址无效"))?;
    let source_host = http_action_source(&url);
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(10_000).clamp(500, 60_000));
    let attempts = u32::from(retries) + 1;
    let mut last_error: Option<String> = None;
    let mut response: Option<reqwest::Response> = None;
    for attempt in 1..=attempts {
        let mut request = http
            .request(method.clone(), parsed_url.clone())
            .timeout(timeout);
        for (key, value) in &headers {
            request = request.header(key, value);
        }
        if !body.is_empty() {
            request = request.body(body.clone());
        }
        match request.send().await {
            Ok(resp) if resp.status().is_success() => {
                response = Some(resp);
                break;
            }
            Ok(resp) => {
                let status = resp.status();
                last_error = Some(format!(
                    "HTTP 请求失败（{} {source_host}）：HTTP {}",
                    method.as_str(),
                    status.as_u16()
                ));
                if attempt < attempts {
                    warn!(
                        event_name = "http.retry",
                        method = %method,
                        host = %source_host,
                        attempt,
                        attempts,
                        status = status.as_u16(),
                        "HTTP 请求失败，准备重试"
                    );
                    tokio::time::sleep(http_retry_backoff(attempt)).await;
                }
            }
            Err(err) => {
                let message = if err.is_timeout() {
                    format!(
                        "HTTP 请求失败（{} {source_host}）：请求超时",
                        method.as_str()
                    )
                } else {
                    format!(
                        "HTTP 请求失败（{} {source_host}）：{}",
                        method.as_str(),
                        err.without_url()
                    )
                };
                if attempt < attempts {
                    warn!(
                        event_name = "http.retry",
                        method = %method,
                        host = %source_host,
                        attempt,
                        attempts,
                        error = %message,
                        "HTTP 请求失败，准备重试"
                    );
                    tokio::time::sleep(http_retry_backoff(attempt)).await;
                }
                last_error = Some(message);
            }
        }
    }
    let response = response.ok_or_else(|| {
        anyhow::anyhow!(
            "{}",
            last_error.unwrap_or_else(|| {
                format!("HTTP 请求失败（{} {source_host}）", method.as_str())
            })
        )
    })?;
    let status = response.status();
    let content_type_raw = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mime = content_type_raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let outcome = match response_mode {
        xa_skill_protocol::HttpRequestResponseMode::Ignore => HttpActionOutcome::Ignored,
        xa_skill_protocol::HttpRequestResponseMode::Auto => {
            if status == reqwest::StatusCode::NO_CONTENT {
                HttpActionOutcome::Empty
            } else if mime.is_empty() || mime.starts_with("text/") {
                let bytes = read_limited_http_body(response, MAX_HTTP_TEXT_BYTES, "文本").await?;
                let text = String::from_utf8_lossy(&bytes).trim().to_string();
                if text.is_empty() {
                    HttpActionOutcome::Empty
                } else {
                    HttpActionOutcome::Text(text)
                }
            } else if mime == "application/json" || mime.ends_with("+json") {
                let bytes = read_limited_http_body(response, MAX_HTTP_JSON_BYTES, "JSON").await?;
                let text = String::from_utf8_lossy(&bytes).trim().to_string();
                if text.is_empty() {
                    HttpActionOutcome::Empty
                } else {
                    HttpActionOutcome::Json(text)
                }
            } else if mime.starts_with("audio/") || mime == "application/octet-stream" {
                let bytes = read_limited_http_body(response, MAX_HTTP_AUDIO_BYTES, "音频").await?;
                anyhow::ensure!(!bytes.is_empty(), "HTTP 音频响应为空");
                HttpActionOutcome::Audio {
                    bytes: axum::body::Bytes::from(bytes),
                    content_type: if mime.is_empty() {
                        "application/octet-stream".into()
                    } else {
                        mime
                    },
                }
            } else {
                bail!("不支持的 HTTP 响应类型：{mime}");
            }
        }
    };
    info!(
        event_name = "http.requested",
        method = %method,
        host = %source_host,
        status = status.as_u16(),
        retries,
        response_mode = match response_mode {
            xa_skill_protocol::HttpRequestResponseMode::Ignore => "ignore",
            xa_skill_protocol::HttpRequestResponseMode::Auto => "auto",
        },
        "HTTP 请求完成"
    );
    Ok(outcome)
}

fn parse_http_response_actions(
    body: &str,
    allow_udp: bool,
    has_more: bool,
) -> Result<Vec<xa_skill_protocol::VoiceAction>> {
    use xa_skill_protocol::{AudioSource, VoiceAction};
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Batch {
        actions: Vec<VoiceAction>,
    }
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|err| anyhow::anyhow!("HTTP JSON 响应解析失败：{err}"))?;
    let actions = if value.get("actions").is_some() {
        serde_json::from_value::<Batch>(value)
            .map_err(|err| anyhow::anyhow!("HTTP JSON 响应动作无效：{err}"))?
            .actions
    } else {
        vec![serde_json::from_value::<VoiceAction>(value)
            .map_err(|err| anyhow::anyhow!("HTTP JSON 响应动作无效：{err}"))?]
    };
    if actions.is_empty() {
        return Ok(actions);
    }
    anyhow::ensure!(
        actions.len() <= MAX_HTTP_RESPONSE_ACTIONS,
        "HTTP 响应动作数量超出限制"
    );
    for action in &actions {
        if matches!(
            action,
            VoiceAction::InvokeSkill { .. } | VoiceAction::HttpRequest { .. }
        ) {
            bail!("HTTP 响应不允许调用其他技能或发送 HTTP 请求");
        }
        if action.reply_options().is_some() {
            bail!("HTTP 响应不支持追问");
        }
        match action {
            VoiceAction::SendUdp { .. } => {
                anyhow::ensure!(allow_udp, "此 HTTP 步骤未允许响应动作发送 UDP 数据包");
            }
            VoiceAction::Audio { source, .. } | VoiceAction::PlayMedia { source, .. } => {
                let AudioSource::Url { url, direct: false } = source else {
                    bail!("HTTP 响应仅支持服务器中转的 HTTP(S) URL 音频");
                };
                crate::audio_proxy::validate(url)?;
            }
            _ => {}
        }
    }
    VoiceAction::validate_sequence(&actions).map_err(anyhow::Error::msg)?;
    if has_more
        && actions.iter().any(|action| {
            matches!(
                action,
                VoiceAction::PlayMedia { .. } | VoiceAction::Resume {} | VoiceAction::Stop {}
            )
        })
    {
        bail!("HTTP 响应中的播放媒体、恢复或停止动作必须位于整条规则最后");
    }
    Ok(actions)
}

enum PreparedAction {
    Voice(xa_skill_protocol::VoiceAction),
    InlineAudio(crate::audio_proxy::Source),
}

struct PreparedStep {
    access: crate::skills::SkillAccess,
    action: PreparedAction,
    audio: Option<crate::audio_proxy::Source>,
    udp_target: Arc<dyn SpeakerBackend>,
}

fn prepare_owned_step(
    owned: OwnedAction,
    devices: &crate::devices::SpeakerRegistry,
    backend: &Arc<dyn SpeakerBackend>,
) -> Result<PreparedStep> {
    use crate::audio_proxy::Source;
    use xa_skill_protocol::VoiceAction as Step;
    let OwnedAction { access, action } = owned;
    if matches!(action, Step::InvokeSkill { .. }) {
        bail!("skill invocation was not expanded");
    }
    if let Step::HttpRequest {
        method,
        url,
        headers,
        ..
    } = &action
    {
        validate_http_action(method, url, headers)?;
    }
    access.check(&action)?;
    let mut udp_target = backend.clone();
    let audio = match &action {
        Step::PlayMedia { source, .. }
            if matches!(source, xa_skill_protocol::AudioSource::PcmStream { .. }) =>
        {
            bail!("PCM stream audio is only supported for play_audio")
        }
        Step::Audio { source, .. } | Step::PlayMedia { source, .. } => {
            Some(Source::bind(source, &access)?)
        }
        Step::SendUdp { via: Some(via), .. } if via == "server" => None,
        Step::SendUdp { via, .. } => {
            if let Some(via) = via
                .as_ref()
                .filter(|via| via.as_str() != backend.device_id())
            {
                udp_target = devices
                    .get_backend(via)
                    .ok_or_else(|| anyhow::anyhow!("unknown speaker {via}"))?;
            }
            anyhow::ensure!(
                udp_target
                    .device_info()
                    .is_some_and(|d| d.speaker_caps.send_udp),
                "音箱不支持局域网发包"
            );
            None
        }
        _ => None,
    };
    Ok(PreparedStep {
        access,
        action: PreparedAction::Voice(action),
        audio,
        udp_target,
    })
}

fn enqueue_dynamic_actions(
    actions: Vec<xa_skill_protocol::VoiceAction>,
    access: &crate::skills::SkillAccess,
    devices: &crate::devices::SpeakerRegistry,
    backend: &Arc<dyn SpeakerBackend>,
    prepared: &mut std::collections::VecDeque<PreparedStep>,
    executed: usize,
) -> Result<()> {
    if actions.is_empty() {
        return Ok(());
    }
    anyhow::ensure!(
        executed
            .saturating_add(prepared.len())
            .saturating_add(actions.len())
            <= MAX_SEQUENCE_ACTIONS,
        "动态动作数量超出限制"
    );
    let mut new_steps = Vec::with_capacity(actions.len());
    for action in actions {
        new_steps.push(prepare_owned_step(
            OwnedAction {
                access: access.clone(),
                action,
            },
            devices,
            backend,
        )?);
    }
    for step in new_steps.into_iter().rev() {
        prepared.push_front(step);
    }
    Ok(())
}

async fn play_dialog_pcm(
    device_id: &str,
    item: &QueuedItem,
    dialog_id: &str,
    playback_id: &str,
    proxy: &crate::audio_proxy::AudioProxy,
    source: &crate::audio_proxy::Source,
    mut cancel_rx: oneshot::Receiver<()>,
) -> Result<()> {
    let crate::audio_proxy::Source::PcmStream {
        sample_rate,
        channels,
        format,
        ..
    } = source
    else {
        bail!("expected PCM stream source");
    };
    let sample_rate = *sample_rate;
    let channels = *channels;
    let format = format.clone();
    let started = std::time::Instant::now();

    let response = tokio::select! {
        biased;
        _ = &mut cancel_rx => Err(anyhow::anyhow!("audio reply dialog interrupted")),
        res = proxy.open_pcm_stream(source) => res,
    }?;
    let mut handle = item
        .backend
        .open_pcm_stream(PcmStreamParams {
            sample_rate,
            channels,
            format: format.clone(),
            meta: RoutingMeta {
                dialog_id: Some(dialog_id.to_string()),
                playback_id: Some(playback_id.to_string()),
                priority: item.priority,
            },
            interrupt_first: false,
        })
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    info!(
        event_name = "pcm.stream.started",
        %device_id,
        sample_rate,
        channels,
        format = %format,
        "开始实时 PCM 音频推送"
    );

    let mut stream = Box::pin(response.bytes_stream());
    let mut total_bytes = 0usize;
    let mut saw_chunk = false;
    let stream_res: Result<()> = async {
        loop {
            tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    bail!("audio reply dialog interrupted");
                }
                next = stream.next() => match next {
                    Some(Ok(bytes)) => {
                        if bytes.is_empty() {
                            continue;
                        }
                        if !saw_chunk {
                            saw_chunk = true;
                            info!(
                                event_name = "pcm.first_chunk",
                                %device_id,
                                elapsed_ms = started.elapsed().as_millis() as u64,
                                bytes = bytes.len(),
                                "收到技能首段 PCM 音频"
                            );
                        }
                        for part in bytes.chunks(MAX_PCM_CHUNK_BYTES) {
                            tokio::select! {
                                biased;
                                _ = &mut cancel_rx => {
                                    bail!("audio reply dialog interrupted");
                                }
                                res = handle.write_chunk(part.to_vec()) => {
                                    res.map_err(|err| anyhow::anyhow!("{err}"))?;
                                }
                            }
                            total_bytes += part.len();
                        }
                    }
                    Some(Err(err)) => {
                        bail!("读取技能 PCM 音频流失败：{err}");
                    }
                    None => break,
                }
            }
        }
        Ok(())
    }
    .await;

    match stream_res {
        Ok(()) => {
            let finish_res: Result<()> = tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    Err(anyhow::anyhow!("audio reply dialog interrupted"))
                }
                res = handle.finish() => res.map_err(|err| anyhow::anyhow!("{err}")),
            };
            finish_res?;
            info!(
                event_name = "playback.finished",
                %device_id,
                bytes = total_bytes,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "回复音频 PCM 播放完成"
            );
            Ok(())
        }
        Err(err) => {
            let _ = handle.cancel().await;
            Err(err)
        }
    }
}

async fn execute_audio_item(
    device_id: &str,
    item: &QueuedItem,
    playback: Option<&Arc<PlaybackCoordinator>>,
    voice_tts: Option<&(Arc<crate::voice_engine::VoiceEngineBridge>, crate::audio_proxy::AudioProxy)>,
) -> Result<()> {
    let is_proactive_foreground = item.source == TriggerSource::Proactive;
    let wait_for_eof = matches!(item.action, AudioAction::PlayUrl { .. });

    xa_log::set("device_id", device_id);
    xa_log::set("backend", item.backend.mode().as_str());
    let playback_id = format!("reply-{}", uuid::Uuid::new_v4());
    if !matches!(item.action, AudioAction::Speak { .. }) {
        xa_log::set("playback_id", playback_id.clone());
    }
    // Register only once the item leaves the queue. The speaker fetches it after ACK.
    let prepared = match &item.action {
        AudioAction::DialogAudio { clip, .. } | AudioAction::PlayUrl { clip, .. } => {
            Some(match clip {
                Clip::Direct(url) => PreparedClip::Url(url.clone(), None),
                Clip::Skill(proxy, source) => match source {
                    crate::audio_proxy::Source::PcmStream { .. } => {
                        PreparedClip::Pcm(proxy.clone(), source.clone())
                    }
                    _ => {
                        let (url, lease) = proxy.register(source.clone(), false)?;
                        PreparedClip::Url(url, lease)
                    }
                },
            })
        }
        _ => None,
    };
    let announcement_seq = if is_proactive_foreground {
        if let Some(coord) = playback {
            Some(
                coord
                    .begin_announcement(device_id, item.backend.clone(), wait_for_eof)
                    .await,
            )
        } else {
            None
        }
    } else {
        None
    };

    let exec_res = match &item.action {
        AudioAction::Speak {
            text,
            voice,
            dialog_id,
            interrupt_first,
        } => {
            info!(event_name="tts.requested",%device_id,"请求文字播报");
            let meta = RoutingMeta {
                dialog_id: dialog_id.clone(),
                playback_id: None,
                priority: item.priority,
            };
            let result = if let Some((ve, proxy)) = voice_tts {
                let tts_cfg = ve.raw_settings().tts;
                if tts_cfg.provider != crate::store::TtsProviderConfig::Factory {
                    crate::tts::speak_with_provider(
                        ve.http_client(),
                        proxy,
                        item.backend.as_ref(),
                        &tts_cfg,
                        text,
                        voice.clone(),
                        meta,
                        *interrupt_first,
                    )
                    .await
                    .map_err(|e| xa_backend::BackendError::CommandFailed(format!("{e:#}")))
                } else {
                    item.backend
                        .speak(SpeakCmd {
                            text: text.clone(),
                            voice: voice.clone(),
                            meta,
                            interrupt_first: *interrupt_first,
                        })
                        .await
                }
            } else {
                item.backend
                    .speak(SpeakCmd {
                        text: text.clone(),
                        voice: voice.clone(),
                        meta,
                        interrupt_first: *interrupt_first,
                    })
                    .await
            };
            if result.is_ok() {
                info!(event_name = "tts.ack", "音箱已确认播报命令");
            }
            result
        }
        AudioAction::DialogAudio { dialog_id, .. } => {
            let id = playback_id;
            match prepared.expect("prepared clip") {
                PreparedClip::Url(url, _lease) => {
                    let Some(finished) = playback.and_then(|coord| {
                        coord.watch_dialog_audio(device_id, dialog_id, id.clone())
                    }) else {
                        bail!("audio reply dialog no longer active");
                    };
                    info!(event_name="playback.requested",%device_id,"请求播放回复音频");
                    item.backend
                        .play_url(PlayUrlCmd {
                            url: url.clone(),
                            meta: RoutingMeta {
                                dialog_id: Some(dialog_id.clone()),
                                playback_id: Some(id),
                                priority: item.priority,
                            },
                            interrupt_first: item
                                .backend
                                .backend_capabilities()
                                .explicit_reply_interrupt,
                            seek_ms: None,
                        })
                        .await?;
                    tracing::debug!(event_name = "playback.ack", "音箱已确认播放命令");
                    // PlayUrl ACK only confirms dispatch. Keep the queue leased through EOF.
                    match tokio::time::timeout(Duration::from_secs(300), finished).await {
                        Ok(Ok(())) => {
                            info!(event_name="playback.finished",%device_id,"回复音频播放完成")
                        }
                        Ok(Err(_)) => bail!("audio reply dialog interrupted"),
                        Err(_) => {
                            let _ = item
                                .backend
                                .playback_ctrl(xa_agent_protocol::PlaybackAction::GetStatus)
                                .await;
                            warn!(event_name="playback.timeout",%device_id,"等待播放结束超时");
                            bail!("unconfirmed playback completion");
                        }
                    }
                    Ok(())
                }
                PreparedClip::Pcm(proxy, source) => {
                    let Some(cancel_rx) = playback
                        .and_then(|coord| coord.watch_dialog_pcm(device_id, dialog_id, id.clone()))
                    else {
                        bail!("audio reply dialog no longer active");
                    };
                    info!(event_name="playback.requested",%device_id,"请求播放回复音频");
                    let result = play_dialog_pcm(
                        device_id, item, dialog_id, &id, &proxy, &source, cancel_rx,
                    )
                    .await;
                    if let Some(coord) = playback {
                        coord.clear_dialog_pcm(device_id, dialog_id, &id);
                    }
                    result
                        .map_err(|err| xa_backend::BackendError::CommandFailed(format!("{err:#}")))
                }
            }
        }
        AudioAction::PlayUrl {
            dialog_id,
            interrupt_first,
            ..
        } => {
            let id = playback_id;
            let (url, lease) = match prepared.expect("prepared clip") {
                PreparedClip::Url(url, lease) => (url, lease),
                PreparedClip::Pcm(_, _) => {
                    bail!("PCM stream audio is only supported for voice dialog replies")
                }
            };
            if let Some(coord) = playback {
                coord.start_clip(id.clone(), lease);
            }
            info!(event_name="playback.requested",%device_id,"请求播放短音频");
            let res = item
                .backend
                .play_url(PlayUrlCmd {
                    url: url.clone(),
                    meta: RoutingMeta {
                        dialog_id: dialog_id.clone(),
                        playback_id: Some(id.clone()),
                        priority: item.priority,
                    },
                    interrupt_first: *interrupt_first,
                    seek_ms: None,
                })
                .await;
            if let Err(ref err) = res {
                if let Some(coord) = playback {
                    coord.cancel_clip(&id);
                }
                warn!(%device_id, mode = ?item.backend.mode(), error = %err, "backend play_url execution failed");
            }
            res
        }
    };

    if let (Some(coord), Some(seq)) = (playback, announcement_seq) {
        if wait_for_eof && exec_res.is_ok() {
            let coord = coord.clone();
            let id = device_id.to_owned();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(300)).await;
                coord.end_announcement(&id, seq, None, None).await;
            });
        } else {
            // Enhanced `xa-agent` waits for `play_status_broadcast_event` (status 1 -> 0)
            // before ACKing `Speak`, so TTS has already finished. Cloud MiNA returns
            // asynchronously and falls back to `estimate_tts_duration`.
            let delayed_resume = if exec_res.is_ok()
                && item.backend.backend_capabilities().async_speak_completion
            {
                match &item.action {
                    AudioAction::Speak { text, .. } => Some(estimate_tts_duration(text)),
                    _ => None,
                }
            } else {
                None
            };
            coord
                .end_announcement(device_id, seq, Some(item.backend.clone()), delayed_resume)
                .await;
        }
    }

    exec_res.map_err(|e| anyhow::anyhow!("{e}"))
}

pub struct SpeakerRuntime {
    store: PersistentStore,
    dnd: Arc<RwLock<DndPolicy>>,
    dnd_write_lock: Mutex<()>,
    queues: Mutex<HashMap<String, Arc<SpeakerHandle>>>,
    connections: Mutex<HashMap<String, xa_backend::ConnectionId>>,
    http: reqwest::Client,

    playback: Option<Arc<PlaybackCoordinator>>,
    audio_bus: Option<Arc<crate::audio_bus::AudioBus>>,
    audio_sessions: Option<Arc<crate::audio_session::AudioSessionRouter>>,
    voice_tts: Option<(Arc<crate::voice_engine::VoiceEngineBridge>, crate::audio_proxy::AudioProxy)>,
    shutting_down: Arc<std::sync::atomic::AtomicBool>,
}

impl SpeakerRuntime {
    #[allow(dead_code)]
    pub fn new(store: PersistentStore) -> Result<Self> {
        Self::with_playback(store, None)
    }

    pub fn with_playback(
        store: PersistentStore,
        playback: Option<Arc<PlaybackCoordinator>>,
    ) -> Result<Self> {
        let mut dnd = store.load_dnd()?;
        normalize_dnd_policy(&mut dnd);
        if let Some(ref coord) = playback {
            coord.set_resume_after_interrupt(dnd.resume_music_after_interrupt);
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            store,
            dnd: Arc::new(RwLock::new(dnd)),
            dnd_write_lock: Mutex::new(()),
            queues: Mutex::new(HashMap::new()),
            connections: Mutex::new(HashMap::new()),
            http,

            playback,
            audio_bus: None,
            audio_sessions: None,
            voice_tts: None,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    /// Enables external TTS routing (Wyoming / OpenAI) for `AudioAction::Speak`.
    pub fn with_voice_tts(
        mut self,
        voice_engine: Arc<crate::voice_engine::VoiceEngineBridge>,
        audio_proxy: crate::audio_proxy::AudioProxy,
    ) -> Self {
        self.voice_tts = Some((voice_engine, audio_proxy));
        self
    }

    /// Enables realtime audio sessions for this runtime. Session lifecycle is
    /// owned by each device's speaker actor; the runtime only supplies the shared
    /// audio bus and uplink router dependencies.
    pub fn with_realtime_audio(
        mut self,
        audio_bus: Arc<crate::audio_bus::AudioBus>,
        audio_sessions: Arc<crate::audio_session::AudioSessionRouter>,
    ) -> Self {
        self.audio_bus = Some(audio_bus);
        self.audio_sessions = Some(audio_sessions);
        self
    }

    pub fn get_dnd(&self) -> DndPolicy {
        self.dnd.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_dnd(&self, mut policy: DndPolicy) -> Result<DndPolicy> {
        normalize_dnd_policy(&mut policy);
        validate_hhmm(&policy.start_time)?;
        validate_hhmm(&policy.end_time)?;
        for (day, slot) in &policy.schedule {
            validate_hhmm(&slot.start_time)
                .map_err(|e| anyhow::anyhow!("day {day} start_time invalid: {e}"))?;
            validate_hhmm(&slot.end_time)
                .map_err(|e| anyhow::anyhow!("day {day} end_time invalid: {e}"))?;
        }
        let _write_guard = self
            .dnd_write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.store.save_dnd(&policy)?;
        {
            let mut guard = self.dnd.write().unwrap_or_else(|e| e.into_inner());
            *guard = policy.clone();
        }
        if let Some(ref coord) = self.playback {
            coord.set_resume_after_interrupt(policy.resume_music_after_interrupt);
            for h in self.queues.lock().unwrap().values() {
                if let Some(f) = &h.focus {
                    f.set_resume_after_interrupt(policy.resume_music_after_interrupt)
                }
            }
        }
        info!(
            category = "system",
            event_name = "dnd.updated",
            enabled = policy.enabled,
            days_enabled = policy.schedule.values().filter(|s| s.enabled).count(),
            "updated global DND policy"
        );
        Ok(policy)
    }

    pub fn queue_snapshot(&self) -> QueueSnapshot {
        let dnd = self.get_dnd();
        let dnd_active_now = is_in_dnd_window(&dnd, Local::now().time());
        let queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        let mut devices: Vec<QueueDeviceSnapshot> = queues
            .iter()
            .map(|(device_id, q)| {
                let snapshot = q.snapshot.borrow();
                let pending_count = snapshot.pending;
                let active = snapshot.active;
                QueueDeviceSnapshot {
                    device_id: device_id.clone(),
                    active,
                    pending_count,
                }
            })
            .collect();
        devices.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        QueueSnapshot {
            dnd,
            dnd_active_now,
            devices,
        }
    }

    #[cfg(test)]
    pub(crate) fn tracked_connection(&self, id: &str) -> Option<xa_backend::ConnectionId> {
        self.connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .copied()
    }

    pub(crate) fn speaker(&self, id: &str) -> Arc<SpeakerHandle> {
        // Lock order: connections -> queues, matching connection lifecycle
        // updates so an actor created after Connected still inherits the
        // current connection generation.
        let connections = self
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let initial_connection = connections
            .get(id)
            .copied()
            .unwrap_or(xa_backend::ConnectionId::NONE);
        self.queues
            .lock()
            .unwrap()
            .entry(id.to_owned())
            .or_insert_with(|| {
                SpeakerHandle::start_with_shutdown(
                    id.to_owned(),
                    self.playback.as_ref().map(|p| p.for_speaker()),
                    self.audio_bus.clone(),
                    self.audio_sessions.clone(),
                    self.shutting_down.clone(),
                    initial_connection,
                )
            })
            .clone()
    }
    pub fn focus(&self, id: &str) -> Arc<PlaybackCoordinator> {
        self.speaker(id).focus.clone().expect("playback runtime")
    }
    pub async fn clear_for_skill(&self, skill: &str, devices: &crate::devices::SpeakerRegistry) {
        let speakers: Vec<_> = self
            .queues
            .lock()
            .unwrap()
            .iter()
            .map(|(id, h)| (id.clone(), h.clone()))
            .collect();
        for (id, h) in speakers {
            if h.conversation.active_skill(&id).as_deref() == Some(skill) {
                h.reset().await;
                h.conversation
                    .end(&id, devices.get_backend(&id), "skill_stopped")
                    .await;
                if let Some(p) = &h.focus {
                    p.end_foreground_dialog(&id, "", devices.get_backend(&id));
                }
            }
        }
    }
    /// Signals all active realtime sessions and waits for their unified cleanup
    /// path to release capture, playback and speaker foreground ownership.
    pub async fn stop_all_realtime(&self) {
        // Refuse new sessions before taking the device snapshot so a handle
        // created concurrently still inherits the shutdown state.
        self.shutting_down
            .store(true, std::sync::atomic::Ordering::Release);
        let handles: Vec<_> = self
            .queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        let results = futures_util::future::join_all(handles.into_iter().map(|handle| async move {
            let id = handle.id.clone();
            // One absolute deadline covers both enqueueing the stop request
            // and waiting for cleanup, so a full actor mailbox cannot hang
            // global shutdown past the timeout.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
            let result: Result<RealtimeExit, String> = tokio::time::timeout_at(deadline, async {
                let rx = handle
                    .realtime_stop_receiver()
                    .await
                    .map_err(|err| err.to_string())?;
                rx.await.map_err(|_| "stop waiter closed".to_string())
            })
            .await
            .map_err(|_| "timed out".to_string())
            .and_then(|res| res);
            (id, result)
        }))
        .await;
        for (id, result) in results {
            match result {
                Ok(RealtimeExit::Clean) => {}
                Ok(RealtimeExit::CleanupFailed) => {
                    tracing::warn!(speaker = %id, "realtime audio session cleanup failed during shutdown");
                }
                Err(err) => {
                    tracing::warn!(speaker = %id, error = %err, "waiting for realtime audio session cleanup failed during shutdown");
                }
            }
        }
    }

    pub async fn connection_established(&self, id: &str, generation: xa_backend::ConnectionId) {
        let handle = {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            connections.insert(id.to_string(), generation);
            self.queues
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(id)
                .cloned()
        };
        if let Some(handle) = handle {
            handle.connection_established(generation).await;
        }
    }

    /// Clears any tracked transport binding for a device (for example when its
    /// active backend switches away from Agent without closing the underlying
    /// management socket). The actor is retained and receives ConnectionLost
    /// for the generation it was actually holding.
    pub async fn disconnect_device(&self, id: &str) {
        let (generation, handle) = {
            let mut connections = self
                .connections
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let generation = connections.remove(id);
            let handle = self
                .queues
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(id)
                .cloned();
            (generation, handle)
        };
        if let (Some(generation), Some(handle)) = (generation, handle) {
            handle.connection_lost(generation).await;
        }
    }

    /// Stops device activity and blocks new realtime starts while the
    /// backend binding is switched. The timing guarantees that realtime
    /// hardware cleanup completes before the old backend enters standby or the
    /// new backend is bound. The device's speaker actor is kept registered so
    /// only one actor ever owns the physical speaker lifecycle.
    pub async fn begin_device_switch(&self, id: &str) -> Result<()> {
        self.speaker(id).begin_mode_switch().await
    }

    pub async fn end_device_switch(&self, id: &str) {
        let handle = self
            .queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned();
        if let Some(handle) = handle {
            handle.end_mode_switch().await;
        }
    }

    pub async fn stop_realtime_for_skill(&self, skill_id: &str) {
        let handles: Vec<_> = self
            .queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for handle in handles {
            handle.realtime_stop_for_skill(skill_id).await;
        }
    }

    /// Synchronously detaches a device handle from the runtime map so later
    /// callbacks cannot reuse stale state while cleanup proceeds asynchronously.
    pub(crate) fn detach(&self, id: &str) -> Option<Arc<SpeakerHandle>> {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
    }

    pub(crate) async fn cleanup_removed(&self, id: &str, handle: Arc<SpeakerHandle>) {
        handle.reset().await;
        handle.conversation.end(id, None, "offline").await;
        if let Some(p) = &handle.focus {
            p.on_device_offline(id).await
        }
    }

    pub async fn remove(&self, id: &str) {
        if let Some(handle) = self.detach(id) {
            self.cleanup_removed(id, handle).await;
        }
    }
    pub async fn run<T: Send + 'static>(
        &self,
        id: &str,
        source: TriggerSource,
        priority: i32,
        task: impl std::future::Future<Output = T> + Send + 'static,
    ) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.speaker(id)
            .request(Work {
                source,
                priority,
                run: Box::pin(async move {
                    if !tx.is_closed() {
                        let _ = tx.send(task.await);
                    }
                }),
            })
            .await?;
        Ok(rx.await?)
    }
    /// Evaluates DND and acquires an exclusive device lease for a real-time PCM stream.
    /// Returns `Ok(None)` if skipped due to DND.
    pub async fn acquire_stream_lease(
        &self,
        device_id: &str,
        source: TriggerSource,
        force: bool,
    ) -> Result<Option<StreamLease>> {
        let policy = self.get_dnd();
        if policy.enabled
            && is_in_dnd_window(&policy, Local::now().time())
            && !force
            && source != TriggerSource::Voice
        {
            info!(%device_id, "skipped proactive PCM stream because global DND is active");
            return Ok(None);
        }

        let (release, wait) = oneshot::channel();
        let (grant, ready) = oneshot::channel();
        let (cancel, cancelled) = oneshot::channel();
        self.speaker(device_id)
            .request(Work {
                source,
                priority: xa_skill_protocol::priority::VOICE,
                run: Box::pin(async move {
                    let _cancel = cancel;
                    if grant.send(()).is_ok() {
                        let _ = wait.await;
                    }
                }),
            })
            .await?;
        ready.await?;
        Ok(Some(StreamLease {
            _release: release,
            cancelled,
        }))
    }

    /// Resolve and authorize the entire response before dispatching its first effect.
    pub async fn deliver_sequence(
        &self,
        devices: &crate::devices::SpeakerRegistry,
        backend: Arc<dyn SpeakerBackend>,
        invoke: Invocation<'_>,
        actions: Vec<xa_skill_protocol::VoiceAction>,
        proxy: &crate::audio_proxy::AudioProxy,
        access: &crate::skills::SkillAccess,
    ) -> Result<()> {
        let steps = actions
            .into_iter()
            .map(|action| OwnedAction {
                access: access.clone(),
                action,
            })
            .collect();
        self.deliver_sequence_steps(devices, backend, invoke, steps, proxy)
            .await
            .map(|_| ())
    }

    /// Execute already-expanded actions owned by one or more skill instances.
    pub async fn deliver_sequence_steps(
        &self,
        devices: &crate::devices::SpeakerRegistry,
        backend: Arc<dyn SpeakerBackend>,
        invoke: Invocation<'_>,
        steps: Vec<OwnedAction>,
        proxy: &crate::audio_proxy::AudioProxy,
    ) -> Result<DeliverySummary> {
        use crate::audio_proxy::Source;
        use crate::playback::CoreMediaPlayRequest;
        use xa_agent_protocol::PlaybackAction;
        use xa_skill_protocol::{priority, VoiceAction as Step};
        let actions: Vec<Step> = steps.iter().map(|step| step.action.clone()).collect();
        match invoke {
            Invocation::Voice(_) => Step::validate_expanded_sequence(&actions),
            _ => Step::validate_non_voice(&actions),
        }
        .map_err(anyhow::Error::msg)?;
        let source = if matches!(invoke, Invocation::Proactive) {
            TriggerSource::Proactive
        } else {
            TriggerSource::Voice
        };
        let priority = if source == TriggerSource::Proactive {
            priority::REMINDER
        } else {
            priority::VOICE
        };
        let dialog = match invoke {
            Invocation::Voice(id) => Some(id.to_string()),
            _ => None,
        };
        let mut prepared: std::collections::VecDeque<PreparedStep> =
            std::collections::VecDeque::new();
        for owned in steps {
            prepared.push_back(prepare_owned_step(owned, devices, &backend)?);
        }
        let id = backend.device_id();
        let mut executed = 0usize;
        let mut summary = DeliverySummary::default();
        let mut spoken_texts: Vec<String> = Vec::new();
        let sequence_deadline = tokio::time::Instant::now() + MAX_SEQUENCE_DURATION;
        while let Some(prep) = prepared.pop_front() {
            anyhow::ensure!(
                tokio::time::Instant::now() < sequence_deadline,
                "组合执行超时（{} 秒）",
                MAX_SEQUENCE_DURATION.as_secs()
            );
            executed += 1;
            let index = executed;
            let total = executed + prepared.len();
            let PreparedStep {
                access,
                action,
                audio,
                udp_target,
            } = prep;
            let owner_id = access.id.clone();
            let mut log_fields = xa_log::current();
            if let Some(caller) = log_fields
                .get("skill_id")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .filter(|caller| caller != &owner_id)
            {
                log_fields.insert("invoked_by".into(), caller.into());
            }
            log_fields.insert("skill_id".into(), owner_id.clone().into());
            let result: Result<()> = xa_log::scope(log_fields, async {
                if let PreparedAction::Voice(step) = &action {
                    access.check(step)?;
                }
                if source == TriggerSource::Proactive {
                    anyhow::ensure!(access.allows("proactive"), "missing proactive permission");
                    anyhow::ensure!(
                        !is_in_dnd_window(&self.get_dnd(), Local::now().time()),
                        "dnd_active"
                    );
                }
                let name: String = match &action {
                    PreparedAction::InlineAudio(_) => "play_audio".to_string(),
                    PreparedAction::Voice(step) => serde_json::to_value(step)?["type"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                };
                info!(event_name="action.started",action=%name,step=index,total,"执行技能动作");
                match action {
                    PreparedAction::InlineAudio(clip_source) => {
                        let clip = Clip::Skill(proxy.clone(), clip_source);
                        let action = if let Some(dialog_id) = dialog.clone() {
                            AudioAction::DialogAudio { clip, dialog_id }
                        } else {
                            AudioAction::PlayUrl {
                                clip,
                                dialog_id: None,
                                interrupt_first: false,
                            }
                        };
                        let outcome = self
                            .submit(backend.clone(), action, priority, source, false)
                            .await?;
                        anyhow::ensure!(
                            outcome.accepted,
                            "播放被跳过 {:?}",
                            outcome.skipped_reason
                        );
                        summary.had_output = true;
                    }
                    PreparedAction::Voice(step) => match step {
                        Step::Speak { text, voice, .. } => {
                            let caps = backend.backend_capabilities();
                            let duration = estimate_tts_duration(&text);
                            let spoken_text = text.clone();
                            let voice = devices.resolve_tts_voice(backend.device_id(), voice);
                            let outcome = self
                                .submit(
                                    backend.clone(),
                                    AudioAction::Speak {
                                        text,
                                        voice,
                                        dialog_id: dialog.clone(),
                                        interrupt_first: caps.explicit_reply_interrupt
                                            && dialog.is_some(),
                                    },
                                    priority,
                                    source,
                                    false,
                                )
                                .await?;
                            anyhow::ensure!(
                                outcome.accepted,
                                "播报被跳过 {:?}",
                                outcome.skipped_reason
                            );
                            spoken_texts.push(spoken_text);
                            summary.had_output = true;
                            if caps.async_speak_completion && !prepared.is_empty() {
                                // Asynchronous reply backends acknowledge speak before playback
                                // finishes; wait an estimated duration before the next action so
                                // the sequence does not overlap.
                                tokio::time::sleep(duration).await;
                            }
                        }
                        Step::Audio { .. } => {
                            let clip = Clip::Skill(proxy.clone(), audio.unwrap());
                            let action = if let Some(dialog_id) = dialog.clone() {
                                AudioAction::DialogAudio { clip, dialog_id }
                            } else {
                                AudioAction::PlayUrl {
                                    clip,
                                    dialog_id: None,
                                    interrupt_first: false,
                                }
                            };
                            let outcome = self
                                .submit(backend.clone(), action, priority, source, false)
                                .await?;
                            anyhow::ensure!(
                                outcome.accepted,
                                "播放被跳过 {:?}",
                                outcome.skipped_reason
                            );
                            summary.had_output = true;
                        }
                        Step::PlayMedia {
                            title,
                            duration_sec,
                            seek_ms,
                            resumable,
                            ..
                        } => {
                            let (session_id, ticket) = match invoke {
                                Invocation::Media(s, t) => (Some(s.to_owned()), Some(t)),
                                _ => (None, None),
                            };
                            let focus = self.focus(id);
                            let owner = access.id.clone();
                            let reserved = access.media_id.clone();
                            let target = backend.clone();
                            let proxy = proxy.clone();
                            let dialog_id = dialog.clone();
                            let outcome = self
                                .run(id, source, priority::MUSIC, async move {
                                    let (url, lease) = proxy.register(audio.unwrap(), true)?;
                                    let req = CoreMediaPlayRequest {
                                        session_id,
                                        url,
                                        title,
                                        duration_sec,
                                        seek_ms,
                                        resumable,
                                        dialog_id,
                                    };
                                    focus
                                        .play_bound(&owner, target, req, reserved, ticket, lease)
                                        .await
                                        .map_err(anyhow::Error::msg)
                                })
                                .await??;
                            anyhow::ensure!(
                                outcome.accepted,
                                "媒体请求被拒绝 {:?}",
                                outcome.skipped_reason
                            );
                        }
                        Step::HttpRequest {
                            method,
                            url,
                            headers,
                            body,
                            timeout_ms,
                            retries,
                            response_mode,
                            allow_udp,
                        } => {
                            let http = self.http.clone();
                            let remaining = sequence_deadline
                                .saturating_duration_since(tokio::time::Instant::now());
                            anyhow::ensure!(
                                !remaining.is_zero(),
                                "组合执行超时（{} 秒）",
                                MAX_SEQUENCE_DURATION.as_secs()
                            );
                            let outcome = tokio::time::timeout(
                                remaining,
                                self.run(id, source, priority, async move {
                                    execute_http_request(
                                        http,
                                        method,
                                        url,
                                        headers,
                                        body,
                                        timeout_ms,
                                        retries,
                                        response_mode,
                                    )
                                    .await
                                }),
                            )
                            .await
                            .map_err(|_| {
                                anyhow::anyhow!(
                                    "组合执行超时（{} 秒）",
                                    MAX_SEQUENCE_DURATION.as_secs()
                                )
                            })???;
                            match outcome {
                                HttpActionOutcome::Ignored | HttpActionOutcome::Empty => {}
                                HttpActionOutcome::Text(text) => {
                                    enqueue_dynamic_actions(
                                        vec![Step::Speak {
                                            text,
                                            voice: None,
                                            expect_reply: None,
                                        }],
                                        &access,
                                        devices,
                                        &backend,
                                        &mut prepared,
                                        executed,
                                    )?;
                                }
                                HttpActionOutcome::Json(body) => {
                                    let has_more = !prepared.is_empty();
                                    let actions =
                                        parse_http_response_actions(&body, allow_udp, has_more)?;
                                    enqueue_dynamic_actions(
                                        actions,
                                        &access,
                                        devices,
                                        &backend,
                                        &mut prepared,
                                        executed,
                                    )?;
                                }
                                HttpActionOutcome::Audio {
                                    bytes,
                                    content_type,
                                } => {
                                    anyhow::ensure!(
                                        executed.saturating_add(prepared.len()).saturating_add(1)
                                            <= MAX_SEQUENCE_ACTIONS,
                                        "动态动作数量超出限制"
                                    );
                                    let clip_source = Source::Bytes {
                                        bytes,
                                        content_type,
                                    };
                                    prepared.push_front(PreparedStep {
                                        access: access.clone(),
                                        action: PreparedAction::InlineAudio(clip_source),
                                        audio: None,
                                        udp_target: backend.clone(),
                                    });
                                }
                            }
                        }
                        Step::Delay { duration_ms } => {
                            let duration = Duration::from_millis(duration_ms);
                            let remaining = sequence_deadline
                                .saturating_duration_since(tokio::time::Instant::now());
                            anyhow::ensure!(
                                duration <= remaining,
                                "组合执行超时（{} 秒）",
                                MAX_SEQUENCE_DURATION.as_secs()
                            );
                            info!(
                                event_name = "delay.started",
                                duration_ms, "延迟等待后继续执行"
                            );
                            tokio::time::sleep(duration).await;
                        }
                        Step::Resume {} if self.focus(id).request_skill_resume(id).await => {}
                        other => {
                            let focus = self.focus(id);
                            let target = backend.clone();
                            self.run(id, source, priority, async move {
                                let id = target.device_id();
                                match other {
                                    Step::SendUdp { packet, via } => {
                                        if via.as_deref() == Some("server") {
                                            server_udp(&packet).await?
                                        } else {
                                            udp_target.send_udp(packet).await?
                                        }
                                    }
                                    Step::SetVolume { value } => {
                                        target
                                            .playback_ctrl(PlaybackAction::SetVolume {
                                                volume: value,
                                            })
                                            .await?
                                    }
                                    Step::Pause {} => {
                                        target.playback_ctrl(PlaybackAction::Pause).await?;
                                        focus.user_pause(id);
                                    }
                                    Step::Resume {} => {
                                        target.playback_ctrl(PlaybackAction::Play).await?;
                                        focus.user_resume(id);
                                    }
                                    Step::Stop {} => {
                                        focus.on_global_stop(id, Some(target.clone())).await
                                    }
                                    _ => bail!("unsupported skill action"),
                                }
                                Ok::<_, anyhow::Error>(())
                            })
                            .await??;
                        }
                    },
                }
                Ok::<_, anyhow::Error>(())
            })
            .await;
            result.map_err(|e| anyhow::anyhow!("action {index}: {e:#}"))?;
        }
        summary.transcript = spoken_texts.join(" ");
        Ok(summary)
    }

    pub async fn submit(
        &self,
        backend: Arc<dyn SpeakerBackend>,
        action: AudioAction,
        priority_val: i32,
        source: TriggerSource,
        force: bool,
    ) -> Result<ArbiterOutcome> {
        self.submit_inner(backend, action, priority_val, source, force, None)
            .await
    }

    #[cfg(test)]
    pub async fn submit_at(
        &self,
        backend: Arc<dyn SpeakerBackend>,
        action: AudioAction,
        priority_val: i32,
        source: TriggerSource,
        force: bool,
        now_time: NaiveTime,
    ) -> Result<ArbiterOutcome> {
        self.submit_inner(backend, action, priority_val, source, force, Some(now_time))
            .await
    }

    async fn submit_inner(
        &self,
        backend: Arc<dyn SpeakerBackend>,
        action: AudioAction,
        priority_val: i32,
        source: TriggerSource,
        force: bool,
        eval_time_override: Option<NaiveTime>,
    ) -> Result<ArbiterOutcome> {
        let now_time = eval_time_override.unwrap_or_else(|| Local::now().time());
        let policy = self.get_dnd();
        if policy.enabled
            && is_in_dnd_window(&policy, now_time)
            && !force
            && source != TriggerSource::Voice
        {
            info!(
                device_id = %backend.device_id(),
                "skipped proactive playback because global DND is active"
            );
            return Ok(ArbiterOutcome {
                accepted: false,
                skipped_reason: Some("dnd_active".to_string()),
            });
        }

        let device_id = backend.device_id().to_string();
        let (done_tx, done_rx) = oneshot::channel();
        let item = QueuedItem {
            priority: priority_val,
            source,
            force,
            action,
            backend,
            done_tx,
            eval_time_override,
        };
        let policy = self.dnd.clone();
        let playback = self.speaker(&device_id).focus.clone();
        let voice_tts = self.voice_tts.clone();
        self.speaker(&device_id)
            .request(Work {
                source,
                priority: priority_val,
                run: Box::pin(async move {
                    if item.done_tx.is_closed() {
                        return;
                    }
                    let dnd = policy.read().unwrap().clone();
                    let time = item
                        .eval_time_override
                        .unwrap_or_else(|| Local::now().time());
                    let result = if dnd.enabled
                        && is_in_dnd_window(&dnd, time)
                        && !item.force
                        && item.source != TriggerSource::Voice
                    {
                        Ok(ArbiterOutcome {
                            accepted: false,
                            skipped_reason: Some("dnd_active".into()),
                        })
                    } else {
                        execute_audio_item(&device_id, &item, playback.as_ref(), voice_tts.as_ref())
                            .await
                            .map(|_| ArbiterOutcome {
                                accepted: true,
                                skipped_reason: None,
                            })
                    };
                    let _ = item.done_tx.send(result);
                }),
            })
            .await?;
        match done_rx.await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(err)) => Err(err),
            Err(_) => bail!("speaker request cancelled or queue full"),
        }
    }
}

pub fn validate_hhmm(s: &str) -> Result<NaiveTime> {
    NaiveTime::parse_from_str(s.trim(), "%H:%M")
        .map_err(|_| anyhow::anyhow!("invalid time `{s}`: expected HH:MM (24-hour)"))
}

pub fn normalize_dnd_policy(policy: &mut DndPolicy) {
    let fallback_start = if validate_hhmm(&policy.start_time).is_ok() {
        policy.start_time.trim().to_string()
    } else {
        "23:00".to_string()
    };
    let fallback_end = if validate_hhmm(&policy.end_time).is_ok() {
        policy.end_time.trim().to_string()
    } else {
        "07:30".to_string()
    };
    policy.start_time = fallback_start.clone();
    policy.end_time = fallback_end.clone();
    policy.schedule.retain(|d, _| (1..=7).contains(d));
    for d in 1u8..=7 {
        policy.schedule.entry(d).or_insert_with(|| DndDaySlot {
            enabled: true,
            start_time: fallback_start.clone(),
            end_time: fallback_end.clone(),
        });
    }
}

/// Evaluates whether `(weekday, now)` falls within today's configured quiet window
/// or yesterday's overnight quiet window when `policy.enabled` is true.
pub fn is_in_dnd_window_at(policy: &DndPolicy, weekday: Weekday, now: NaiveTime) -> bool {
    if !policy.enabled {
        return false;
    }

    let today_num = weekday.number_from_monday() as u8;
    let prev_num = weekday.pred().number_from_monday() as u8;

    let slot_for = |day: u8| -> DndDaySlot {
        policy
            .schedule
            .get(&day)
            .cloned()
            .unwrap_or_else(|| DndDaySlot {
                enabled: true,
                start_time: policy.start_time.clone(),
                end_time: policy.end_time.clone(),
            })
    };

    // 1. Check today's window
    let today_slot = slot_for(today_num);
    if today_slot.enabled {
        if let (Ok(start), Ok(end)) = (
            validate_hhmm(&today_slot.start_time),
            validate_hhmm(&today_slot.end_time),
        ) {
            if start == end
                || (start < end && now >= start && now < end)
                || (start > end && now >= start)
            {
                return true;
            }
        }
    }

    // 2. Check overnight spillover from yesterday's window
    let prev_slot = slot_for(prev_num);
    if prev_slot.enabled {
        if let (Ok(start), Ok(end)) = (
            validate_hhmm(&prev_slot.start_time),
            validate_hhmm(&prev_slot.end_time),
        ) {
            if start > end && now < end {
                return true;
            }
        }
    }

    false
}

pub fn is_in_dnd_window(policy: &DndPolicy, now: NaiveTime) -> bool {
    is_in_dnd_window_at(policy, Local::now().weekday(), now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::default_dnd_schedule;
    use async_trait::async_trait;
    use std::sync::atomic::AtomicBool;
    use xa_agent_protocol::{DeviceInfo, InterruptMode};
    use xa_agent_protocol::{PlaybackAction, PlaybackStatus};
    use xa_backend::{BackendResult, PcmStreamHandle, PcmStreamParams};
    use xa_skill_protocol::priority;
    use xa_skill_protocol::BackendKind;

    #[derive(Clone)]
    struct HttpHitState {
        hits: Arc<std::sync::Mutex<Vec<(std::time::Instant, Option<String>, String)>>>,
    }

    async fn http_hit_handler(
        axum::extract::State(state): axum::extract::State<HttpHitState>,
        headers: axum::http::HeaderMap,
        body: axum::body::Bytes,
    ) -> axum::http::StatusCode {
        let header = headers
            .get("x-test")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        state.hits.lock().unwrap().push((
            std::time::Instant::now(),
            header,
            String::from_utf8_lossy(&body).into_owned(),
        ));
        axum::http::StatusCode::NO_CONTENT
    }

    struct MockBackend {
        id: String,
        mode: BackendKind,
        status: RwLock<PlaybackStatus>,
        log: Mutex<Vec<String>>,
        speak_voices: Mutex<Vec<Option<String>>>,
        speak_timings: Mutex<Vec<(String, std::time::Instant, std::time::Instant)>>,
        speak_delay: Mutex<Duration>,
        online: AtomicBool,
    }

    impl MockBackend {
        fn new(id: &str, status: PlaybackStatus) -> Arc<Self> {
            Self::with_mode(id, BackendKind::Agent, status)
        }

        fn with_mode(id: &str, mode: BackendKind, status: PlaybackStatus) -> Arc<Self> {
            Arc::new(Self {
                id: id.into(),
                mode,
                status: RwLock::new(status),
                log: Mutex::new(Vec::new()),
                speak_voices: Mutex::new(Vec::new()),
                speak_timings: Mutex::new(Vec::new()),
                speak_delay: Mutex::new(Duration::ZERO),
                online: AtomicBool::new(true),
            })
        }

        fn events(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }

        fn speak_voices(&self) -> Vec<Option<String>> {
            self.speak_voices.lock().unwrap().clone()
        }

        fn set_speak_delay(&self, delay: Duration) {
            *self.speak_delay.lock().unwrap() = delay;
        }

        fn speak_timings(&self) -> Vec<(String, std::time::Instant, std::time::Instant)> {
            self.speak_timings.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SpeakerBackend for MockBackend {
        fn device_id(&self) -> &str {
            &self.id
        }
        fn mode(&self) -> BackendKind {
            self.mode.clone()
        }
        fn backend_capabilities(&self) -> xa_backend::BackendCapabilities {
            match self.mode {
                BackendKind::Agent => xa_backend::BackendCapabilities::agent(),
                BackendKind::Cloud => xa_backend::BackendCapabilities::cloud(),
            }
        }
        fn is_online(&self) -> bool {
            self.online.load(std::sync::atomic::Ordering::Relaxed)
        }
        fn device_info(&self) -> Option<DeviceInfo> {
            None
        }
        fn playback_status(&self) -> PlaybackStatus {
            *self.status.read().unwrap()
        }
        async fn speak(&self, cmd: SpeakCmd) -> BackendResult<()> {
            let started = std::time::Instant::now();
            let delay = *self.speak_delay.lock().unwrap();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            self.speak_timings.lock().unwrap().push((
                cmd.text.clone(),
                started,
                std::time::Instant::now(),
            ));
            self.speak_voices.lock().unwrap().push(cmd.voice.clone());
            self.log.lock().unwrap().push(format!("speak:{}", cmd.text));
            Ok(())
        }
        async fn play_url(&self, cmd: PlayUrlCmd) -> BackendResult<()> {
            self.log
                .lock()
                .unwrap()
                .push(format!("play_url:{}", cmd.url));
            Ok(())
        }
        async fn interrupt(&self, _: Option<String>, _: InterruptMode) -> BackendResult<()> {
            Ok(())
        }
        async fn playback_ctrl(&self, action: PlaybackAction) -> BackendResult<()> {
            self.log.lock().unwrap().push(format!("ctrl:{action:?}"));
            Ok(())
        }
        async fn open_pcm_stream(&self, _: PcmStreamParams) -> BackendResult<PcmStreamHandle> {
            Err(xa_backend::BackendError::Unsupported("mock".into()))
        }
        fn shutdown(&self) {}
    }

    #[test]
    fn dnd_window_handles_overnight_and_daytime() {
        let overnight = DndPolicy {
            enabled: true,
            start_time: "23:00".into(),
            end_time: "07:30".into(),
            schedule: default_dnd_schedule("23:00", "07:30"),
            resume_music_after_interrupt: true,
        };
        assert!(is_in_dnd_window(
            &overnight,
            NaiveTime::from_hms_opt(23, 30, 0).unwrap()
        ));
        assert!(is_in_dnd_window(
            &overnight,
            NaiveTime::from_hms_opt(2, 0, 0).unwrap()
        ));
        assert!(!is_in_dnd_window(
            &overnight,
            NaiveTime::from_hms_opt(7, 30, 0).unwrap()
        ));
        assert!(!is_in_dnd_window(
            &overnight,
            NaiveTime::from_hms_opt(12, 0, 0).unwrap()
        ));

        let daytime = DndPolicy {
            enabled: true,
            start_time: "13:00".into(),
            end_time: "14:30".into(),
            schedule: default_dnd_schedule("13:00", "14:30"),
            resume_music_after_interrupt: true,
        };
        assert!(is_in_dnd_window(
            &daytime,
            NaiveTime::from_hms_opt(13, 15, 0).unwrap()
        ));
        assert!(!is_in_dnd_window(
            &daytime,
            NaiveTime::from_hms_opt(15, 0, 0).unwrap()
        ));

        let all_day = DndPolicy {
            enabled: true,
            start_time: "00:00".into(),
            end_time: "00:00".into(),
            schedule: default_dnd_schedule("00:00", "00:00"),
            resume_music_after_interrupt: true,
        };
        assert!(is_in_dnd_window(
            &all_day,
            NaiveTime::from_hms_opt(15, 0, 0).unwrap()
        ));

        // Per-weekday different windows: Mon-Thu 23:00..07:30, Fri 23:30..09:00, Sat/Sun disabled
        let mut sched = default_dnd_schedule("23:00", "07:30");
        sched.insert(
            5,
            DndDaySlot {
                enabled: true,
                start_time: "23:30".into(),
                end_time: "09:00".into(),
            },
        );
        sched.get_mut(&6).unwrap().enabled = false;
        sched.get_mut(&7).unwrap().enabled = false;

        let custom = DndPolicy {
            enabled: true,
            start_time: "23:00".into(),
            end_time: "07:30".into(),
            schedule: sched,
            resume_music_after_interrupt: true,
        };
        // Friday 23:15 -> before Friday's 23:30 start -> NOT active
        assert!(!is_in_dnd_window_at(
            &custom,
            Weekday::Fri,
            NaiveTime::from_hms_opt(23, 15, 0).unwrap()
        ));
        // Friday 23:45 -> active
        assert!(is_in_dnd_window_at(
            &custom,
            Weekday::Fri,
            NaiveTime::from_hms_opt(23, 45, 0).unwrap()
        ));
        // Saturday 08:30 -> still inside Friday's 23:30..09:00 overnight spillover -> active
        assert!(is_in_dnd_window_at(
            &custom,
            Weekday::Sat,
            NaiveTime::from_hms_opt(8, 30, 0).unwrap()
        ));
        // Saturday 09:00 -> ended -> NOT active
        assert!(!is_in_dnd_window_at(
            &custom,
            Weekday::Sat,
            NaiveTime::from_hms_opt(9, 0, 0).unwrap()
        ));
        // Saturday 23:30 -> Sat disabled -> NOT active
        assert!(!is_in_dnd_window_at(
            &custom,
            Weekday::Sat,
            NaiveTime::from_hms_opt(23, 30, 0).unwrap()
        ));
        // Monday 02:00 -> Sun disabled -> NOT active
        assert!(!is_in_dnd_window_at(
            &custom,
            Weekday::Mon,
            NaiveTime::from_hms_opt(2, 0, 0).unwrap()
        ));
    }

    #[tokio::test]
    async fn speaker_runtime_respects_dnd_force_voice_and_music_resume() {
        let tmp =
            std::env::temp_dir().join(format!("xa-speaker_runtime-test-{}", uuid::Uuid::new_v4()));
        let store = PersistentStore::new(tmp.clone()).unwrap();
        let speaker_runtime = SpeakerRuntime::new(store).unwrap();
        speaker_runtime
            .set_dnd(DndPolicy {
                enabled: true,
                start_time: "23:00".into(),
                end_time: "07:30".into(),
                schedule: default_dnd_schedule("23:00", "07:30"),
                resume_music_after_interrupt: true,
            })
            .unwrap();

        let backend = MockBackend::new("spk-1", PlaybackStatus::Playing);
        let night = NaiveTime::from_hms_opt(23, 30, 0).unwrap();

        // 1. Proactive during DND without force -> skipped
        let out = speaker_runtime
            .submit_at(
                backend.clone(),
                AudioAction::Speak {
                    voice: None,
                    text: "skipped".into(),
                    dialog_id: None,
                    interrupt_first: false,
                },
                priority::REMINDER,
                TriggerSource::Proactive,
                false,
                night,
            )
            .await
            .unwrap();
        assert!(!out.accepted);
        assert_eq!(out.skipped_reason.as_deref(), Some("dnd_active"));

        // 2. Proactive during DND WITH force -> accepted + pauses & resumes music
        let out = speaker_runtime
            .submit_at(
                backend.clone(),
                AudioAction::Speak {
                    voice: Some("XiaoMi_M88".into()),
                    text: "urgent".into(),
                    dialog_id: None,
                    interrupt_first: false,
                },
                priority::EMERGENCY,
                TriggerSource::Proactive,
                true,
                night,
            )
            .await
            .unwrap();
        assert!(out.accepted);

        // 3. Voice during DND without force -> accepted
        let out = speaker_runtime
            .submit_at(
                backend.clone(),
                AudioAction::Speak {
                    voice: None,
                    text: "voice-reply".into(),
                    dialog_id: Some("dlg-1".into()),
                    interrupt_first: true,
                },
                priority::VOICE,
                TriggerSource::Voice,
                false,
                night,
            )
            .await
            .unwrap();
        assert!(out.accepted);

        assert_eq!(backend.events(), vec!["speak:urgent", "speak:voice-reply",]);
        assert_eq!(
            backend.speak_voices(),
            vec![Some("XiaoMi_M88".into()), None]
        );

        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn deliver_sequence_waits_for_previous_skill_speak_completion() {
        let tmp =
            std::env::temp_dir().join(format!("xa-speaker_runtime-wait-{}", uuid::Uuid::new_v4()));
        let store = PersistentStore::new(tmp.clone()).unwrap();
        let speaker_runtime = SpeakerRuntime::new(store.clone()).unwrap();
        let (backend_event_tx, _) = tokio::sync::broadcast::channel(8);
        let devices =
            crate::devices::SpeakerRegistry::new(store.clone(), backend_event_tx).unwrap();
        let proxy =
            crate::audio_proxy::AudioProxy::new("127.0.0.1:0".parse().unwrap(), None).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = axum::Router::new()
            .route("/switch", axum::routing::post(http_hit_handler))
            .with_state(HttpHitState { hits: hits.clone() });
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let backend = MockBackend::new("spk-wait", PlaybackStatus::Idle);
        backend.set_speak_delay(Duration::from_millis(120));
        let steps = vec![
            OwnedAction {
                access: crate::skills::SkillAccess::for_test("schedule", tmp.join("schedule")),
                action: xa_skill_protocol::VoiceAction::Speak {
                    voice: None,
                    text: "今天有一项日程".into(),
                    expect_reply: None,
                },
            },
            OwnedAction {
                access: crate::skills::SkillAccess::for_test("radio", tmp.join("radio")),
                action: xa_skill_protocol::VoiceAction::Speak {
                    voice: None,
                    text: "接下来播放电台".into(),
                    expect_reply: None,
                },
            },
            OwnedAction {
                access: crate::skills::SkillAccess::for_test("rules", tmp.join("rules")),
                action: xa_skill_protocol::VoiceAction::Delay { duration_ms: 120 },
            },
            OwnedAction {
                access: crate::skills::SkillAccess::for_test("rules", tmp.join("rules")),
                action: xa_skill_protocol::VoiceAction::HttpRequest {
                    method: "POST".into(),
                    url: format!("http://{http_addr}/switch?token=secret"),
                    headers: [("X-Test".into(), "ok".into())].into_iter().collect(),
                    body: "{\"input\":\"hdmi1\"}".into(),
                    timeout_ms: Some(5_000),
                    retries: 0,
                    response_mode: xa_skill_protocol::HttpRequestResponseMode::Ignore,
                    allow_udp: false,
                },
            },
        ];
        speaker_runtime
            .deliver_sequence_steps(
                &devices,
                backend.clone(),
                Invocation::Voice("dlg-wait"),
                steps,
                &proxy,
            )
            .await
            .unwrap();
        let timings = backend.speak_timings();
        assert_eq!(timings.len(), 2);
        let (first_text, first_start, first_end) = &timings[0];
        let (second_text, second_start, second_end) = &timings[1];
        assert_eq!(first_text, "今天有一项日程");
        assert_eq!(second_text, "接下来播放电台");
        assert!(
            first_end.duration_since(*first_start) >= Duration::from_millis(100),
            "mock speak delay was not applied"
        );
        assert!(
            *second_start >= *first_end,
            "next skill action started before the previous speak completed"
        );
        let hits = hits.lock().unwrap();
        assert_eq!(hits.len(), 1);
        assert!(
            hits[0].0 >= *second_end + Duration::from_millis(100),
            "HTTP request ran before the previous speak completed and delay elapsed"
        );
        assert_eq!(hits[0].1.as_deref(), Some("ok"));
        assert_eq!(hits[0].2, "{\"input\":\"hdmi1\"}");
        drop(hits);
        server.abort();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn deliver_sequence_expands_http_text_response_into_speech() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/text",
            axum::routing::get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/plain")],
                    "动态播报",
                )
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let tmp =
            std::env::temp_dir().join(format!("xa-speaker_runtime-http-{}", uuid::Uuid::new_v4()));
        let store = PersistentStore::new(tmp.clone()).unwrap();
        let speaker_runtime = SpeakerRuntime::new(store.clone()).unwrap();
        let (backend_event_tx, _) = tokio::sync::broadcast::channel(8);
        let devices =
            crate::devices::SpeakerRegistry::new(store.clone(), backend_event_tx).unwrap();
        let proxy =
            crate::audio_proxy::AudioProxy::new("127.0.0.1:0".parse().unwrap(), None).unwrap();
        let backend = MockBackend::new("spk-http", PlaybackStatus::Idle);
        let steps = vec![OwnedAction {
            access: crate::skills::SkillAccess::for_test("rules", tmp.join("rules")),
            action: xa_skill_protocol::VoiceAction::HttpRequest {
                method: "GET".into(),
                url: format!("http://{addr}/text"),
                headers: Default::default(),
                body: String::new(),
                timeout_ms: Some(5_000),
                retries: 0,
                response_mode: xa_skill_protocol::HttpRequestResponseMode::Auto,
                allow_udp: false,
            },
        }];
        let summary = speaker_runtime
            .deliver_sequence_steps(
                &devices,
                backend.clone(),
                Invocation::Voice("dlg-http"),
                steps,
                &proxy,
            )
            .await
            .unwrap();
        assert!(summary.had_output);
        assert_eq!(summary.transcript, "动态播报");
        let timings = backend.speak_timings();
        assert_eq!(timings.len(), 1);
        assert_eq!(timings[0].0, "动态播报");
        server.abort();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn http_action_supports_response_modes_and_restrictions() {
        use xa_skill_protocol::HttpRequestResponseMode;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let flaky_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = axum::Router::new()
            .route(
                "/text",
                axum::routing::get(|| async {
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                        "来自接口的播报",
                    )
                }),
            )
            .route(
                "/json",
                axum::routing::get(|| async {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"actions":[{"type":"set_volume","value":30},{"type":"speak","text":"动作播报"}]}"#,
                    )
                }),
            )
            .route(
                "/json-invoke",
                axum::routing::get(|| async {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"actions":[{"type":"invoke_skill","skill_id":"radio","text":"x"}]}"#,
                    )
                }),
            )
            .route(
                "/json-expect",
                axum::routing::get(|| async {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"actions":[{"type":"speak","text":"继续吗","expect_reply":{}}]}"#,
                    )
                }),
            )
            .route(
                "/json-http",
                axum::routing::get(|| async {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"actions":[{"type":"http_request","url":"http://example.local"}]}"#,
                    )
                }),
            )
            .route(
                "/json-media",
                axum::routing::get(|| async {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"actions":[{"type":"play_media","source":{"type":"url","url":"http://example.local/a.mp3"}}]}"#,
                    )
                }),
            )
            .route(
                "/json-udp",
                axum::routing::get(|| async {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"actions":[{"type":"send_udp","packet":{"address":"192.168.1.255","port":9,"payload":[1]}}]}"#,
                    )
                }),
            )
            .route(
                "/audio",
                axum::routing::get(|| async {
                    (
                        [(axum::http::header::CONTENT_TYPE, "audio/mpeg")],
                        vec![1u8, 2, 3, 4],
                    )
                }),
            )
            .route(
                "/empty",
                axum::routing::get(|| async { axum::http::StatusCode::NO_CONTENT }),
            )
            .route(
                "/fail",
                axum::routing::get(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
            )
            .route(
                "/slow",
                axum::routing::get(|| async {
                    tokio::time::sleep(Duration::from_millis(800)).await;
                    ([(axum::http::header::CONTENT_TYPE, "text/plain")], "slow")
                }),
            )
            .route(
                "/flaky",
                axum::routing::get({
                    let attempts = flaky_attempts.clone();
                    move || {
                        let attempts = attempts.clone();
                        async move {
                            let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                            let status = if attempt == 1 {
                                axum::http::StatusCode::INTERNAL_SERVER_ERROR
                            } else {
                                axum::http::StatusCode::OK
                            };
                            let body = if attempt == 1 { "fail" } else { "retry ok" };
                            (
                                status,
                                [(axum::http::header::CONTENT_TYPE, "text/plain")],
                                body,
                            )
                        }
                    }
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let call = |path: &str, mode: HttpRequestResponseMode, h: reqwest::Client| {
            let url = format!("http://{addr}{path}");
            async move {
                execute_http_request(
                    h,
                    "GET".into(),
                    url,
                    Default::default(),
                    String::new(),
                    Some(3_000),
                    0,
                    mode,
                )
                .await
            }
        };

        let ignored = call("/text", HttpRequestResponseMode::Ignore, http.clone())
            .await
            .unwrap();
        assert!(matches!(ignored, HttpActionOutcome::Ignored));

        let text = call("/text", HttpRequestResponseMode::Auto, http.clone())
            .await
            .unwrap();
        assert!(matches!(text, HttpActionOutcome::Text(v) if v == "来自接口的播报"));

        let json = call("/json", HttpRequestResponseMode::Auto, http.clone())
            .await
            .unwrap();
        let body = match json {
            HttpActionOutcome::Json(body) => body,
            _ => panic!("expected JSON outcome"),
        };
        let actions = parse_http_response_actions(&body, false, false).unwrap();
        assert_eq!(actions.len(), 2);
        assert!(matches!(
            &actions[1],
            xa_skill_protocol::VoiceAction::Speak { text, .. } if text == "动作播报"
        ));

        for (path, needle) in [
            ("/json-invoke", "不允许调用"),
            ("/json-expect", "不支持追问"),
            ("/json-http", "不允许调用"),
            ("/json-udp", "未允许响应动作发送 UDP"),
        ] {
            let outcome = call(path, HttpRequestResponseMode::Auto, http.clone())
                .await
                .unwrap();
            let body = match outcome {
                HttpActionOutcome::Json(body) => body,
                _ => panic!("expected JSON outcome"),
            };
            let err = parse_http_response_actions(&body, false, false)
                .err()
                .unwrap()
                .to_string();
            assert!(err.contains(needle), "{path}: {err}");
        }
        let udp = call("/json-udp", HttpRequestResponseMode::Auto, http.clone())
            .await
            .unwrap();
        let HttpActionOutcome::Json(body) = udp else {
            panic!("expected JSON outcome");
        };
        assert!(parse_http_response_actions(&body, true, false).is_ok());

        let media = call("/json-media", HttpRequestResponseMode::Auto, http.clone())
            .await
            .unwrap();
        let HttpActionOutcome::Json(body) = media else {
            panic!("expected JSON outcome");
        };
        let err = parse_http_response_actions(&body, false, true)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("必须位于整条规则最后"), "{err}");

        let audio = call("/audio", HttpRequestResponseMode::Auto, http.clone())
            .await
            .unwrap();
        assert!(matches!(
            audio,
            HttpActionOutcome::Audio { ref bytes, ref content_type }
            if bytes.as_ref() == [1, 2, 3, 4] && content_type == "audio/mpeg"
        ));
        let empty = call("/empty", HttpRequestResponseMode::Auto, http.clone())
            .await
            .unwrap();
        assert!(matches!(empty, HttpActionOutcome::Empty));
        let err = call("/fail", HttpRequestResponseMode::Auto, http.clone())
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("HTTP 500"), "{err}");
        let err = execute_http_request(
            http,
            "GET".into(),
            format!("http://{addr}/slow"),
            Default::default(),
            String::new(),
            Some(500),
            0,
            HttpRequestResponseMode::Auto,
        )
        .await
        .err()
        .unwrap()
        .to_string();
        let lower = err.to_lowercase();
        assert!(
            err.contains("超时") || lower.contains("timed out") || lower.contains("timeout"),
            "{err}"
        );
        let retried = execute_http_request(
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            "GET".into(),
            format!("http://{addr}/flaky"),
            Default::default(),
            String::new(),
            Some(3_000),
            1,
            HttpRequestResponseMode::Auto,
        )
        .await
        .unwrap();
        assert!(matches!(retried, HttpActionOutcome::Text(v) if v == "retry ok"));
        assert_eq!(flaky_attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn cloud_backend_skips_pause_resume_around_speak() {
        let tmp =
            std::env::temp_dir().join(format!("xa-speaker_runtime-cloud-{}", uuid::Uuid::new_v4()));
        let store = PersistentStore::new(tmp.clone()).unwrap();
        let speaker_runtime = SpeakerRuntime::new(store).unwrap();
        speaker_runtime
            .set_dnd(DndPolicy {
                enabled: false,
                start_time: "23:00".into(),
                end_time: "07:30".into(),
                schedule: default_dnd_schedule("23:00", "07:30"),
                resume_music_after_interrupt: true,
            })
            .unwrap();

        let backend =
            MockBackend::with_mode("spk-cloud", BackendKind::Cloud, PlaybackStatus::Playing);
        let out = speaker_runtime
            .submit(
                backend.clone(),
                AudioAction::Speak {
                    voice: None,
                    text: "今天共有1项安排".into(),
                    dialog_id: Some("cloud-1".into()),
                    interrupt_first: true,
                },
                priority::VOICE,
                TriggerSource::Voice,
                false,
            )
            .await
            .unwrap();
        assert!(out.accepted);
        assert_eq!(backend.events(), vec!["speak:今天共有1项安排"]);

        // Without a PlaybackCoordinator attached, SpeakerRuntime never blindly sends Pause/Play
        // (focus suspension & resume are owned exclusively by PlaybackCoordinator).
        let out2 = speaker_runtime
            .submit(
                backend.clone(),
                AudioAction::Speak {
                    voice: None,
                    text: "日程提醒：马上开会".into(),
                    dialog_id: None,
                    interrupt_first: false,
                },
                priority::REMINDER,
                TriggerSource::Proactive,
                false,
            )
            .await
            .unwrap();
        assert!(out2.accepted);
        assert_eq!(
            backend.events(),
            vec!["speak:今天共有1项安排", "speak:日程提醒：马上开会",]
        );
        assert!(
            estimate_tts_duration("日程提醒：30分钟后，8点30分将开始少年宫作文课").as_secs() >= 8
        );

        let _ = std::fs::remove_dir_all(tmp);
    }
}

pub async fn server_udp(packet: &xa_skill_protocol::UdpDatagram) -> Result<()> {
    packet.validate_server().map_err(anyhow::Error::msg)?;
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    socket.set_broadcast(true)?;
    socket
        .send_to(&packet.payload, (packet.address, packet.port))
        .await?;
    Ok(())
}
