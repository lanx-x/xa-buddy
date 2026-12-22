//! Bounded async Wyoming Protocol v1.12 TCP client for `xa-server`.
//!
//! Wire format:
//! 1. Header line: UTF-8 JSON object terminated by `\n` containing `type`, `version`,
//!    optional `data_length`, optional `payload_length`, optional inline `data`.
//! 2. Optional `data_length` UTF-8 JSON object bytes (merged over inline `data`).
//! 3. Optional `payload_length` raw binary payload bytes.

use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

pub const WYOMING_VERSION: &str = "1.12.0";
pub const MAX_HEADER_LINE_BYTES: usize = 64 * 1024;
pub const MAX_DATA_BYTES: usize = 256 * 1024;
pub const MAX_PAYLOAD_BYTES: usize = 1024 * 1024;

fn default_true() -> bool {
    true
}

/// Parses a Wyoming TCP endpoint (`tcp://host:port` or `host:port`).
/// Explicitly rejects `ws://` / `wss://` / `http://` / `https://` so legacy
/// WebSocket URLs are never misinterpreted as Wyoming TCP addresses.
pub fn parse_wyoming_addr(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "Wyoming 服务地址不能为空");
    if trimmed.starts_with("ws://")
        || trimmed.starts_with("wss://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
    {
        bail!("Wyoming 服务地址须使用 tcp://host:port 格式，不支持 {trimmed}");
    }
    let host_port = trimmed.strip_prefix("tcp://").unwrap_or(trimmed);
    let host_port = host_port.trim_end_matches('/');
    ensure!(
        host_port.contains(':') && !host_port.contains('/'),
        "无效的 Wyoming 地址格式（示例：tcp://xa-voice:10400）: {trimmed}"
    );
    Ok(host_port.to_string())
}

#[derive(Debug, Clone, PartialEq)]
pub struct WyomingEvent {
    pub event_type: String,
    pub data: Map<String, Value>,
    pub payload: Vec<u8>,
}

impl WyomingEvent {
    pub fn new(event_type: impl Into<String>, data: Value) -> Self {
        let map = match data {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        Self {
            event_type: event_type.into(),
            data: map,
            payload: Vec::new(),
        }
    }

    pub fn with_payload(mut self, payload: Vec<u8>) -> Self {
        self.payload = payload;
        self
    }

    pub fn encode_wire(&self) -> Result<Vec<u8>> {
        let data_bytes = if self.data.is_empty() {
            Vec::new()
        } else {
            serde_json::to_vec(&self.data)?
        };
        ensure!(
            data_bytes.len() <= MAX_DATA_BYTES,
            "wyoming data exceeds max size"
        );
        ensure!(
            self.payload.len() <= MAX_PAYLOAD_BYTES,
            "wyoming payload exceeds max size"
        );

        let mut header = Map::new();
        header.insert("type".into(), Value::String(self.event_type.clone()));
        header.insert("version".into(), Value::String(WYOMING_VERSION.into()));
        if !data_bytes.is_empty() {
            header.insert("data_length".into(), json!(data_bytes.len()));
        }
        if !self.payload.is_empty() {
            header.insert("payload_length".into(), json!(self.payload.len()));
        }

        let mut out = serde_json::to_vec(&header)?;
        out.push(b'\n');
        out.extend_from_slice(&data_bytes);
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    pub fn data_str(&self, key: &str) -> Option<&str> {
        self.data.get(key).and_then(|v| v.as_str())
    }

    pub fn data_i64(&self, key: &str) -> Option<i64> {
        self.data.get(key).and_then(|v| v.as_i64())
    }

    pub fn data_u32(&self, key: &str) -> Option<u32> {
        self.data
            .get(key)
            .and_then(|v| v.as_u64())
            .and_then(|v| u32::try_from(v).ok())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WyomingWakeModel {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub phrase: Option<String>,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub languages: Vec<String>,
}

impl WyomingWakeModel {
    /// Client display fallback: `phrase -> description -> name`.
    #[allow(dead_code)]
    pub fn display_label(&self) -> String {
        for cand in [
            self.phrase.as_deref(),
            self.description.as_deref(),
            Some(self.name.as_str()),
        ] {
            if let Some(s) = cand {
                let t = s.trim();
                if !t.is_empty() {
                    return t.to_string();
                }
            }
        }
        self.name.clone()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WyomingWakeProgram {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub models: Vec<WyomingWakeModel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WyomingAsrModel {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub languages: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WyomingAsrProgram {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default = "default_true")]
    pub requires_external_vad: bool,
    #[serde(default)]
    pub supports_transcript_streaming: bool,
    #[serde(default)]
    pub models: Vec<WyomingAsrModel>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WyomingTtsVoiceSpeaker {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WyomingTtsVoice {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub speakers: Option<Vec<WyomingTtsVoiceSpeaker>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WyomingTtsProgram {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub installed: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub supports_synthesize_streaming: bool,
    #[serde(default)]
    pub voices: Vec<WyomingTtsVoice>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WyomingInfo {
    #[serde(default)]
    pub wake: Vec<WyomingWakeProgram>,
    #[serde(default)]
    pub asr: Vec<WyomingAsrProgram>,
    #[serde(default)]
    pub tts: Vec<WyomingTtsProgram>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WyomingAudioFormat {
    pub rate: u32,
    pub width: u8,
    pub channels: u8,
}

pub struct WyomingConn {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
}

impl WyomingConn {
    pub async fn connect(endpoint: &str, timeout: Duration) -> Result<Self> {
        let addr = parse_wyoming_addr(endpoint)?;
        let stream = tokio::time::timeout(timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| anyhow!("连接 Wyoming 服务超时: {addr}"))?
            .with_context(|| format!("连接 Wyoming 服务失败: {addr}"))?;
        let _ = stream.set_nodelay(true);
        let (r, w) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(r),
            writer: w,
        })
    }

    pub fn split(
        self,
    ) -> (
        WyomingReader<tokio::net::tcp::OwnedReadHalf>,
        WyomingWriter<tokio::net::tcp::OwnedWriteHalf>,
    ) {
        (
            WyomingReader {
                reader: self.reader,
            },
            WyomingWriter {
                writer: self.writer,
            },
        )
    }

    pub async fn write_event(&mut self, event: &WyomingEvent) -> Result<()> {
        let bytes = event.encode_wire()?;
        self.writer.write_all(&bytes).await?;
        self.writer.flush().await?;
        Ok(())
    }

    pub async fn read_event(&mut self) -> Result<Option<WyomingEvent>> {
        read_bounded_event(&mut self.reader).await
    }
}

pub struct WyomingReader<R> {
    reader: BufReader<R>,
}

impl<R: tokio::io::AsyncRead + Unpin> WyomingReader<R> {
    #[allow(dead_code)]
    pub fn new(inner: R) -> Self {
        Self {
            reader: BufReader::new(inner),
        }
    }

    pub async fn read_event(&mut self) -> Result<Option<WyomingEvent>> {
        read_bounded_event(&mut self.reader).await
    }
}

pub struct WyomingWriter<W> {
    writer: W,
}

impl<W: tokio::io::AsyncWrite + Unpin> WyomingWriter<W> {
    pub async fn write_event(&mut self, event: &WyomingEvent) -> Result<()> {
        let bytes = event.encode_wire()?;
        self.writer.write_all(&bytes).await?;
        self.writer.flush().await?;
        Ok(())
    }
}

pub async fn read_bounded_event<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<WyomingEvent>> {
    let mut header_buf = Vec::new();
    let n = reader.read_until(b'\n', &mut header_buf).await?;
    if n == 0 {
        return Ok(None);
    }
    ensure!(
        header_buf.len() <= MAX_HEADER_LINE_BYTES && header_buf.ends_with(b"\n"),
        "wyoming header exceeds limit or truncated"
    );
    let header_val: Value = serde_json::from_slice(&header_buf)
        .context("malformed wyoming header JSON")?;
    let header_obj = header_val
        .as_object()
        .ok_or_else(|| anyhow!("wyoming header must be a JSON object"))?;
    let event_type = header_obj
        .get("type")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("wyoming header missing type"))?
        .to_string();

    let data_len = header_obj
        .get("data_length")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let payload_len = header_obj
        .get("payload_length")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    ensure!(data_len <= MAX_DATA_BYTES, "wyoming data_length too large");
    ensure!(
        payload_len <= MAX_PAYLOAD_BYTES,
        "wyoming payload_length too large"
    );

    let mut data = header_obj
        .get("data")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    if data_len > 0 {
        let mut raw_data = vec![0u8; data_len];
        reader.read_exact(&mut raw_data).await?;
        let extra: Value =
            serde_json::from_slice(&raw_data).context("malformed wyoming data JSON")?;
        if let Some(extra_obj) = extra.as_object() {
            for (k, v) in extra_obj {
                data.insert(k.clone(), v.clone());
            }
        }
    }

    let mut payload = Vec::new();
    if payload_len > 0 {
        payload.resize(payload_len, 0);
        reader.read_exact(&mut payload).await?;
    }

    Ok(Some(WyomingEvent {
        event_type,
        data,
        payload,
    }))
}

/// Probes a Wyoming endpoint via `Describe` -> `Info` (guaranteed zero inference).
pub async fn describe(endpoint: &str, timeout: Duration) -> Result<WyomingInfo> {
    let mut conn = WyomingConn::connect(endpoint, timeout).await?;
    conn.write_event(&WyomingEvent::new("describe", json!({})))
        .await?;
    let evt = tokio::time::timeout(timeout, conn.read_event())
        .await
        .map_err(|_| anyhow!("等待 Wyoming describe 响应超时"))??
        .ok_or_else(|| anyhow!("Wyoming 服务在响应 describe 前关闭连接"))?;
    if evt.event_type == "error" {
        let msg = evt.data_str("text").unwrap_or("unknown error");
        bail!("Wyoming describe 返回错误: {msg}");
    }
    ensure!(
        evt.event_type == "info",
        "期望 Wyoming info 事件，实际收到 {}",
        evt.event_type
    );
    let info: WyomingInfo =
        serde_json::from_value(Value::Object(evt.data)).context("解析 Wyoming info 失败")?;
    Ok(info)
}

/// Sends a complete 16kHz mono S16_LE PCM utterance to a Wyoming ASR endpoint.
pub async fn transcribe_pcm16(
    endpoint: &str,
    model: Option<&str>,
    language: Option<&str>,
    transcript_names: &[String],
    transcript_terms: &[String],
    pcm: &[u8],
    timeout: Duration,
) -> Result<String> {
    let mut conn = WyomingConn::connect(endpoint, timeout).await?;
    let mut data = Map::new();
    if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
        data.insert("name".into(), json!(m.trim()));
    }
    if let Some(lang) = language.filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("auto")) {
        data.insert("language".into(), json!(lang.trim()));
    }
    if !transcript_names.is_empty() {
        data.insert("transcript_names".into(), json!(transcript_names));
    }
    if !transcript_terms.is_empty() {
        data.insert("transcript_terms".into(), json!(transcript_terms));
    }
    conn.write_event(&WyomingEvent::new("transcribe", Value::Object(data)))
        .await?;
    conn.write_event(&WyomingEvent::new(
        "audio-start",
        json!({ "rate": 16000, "width": 2, "channels": 1 }),
    ))
    .await?;

    const CHUNK_SIZE: usize = 3200; // 100ms
    for slice in pcm.chunks(CHUNK_SIZE) {
        conn.write_event(
            &WyomingEvent::new(
                "audio-chunk",
                json!({ "rate": 16000, "width": 2, "channels": 1 }),
            )
            .with_payload(slice.to_vec()),
        )
        .await?;
    }
    conn.write_event(&WyomingEvent::new("audio-stop", json!({})))
        .await?;

    let deadline = tokio::time::Instant::now() + timeout;
    let mut streamed = String::new();
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            bail!("Wyoming ASR 转写超时");
        }
        let Some(evt) = tokio::time::timeout(rem, conn.read_event())
            .await
            .map_err(|_| anyhow!("Wyoming ASR 转写超时"))??
        else {
            if !streamed.is_empty() {
                return Ok(streamed.trim().to_string());
            }
            bail!("Wyoming ASR 在返回转写前关闭连接");
        };
        match evt.event_type.as_str() {
            "transcript" => {
                return Ok(evt.data_str("text").unwrap_or("").trim().to_string());
            }
            "transcript-chunk" => {
                if let Some(part) = evt.data_str("text") {
                    streamed.push_str(part);
                }
            }
            "error" => {
                let code = evt.data_str("code").unwrap_or("error");
                let text = evt.data_str("text").unwrap_or("unknown");
                bail!("Wyoming ASR 错误 ({code}): {text}");
            }
            _ => continue,
        }
    }
}

/// Streams TTS audio chunks from a Wyoming TTS endpoint.
/// Dropping the returned receiver immediately cancels the underlying TCP connection.
pub async fn synthesize_stream(
    endpoint: &str,
    text: &str,
    voice_name: Option<&str>,
    language: Option<&str>,
    speaker: Option<&str>,
    speed_extension: Option<f32>,
    timeout: Duration,
) -> Result<(WyomingAudioFormat, mpsc::Receiver<Result<Vec<u8>>>)> {
    let mut conn = WyomingConn::connect(endpoint, timeout).await?;
    let mut voice_obj = Map::new();
    if let Some(v) = voice_name.filter(|s| !s.trim().is_empty()) {
        voice_obj.insert("name".into(), json!(v.trim()));
    }
    if let Some(l) = language.filter(|s| !s.trim().is_empty() && !s.eq_ignore_ascii_case("auto")) {
        voice_obj.insert("language".into(), json!(l.trim()));
    }
    if let Some(sp) = speaker.filter(|s| !s.trim().is_empty()) {
        voice_obj.insert("speaker".into(), json!(sp.trim()));
    }

    let mut req = Map::new();
    req.insert("text".into(), json!(text));
    if !voice_obj.is_empty() {
        req.insert("voice".into(), Value::Object(voice_obj));
    }
    if let Some(speed) = speed_extension {
        req.insert("context".into(), json!({ "speed": speed.clamp(0.5, 2.0) }));
    }

    conn.write_event(&WyomingEvent::new("synthesize", Value::Object(req)))
        .await?;

    // Wait for initial AudioStart (or Error)
    let first = tokio::time::timeout(timeout, conn.read_event())
        .await
        .map_err(|_| anyhow!("等待 Wyoming TTS 响应超时"))??
        .ok_or_else(|| anyhow!("Wyoming TTS 未返回音频即断开"))?;

    if first.event_type == "error" {
        let code = first.data_str("code").unwrap_or("error");
        let msg = first.data_str("text").unwrap_or("unknown");
        bail!("Wyoming TTS 错误 ({code}): {msg}");
    }
    ensure!(
        first.event_type == "audio-start",
        "期望 Wyoming audio-start，实际收到 {}",
        first.event_type
    );
    let fmt = WyomingAudioFormat {
        rate: first.data_u32("rate").unwrap_or(16000),
        width: first.data_u32("width").unwrap_or(2) as u8,
        channels: first.data_u32("channels").unwrap_or(1) as u8,
    };

    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        loop {
            match tokio::time::timeout(Duration::from_secs(30), conn.read_event()).await {
                Ok(Ok(Some(evt))) => match evt.event_type.as_str() {
                    "audio-chunk" => {
                        if !evt.payload.is_empty() && tx.send(Ok(evt.payload)).await.is_err() {
                            // Receiver dropped -> close socket immediately to cancel synthesis
                            break;
                        }
                    }
                    "audio-stop" => break,
                    "error" => {
                        let msg = evt.data_str("text").unwrap_or("tts stream error").to_string();
                        let _ = tx.send(Err(anyhow!("Wyoming TTS 错误: {msg}"))).await;
                        break;
                    }
                    _ => continue,
                },
                Ok(Ok(None)) => break,
                Ok(Err(err)) => {
                    let _ = tx.send(Err(err)).await;
                    break;
                }
                Err(_) => {
                    let _ = tx.send(Err(anyhow!("Wyoming TTS 音频流读取超时"))).await;
                    break;
                }
            }
        }
    });

    Ok((fmt, rx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parse_wyoming_addr_rejects_legacy_ws_and_http() {
        assert_eq!(
            parse_wyoming_addr("tcp://xa-voice:10400").unwrap(),
            "xa-voice:10400"
        );
        assert_eq!(
            parse_wyoming_addr("192.168.1.10:10300").unwrap(),
            "192.168.1.10:10300"
        );
        assert!(parse_wyoming_addr("ws://xa-voice:37900/ws").is_err());
        assert!(parse_wyoming_addr("http://xa-voice:37900").is_err());
        assert!(parse_wyoming_addr("").is_err());
    }

    #[tokio::test]
    async fn decodes_all_p0_golden_wyoming_wire_frames() {
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../xa-voice/tests/fixtures/wyoming_golden_frames.json");
        let raw = std::fs::read_to_string(&fixture_path)
            .expect("P0 golden wyoming fixture must exist");
        let doc: Value = serde_json::from_str(&raw).unwrap();
        let frames = doc["frames"].as_object().unwrap();
        assert!(frames.len() >= 25);

        for (name, entry) in frames {
            let header_line = entry["wire_header_line"].as_str().unwrap();
            let data_json = entry["wire_data_json"].as_str().unwrap();
            let payload_len = entry["payload_length"].as_u64().unwrap() as usize;
            let logical_type = entry["logical_type"].as_str().unwrap();

            let mut wire = Vec::new();
            wire.extend_from_slice(header_line.as_bytes());
            wire.push(b'\n');
            wire.extend_from_slice(data_json.as_bytes());
            wire.resize(wire.len() + payload_len, 0u8);

            let mut cursor = std::io::Cursor::new(wire);
            let evt = read_bounded_event(&mut cursor)
                .await
                .unwrap_or_else(|e| panic!("failed to decode golden frame {name}: {e}"))
                .unwrap_or_else(|| panic!("empty decode for golden frame {name}"));
            assert_eq!(evt.event_type, logical_type, "frame {name}");
            assert_eq!(evt.payload.len(), payload_len, "frame {name}");

            if name == "info_asr" {
                let info: WyomingInfo =
                    serde_json::from_value(Value::Object(evt.data.clone())).unwrap();
                assert!(info.asr[0].requires_external_vad);
                assert_eq!(info.asr[0].models.len(), 2);
                assert!(info.asr[0].models[0].installed);
                assert!(!info.asr[0].models[1].installed);
            }
            if name == "info_kws" {
                let info: WyomingInfo =
                    serde_json::from_value(Value::Object(evt.data.clone())).unwrap();
                assert_eq!(info.wake[0].models[0].display_label(), "你好小智");
                assert_eq!(info.wake[0].models[1].display_label(), "text:fallback_only");
            }
        }
    }
}
