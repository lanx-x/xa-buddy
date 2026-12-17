use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use regex::Regex;
use reqwest::Method;
use serde::{Deserialize, Serialize};

use tracing::{info, warn};
use uuid::Uuid;
use xa_skill_sdk::{
    AudioSource, CoreDynamicTriggersRequest, VoiceAction, VoiceInvokeRequest, VoiceInvokeResponse,
};
use xa_skill_sdk::{SkillContext, SkillHandler, SkillRuntime};

const MAX_BUFFERED_AUDIO_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB
const SOURCE_TTL: Duration = Duration::from_secs(310);

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct WebhookConfig {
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
    #[serde(default)]
    pub allow_udp: bool,
}

fn default_method() -> String {
    "POST".to_string()
}

fn default_timeout_ms() -> u64 {
    10_000
}

struct ActionPlan {
    actions: Vec<VoiceAction>,
    headers: HashMap<usize, HashMap<String, String>>,
}

impl ActionPlan {
    fn parse(raw: &str, allow_udp: bool) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_str(raw)?;
        let items = if value.get("actions").is_some() {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Batch {
                actions: Vec<serde_json::Value>,
            }
            serde_json::from_value::<Batch>(value)?.actions
        } else {
            vec![value]
        };
        let mut actions = Vec::new();
        let mut headers = HashMap::new();
        for (idx, mut item) in items.into_iter().enumerate() {
            if item["type"] == "play_audio" {
                if let Some(raw) = item
                    .get_mut("source")
                    .and_then(|v| v.as_object_mut())
                    .and_then(|obj| obj.remove("headers"))
                {
                    let fields: HashMap<String, String> = serde_json::from_value(raw)?;
                    for (key, val) in &fields {
                        header::HeaderName::from_bytes(key.as_bytes())?;
                        header::HeaderValue::from_str(val)?;
                    }
                    if !fields.is_empty() {
                        headers.insert(idx, fields);
                    }
                }
            }
            let action: VoiceAction = serde_json::from_value(item)?;
            if matches!(action, VoiceAction::SendUdp { .. }) {
                anyhow::ensure!(allow_udp, "此规则未允许发送 UDP 数据包");
            }
            if let VoiceAction::Audio { source, .. } | VoiceAction::PlayMedia { source, .. } =
                &action
            {
                let AudioSource::Url { url, direct: false } = source else {
                    anyhow::bail!("Webhook 仅支持由服务器中转的 URL 来源");
                };
                let url = reqwest::Url::parse(url)?;
                anyhow::ensure!(
                    matches!(url.scheme(), "http" | "https")
                        && url.has_host()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && !url.path().starts_with("/audio/reply/"),
                    "音频地址无效"
                );
            }
            actions.push(action);
        }
        VoiceAction::validate_sequence(&actions).map_err(anyhow::Error::msg)?;
        Ok(Self { actions, headers })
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

#[derive(Clone)]
enum StreamEntry {
    Upstream {
        url: String,
        headers: HashMap<String, String>,
        expires_at: Instant,
    },
    LivePipe {
        content_type: String,
        response: Arc<Mutex<Option<reqwest::Response>>>,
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
    // One route per speaker. Only the server can mark a turn as in-session.
    routes: HashMap<String, (String, usize)>,
}

#[derive(Clone)]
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
    session_id: &'a str,
    in_session: bool,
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
        .replace("{{session_id}}", &percent_encode_component(vars.session_id))
        .replace(
            "{{in_session}}",
            if vars.in_session { "true" } else { "false" },
        )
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
            .replace("{{session_id}}", &json_escape_inner(vars.session_id))
            .replace(
                "{{in_session}}",
                if vars.in_session { "true" } else { "false" },
            )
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
            .replace("{{session_id}}", vars.session_id)
            .replace(
                "{{in_session}}",
                if vars.in_session { "true" } else { "false" },
            )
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
                "session_id": vars.session_id,
                "in_session": vars.in_session,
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
    prepared: &PreparedRequest,
) -> reqwest::RequestBuilder {
    let mut builder = http.request(prepared.method.clone(), &prepared.url);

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
            .read_timeout(Duration::from_secs(15))
            .no_proxy()
            .danger_accept_invalid_certs(true)
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("build reqwest client");
        let stream_http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("build reqwest stream client");
        Self {
            state: Arc::new(RwLock::new(LoadedState {
                config: WebhookConfig::default(),
                compiled_rules: Vec::new(),
                routes: HashMap::new(),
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
        guard.routes.clear();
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

    fn voice_rule(&self, req: &VoiceInvokeRequest) -> Option<(WebhookRule, Vec<String>)> {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if req.in_session {
            let (session, idx) = state.routes.get(&req.device_id)?;
            if session != &req.session_id {
                return None;
            }
            let rule = state.compiled_rules.get(*idx)?;
            let captures = Self::match_rule(std::slice::from_ref(rule), &req.text)
                .map(|(_, captures)| captures)
                .unwrap_or_default();
            return Some((rule.rule.clone(), captures));
        }
        state.routes.remove(&req.device_id);
        let (idx, captures) = Self::match_rule(&state.compiled_rules, &req.text)?;
        state
            .routes
            .insert(req.device_id.clone(), (req.session_id.clone(), idx));
        Some((state.compiled_rules[idx].rule.clone(), captures))
    }

    fn match_rule(rules: &[CompiledRule], text: &str) -> Option<(usize, Vec<String>)> {
        for (idx, compiled) in rules.iter().enumerate() {
            if compiled
                .rule
                .keywords
                .iter()
                .any(|kw| !kw.is_empty() && text.contains(kw))
            {
                return Some((idx, Vec::new()));
            }
            for re in &compiled.compiled_regex {
                if let Some(caps) = re.captures(text) {
                    let groups = (0..caps.len())
                        .map(|i| {
                            caps.get(i)
                                .map(|m| m.as_str().to_string())
                                .unwrap_or_default()
                        })
                        .collect();
                    return Some((idx, groups));
                }
            }
        }
        None
    }

    fn register_stream(&self, entry: StreamEntry) -> Result<String> {
        let token = Uuid::new_v4().simple().to_string();
        let now = Instant::now();
        let mut map = self.streams.write().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.expires_at() > now);
        anyhow::ensure!(map.len() < 256, "too many pending audio sources");
        if let StreamEntry::Buffered { bytes, .. } = &entry {
            let used: usize = map
                .values()
                .filter_map(|v| match v {
                    StreamEntry::Buffered { bytes, .. } => Some(bytes.len()),
                    _ => None,
                })
                .sum();
            anyhow::ensure!(
                used + bytes.len() <= 128 * 1024 * 1024,
                "webhook audio buffer full"
            );
        }
        let expires_at = entry.expires_at();
        map.insert(token.clone(), entry);
        let streams = Arc::downgrade(&self.streams);
        let key = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep_until(expires_at.into()).await;
            if let Some(streams) = streams.upgrade() {
                streams
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
            }
        });
        Ok(token)
    }

    fn action_reply(
        &self,
        _ctx: &SkillContext,
        mut plan: ActionPlan,
    ) -> Result<VoiceInvokeResponse> {
        // Only the skill sees upstream credentials. The server receives a stream ID.
        for (idx, headers) in plan.headers {
            if let VoiceAction::Audio { source, .. } = &mut plan.actions[idx] {
                let AudioSource::Url { url, .. } = source else {
                    anyhow::bail!("鉴权请求头仅适用于 URL 音频");
                };
                let token = self.register_stream(StreamEntry::Upstream {
                    url: std::mem::take(url),
                    headers,
                    expires_at: Instant::now() + SOURCE_TTL,
                })?;
                *source = AudioSource::stream(token);
            }
        }
        VoiceInvokeResponse::sequence(plan.actions).map_err(anyhow::Error::msg)
    }
}

#[async_trait]
impl SkillHandler for WebhookSkill {
    async fn on_config_reload(&self, ctx: &SkillContext) -> Result<()> {
        let cfg: WebhookConfig = ctx.load_config()?;
        let rule_count = Self::apply_config(&self.state, cfg);
        info!(rules = rule_count, "webhook skill config loaded");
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
        let Some((rule, captures)) = self.voice_rule(&req) else {
            return Ok(VoiceInvokeResponse::default());
        };

        let vars = TemplateVars {
            rule_id: &rule.id,
            device_id: &req.device_id,
            dialog_id: &req.dialog_id,
            session_id: &req.session_id,
            in_session: req.in_session,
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

        let resp = tokio::time::timeout(
            Duration::from_millis(rule.timeout_ms.clamp(500, 60_000)),
            build_http_request(&self.http, &prepared).send(),
        )
        .await?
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
            return Ok(VoiceInvokeResponse::text("外部服务调用失败".to_string()));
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
            return Ok(VoiceInvokeResponse::optional_text(fallback));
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
                // Keep the original response, including GET. A signed URL or generated
                // speech may only be fetched once.
                let entry = if resp
                    .content_length()
                    .is_some_and(|n| n > 0 && n <= MAX_BUFFERED_AUDIO_BYTES)
                {
                    StreamEntry::Buffered {
                        content_type: mime,
                        bytes: resp.bytes().await?,
                        expires_at: Instant::now() + SOURCE_TTL,
                    }
                } else {
                    StreamEntry::LivePipe {
                        content_type: mime,
                        response: Arc::new(Mutex::new(Some(resp))),
                        expires_at: Instant::now() + SOURCE_TTL,
                    }
                };
                let token = self.register_stream(entry)?;
                Ok(VoiceInvokeResponse::from_source(AudioSource::stream(token)))
            }
            ResponseKind::Json | ResponseKind::Other => {
                let body = resp.text().await?;
                if body.trim().is_empty() {
                    return Ok(VoiceInvokeResponse::optional_text(fallback));
                }
                match ActionPlan::parse(&body, rule.allow_udp) {
                    Ok(plan) => self.action_reply(ctx, plan),
                    Err(err) => {
                        warn!(rule_id=%rule.id,error=%err,"invalid webhook response");
                        Ok(VoiceInvokeResponse::optional_text(fallback.or_else(|| {
                            (kind == ResponseKind::Json)
                                .then(|| "外部服务返回格式不符合 Webhook 协议".into())
                        })))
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
                Ok(VoiceInvokeResponse::optional_text(reply))
            }
        }
    }

    fn audio_router(&self, _ctx: SkillContext) -> Option<Router> {
        Some(
            Router::new()
                .route("/{token}", get(api_stream))
                .with_state(self.clone()),
        )
    }

    fn api_router(&self, ctx: SkillContext) -> Option<Router> {
        let api_state = ApiState {
            state: self.state.clone(),
            streams: self.streams.clone(),
            http: self.http.clone(),
            ctx,
        };
        Some(
            Router::new()
                .route("/status", get(api_status))
                .route("/config", get(api_get_config).put(api_put_config))
                .route("/test", post(api_test_rule))
                .with_state(api_state),
        )
    }
}

#[derive(Clone)]
struct ApiState {
    state: Arc<RwLock<LoadedState>>,
    streams: Arc<RwLock<HashMap<String, StreamEntry>>>,
    http: reqwest::Client,
    ctx: SkillContext,
}

async fn api_status(State(api): State<ApiState>) -> impl IntoResponse {
    let guard = api.state.read().unwrap_or_else(|e| e.into_inner());
    let active_streams = api.streams.read().unwrap_or_else(|e| e.into_inner()).len();
    Json(serde_json::json!({
        "rule_count": guard.config.rules.len(),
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
    Json(cfg): Json<WebhookConfig>,
) -> impl IntoResponse {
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
    info!(rules = count, "webhook config updated via panel");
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
        guard
            .compiled_rules
            .iter()
            .find(|c| c.rule.id == rid)
            .map(|c| {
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
        let state = api.state.read().unwrap_or_else(|e| e.into_inner());
        WebhookSkill::match_rule(&state.compiled_rules, &text)
            .map(|(idx, captures)| (state.compiled_rules[idx].rule.clone(), captures))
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
        session_id: "test-session",
        in_session: false,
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

    match build_http_request(&api.http, &prepared)
        .timeout(Duration::from_millis(rule.timeout_ms.clamp(500, 60_000)))
        .send()
        .await
    {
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
                let mode = if content_length.is_some_and(|l| l > 0 && l <= MAX_BUFFERED_AUDIO_BYTES)
                {
                    "短时缓存，支持分段读取"
                } else {
                    "边收边播"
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
                        match ActionPlan::parse(&raw_body, rule.allow_udp) {
                            Ok(parsed) => (Some(parsed.actions), None, None),
                            Err(err) => (None, None, Some(format!("JSON 不符合动作协议：{err}"))),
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
                    if let Ok(parsed) = ActionPlan::parse(&raw_body, rule.allow_udp) {
                        (Some(parsed.actions), None, None)
                    } else {
                        (None, fallback, None)
                    }
                }
            };

            // The parsed preview already omits audio credentials. Do not echo
            // them a second time through the raw response field.
            let preview = if actions.is_some() || parse_error.is_some() {
                "[请查看解析结果，原始动作可能包含鉴权信息]"
            } else {
                &raw_body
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
                "raw_body": truncate(preview, 2000),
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
    State(api): State<WebhookSkill>,
    method: Method,
    Path(token): Path<String>,
    req_headers: HeaderMap,
) -> Response {
    let now = Instant::now();
    let resolved = api
        .streams
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&token)
        .filter(|entry| entry.expires_at() > now)
        .cloned();

    let Some(resolved) = resolved else {
        return (StatusCode::NOT_FOUND, "stream token expired or not found").into_response();
    };

    match resolved {
        StreamEntry::Upstream {
            url,
            headers: custom_headers,
            ..
        } => {
            let mut builder = api.stream_http.request(method, &url);
            for (k, v) in &custom_headers {
                builder = builder.header(k, v);
            }
            if let Some(range) = req_headers.get(header::RANGE) {
                builder = builder.header(header::RANGE, range);
            }
            info!(target = %sanitize_url_for_log(&url), "webhook upstream stream proxy request");
            let upstream = match builder.send().await {
                Ok(r) => r,
                Err(err) => {
                    warn!(error = %err.without_url(), "webhook upstream stream fetch failed");
                    return (StatusCode::BAD_GATEWAY, "upstream stream failed").into_response();
                }
            };
            let status =
                StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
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
        StreamEntry::LivePipe {
            content_type,
            response: slot,
            ..
        } => {
            let body = if method == Method::HEAD {
                Body::empty()
            } else {
                let Some(resp) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() else {
                    return (StatusCode::GONE, "audio already consumed").into_response();
                };
                Body::from_stream(resp.bytes_stream())
            };
            Response::builder()
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CACHE_CONTROL, "no-store")
                .body(body)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        StreamEntry::Buffered {
            content_type,
            bytes,
            ..
        } => {
            let total = bytes.len();
            if let Some(range_str) = req_headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
                if let Some((start, end)) = parse_byte_range(range_str, total) {
                    let slice = bytes.slice(start..=end);
                    return Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::CONTENT_TYPE, content_type)
                        .header(header::ACCEPT_RANGES, "bytes")
                        .header(header::CONTENT_LENGTH, slice.len())
                        .header(
                            header::CONTENT_RANGE,
                            format!("bytes {start}-{end}/{total}"),
                        )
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
            session_id: "s1",
            in_session: false,
            text: "查一下北京天气",
            voiceprint_name: None,
            captures: &captures,
        };
        assert_eq!(
            render_url_template("{{session_id}}?follow={{in_session}}", &vars),
            "s1?follow=false"
        );
        let follow_up = TemplateVars {
            in_session: true,
            ..vars
        };
        let body = render_body_template(
            r#"{"id":"{{session_id}}","follow":{{in_session}}}"#,
            &follow_up,
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"id":"s1","follow":true})
        );
        let url = render_url_template(
            "http://10.0.0.2/q?city={{match.1}}&unused={{match.2}}",
            &vars,
        );
        assert!(url.starts_with("http://10.0.0.2/q?city=%E5%8C%97%E4%BA%AC%22"));
        assert!(url.ends_with("&unused="));

        let body = render_body_template(r#"{"city":"{{match.1}}"}"#, &vars);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["city"], "北京\"朝阳\"");
    }

    #[test]
    fn action_plan_validates_every_step_and_keeps_credentials_local() {
        let plan = ActionPlan::parse(r#"{"actions":[
            {"type":"set_volume","value":0},
            {"type":"play_audio","source":{"type":"url","url":"http://example.local/test","headers":{"Authorization":"test-secret"}}},
            {"type":"resume"}
        ]}"#, false).unwrap();
        assert_eq!(plan.headers[&1]["Authorization"], "test-secret");
        assert!(!serde_json::to_string(&plan.actions)
            .unwrap()
            .contains("test-secret"));
        for bad in [
            r#"{"actions":[]}"#,
            r#"{"type":"control","action":"volume"}"#,
            r#"{"type":"play","url":"https://example.local"}"#,
            r#"{"type":"pause","value":42}"#,
            r#"{"type":"set_volume","value":101}"#,
            r#"{"type":"audio","url":"https://example.local/test"}"#,
            r#"{"type":"play_audio","source":{"type":"url","url":"file:///etc/test"}}"#,
            r#"{"type":"play_audio","source":{"type":"stream","id":"private"}}"#,
            r#"{"type":"play_media","source":{"type":"file","path":"secret"}}"#,
            r#"{"type":"play_media","source":{"type":"url","url":"https://example.local/test","direct":true}}"#,
            r#"{"actions":[{"type":"play_media","source":{"type":"url","url":"https://example.local/test"}},{"type":"pause"}]}"#,
            r#"{"actions":[{"type":"stop"},{"type":"pause"}]}"#,
        ] {
            assert!(ActionPlan::parse(bad, true).is_err(), "{bad}");
        }
    }

    #[test]
    fn webhook_actions_use_protocol_fields_and_require_udp_opt_in() {
        let raw = r#"{"actions":[
            {"type":"send_udp","via":"server","packet":{"address":"192.168.1.10","port":9000,"payload":[0,255]}},
            {"type":"play_media","source":{"type":"url","url":"https://example.local/live","direct":false},"title":"Live","duration_sec":42,"seek_ms":500,"resumable":false}
        ]}"#;
        assert!(ActionPlan::parse(raw, false).is_err());
        let plan = ActionPlan::parse(raw, true).unwrap();
        assert_eq!(
            plan.actions,
            serde_json::from_value::<Vec<VoiceAction>>(
                serde_json::from_str::<serde_json::Value>(raw).unwrap()["actions"].clone()
            )
            .unwrap()
        );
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
