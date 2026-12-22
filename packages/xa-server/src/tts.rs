//! External ASR (OpenAI-compatible) and TTS (Wyoming & OpenAI-compatible) clients
//! for `xa-server`, supporting both Agent real-time PCM streaming and Cloud short-lived
//! HTTP audio URL (`AudioProxy` + `play_url`) playback.

use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use axum::body::Bytes;
use reqwest::Client;
use serde_json::{json, Value};
use tracing::{info, warn};
use xa_agent_protocol::RoutingMeta;
use xa_backend::{PcmStreamParams, PlayUrlCmd, SpeakCmd, SpeakerBackend};
use xa_skill_protocol::BackendKind;

use crate::audio_proxy::{AudioProxy, Source};
use crate::store::{AsrServiceConfig, TtsProviderConfig, TtsServiceConfig};
use crate::wyoming;

const CLOUD_TTS_GRACE_SEC: u64 = 45;

/// Encodes raw S16_LE PCM bytes into a standard 44-byte RIFF WAV byte buffer.
pub fn encode_wav_pcm16(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_len = pcm.len().min(u32::MAX as usize - 36) as u32;
    let riff_size = 36u32.saturating_add(data_len);
    let byte_rate = sample_rate.saturating_mul(u32::from(channels)).saturating_mul(2);
    let block_align = channels.saturating_mul(2);

    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&pcm[..data_len as usize]);
    out
}

fn build_multipart_wav(
    fields: &[(&str, String)],
    wav_bytes: &[u8],
) -> (Vec<u8>, String) {
    let boundary = format!("----XaServerBoundary{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::with_capacity(wav_bytes.len() + 512);
    for (name, val) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (body, format!("multipart/form-data; boundary={boundary}"))
}

/// Calls an OpenAI-compatible `/audio/transcriptions` endpoint directly from `xa-server`.
pub async fn transcribe_openai_pcm16(
    client: &Client,
    cfg: &AsrServiceConfig,
    hotwords: &[String],
    pcm_16k_mono: &[u8],
    timeout: Duration,
) -> Result<String> {
    let base = cfg.endpoint.trim().trim_end_matches('/');
    ensure!(!base.is_empty(), "OpenAI ASR 地址为空");
    let endpoint = if base.ends_with("/transcriptions") {
        base.to_string()
    } else {
        format!("{base}/audio/transcriptions")
    };

    let wav = encode_wav_pcm16(pcm_16k_mono, 16_000, 1);
    let mut fields = vec![
        (
            "model",
            if cfg.model.trim().is_empty() {
                "whisper-1".to_string()
            } else {
                cfg.model.trim().to_string()
            },
        ),
        ("response_format", "json".to_string()),
    ];
    let lang = cfg.language.trim();
    if !lang.is_empty() && !lang.eq_ignore_ascii_case("auto") {
        fields.push(("language", lang.to_string()));
    }
    if !hotwords.is_empty() {
        let joined = hotwords
            .iter()
            .take(40)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("、");
        if !joined.is_empty() {
            fields.push(("prompt", format!("常用指令词：{joined}")));
        }
    }

    let (body, content_type) = build_multipart_wav(&fields, &wav);
    let mut req = client
        .post(&endpoint)
        .timeout(timeout)
        .header("Content-Type", content_type)
        .header("Accept", "application/json")
        .body(body);
    if let Some(key) = cfg.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        req = req.bearer_auth(key);
    }

    let resp = req
        .send()
        .await
        .with_context(|| format!("请求 OpenAI 兼容 ASR 失败: {endpoint}"))?;
    let status = resp.status();
    let raw = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("OpenAI 兼容 ASR 返回 HTTP {status}: {}", raw.chars().take(200).collect::<String>());
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
        if let Some(t) = parsed.get("text").and_then(|v| v.as_str()) {
            return Ok(t.trim().to_string());
        }
    }
    Ok(raw.trim().to_string())
}

/// Probes an OpenAI-compatible `/models` endpoint (non-fatal if provider doesn't expose `/models`).
pub async fn probe_openai_models(
    client: &Client,
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> Result<Vec<String>> {
    let base = base_url.trim().trim_end_matches('/');
    ensure!(
        base.starts_with("http://") || base.starts_with("https://"),
        "OpenAI 兼容服务地址必须以 http:// 或 https:// 开头"
    );
    let url = if base.ends_with("/models") {
        base.to_string()
    } else {
        format!("{base}/models")
    };
    let mut req = client.get(&url).timeout(timeout);
    if let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.bearer_auth(key);
    }
    let resp = req.send().await.context("连接 OpenAI 兼容服务失败")?;
    let status = resp.status();
    if !status.is_success() {
        bail!("GET {url} 返回 HTTP {status}");
    }
    let body: Value = resp.json().await.context("解析模型列表 JSON 失败")?;
    let mut models = Vec::new();
    if let Some(arr) = body.get("data").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                models.push(id.to_string());
            }
        }
    }
    Ok(models)
}

/// Executes TTS using configured external provider (`Wyoming` or `OpenAi`) on either
/// Agent (real-time PCM stream) or Cloud (`AudioProxy` short-lived HTTP URL -> `play_url`).
/// Falls back to `backend.speak(...)` if `cfg.fallback_to_factory` is enabled and external TTS fails.
#[allow(clippy::too_many_arguments)]
pub async fn speak_with_provider(
    client: &Client,
    proxy: &AudioProxy,
    backend: &dyn SpeakerBackend,
    cfg: &TtsServiceConfig,
    text: &str,
    voice_override: Option<String>,
    meta: RoutingMeta,
    interrupt_first: bool,
) -> Result<()> {
    if cfg.provider == TtsProviderConfig::Factory {
        return backend
            .speak(SpeakCmd {
                text: text.to_string(),
                voice: voice_override,
                meta,
                interrupt_first,
            })
            .await
            .map_err(|e| anyhow!("{e}"));
    }

    let attempt = match cfg.provider {
        TtsProviderConfig::Factory => unreachable!(),
        TtsProviderConfig::Wyoming => {
            speak_wyoming(proxy, backend, cfg, text, meta.clone(), interrupt_first).await
        }
        TtsProviderConfig::OpenAi => {
            speak_openai(client, proxy, backend, cfg, text, meta.clone(), interrupt_first).await
        }
    };

    match attempt {
        Ok(()) => Ok(()),
        Err(err) if cfg.fallback_to_factory => {
            warn!(error = %err, provider = ?cfg.provider, "外部 TTS 失败，已回退小爱原厂 TTS");
            backend
                .speak(SpeakCmd {
                    text: text.to_string(),
                    voice: voice_override,
                    meta,
                    interrupt_first,
                })
                .await
                .map_err(|e| anyhow!("{e}"))
        }
        Err(err) => Err(err),
    }
}

async fn speak_wyoming(
    proxy: &AudioProxy,
    backend: &dyn SpeakerBackend,
    cfg: &TtsServiceConfig,
    text: &str,
    meta: RoutingMeta,
    interrupt_first: bool,
) -> Result<()> {
    let speed_ext = cfg.send_speed_extension.then_some(cfg.speed);
    let (fmt, mut rx) = wyoming::synthesize_stream(
        &cfg.endpoint,
        text,
        (!cfg.voice.is_empty()).then_some(cfg.voice.as_str()),
        Some("zh"),
        cfg.speaker.as_deref(),
        speed_ext,
        Duration::from_secs(15),
    )
    .await?;

    if backend.mode() == BackendKind::Agent {
        // Low-latency real-time PCM streaming directly to speaker `aplay`
        let mut handle = backend
            .open_pcm_stream(PcmStreamParams {
                meta,
                sample_rate: fmt.rate,
                channels: fmt.channels,
                format: "S16_LE".to_string(),
                interrupt_first,
            })
            .await
            .map_err(|e| anyhow!("打开 Agent PCM 流失败: {e}"))?;

        while let Some(chunk_res) = rx.recv().await {
            let chunk = chunk_res?;
            handle
                .write_chunk(chunk)
                .await
                .map_err(|e| anyhow!("推送 TTS PCM 失败: {e}"))?;
        }
        handle
            .finish()
            .await
            .map_err(|e| anyhow!("等待 TTS PCM 播放完成失败: {e}"))?;
        return Ok(());
    }

    // Cloud mode: collect PCM -> wrap WAV -> register short-lived AudioProxy URL -> play_url
    let mut all_pcm = Vec::new();
    while let Some(chunk_res) = rx.recv().await {
        all_pcm.extend_from_slice(&chunk_res?);
    }
    ensure!(!all_pcm.is_empty(), "Wyoming TTS 未返回任何音频数据");
    let dur_sec = (all_pcm.len() as u64)
        / (u64::from(fmt.rate.max(8000)) * u64::from(fmt.channels.max(1)) * 2).max(1);
    let wav = encode_wav_pcm16(&all_pcm, fmt.rate, u16::from(fmt.channels));
    play_cloud_bytes(
        proxy,
        backend,
        Bytes::from(wav),
        "audio/wav",
        Duration::from_secs(dur_sec + CLOUD_TTS_GRACE_SEC),
        meta,
        interrupt_first,
    )
    .await
}

async fn speak_openai(
    client: &Client,
    proxy: &AudioProxy,
    backend: &dyn SpeakerBackend,
    cfg: &TtsServiceConfig,
    text: &str,
    meta: RoutingMeta,
    interrupt_first: bool,
) -> Result<()> {
    let base = cfg.endpoint.trim().trim_end_matches('/');
    ensure!(!base.is_empty(), "OpenAI TTS 地址为空");
    let endpoint = if base.ends_with("/speech") {
        base.to_string()
    } else {
        format!("{base}/audio/speech")
    };

    let is_agent = backend.mode() == BackendKind::Agent;
    let requested_fmt = if is_agent { "pcm" } else { "mp3" };
    let payload = json!({
        "model": if cfg.model.is_empty() { "tts-1" } else { cfg.model.as_str() },
        "input": text,
        "voice": if cfg.voice.is_empty() { "alloy" } else { cfg.voice.as_str() },
        "speed": cfg.speed.clamp(0.5, 2.0),
        "response_format": requested_fmt,
    });

    let mut req = client
        .post(&endpoint)
        .timeout(Duration::from_secs(30))
        .json(&payload);
    if let Some(key) = cfg.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        req = req.bearer_auth(key);
    }

    let resp = req
        .send()
        .await
        .with_context(|| format!("请求 OpenAI 兼容 TTS 失败: {endpoint}"))?;
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !status.is_success() {
        let err_body = resp.text().await.unwrap_or_default();
        bail!(
            "OpenAI 兼容 TTS 返回 HTTP {status}: {}",
            err_body.chars().take(200).collect::<String>()
        );
    }

    let bytes = resp.bytes().await.context("读取 OpenAI TTS 响应体失败")?;
    ensure!(!bytes.is_empty(), "OpenAI TTS 返回空音频");

    let looks_like_pcm = requested_fmt == "pcm"
        && !content_type.contains("mpeg")
        && !content_type.contains("mp3")
        && !content_type.contains("wav")
        && !bytes.starts_with(b"RIFF")
        && !bytes.starts_with(b"ID3");

    if is_agent && looks_like_pcm {
        // OpenAI `pcm` format is 24kHz 16-bit signed little-endian mono
        let mut handle = backend
            .open_pcm_stream(PcmStreamParams {
                meta,
                sample_rate: 24_000,
                channels: 1,
                format: "S16_LE".to_string(),
                interrupt_first,
            })
            .await
            .map_err(|e| anyhow!("打开 Agent PCM 流失败: {e}"))?;
        for chunk in bytes.chunks(8192) {
            handle
                .write_chunk(chunk.to_vec())
                .await
                .map_err(|e| anyhow!("推送 OpenAI PCM 失败: {e}"))?;
        }
        handle
            .finish()
            .await
            .map_err(|e| anyhow!("等待 OpenAI PCM 播放完成失败: {e}"))?;
        return Ok(());
    }

    // Cloud mode (or Agent fallback when provider returned MP3/WAV instead of raw PCM):
    // serve via short-lived AudioProxy URL + play_url.
    let mime = if content_type.starts_with("audio/") {
        content_type.split(';').next().unwrap_or("audio/mpeg").trim().to_string()
    } else if bytes.starts_with(b"RIFF") {
        "audio/wav".to_string()
    } else {
        "audio/mpeg".to_string()
    };
    let est_sec = ((bytes.len() as u64) / 16_000).clamp(5, 180);
    play_cloud_bytes(
        proxy,
        backend,
        bytes,
        &mime,
        Duration::from_secs(est_sec + CLOUD_TTS_GRACE_SEC),
        meta,
        interrupt_first,
    )
    .await
}

async fn play_cloud_bytes(
    proxy: &AudioProxy,
    backend: &dyn SpeakerBackend,
    bytes: Bytes,
    content_type: &str,
    ttl: Duration,
    meta: RoutingMeta,
    interrupt_first: bool,
) -> Result<()> {
    let (url, lease) = proxy.register_with_ttl(
        Source::Bytes {
            bytes,
            content_type: content_type.to_string(),
        },
        Some(ttl),
    )?;
    info!(relay_url = %url, ttl_sec = ttl.as_secs(), "已生成外部 TTS 短时音频地址");
    backend
        .play_url(PlayUrlCmd {
            url,
            meta,
            interrupt_first,
            seek_ms: None,
        })
        .await
        .map_err(|e| anyhow!("音箱 play_url 播放外部 TTS 失败: {e}"))?;
    // Detach the Lease into a background timer matching `ttl` so Cloud speakers
    // fetching asynchronously via MiNA are not cut off immediately when play_url ACKs,
    // while guaranteeing cleanup after the estimated duration + grace window.
    if let Some(lease) = lease {
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            drop(lease);
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use xa_agent_protocol::{DeviceInfo, InterruptMode, PlaybackAction, PlaybackStatus};
    use xa_backend::{
        BackendCapabilities, BackendError, BackendResult, PcmStreamHandle, SpeakerBackend,
    };

    struct CloudTtsStub {
        played_urls: Arc<Mutex<Vec<String>>>,
        spoken_texts: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl SpeakerBackend for CloudTtsStub {
        fn mode(&self) -> BackendKind {
            BackendKind::Cloud
        }
        fn device_id(&self) -> &str {
            "cloud-dev-1"
        }
        fn is_online(&self) -> bool {
            true
        }
        fn device_info(&self) -> Option<DeviceInfo> {
            None
        }
        fn backend_capabilities(&self) -> BackendCapabilities {
            BackendCapabilities::cloud()
        }
        fn playback_status(&self) -> PlaybackStatus {
            PlaybackStatus::Idle
        }
        fn volume(&self) -> Option<u8> {
            Some(50)
        }
        async fn speak(&self, cmd: SpeakCmd) -> BackendResult<()> {
            self.spoken_texts.lock().unwrap().push(cmd.text);
            Ok(())
        }
        async fn play_url(&self, cmd: PlayUrlCmd) -> BackendResult<()> {
            self.played_urls.lock().unwrap().push(cmd.url);
            Ok(())
        }
        async fn interrupt(
            &self,
            _dialog_id: Option<String>,
            _mode: InterruptMode,
        ) -> BackendResult<()> {
            Ok(())
        }
        async fn playback_ctrl(&self, _action: PlaybackAction) -> BackendResult<()> {
            Ok(())
        }
        async fn open_pcm_stream(&self, _params: PcmStreamParams) -> BackendResult<PcmStreamHandle> {
            Err(BackendError::Unsupported("cloud mode".into()))
        }
        fn shutdown(&self) {}
    }

    #[test]
    fn encodes_valid_wav_header_for_pcm16() {
        let pcm = vec![0u8; 3200]; // 100ms @ 16kHz mono
        let wav = encode_wav_pcm16(&pcm, 16_000, 1);
        assert_eq!(wav.len(), 44 + 3200);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 3200);
    }

    #[tokio::test]
    async fn cloud_mode_wyoming_tts_generates_audio_proxy_wav_url_and_plays() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tts_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((sock, _)) = listener.accept().await else { return };
            let (r, mut w) = sock.into_split();
            let mut reader = wyoming::WyomingReader::new(r);
            if let Ok(Some(ev)) = reader.read_event().await {
                if ev.event_type == "synthesize" {
                    let s = wyoming::WyomingEvent::new(
                        "audio-start",
                        json!({ "rate": 16000, "width": 2, "channels": 1 }),
                    );
                    let c = wyoming::WyomingEvent::new(
                        "audio-chunk",
                        json!({ "rate": 16000, "width": 2, "channels": 1 }),
                    )
                    .with_payload(vec![42u8; 1600]);
                    let e = wyoming::WyomingEvent::new("audio-stop", json!({}));
                    let _ = w.write_all(&s.encode_wire().unwrap()).await;
                    let _ = w.write_all(&c.encode_wire().unwrap()).await;
                    let _ = w.write_all(&e.encode_wire().unwrap()).await;
                    let _ = w.flush().await;
                }
            }
        });

        let proxy = AudioProxy::new(
            "127.0.0.1:37890".parse().unwrap(),
            Some("http://192.168.1.10:37890".into()),
        )
        .unwrap();
        let played = Arc::new(Mutex::new(Vec::new()));
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let backend = CloudTtsStub {
            played_urls: played.clone(),
            spoken_texts: spoken.clone(),
        };
        let mut cfg = TtsServiceConfig::default();
        cfg.provider = TtsProviderConfig::Wyoming;
        cfg.endpoint = format!("tcp://127.0.0.1:{tts_port}");
        cfg.fallback_to_factory = false;

        let client = Client::new();
        speak_with_provider(
            &client,
            &proxy,
            &backend,
            &cfg,
            "云端播报测试",
            None,
            RoutingMeta {
                dialog_id: None,
                playback_id: None,
                priority: xa_skill_protocol::priority::VOICE,
            },
            true,
        )
        .await
        .unwrap();

        let urls = played.lock().unwrap().clone();
        assert_eq!(urls.len(), 1);
        assert!(urls[0].starts_with("http://192.168.1.10:37890/audio/reply/"));
        assert!(spoken.lock().unwrap().is_empty());
    }
}
