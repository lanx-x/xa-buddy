//! A token names one skill-supplied URL. The speaker never supplies the destination.
use crate::api::AppState;
use anyhow::{ensure, Result};
use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::Response,
};
use reqwest::{Client, Url};
use std::{
    collections::HashMap,
    net::{SocketAddr, UdpSocket},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;
use xa_skill_protocol::VoiceReplyAudio;

const TTL: Duration = Duration::from_secs(310);
#[derive(Clone)]
pub struct AudioProxy {
    client: Client,
    base: Option<String>,
    routes: Arc<Mutex<HashMap<String, Route>>>,
    permits: Arc<tokio::sync::Semaphore>,
}
struct Route {
    url: Url,
    expires: Instant,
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
fn local_base(addr: SocketAddr) -> Option<String> {
    let ip = if addr.ip().is_unspecified() {
        let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
        sock.connect("192.0.2.1:80").ok()?;
        sock.local_addr().ok()?.ip()
    } else {
        addr.ip()
    };
    Some(format!("http://{}", SocketAddr::new(ip, addr.port())))
}
impl AudioProxy {
    pub fn new(addr: SocketAddr, base: Option<String>) -> Result<Self> {
        if let Some(ref value) = base {
            let url = validate(value)?;
            ensure!(
                url.query().is_none() && url.fragment().is_none(),
                "invalid XA_AUDIO_BASE_URL"
            );
        }
        Ok(Self {
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .read_timeout(Duration::from_secs(15))
                .timeout(TTL)
                .build()?,
            base: base.or_else(|| local_base(addr)),
            routes: Default::default(),
            permits: Arc::new(tokio::sync::Semaphore::new(64)),
        })
    }
    pub fn register(&self, clip: VoiceReplyAudio) -> Result<(String, Option<Lease>)> {
        let url = validate(&clip.url)?;
        if clip.direct {
            return Ok((url.to_string(), None));
        }
        let base = self
            .base
            .as_deref()
            .ok_or_else(|| {
                anyhow::anyhow!("set XA_AUDIO_BASE_URL to a speaker-accessible server address")
            })?
            .trim_end_matches('/');
        let token = uuid::Uuid::new_v4().simple().to_string();
        let mut routes = self.routes.lock().unwrap();
        routes.retain(|_, r| r.expires > Instant::now());
        ensure!(routes.len() < 256, "audio relay full");
        routes.insert(
            token.clone(),
            Route {
                url,
                expires: Instant::now() + TTL,
                context: xa_log::current(),
            },
        );
        drop(routes);
        tracing::info!(event_name = "audio.registered", "已创建音频中转地址");
        Ok((
            format!("{base}/audio/reply/{token}"),
            Some(Lease {
                proxy: self.clone(),
                token,
            }),
        ))
    }

    async fn serve(
        &self,
        token: &str,
        method: Method,
        headers: HeaderMap,
    ) -> Result<Response, StatusCode> {
        let (url, context) = self
            .routes
            .lock()
            .unwrap()
            .get(token)
            .filter(|r| r.expires > Instant::now())
            .map(|r| (r.url.clone(), r.context.clone()))
            .ok_or(StatusCode::NOT_FOUND)?;
        xa_log::scope(context, async move {
            let started = Instant::now();
            tracing::debug!(
                event_name = "audio.request",
                %method,
                range = headers.contains_key(header::RANGE),
                "收到音频读取请求"
            );
            let result = self.fetch(url, method, headers).await;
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
        }).await
    }

    async fn fetch(
        &self,
        url: Url,
        method: Method,
        headers: HeaderMap,
    ) -> Result<Response, StatusCode> {
        let permit = self
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
        let mut req = self.client.request(method, url);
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
        let p = AudioProxy::new(addr, None).unwrap();
        let (url, lease) = p
            .register(VoiceReplyAudio {
                url: format!("http://{addr}/clip"),
                direct: false,
            })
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
}
