use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{StreamExt, stream};
use regex::Regex;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{info, warn};
use uuid::Uuid;
use xa_protocol::skill::{
    CoreControlAction, CoreControlRequest, CoreDynamicTriggersRequest, CorePlayUrlRequest,
    CoreSpeakRequest, VoiceInvokeRequest, VoiceInvokeResponse, priority,
};
use xa_skill_sdk::{SkillContext, SkillHandler, SkillRuntime};

const MAX_BUFFERED_AUDIO_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB
const BUFFERED_TTL: Duration = Duration::from_secs(5 * 60);
const LIVE_PIPE_TTL: Duration = Duration::from_secs(60);
const UPSTREAM_TTL: Duration = Duration::from_secs(2 * 3600);

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct WebhookConfig {
    #[serde(default)]
    public_base_url: Option<String>,
    #[serde(default)]
    rules: Vec<WebhookRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WebhookRule {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub regex: Vec<String>,
    #[serde(default = "default_method")]
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub body_template: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub fallback_reply: String,
    #[serde(default)]
    pub ignore_response: bool,
}

fn default_method() -> String {
    "POST".to_string()
}

fn default_timeout_ms() -> u64 {
    10_000
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ControlActionKind {
    Play,
    Pause,
    Stop,
    Volume,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WebhookAction {
    Speak {
        text: String,
    },
    Play {
        url: String,
        #[serde(default)]
        proxy: bool,
        #[serde(default)]
        headers: HashMap<String, String>,
    },
    Control {
        action: ControlActionKind,
        #[serde(default)]
        value: Option<u8>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
enum WebhookResponse {
    Multi { actions: Vec<WebhookAction> },
    Single(WebhookAction),
}

impl WebhookResponse {
    fn into_actions(self) -> Vec<WebhookAction> {
        match self {
            WebhookResponse::Multi { actions } => actions,
            WebhookResponse::Single(action) => vec![action],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseKind {
    Audio,
    Json,
    PlainText,
    Other,
}

fn classify_content_type(raw: &str) -> ResponseKind {
    let mime = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime.starts_with("audio/") || mime == "application/octet-stream" {
        ResponseKind::Audio
    } else if mime == "application/json" || mime.ends_with("+json") {
        ResponseKind::Json
    } else if mime == "text/plain" {
        ResponseKind::PlainText
    } else {
        ResponseKind::Other
    }
}

enum StreamEntry {
    Upstream {
        url: String,
        headers: HashMap<String, String>,
        expires_at: Instant,
    },
    LivePipe {
        content_type: String,
        rx: Arc<Mutex<Option<mpsc::Receiver<std::result::Result<Bytes, std::io::Error>>>>>,
        expires_at: Instant,
    },
    Buffered {
        content_type: String,
        bytes: Bytes,
        expires_at: Instant,
    },
}

impl StreamEntry {
    fn expires_at(&self) -> Instant {
        match self {
            StreamEntry::Upstream { expires_at, .. }
            | StreamEntry::LivePipe { expires_at, .. }
            | StreamEntry::Buffered { expires_at, .. } => *expires_at,
        }
    }
}

struct CompiledRule {
    rule: WebhookRule,
    compiled_regex: Vec<Regex>,
}

struct LoadedState {
    config: WebhookConfig,
    compiled_rules: Vec<CompiledRule>,
}

struct WebhookSkill {
    state: Arc<RwLock<LoadedState>>,
    streams: Arc<RwLock<HashMap<String, StreamEntry>>>,
    http: reqwest::Client,
    stream_http: reqwest::Client,
}

struct TemplateVars<'a> {
    rule_id: &'a str,
    device_id: &'a str,
    dialog_id: &'a str,
    text: &'a str,
    voiceprint_name: Option<&'a str>,
    captures: &'a [String],
}

struct PreparedRequest {
    method: Method,
    method_str: String,
    url: String,
    headers: HashMap<String, String>,
    body: Option<String>,
}

fn parse_http_method(raw: &str) -> Method {
    match raw.trim().to_ascii_uppercase().as_str() {
        "GET" => Method::GET,
        "PUT" => Method::PUT,
        "PATCH" => Method::PATCH,
        "DELETE" => Method::DELETE,
        _ => Method::POST,
    }
}

fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn json_escape_inner(s: &str) -> String {
    let serialized = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
    serialized
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(&serialized)
        .to_string()
}

fn replace_match_vars(input: &str, captures: &[String], encode: fn(&str) -> String) -> String {
    let mut out = input.to_string();
    for (idx, val) in captures.iter().enumerate() {
        let placeholder = format!("{{{{match.{idx}}}}}");
        if out.contains(&placeholder) {
            out = out.replace(&placeholder, &encode(val));
        }
    }
    // Replace any remaining {{match.N}} with empty string
    if out.contains("{{match.") {
        if let Ok(re) = Regex::new(r"\{\{match\.\d+\}\}") {
            out = re.replace_all(&out, "").into_owned();
        }
    }
    out
}

fn identity_str(s: &str) -> String {
    s.to_string()
}

fn render_url_template(tpl: &str, vars: &TemplateVars<'_>) -> String {
    let base = tpl
        .replace("{{text}}", &percent_encode_component(vars.text))
        .replace("{{device_id}}", &percent_encode_component(vars.device_id))
        .replace("{{dialog_id}}", &percent_encode_component(vars.dialog_id))
        .replace("{{rule_id}}", &percent_encode_component(vars.rule_id))
        .replace(
            "{{voiceprint_name}}",
            &percent_encode_component(vars.voiceprint_name.unwrap_or("")),
        );
    replace_match_vars(&base, vars.captures, percent_encode_component)
}

fn render_body_template(tpl: &str, vars: &TemplateVars<'_>) -> String {
    let trimmed = tpl.trim();
    let looks_json = trimmed.starts_with('{') || trimmed.starts_with('[');
    if looks_json {
        let base = tpl
            .replace("{{text}}", &json_escape_inner(vars.text))
            .replace("{{device_id}}", &json_escape_inner(vars.device_id))
            .replace("{{dialog_id}}", &json_escape_inner(vars.dialog_id))
            .replace("{{rule_id}}", &json_escape_inner(vars.rule_id))
            .replace(
                "{{voiceprint_name}}",
                &json_escape_inner(vars.voiceprint_name.unwrap_or("")),
            );
        replace_match_vars(&base, vars.captures, json_escape_inner)
    } else {
        let base = tpl
            .replace("{{text}}", vars.text)
            .replace("{{device_id}}", vars.device_id)
            .replace("{{dialog_id}}", vars.dialog_id)
            .replace("{{rule_id}}", vars.rule_id)
            .replace("{{voiceprint_name}}", vars.voiceprint_name.unwrap_or(""));
        replace_match_vars(&base, vars.captures, identity_str)
    }
}

fn prepare_request(rule: &WebhookRule, vars: &TemplateVars<'_>) -> PreparedRequest {
    let method = parse_http_method(&rule.method);
    let method_str = method.as_str().to_string();
    let url = render_url_template(rule.url.trim(), vars);

    let (body, is_json_body) = if method == Method::GET {
        (None, false)
    } else if rule.body_template.trim().is_empty() {
        if method == Method::DELETE {
            (None, false)
        } else {
            let default_payload = serde_json::json!({
                "rule_id": vars.rule_id,
                "device_id": vars.device_id,
                "dialog_id": vars.dialog_id,
                "text": vars.text,
                "voiceprint_name": vars.voiceprint_name,
                "matches": vars.captures,
            });
            (Some(default_payload.to_string()), true)
        }
    } else {
        let rendered = render_body_template(&rule.body_template, vars);
        let is_json = serde_json::from_str::<serde_json::Value>(&rendered).is_ok();
        (Some(rendered), is_json)
    };

    let mut headers = rule.headers.clone();
    let has_content_type = headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("content-type"));
    if body.is_some() && !has_content_type {
        headers.insert(
            "Content-Type".to_string(),
            if is_json_body {
                "application/json".to_string()
            } else {
                "text/plain; charset=utf-8".to_string()
            },
        );
    }

    PreparedRequest {
        method,
        method_str,
        url,
        headers,
        body,
    }
}

fn build_http_request(
    http: &reqwest::Client,
    rule: &WebhookRule,
    prepared: &PreparedRequest,
) -> reqwest::RequestBuilder {
    let mut builder = http
        .request(prepared.method.clone(), &prepared.url)
        .timeout(Duration::from_millis(rule.timeout_ms.clamp(500, 60_000)));

    for (k, v) in &prepared.headers {
        builder = builder.header(k, v);
    }

    if let Some(body) = &prepared.body {
        builder = builder.body(body.clone());
    }
    builder
}

fn parse_byte_range(range_header: &str, total: usize) -> Option<(usize, usize)> {
    if total == 0 {
        return None;
    }
    let spec = range_header.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (start_s, end_s) = first.split_once('-')?;
    if start_s.is_empty() {
        let suffix: usize = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: usize = start_s.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if end_s.is_empty() {
        total - 1
    } else {
        end_s.parse::<usize>().ok()?.min(total - 1)
    };
    if start > end {
        return None;
    }
    Some((start, end))
}

impl WebhookSkill {
    fn new() -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .danger_accept_invalid_certs(true)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("build reqwest client");
        let stream_http = reqwest::Client::builder()
            .no_proxy()
            .danger_accept_invalid_certs(true)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("build reqwest stream client");
        Self {
            state: Arc::new(RwLock::new(LoadedState {
                config: WebhookConfig::default(),
                compiled_rules: Vec::new(),
            })),
            streams: Arc::new(RwLock::new(HashMap::new())),
            http,
            stream_http,
        }
    }

    fn apply_config(state: &Arc<RwLock<LoadedState>>, cfg: WebhookConfig) -> usize {
        let mut compiled = Vec::with_capacity(cfg.rules.len());
        for rule in &cfg.rules {
            let mut regexes = Vec::new();
            for pat in &rule.regex {
                if pat.trim().is_empty() {
                    continue;
                }
                match Regex::new(pat) {
                    Ok(re) => regexes.push(re),
                    Err(err) => {
                        warn!(rule_id = %rule.id, pattern = %pat, error = %err, "invalid webhook rule regex");
                    }
                }
            }
            compiled.push(CompiledRule {
                rule: rule.clone(),
                compiled_regex: regexes,
            });
        }
        let rule_count = compiled.len();
        let mut guard = state.write().unwrap_or_else(|e| e.into_inner());
        guard.config = cfg;
        guard.compiled_rules = compiled;
        rule_count
    }

    fn collect_dynamic_triggers(state: &Arc<RwLock<LoadedState>>) -> CoreDynamicTriggersRequest {
        let guard = state.read().unwrap_or_else(|e| e.into_inner());
        let mut keywords = Vec::new();
        let mut regex = Vec::new();
        for rule in &guard.config.rules {
            for kw in &rule.keywords {
                let k = kw.trim();
                if !k.is_empty() && !keywords.iter().any(|existing| existing == k) {
                    keywords.push(k.to_string());
                }
            }
            for pat in &rule.regex {
                let p = pat.trim();
                if !p.is_empty() && !regex.iter().any(|existing| existing == p) {
                    regex.push(p.to_string());
                }
            }
        }
        CoreDynamicTriggersRequest { keywords, regex }
    }

    fn match_rule(
        state: &Arc<RwLock<LoadedState>>,
        text: &str,
    ) -> Option<(WebhookRule, Vec<String>)> {
        let guard = state.read().unwrap_or_else(|e| e.into_inner());
        for compiled in &guard.compiled_rules {
            if compiled
                .rule
                .keywords
                .iter()
                .any(|kw| !kw.is_empty() && text.contains(kw))
            {
                return Some((compiled.rule.clone(), Vec::new()));
            }
            for re in &compiled.compiled_regex {
                if let Some(caps) = re.captures(text) {
                    let groups = (0..caps.len())
                        .map(|i| caps.get(i).map(|m| m.as_str().to_string()).unwrap_or_default())
                        .collect();
                    return Some((compiled.rule.clone(), groups));
                }
            }
        }
        None
    }

    fn register_stream(&self, entry: StreamEntry) -> String {
        let token = Uuid::new_v4().simple().to_string();
        let now = Instant::now();
        let mut map = self.streams.write().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.expires_at() > now);
        map.insert(token.clone(), entry);
        token
    }

    fn build_proxy_url(&self, ctx: &SkillContext, token: &str) -> Result<String> {
        let configured = self
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .public_base_url
            .clone();
        let base = resolve_public_base(configured.as_deref(), ctx)?;
        Ok(format!("{base}/skills/webhook/api/stream/{token}"))
    }

    async fn execute_actions(
        &self,
        ctx: &SkillContext,
        req: &VoiceInvokeRequest,
        rule_id: &str,
        actions: Vec<WebhookAction>,
    ) -> Option<String> {
        let total = actions.len();
        let mut final_reply: Option<String> = None;

        for (idx, action) in actions.into_iter().enumerate() {
            let is_last = idx + 1 == total;
            match action {
                WebhookAction::Speak { text } => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if is_last {
                        final_reply = Some(trimmed.to_string());
                    } else if let Err(err) = ctx
                        .core
                        .speak(
                            &req.device_id,
                            &CoreSpeakRequest {
                                text: trimmed.to_string(),
                                priority: Some(priority::VOICE),
                                force: false,
                                dialog_id: Some(req.dialog_id.clone()),
                                interrupt_first: Some(false),
                            },
                        )
                        .await
                    {
                        warn!(%rule_id, error = %err, "webhook action speak failed");
                    }
                }
                WebhookAction::Play {
                    url,
                    proxy,
                    headers,
                } => {
                    let raw_url = url.trim().to_string();
                    if raw_url.is_empty() {
                        continue;
                    }
                    let use_proxy = proxy || !headers.is_empty();
                    let target_url = if use_proxy {
                        let token = self.register_stream(StreamEntry::Upstream {
                            url: raw_url.clone(),
                            headers,
                            expires_at: Instant::now() + UPSTREAM_TTL,
                        });
                        match self.build_proxy_url(ctx, &token) {
                            Ok(u) => u,
                            Err(err) => {
                                warn!(%rule_id, error = %err, "failed to resolve public base url for webhook stream proxy");
                                final_reply = Some("代理音频流地址配置无效".to_string());
                                continue;
                            }
                        }
                    } else {
                        raw_url
                    };
                    info!(
                        %rule_id,
                        device_id = %req.device_id,
                        proxied = use_proxy,
                        url = %sanitize_url_for_log(&target_url),
                        "executing webhook play action"
                    );
                    if let Err(err) = ctx
                        .core
                        .play_url(
                            &req.device_id,
                            &CorePlayUrlRequest {
                                url: target_url,
                                priority: Some(priority::VOICE),
                                force: false,
                                dialog_id: Some(req.dialog_id.clone()),
                                interrupt_first: Some(true),
                            },
                        )
                        .await
                    {
                        warn!(%rule_id, error = %err, "webhook play action failed");
                        final_reply = Some("音频播放失败".to_string());
                    }
                }
                WebhookAction::Control { action, value } => {
                    let core_action = match action {
                        ControlActionKind::Play => CoreControlAction::Play,
                        ControlActionKind::Pause | ControlActionKind::Stop => {
                            CoreControlAction::Pause
                        }
                        ControlActionKind::Volume => CoreControlAction::Volume,
                    };
                    if let Err(err) = ctx
                        .core
                        .control(
                            &req.device_id,
                            &CoreControlRequest {
                                action: core_action,
                                value: value.map(|v| v.min(100)),
                            },
                        )
                        .await
                    {
                        warn!(%rule_id, ?action, error = %err, "webhook control action failed");
                    }
                }
            }
        }
        final_reply
    }
}

#[async_trait]
impl SkillHandler for WebhookSkill {
    async fn on_config_reload(&self, ctx: &SkillContext) -> Result<()> {
        let cfg: WebhookConfig = ctx.load_config()?;
        let rule_count = Self::apply_config(&self.state, cfg);
        info!(rules = rule_count, "webhook v2 skill config loaded");
        let triggers = Self::collect_dynamic_triggers(&self.state);
        let _ = ctx.core.update_dynamic_triggers(&triggers).await;
        Ok(())
    }

    fn dynamic_triggers(&self) -> Option<CoreDynamicTriggersRequest> {
        Some(Self::collect_dynamic_triggers(&self.state))
    }

    async fn on_voice(
        &self,
        ctx: &SkillContext,
        req: VoiceInvokeRequest,
    ) -> Result<VoiceInvokeResponse> {
        let Some((rule, captures)) = Self::match_rule(&self.state, &req.text) else {
            return Ok(VoiceInvokeResponse {
                handled: false,
                reply: None,
                ..Default::default()
            });
        };

        let vars = TemplateVars {
            rule_id: &rule.id,
            device_id: &req.device_id,
            dialog_id: &req.dialog_id,
            text: &req.text,
            voiceprint_name: (!req.voiceprint_name.is_empty())
                .then_some(req.voiceprint_name.as_str()),
            captures: &captures,
        };
        let prepared = prepare_request(&rule, &vars);
        let sanitized_target = sanitize_url_for_log(&prepared.url);
        info!(
            rule_id = %rule.id,
            method = %prepared.method_str,
            target = %sanitized_target,
            text = %req.text,
            captures = ?captures,
            "forwarding voice command to webhook"
        );

        let resp = build_http_request(&self.http, &rule, &prepared)
            .send()
            .await
            .map_err(|err| {
                anyhow::anyhow!(
                    "webhook `{}` ({} {}) failed: {}",
                    rule.id,
                    prepared.method_str,
                    sanitized_target,
                    err.without_url()
                )
            })?;

        let status = resp.status();
        if !status.is_success() {
            warn!(rule_id = %rule.id, status = %status, "webhook returned non-2xx");
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: Some("外部服务调用失败".to_string()),
                ..Default::default()
            });
        }

        let fallback = (!rule.fallback_reply.trim().is_empty())
            .then(|| rule.fallback_reply.trim().to_string());

        if rule.ignore_response || status == StatusCode::NO_CONTENT {
            info!(
                rule_id = %rule.id,
                status = %status,
                ignore_response = rule.ignore_response,
                "webhook succeeded without parsing response body"
            );
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: fallback,
                ..Default::default()
            });
        }

        let content_type = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let kind = classify_content_type(&content_type);

        match kind {
            ResponseKind::Audio => {
                let mime = if content_type.trim().is_empty() {
                    "audio/mpeg".to_string()
                } else {
                    content_type.clone()
                };
                let (token, mode_label) = if prepared.method == Method::GET {
                    drop(resp);
                    let tok = self.register_stream(StreamEntry::Upstream {
                        url: prepared.url.clone(),
                        headers: prepared.headers.clone(),
                        expires_at: Instant::now() + UPSTREAM_TTL,
                    });
                    (tok, "upstream")
                } else if let Some(len) = resp.content_length() {
                    if len > 0 && len <= MAX_BUFFERED_AUDIO_BYTES {
                        let bytes = resp.bytes().await.unwrap_or_default();
                        let tok = self.register_stream(StreamEntry::Buffered {
                            content_type: mime,
                            bytes,
                            expires_at: Instant::now() + BUFFERED_TTL,
                        });
                        (tok, "buffered")
                    } else {
                        let tok = spawn_live_pipe_entry(self, resp, mime);
                        (tok, "live_pipe")
                    }
                } else {
                    let tok = spawn_live_pipe_entry(self, resp, mime);
                    (tok, "live_pipe")
                };

                let stream_url = match self.build_proxy_url(ctx, &token) {
                    Ok(u) => u,
                    Err(err) => {
                        warn!(rule_id = %rule.id, error = %err, "cannot build webhook audio stream URL");
                        return Ok(VoiceInvokeResponse {
                            handled: true,
                            reply: Some("代理音频流地址未配置".to_string()),
                            ..Default::default()
                        });
                    }
                };

                info!(
                    rule_id = %rule.id,
                    device_id = %req.device_id,
                    content_type = %content_type,
                    mode = mode_label,
                    stream_url = %stream_url,
                    "dispatching webhook audio response to speaker"
                );
                if let Err(err) = ctx
                    .core
                    .play_url(
                        &req.device_id,
                        &CorePlayUrlRequest {
                            url: stream_url,
                            priority: Some(priority::VOICE),
                            force: false,
                            dialog_id: Some(req.dialog_id.clone()),
                            interrupt_first: Some(true),
                        },
                    )
                    .await
                {
                    warn!(rule_id = %rule.id, error = %err, "failed to play webhook audio stream");
                    return Ok(VoiceInvokeResponse {
                        handled: true,
                        reply: Some("音频流播放失败".to_string()),
                        ..Default::default()
                    });
                }
                Ok(VoiceInvokeResponse {
                    handled: true,
                    reply: None,
                    ..Default::default()
                })
            }
            ResponseKind::Json => {
                let body = resp.text().await.unwrap_or_default();
                if body.trim().is_empty() {
                    return Ok(VoiceInvokeResponse {
                        handled: true,
                        reply: fallback,
                        ..Default::default()
                    });
                }
                match serde_json::from_str::<WebhookResponse>(&body) {
                    Ok(parsed) => {
                        let actions = parsed.into_actions();
                        if actions.is_empty() {
                            return Ok(VoiceInvokeResponse {
                                handled: true,
                                reply: fallback,
                                ..Default::default()
                            });
                        }
                        let reply = self.execute_actions(ctx, &req, &rule.id, actions).await;
                        Ok(VoiceInvokeResponse {
                            handled: true,
                            reply,
                            ..Default::default()
                        })
                    }
                    Err(err) => {
                        warn!(
                            rule_id = %rule.id,
                            error = %err,
                            body = %truncate(&body, 200),
                            "webhook JSON response does not match v2 action schema"
                        );
                        Ok(VoiceInvokeResponse {
                            handled: true,
                            reply: Some("外部服务返回格式不符合 Webhook 协议".to_string()),
                            ..Default::default()
                        })
                    }
                }
            }
            ResponseKind::PlainText => {
                let body = resp.text().await.unwrap_or_default();
                let trimmed = body.trim();
                let reply = if trimmed.is_empty() {
                    fallback
                } else {
                    Some(trimmed.to_string())
                };
                Ok(VoiceInvokeResponse {
                    handled: true,
                    reply,
                    ..Default::default()
                })
            }
            ResponseKind::Other => {
                let body = resp.text().await.unwrap_or_default();
                if body.trim().is_empty() {
                    return Ok(VoiceInvokeResponse {
                        handled: true,
                        reply: fallback,
                        ..Default::default()
                    });
                }
                // If upstream omitted Content-Type but returned valid v2 JSON, accept it cleanly.
                if let Ok(parsed) = serde_json::from_str::<WebhookResponse>(&body) {
                    let actions = parsed.into_actions();
                    let reply = self.execute_actions(ctx, &req, &rule.id, actions).await;
                    return Ok(VoiceInvokeResponse {
                        handled: true,
                        reply: reply.or(fallback),
                        ..Default::default()
                    });
                }
                Ok(VoiceInvokeResponse {
                    handled: true,
                    reply: fallback,
                    ..Default::default()
                })
            }
        }
    }

    fn api_router(&self, ctx: SkillContext) -> Option<Router> {
        let api_state = ApiState {
            state: self.state.clone(),
            streams: self.streams.clone(),
            http: self.http.clone(),
            stream_http: self.stream_http.clone(),
            ctx,
        };
        Some(
            Router::new()
                .route("/status", get(api_status))
                .route("/config", get(api_get_config).put(api_put_config))
                .route("/test", post(api_test_rule))
                .route("/stream/{token}", get(api_stream))
                .with_state(api_state),
        )
    }
}

fn spawn_live_pipe_entry(
    skill: &WebhookSkill,
    resp: reqwest::Response,
    content_type: String,
) -> String {
    let (tx, rx) = mpsc::channel::<std::result::Result<Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let mut upstream = resp.bytes_stream();
        while let Some(chunk) = upstream.next().await {
            match chunk {
                Ok(bytes) => {
                    if !bytes.is_empty() && tx.send(Ok(bytes)).await.is_err() {
                        break;
                    }
                }
                Err(err) => {
                    warn!(error = %err, "webhook live pipe upstream chunk error");
                    let _ = tx.send(Err(std::io::Error::other(err.to_string()))).await;
                    break;
                }
            }
        }
    });
    skill.register_stream(StreamEntry::LivePipe {
        content_type,
        rx: Arc::new(Mutex::new(Some(rx))),
        expires_at: Instant::now() + LIVE_PIPE_TTL,
    })
}

#[derive(Clone)]
struct ApiState {
    state: Arc<RwLock<LoadedState>>,
    streams: Arc<RwLock<HashMap<String, StreamEntry>>>,
    http: reqwest::Client,
    stream_http: reqwest::Client,
    ctx: SkillContext,
}

async fn api_status(State(api): State<ApiState>) -> impl IntoResponse {
    let guard = api.state.read().unwrap_or_else(|e| e.into_inner());
    let active_streams = api
        .streams
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .len();
    Json(serde_json::json!({
        "rule_count": guard.config.rules.len(),
        "public_base_url": guard.config.public_base_url,
        "active_streams": active_streams,
        "rules": guard.config.rules,
    }))
}

async fn api_get_config(State(api): State<ApiState>) -> impl IntoResponse {
    let guard = api.state.read().unwrap_or_else(|e| e.into_inner());
    Json(guard.config.clone())
}

async fn api_put_config(
    State(api): State<ApiState>,
    Json(mut cfg): Json<WebhookConfig>,
) -> impl IntoResponse {
    cfg.public_base_url = cfg
        .public_base_url
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());
    if let Err(err) = api.ctx.save_config(&cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    let count = WebhookSkill::apply_config(&api.state, cfg.clone());
    let triggers = WebhookSkill::collect_dynamic_triggers(&api.state);
    if let Err(err) = api.ctx.core.update_dynamic_triggers(&triggers).await {
        warn!(error = %err, "failed to sync webhook dynamic triggers to core");
    }
    info!(rules = count, "webhook v2 config updated via panel");
    Json(cfg).into_response()
}

#[derive(Debug, Deserialize)]
struct TestRuleRequest {
    text: String,
    #[serde(default)]
    rule_id: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

async fn api_test_rule(
    State(api): State<ApiState>,
    Json(req): Json<TestRuleRequest>,
) -> impl IntoResponse {
    let text = req.text.trim().to_string();
    if text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "请输入测试语音文本" })),
        )
            .into_response();
    }

    let matched = if let Some(rid) = req.rule_id.as_deref().filter(|s| !s.trim().is_empty()) {
        let guard = api.state.read().unwrap_or_else(|e| e.into_inner());
        guard.compiled_rules.iter().find(|c| c.rule.id == rid).map(|c| {
            let mut caps = Vec::new();
            for re in &c.compiled_regex {
                if let Some(m) = re.captures(&text) {
                    caps = (0..m.len())
                        .map(|i| m.get(i).map(|g| g.as_str().to_string()).unwrap_or_default())
                        .collect();
                    break;
                }
            }
            (c.rule.clone(), caps)
        })
    } else {
        WebhookSkill::match_rule(&api.state, &text)
    };

    let Some((rule, captures)) = matched else {
        return Json(serde_json::json!({
            "matched": false,
            "message": "未命中任何 Webhook 规则",
        }))
        .into_response();
    };

    let vars = TemplateVars {
        rule_id: &rule.id,
        device_id: "panel-test",
        dialog_id: "test-dialog",
        text: &text,
        voiceprint_name: None,
        captures: &captures,
    };
    let prepared = prepare_request(&rule, &vars);

    let req_preview = serde_json::json!({
        "method": prepared.method_str,
        "url": prepared.url,
        "headers": prepared.headers,
        "body": prepared.body,
    });

    if req.dry_run || prepared.url.trim().is_empty() {
        return Json(serde_json::json!({
            "matched": true,
            "dry_run": true,
            "rule": rule,
            "captures": captures,
            "request": req_preview,
        }))
        .into_response();
    }

    match build_http_request(&api.http, &rule, &prepared).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let ok = resp.status().is_success();
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let content_length = resp.content_length();
            let kind = classify_content_type(&content_type);

            if rule.ignore_response {
                let fallback = (ok && !rule.fallback_reply.trim().is_empty())
                    .then(|| rule.fallback_reply.trim().to_string());
                let raw_preview = if kind == ResponseKind::Audio {
                    None
                } else {
                    Some(truncate(&resp.text().await.unwrap_or_default(), 500))
                };
                return Json(serde_json::json!({
                    "matched": true,
                    "ok": ok,
                    "status": status,
                    "content_type": content_type,
                    "response_kind": "ignored",
                    "reply": fallback,
                    "raw_body": raw_preview,
                    "rule": rule,
                    "captures": captures,
                    "request": req_preview,
                }))
                .into_response();
            }

            if kind == ResponseKind::Audio {
                let mode = if prepared.method == Method::GET {
                    "upstream (GET 实时透传代理)"
                } else if content_length.is_some_and(|l| l > 0 && l <= MAX_BUFFERED_AUDIO_BYTES) {
                    "buffered (短时内存缓存 + Range)"
                } else {
                    "live_pipe (POST 边收边播流式管道)"
                };
                return Json(serde_json::json!({
                    "matched": true,
                    "ok": ok,
                    "status": status,
                    "content_type": content_type,
                    "response_kind": "audio",
                    "stream_preview": {
                        "mode": mode,
                        "content_length": content_length,
                    },
                    "rule": rule,
                    "captures": captures,
                    "request": req_preview,
                }))
                .into_response();
            }

            let raw_body = resp.text().await.unwrap_or_default();
            let fallback = (ok && !rule.fallback_reply.trim().is_empty())
                .then(|| rule.fallback_reply.trim().to_string());

            let (actions, reply, parse_error) = match kind {
                ResponseKind::Json => {
                    if raw_body.trim().is_empty() {
                        (None, fallback, None)
                    } else {
                        match serde_json::from_str::<WebhookResponse>(&raw_body) {
                            Ok(parsed) => (Some(parsed.into_actions()), None, None),
                            Err(err) => (None, None, Some(format!("JSON 不符合 v2 Action 协议：{err}"))),
                        }
                    }
                }
                ResponseKind::PlainText => {
                    let trimmed = raw_body.trim();
                    (
                        None,
                        if trimmed.is_empty() {
                            fallback
                        } else {
                            Some(trimmed.to_string())
                        },
                        None,
                    )
                }
                _ => {
                    if let Ok(parsed) = serde_json::from_str::<WebhookResponse>(&raw_body) {
                        (Some(parsed.into_actions()), None, None)
                    } else {
                        (None, fallback, None)
                    }
                }
            };

            Json(serde_json::json!({
                "matched": true,
                "ok": ok,
                "status": status,
                "content_type": content_type,
                "response_kind": format!("{kind:?}").to_lowercase(),
                "actions": actions,
                "reply": reply,
                "parse_error": parse_error,
                "raw_body": truncate(&raw_body, 2000),
                "rule": rule,
                "captures": captures,
                "request": req_preview,
            }))
            .into_response()
        }
        Err(err) => Json(serde_json::json!({
            "matched": true,
            "ok": false,
            "rule": rule,
            "captures": captures,
            "request": req_preview,
            "error": err.without_url().to_string(),
        }))
        .into_response(),
    }
}

async fn api_stream(
    State(api): State<ApiState>,
    Path(token): Path<String>,
    req_headers: HeaderMap,
) -> Response {
    let now = Instant::now();
    enum Resolved {
        Upstream(String, HashMap<String, String>),
        LivePipe(String, Arc<Mutex<Option<mpsc::Receiver<std::result::Result<Bytes, std::io::Error>>>>>),
        Buffered(String, Bytes),
    }

    let resolved = {
        let map = api.streams.read().unwrap_or_else(|e| e.into_inner());
        match map.get(&token) {
            Some(entry) if entry.expires_at() > now => match entry {
                StreamEntry::Upstream { url, headers, .. } => {
                    Some(Resolved::Upstream(url.clone(), headers.clone()))
                }
                StreamEntry::LivePipe {
                    content_type, rx, ..
                } => Some(Resolved::LivePipe(content_type.clone(), rx.clone())),
                StreamEntry::Buffered {
                    content_type,
                    bytes,
                    ..
                } => Some(Resolved::Buffered(content_type.clone(), bytes.clone())),
            },
            _ => None,
        }
    };

    let Some(resolved) = resolved else {
        return (StatusCode::NOT_FOUND, "stream token expired or not found").into_response();
    };

    match resolved {
        Resolved::Upstream(url, custom_headers) => {
            let mut builder = api.stream_http.get(&url);
            for (k, v) in &custom_headers {
                builder = builder.header(k, v);
            }
            if let Some(range) = req_headers.get(header::RANGE) {
                builder = builder.header(header::RANGE, range);
            }
            info!(token = %token, target = %sanitize_url_for_log(&url), "webhook upstream stream proxy request");
            let upstream = match builder.send().await {
                Ok(r) => r,
                Err(err) => {
                    warn!(token = %token, error = %err, "webhook upstream stream fetch failed");
                    return (StatusCode::BAD_GATEWAY, "upstream stream failed").into_response();
                }
            };
            let status = StatusCode::from_u16(upstream.status().as_u16())
                .unwrap_or(StatusCode::BAD_GATEWAY);
            let mut resp_builder = Response::builder().status(status);
            for h in [
                header::CONTENT_TYPE,
                header::CONTENT_LENGTH,
                header::CONTENT_RANGE,
                header::ACCEPT_RANGES,
            ] {
                if let Some(val) = upstream.headers().get(&h) {
                    resp_builder = resp_builder.header(h, val);
                }
            }
            let body_stream = upstream
                .bytes_stream()
                .map(|res| res.map_err(|e| std::io::Error::other(e.to_string())));
            resp_builder
                .body(Body::from_stream(body_stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Resolved::LivePipe(content_type, rx_slot) => {
            let rx = rx_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let Some(rx) = rx else {
                return (StatusCode::GONE, "live pipe stream already consumed").into_response();
            };
            info!(token = %token, content_type = %content_type, "speaker connected to webhook live_pipe stream");
            let byte_stream = stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CACHE_CONTROL, "no-store")
                .body(Body::from_stream(byte_stream))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Resolved::Buffered(content_type, bytes) => {
            let total = bytes.len();
            if let Some(range_str) = req_headers
                .get(header::RANGE)
                .and_then(|v| v.to_str().ok())
            {
                if let Some((start, end)) = parse_byte_range(range_str, total) {
                    let slice = bytes.slice(start..=end);
                    return Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::CONTENT_TYPE, content_type)
                        .header(header::ACCEPT_RANGES, "bytes")
                        .header(header::CONTENT_LENGTH, slice.len())
                        .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                        .body(Body::from(slice))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                }
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                    .body(Body::empty())
                    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            }
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_LENGTH, total)
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

fn resolve_public_base(configured: Option<&str>, ctx: &SkillContext) -> Result<String> {
    if let Some(base) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(base.trim_end_matches('/').to_string());
    }
    if let Some(detected) = detect_lan_base_from_core_url(&ctx.env.core_api_url) {
        return Ok(detected);
    }
    anyhow::bail!("无法自动探测局域网地址，请在 Webhook 设置中填写代理流基地址")
}

fn detect_lan_base_from_core_url(core_api_url: &str) -> Option<String> {
    let rest = core_api_url
        .strip_prefix("http://")
        .or_else(|| core_api_url.strip_prefix("https://"))?;
    let host_port = rest.split('/').next()?;
    let port = host_port
        .rsplit_once(':')
        .map(|(_, p)| p)
        .unwrap_or("37890");
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        return None;
    }
    Some(format!("http://{ip}:{port}"))
}

fn sanitize_url_for_log(raw: &str) -> String {
    match reqwest::Url::parse(raw) {
        Ok(u) => {
            let host = u.host_str().unwrap_or("unknown");
            match u.port() {
                Some(p) => format!("{}://{host}:{p}", u.scheme()),
                None => format!("{}://{host}", u.scheme()),
            }
        }
        Err(_) => "<invalid-url>".to_string(),
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}

pub async fn run() -> Result<()> {
    SkillRuntime::run(WebhookSkill::new()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_regex_capture_groups_in_url_and_json_body() {
        let captures = vec!["查一下北京天气".to_string(), "北京\"朝阳\"".to_string()];
        let vars = TemplateVars {
            rule_id: "r1",
            device_id: "lx06",
            dialog_id: "d1",
            text: "查一下北京天气",
            voiceprint_name: None,
            captures: &captures,
        };
        let url = render_url_template("http://10.0.0.2/q?city={{match.1}}&unused={{match.2}}", &vars);
        assert!(url.starts_with("http://10.0.0.2/q?city=%E5%8C%97%E4%BA%AC%22"));
        assert!(url.ends_with("&unused="));

        let body = render_body_template(r#"{"city":"{{match.1}}"}"#, &vars);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["city"], "北京\"朝阳\"");
    }

    #[test]
    fn parses_v2_single_and_multi_actions_and_rejects_legacy() {
        let single: WebhookResponse =
            serde_json::from_str(r#"{"type":"speak","text":"你好"}"#).unwrap();
        assert_eq!(
            single.into_actions(),
            vec![WebhookAction::Speak {
                text: "你好".into()
            }]
        );

        let multi: WebhookResponse = serde_json::from_str(
            r#"{"actions":[
                {"type":"control","action":"volume","value":40},
                {"type":"play","url":"https://radio.example/live.mp3","proxy":true}
            ]}"#,
        )
        .unwrap();
        assert_eq!(multi.into_actions().len(), 2);

        // Legacy fields must NOT parse under v2 strict schema
        assert!(serde_json::from_str::<WebhookResponse>(r#"{"reply":"old"}"#).is_err());
        assert!(serde_json::from_str::<WebhookResponse>(r#"{"url":"http://a.mp3"}"#).is_err());
    }

    #[test]
    fn classifies_content_types() {
        assert_eq!(classify_content_type("audio/mpeg"), ResponseKind::Audio);
        assert_eq!(
            classify_content_type("audio/wav; charset=binary"),
            ResponseKind::Audio
        );
        assert_eq!(
            classify_content_type("application/octet-stream"),
            ResponseKind::Audio
        );
        assert_eq!(
            classify_content_type("application/json; charset=utf-8"),
            ResponseKind::Json
        );
        assert_eq!(
            classify_content_type("text/plain; charset=utf-8"),
            ResponseKind::PlainText
        );
        assert_eq!(classify_content_type("text/html"), ResponseKind::Other);
    }

    #[test]
    fn parses_http_byte_ranges() {
        assert_eq!(parse_byte_range("bytes=0-9", 100), Some((0, 9)));
        assert_eq!(parse_byte_range("bytes=50-", 100), Some((50, 99)));
        assert_eq!(parse_byte_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_byte_range("bytes=90-500", 100), Some((90, 99)));
        assert_eq!(parse_byte_range("bytes=100-110", 100), None);
    }
}
