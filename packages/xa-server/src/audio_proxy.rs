//! A short-lived speaker URL names one validated, server-bound source.
use crate::api::AppState;
use crate::skills::SkillAccess;
use anyhow::{ensure, Context, Result};
use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::Response,
};
use reqwest::{Client, Url};
use std::path::{Component, PathBuf};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;
use xa_skill_protocol::AudioSource;

#[derive(Clone)]
pub enum Source {
    Remote(Url, bool),
    File(PathBuf),
    Stream(Url, String),
    Bytes {
        bytes: Bytes,
        content_type: String,
    },
    PcmStream {
        url: Url,
        secret: String,
        sample_rate: u32,
        channels: u8,
        format: String,
    },
}
impl Source {
    pub fn bind(source: &AudioSource, access: &SkillAccess) -> Result<Self> {
        match source {
            AudioSource::Url { url, direct } => Ok(Self::Remote(validate(url)?, *direct)),
            AudioSource::File { path } => {
                ensure!(
                    std::path::Path::new(path)
                        .components()
                        .all(|c| matches!(c, Component::Normal(_))),
                    "invalid skill audio path"
                );
                let root = access.dir.canonicalize()?;
                let file = root.join(path).canonicalize()?;
                ensure!(
                    file.starts_with(&root) && file.is_file(),
                    "audio file outside skill"
                );
                let ext = file
                    .extension()
                    .and_then(|v| v.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                ensure!(
                    matches!(
                        ext.as_str(),
                        "mp3" | "wav" | "flac" | "aac" | "m4a" | "ogg" | "opus"
                    ),
                    "unsupported audio file"
                );
                Ok(Self::File(file))
            }
            AudioSource::Stream { id } => {
                ensure!(
                    !id.is_empty()
                        && id.len() <= 256
                        && id
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
                    "invalid audio stream id"
                );
                Ok(Self::Stream(
                    Url::parse(&format!("http://{}/audio/{id}", access.addr))?,
                    access.secret.clone(),
                ))
            }
            AudioSource::PcmStream {
                id,
                sample_rate,
                channels,
                format,
            } => {
                ensure!(
                    !id.is_empty()
                        && id.len() <= 256
                        && id
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
                    "invalid audio stream id"
                );
                ensure!(
                    matches!(*sample_rate, 8_000 | 12_000 | 16_000 | 24_000 | 48_000),
                    "unsupported PCM sample rate {sample_rate}"
                );
                ensure!(
                    matches!(*channels, 1 | 2),
                    "unsupported PCM channel count {channels}"
                );
                ensure!(format == "S16_LE", "unsupported PCM format {format}");
                Ok(Self::PcmStream {
                    url: Url::parse(&format!("http://{}/audio/{id}", access.addr))?,
                    secret: access.secret.clone(),
                    sample_rate: *sample_rate,
                    channels: *channels,
                    format: format.clone(),
                })
            }
        }
    }
}

const TTL: Duration = Duration::from_secs(310);
#[derive(Clone)]
pub struct AudioProxy {
    client: Client,
    base: Arc<std::sync::RwLock<Option<String>>>,
    routes: Arc<Mutex<HashMap<String, Route>>>,
    permits: Arc<tokio::sync::Semaphore>,
}
struct Route {
    source: Source,
    expires: Option<Instant>,
    context: xa_log::Fields,
}
pub struct Lease {
    proxy: AudioProxy,
    token: String,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let removed = self.proxy.routes.lock().unwrap().remove(&self.token);
        if let Some(route) = removed {
            xa_log::with_fields(route.context, || {
                tracing::info!(event_name = "audio.revoked", "已回收音频中转地址")
            });
        }
    }
}
pub(crate) fn validate(raw: &str) -> Result<Url> {
    let url = Url::parse(raw)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none(),
        "invalid audio URL"
    );
    ensure!(
        !url.path().starts_with("/audio/reply/"),
        "recursive audio relay"
    );
    Ok(url)
}
impl AudioProxy {
    pub fn new(_addr: SocketAddr, base: Option<String>) -> Result<Self> {
        if let Some(ref value) = base {
            let url = validate(value)?;
            ensure!(
                url.query().is_none() && url.fragment().is_none(),
                "invalid speaker server URL"
            );
        }
        Ok(Self {
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .read_timeout(Duration::from_secs(15))
                .build()?,
            base: Arc::new(std::sync::RwLock::new(base)),
            routes: Default::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(64)),
        })
    }
    pub fn register(&self, source: Source, media: bool) -> Result<(String, Option<Lease>)> {
        let ttl = (!media).then_some(TTL);
        self.register_with_ttl(source, ttl)
    }

    /// Registers a server-bound audio source with an explicit TTL (used for Cloud TTS
    /// `Source::Bytes` clips so audio stays reachable across estimated playback duration
    /// + grace window, then is automatically swept by the background reaper).
    pub fn register_with_ttl(
        &self,
        source: Source,
        ttl: Option<Duration>,
    ) -> Result<(String, Option<Lease>)> {
        if let Source::Remote(url, true) = &source {
            return Ok((url.to_string(), None));
        }
        if let Source::Bytes { content_type, .. } = &source {
            ensure!(
                content_type.to_ascii_lowercase().starts_with("audio/"),
                "invalid audio bytes content-type: {content_type}"
            );
        }
        let configured = self.base.read().unwrap_or_else(|e| e.into_inner()).clone();
        let base = configured
            .as_deref()
            .ok_or_else(|| {
                anyhow::anyhow!("请先在系统设置中填写“音箱访问服务器地址”")
            })?
            .trim_end_matches('/');
        let token = uuid::Uuid::new_v4().simple().to_string();
        let mut routes = self.routes.lock().unwrap();
        routes.retain(|_, r| r.expires.is_none_or(|end| end > Instant::now()));
        ensure!(routes.len() < 256, "audio relay full");
        routes.insert(
            token.clone(),
            Route {
                source,
                expires: ttl.map(|d| Instant::now() + d),
                context: xa_log::current(),
            },
        );
        drop(routes);
        let relay_url = format!("{base}/audio/reply/{token}");
        tracing::info!(event_name = "audio.registered", relay_url = %relay_url, "已创建音频中转地址");
        Ok((
            relay_url,
            Some(Lease {
                proxy: self.clone(),
                token,
            }),
        ))
    }

    /// Purges all expired routes immediately and returns the number removed.
    pub fn sweep_expired(&self) -> usize {
        let mut routes = self.routes.lock().unwrap();
        let before = routes.len();
        routes.retain(|_, r| r.expires.is_none_or(|end| end > Instant::now()));
        before.saturating_sub(routes.len())
    }

    /// Spawns a periodic background task that sweeps expired `Source::Bytes` / reply routes
    /// even when the server is idle.
    pub fn spawn_expiry_reaper(&self, mut shutdown_rx: tokio::sync::watch::Receiver<bool>) {
        let proxy = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = interval.tick() => {
                        let swept = proxy.sweep_expired();
                        if swept > 0 {
                            tracing::debug!(swept, "swept expired audio proxy routes");
                        }
                    }
                }
            }
        });
    }

    pub fn set_base(&self, base: Option<String>) -> Result<()> {
        if let Some(value) = base.as_deref() {
            let url = validate(value)?;
            ensure!(url.query().is_none() && url.fragment().is_none(), "invalid audio base URL");
        }
        *self.base.write().unwrap_or_else(|e| e.into_inner()) = base;
        Ok(())
    }

    pub async fn open_pcm_stream(&self, source: &Source) -> Result<reqwest::Response> {
        let Source::PcmStream { url, secret, .. } = source else {
            anyhow::bail!("expected PCM stream source");
        };
        let response = self
            .client
            .get(url.clone())
            .bearer_auth(secret)
            .send()
            .await
            .context("打开技能 PCM 音频流失败")?;
        ensure!(
            response.status().is_success(),
            "技能 PCM 音频流返回 HTTP {}",
            response.status()
        );
        Ok(response)
    }

    async fn serve(
        &self,
        token: &str,
        method: Method,
        headers: HeaderMap,
    ) -> Result<Response, StatusCode> {
        let (source, context) = self
            .routes
            .lock()
            .unwrap()
            .get(token)
            .filter(|r| r.expires.is_none_or(|end| end > Instant::now()))
            .map(|r| (r.source.clone(), r.context.clone()))
            .ok_or(StatusCode::NOT_FOUND)?;
        xa_log::scope(context, async move {
            let started = Instant::now();
            tracing::debug!(
                event_name = "audio.request",
                %method,
                range = headers.contains_key(header::RANGE),
                "收到音频读取请求"
            );
            let result = self.fetch(source, method, headers).await;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            match &result {
                Ok(resp) => tracing::info!(
                    event_name = "audio.response",
                    status = resp.status().as_u16(),
                    elapsed_ms,
                    "音频源已响应"
                ),
                Err(status) => tracing::warn!(
                    event_name = "audio.failed",
                    status = status.as_u16(),
                    elapsed_ms,
                    "音频中转失败"
                ),
            }
            result
        })
        .await
    }

    async fn fetch(
        &self,
        source: Source,
        method: Method,
        headers: HeaderMap,
    ) -> Result<Response, StatusCode> {
        let permit = self
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
        let mut req = match source {
            Source::Remote(url, _) => self.client.request(method, url),
            Source::Stream(url, secret) => self.client.request(method, url).bearer_auth(secret),
            Source::Bytes { bytes, content_type } => {
                return bytes_response(&bytes, &content_type, method, &headers);
            }
            Source::PcmStream { .. } => return Err(StatusCode::NOT_IMPLEMENTED),
            Source::File(file) => {
                // The skill may have been updated between issuing and fetching the URL.
                if tokio::fs::canonicalize(&file).await.as_ref().ok() != Some(&file) {
                    return Err(StatusCode::NOT_FOUND);
                }
                let mut request = axum::http::Request::builder().method(method);
                if let Some(v) = headers.get(header::RANGE) {
                    request = request.header(header::RANGE, v);
                }
                let mut response = tower_http::services::ServeFile::new(file)
                    .try_call(request.body(Body::empty()).unwrap())
                    .await
                    .map_err(|_| StatusCode::BAD_GATEWAY)?;
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    header::HeaderValue::from_static("private, no-store"),
                );
                return Ok(response.map(|body| {
                    use futures_util::StreamExt;
                    Body::from_stream(Body::new(body).into_data_stream().map(move |chunk| {
                        let _ = &permit;
                        chunk
                    }))
                }));
            }
        };
        if let Some(range) = headers.get(header::RANGE) {
            req = req.header(header::RANGE, range)
        }
        let upstream = req.send().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
        if !matches!(
            upstream.status(),
            StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE
        ) {
            tracing::warn!(
                event_name = "audio.upstream_failed",
                status = upstream.status().as_u16(),
                "音频源返回异常状态"
            );
            return Err(StatusCode::BAD_GATEWAY);
        }
        let mut resp = Response::builder()
            .status(upstream.status())
            .header(header::CACHE_CONTROL, "private, no-store")
            .header("x-content-type-options", "nosniff");
        for key in [
            header::CONTENT_LENGTH,
            header::CONTENT_RANGE,
            header::ACCEPT_RANGES,
        ] {
            if let Some(v) = upstream.headers().get(&key) {
                resp = resp.header(key, v)
            }
        }
        let mime = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .filter(|v| v.starts_with("audio/"))
            .unwrap_or("application/octet-stream");
        resp = resp.header(header::CONTENT_TYPE, mime);
        use futures_util::StreamExt;
        let context = xa_log::current();
        let body = upstream.bytes_stream().map(move |chunk| {
            let _keep = &permit;
            if chunk.is_err() {
                xa_log::with_fields(context.clone(), || {
                    tracing::warn!(event_name = "audio.interrupted", "音频传输中断")
                });
            }
            chunk
        });
        resp.body(Body::from_stream(body))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }
}
fn bytes_response(
    bytes: &Bytes,
    content_type: &str,
    method: Method,
    headers: &HeaderMap,
) -> Result<Response, StatusCode> {
    if method != Method::GET && method != Method::HEAD {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    let total = bytes.len();
    let content_type = if content_type.trim().is_empty() {
        "application/octet-stream"
    } else {
        content_type
    };
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header("x-content-type-options", "nosniff");
    if let Some(range) = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .filter(|_| method == Method::GET)
    {
        let Some((start, end)) = parse_single_byte_range(range, total) else {
            return Ok(builder
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                .body(Body::empty())
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?);
        };
        let length = end - start + 1;
        return builder
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
            .header(header::CONTENT_LENGTH, length)
            .body(Body::from(bytes.slice(start..=end)))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR);
    }
    builder = builder.header(header::CONTENT_LENGTH, total);
    if method == Method::HEAD {
        builder
            .status(StatusCode::OK)
            .body(Body::empty())
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    } else {
        builder
            .status(StatusCode::OK)
            .body(Body::from(bytes.clone()))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }
}

fn parse_single_byte_range(raw: &str, total: usize) -> Option<(usize, usize)> {
    let spec = raw.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || total == 0 {
        return None;
    }
    let (start_raw, end_raw) = spec.split_once('-')?;
    let start_raw = start_raw.trim();
    let end_raw = end_raw.trim();
    let (start, end) = if start_raw.is_empty() {
        let suffix: usize = end_raw.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        (total.saturating_sub(suffix), total - 1)
    } else {
        let start: usize = start_raw.parse().ok()?;
        if start >= total {
            return None;
        }
        let end = if end_raw.is_empty() {
            total - 1
        } else {
            end_raw.parse::<usize>().ok()?.min(total - 1)
        };
        if end < start {
            return None;
        }
        (start, end)
    };
    Some((start, end))
}

pub async fn relay(
    State(state): State<AppState>,
    Path(token): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    state.audio_proxy.serve(&token, method, headers).await
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn opens_pcm_stream_with_skill_bearer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/audio/sdk_pcm",
            axum::routing::get(|h: HeaderMap| async move {
                if h.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer secret") {
                    return (StatusCode::UNAUTHORIZED, Vec::new());
                }
                (StatusCode::OK, vec![1u8, 2, 3, 4])
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let proxy = AudioProxy::new(addr, Some(format!("http://{addr}"))).unwrap();
        let source = Source::PcmStream {
            url: Url::parse(&format!("http://{addr}/audio/sdk_pcm")).unwrap(),
            secret: "secret".into(),
            sample_rate: 24_000,
            channels: 1,
            format: "S16_LE".into(),
        };
        let resp = proxy.open_pcm_stream(&source).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.bytes().await.unwrap().as_ref(), &[1, 2, 3, 4]);
        let wrong = Source::PcmStream {
            url: Url::parse(&format!("http://{addr}/audio/sdk_pcm")).unwrap(),
            secret: "wrong".into(),
            sample_rate: 24_000,
            channels: 1,
            format: "S16_LE".into(),
        };
        assert!(proxy.open_pcm_stream(&wrong).await.is_err());
        task.abort();
    }

    #[tokio::test]
    async fn range_head_and_revocation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/clip",
            axum::routing::get(|h: HeaderMap| async move {
                assert!(!h.contains_key(header::AUTHORIZATION));
                if h.contains_key(header::RANGE) {
                    (StatusCode::PARTIAL_CONTENT, "bc")
                } else {
                    (StatusCode::OK, "abc")
                }
            }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let p = AudioProxy::new(addr, Some(format!("http://{addr}"))).unwrap();
        let (url, lease) = p
            .register(
                Source::Remote(validate(&format!("http://{addr}/clip")).unwrap(), false),
                false,
            )
            .unwrap();
        let token = url.rsplit('/').next().unwrap();
        assert_eq!(
            p.serve(token, Method::HEAD, HeaderMap::new())
                .await
                .unwrap()
                .status(),
            200
        );
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=1-2".parse().unwrap());
        let response = p.serve(token, Method::GET, headers).await.unwrap();
        assert_eq!(response.status(), 206);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 10)
                .await
                .unwrap(),
            "bc"
        );
        drop(lease);
        assert_eq!(
            p.serve(token, Method::GET, HeaderMap::new())
                .await
                .unwrap_err(),
            StatusCode::NOT_FOUND
        );
        task.abort();
    }

    #[tokio::test]
    async fn serves_inline_bytes_with_head_and_ranges() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let proxy = AudioProxy::new(addr, Some(test_base(addr))).unwrap();
        let (url, lease) = proxy
            .register(
                Source::Bytes {
                    bytes: Bytes::from_static(b"abcdef"),
                    content_type: "audio/mpeg".into(),
                },
                false,
            )
            .unwrap();
        let token = url.rsplit('/').next().unwrap();
        assert_eq!(
            proxy
                .serve(token, Method::HEAD, HeaderMap::new())
                .await
                .unwrap()
                .status(),
            200
        );
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=1-3".parse().unwrap());
        let response = proxy.serve(token, Method::GET, headers).await.unwrap();
        assert_eq!(response.status(), 206);
        assert_eq!(
            response.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 1-3/6"
        );
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 10)
                .await
                .unwrap(),
            "bcd"
        );
        drop(lease);
    }

    #[tokio::test]
    async fn bytes_content_type_validated_and_expired_routes_swept() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let proxy = AudioProxy::new(addr, Some(test_base(addr))).unwrap();
        // Non-audio content-type rejected
        assert!(proxy
            .register_with_ttl(
                Source::Bytes {
                    bytes: Bytes::from_static(b"<html></html>"),
                    content_type: "text/html".into(),
                },
                Some(Duration::from_secs(10)),
            )
            .is_err());

        // Short TTL audio/wav route is automatically reclaimed by sweep_expired
        let (url, _lease) = proxy
            .register_with_ttl(
                Source::Bytes {
                    bytes: Bytes::from_static(b"RIFF....WAVE"),
                    content_type: "audio/wav".into(),
                },
                Some(Duration::from_millis(20)),
            )
            .unwrap();
        let token = url.rsplit('/').next().unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(proxy.sweep_expired(), 1);
        assert_eq!(
            proxy.serve(token, Method::GET, HeaderMap::new()).await.unwrap_err(),
            StatusCode::NOT_FOUND
        );
    }

    fn test_base(addr: SocketAddr) -> String {
        // AudioProxy only parses the configured server base URL; use a valid dummy root.
        format!("http://{addr}/")
    }
}
