//! Bidirectional audio sessions between the server, a speaker and a skill.
//!
//! The speaker/agent owns hardware capture and playback. The server exposes a
//! normalized 16 kHz mono S16_LE uplink to the skill over `/invoke/audio` WebSocket
//! and forwards the skill's PCM downlink to the speaker via the existing PCM stream
//! playback path. Half-duplex gating is handled here so skills only need to obey
//! the session `duplex` flag for interruption semantics.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tracing::{debug, info, warn};
use xa_agent_protocol::{AudioDuplex, RoutingMeta};
use xa_backend::{PcmStreamHandle, PcmStreamParams, SpeakerBackend};

use crate::audio_bus::AudioBus;

const UPLINK_QUEUE_CAP: usize = 64;
const DEFAULT_OUTPUT_RATE: u32 = 24_000;

fn encode_format(format: &str) -> [u8; 8] {
    let mut out = [0u8; 8];
    for (dst, src) in out.iter_mut().zip(format.bytes()) {
        *dst = src;
    }
    out
}

struct SessionEntry {
    session_id: String,
    skill_id: String,
    duplex: RwLock<AudioDuplex>,
    uplink_tx: mpsc::Sender<Vec<u8>>,
    gate_half_duplex: Arc<AtomicBool>,
    uplink_stream: RwLock<Option<u32>>,
    stop_tx: watch::Sender<bool>,
}

pub struct AudioSessionManager {
    sessions: RwLock<HashMap<String, Arc<SessionEntry>>>,
    audio_bus: Arc<AudioBus>,
}

impl Default for AudioSessionManager {
    fn default() -> Self {
        Self::new(Arc::new(AudioBus::new()))
    }
}

impl AudioSessionManager {
    pub fn new(audio_bus: Arc<AudioBus>) -> Self {
        Self {
            sessions: RwLock::new(HashMap::new()),
            audio_bus,
        }
    }

    pub fn is_active(&self, device_id: &str) -> bool {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(device_id)
    }

    /// Stop an active session for a device (if any). The background task performs
    /// speaker capture stop, PCM cancellation and skill notification.
    pub fn stop(&self, device_id: &str) -> bool {
        let entry = self
            .sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(device_id);
        if let Some(entry) = entry {
            let _ = entry.stop_tx.send(true);
            true
        } else {
            false
        }
    }

    pub fn stop_all(&self) {
        let entries: Vec<Arc<SessionEntry>> = {
            let mut map = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            let _ = entry.stop_tx.send(true);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        self: &Arc<Self>,
        device_id: String,
        dialog_id: Option<String>,
        session_id: String,
        skill_id: String,
        skill_addr: String,
        skill_secret: String,
        backend: Arc<dyn SpeakerBackend>,
    ) -> Result<()> {
        if self.is_active(&device_id) {
            bail!("该音箱已有正在进行的双向音频会话");
        }
        let info = backend.device_info().context("音箱不在线")?;
        let Some(caps) = info.speaker_caps.audio_session else {
            bail!("当前音箱不支持双向音频会话");
        };
        let requested_duplex = caps.duplex;

        let base = skill_addr
            .trim()
            .trim_end_matches('/')
            .trim_start_matches("http://")
            .trim_start_matches("https://");
        let url = if base.starts_with("ws://") || base.starts_with("wss://") {
            format!("{base}/invoke/audio")
        } else {
            format!("ws://{base}/invoke/audio")
        };
        let mut request = url
            .clone()
            .into_client_request()
            .context("技能实时音频地址无效")?;
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {skill_secret}").parse()?,
        );
        let connect = tokio::time::timeout(Duration::from_secs(5), connect_async(request))
            .await
            .context("连接技能实时音频接口超时")??;
        let (mut ws, _) = connect;

        let (uplink_tx, uplink_rx) = mpsc::channel::<Vec<u8>>(UPLINK_QUEUE_CAP);
        let gate = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop_rx) = watch::channel(false);
        let entry = Arc::new(SessionEntry {
            session_id: session_id.clone(),
            skill_id: skill_id.clone(),
            duplex: RwLock::new(requested_duplex),
            uplink_tx,
            gate_half_duplex: gate.clone(),
            uplink_stream: RwLock::new(None),
            stop_tx,
        });
        {
            let mut map = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            if map.contains_key(&device_id) {
                bail!("该音箱已有正在进行的双向音频会话");
            }
            map.insert(device_id.clone(), entry.clone());
        }

        let mut actual_duplex = requested_duplex;
        if let Err(err) = backend
            .audio_capture_start(&session_id, Some(requested_duplex))
            .await
        {
            if requested_duplex == AudioDuplex::Full {
                warn!(
                    %device_id,
                    %session_id,
                    %skill_id,
                    error = %err,
                    "full-duplex audio capture failed; falling back to half-duplex"
                );
                let _ = backend.audio_capture_stop(&session_id).await;
                {
                    let mut d = entry.duplex.write().unwrap_or_else(|e| e.into_inner());
                    *d = AudioDuplex::Half;
                }
                if let Err(half_err) = backend
                    .audio_capture_start(&session_id, Some(AudioDuplex::Half))
                    .await
                {
                    self.remove_if(&device_id, &session_id);
                    let _ = ws.close(None).await;
                    bail!("启动音箱实时音频采集失败：{err}；半双工回退失败：{half_err}");
                }
                actual_duplex = AudioDuplex::Half;
            } else {
                self.remove_if(&device_id, &session_id);
                let _ = ws.close(None).await;
                bail!("启动音箱实时音频采集失败：{err}");
            }
        }

        let initial = json!({
            "type": "session.start",
            "session_id": session_id,
            "device_id": device_id,
            "dialog_id": dialog_id,
            "duplex": match actual_duplex {
                AudioDuplex::Half => "half",
                AudioDuplex::Full => "full",
            },
            "input": {"sample_rate": 16_000, "channels": 1, "format": "S16_LE"},
            "output": {"sample_rate": DEFAULT_OUTPUT_RATE, "channels": 1, "format": "S16_LE"},
        });
        if let Err(err) = ws.send(TungMsg::Text(initial.to_string().into())).await {
            let _ = backend.audio_capture_stop(&session_id).await;
            self.remove_if(&device_id, &session_id);
            let _ = ws.close(None).await;
            bail!("发送实时音频会话开始消息失败：{err}");
        }

        info!(
            category = "conversation",
            event_name = "audio_session.started",
            %device_id,
            %session_id,
            skill_id = %skill_id,
            duplex = ?actual_duplex,
            requested_duplex = ?requested_duplex,
            "双向音频会话已开启"
        );
        tokio::spawn(run_session_task(
            ws,
            uplink_rx,
            gate,
            stop_rx,
            backend,
            self.clone(),
            device_id,
            session_id,
            skill_id,
            actual_duplex,
        ));
        Ok(())
    }

    fn remove_if(&self, device_id: &str, session_id: &str) {
        let mut map = self.sessions.write().unwrap_or_else(|e| e.into_inner());
        if map
            .get(device_id)
            .is_some_and(|entry| entry.session_id == session_id)
        {
            map.remove(device_id);
        }
    }

    pub fn on_uplink_start(&self, device_id: &str, stream_id: u32) {
        let Some(entry) = self
            .sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .cloned()
        else {
            return;
        };
        debug!(
            %device_id,
            skill_id = %entry.skill_id,
            stream_id,
            "audio session uplink stream registered"
        );
        *entry.uplink_stream.write().unwrap_or_else(|e| e.into_inner()) = Some(stream_id);
    }

    pub fn on_uplink_frame(&self, device_id: &str, stream_id: u32, pcm: &[u8]) {
        let Some(entry) = self
            .sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .cloned()
        else {
            return;
        };
        if *entry.uplink_stream.read().unwrap_or_else(|e| e.into_inner()) != Some(stream_id) {
            return;
        }
        let duplex = *entry.duplex.read().unwrap_or_else(|e| e.into_inner());
        if duplex == AudioDuplex::Half && entry.gate_half_duplex.load(Ordering::Relaxed) {
            return;
        }
        if pcm.is_empty() {
            return;
        }
        if entry.uplink_tx.try_send(pcm.to_vec()).is_err() {
            debug!(device_id, skill_id = %entry.skill_id, "audio session uplink queue full; dropping frame");
        }
    }

    pub fn on_uplink_stop(&self, device_id: &str, stream_id: u32) {
        let Some(entry) = self
            .sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .cloned()
        else {
            return;
        };
        let mut guard = entry.uplink_stream.write().unwrap_or_else(|e| e.into_inner());
        if *guard == Some(stream_id) {
            *guard = None;
        }
    }

    async fn process_downlink(&self, device_id: &str, pcm: Vec<u8>) -> Option<Vec<u8>> {
        self.audio_bus.process_downlink(device_id, pcm).await
    }
}

#[derive(Clone, Copy)]
struct OutputConfig {
    sample_rate: u32,
    channels: u8,
    format: [u8; 8],
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            sample_rate: DEFAULT_OUTPUT_RATE,
            channels: 1,
            format: encode_format("S16_LE"),
        }
    }
}

impl OutputConfig {
    fn format_str(&self) -> &str {
        let len = self
            .format
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(self.format.len());
        std::str::from_utf8(&self.format[..len]).unwrap_or("S16_LE")
    }
}

async fn finish_output(
    handle: &mut Option<PcmStreamHandle>,
    gate: &Arc<AtomicBool>,
    normal: bool,
) {
    if let Some(stream) = handle.take() {
        if normal {
            if let Err(err) = stream.finish().await {
                warn!(error = %err, "audio session PCM finish failed");
            }
        } else if let Err(err) = stream.cancel().await {
            warn!(error = %err, "audio session PCM cancel failed");
        }
    }
    gate.store(false, Ordering::Relaxed);
}

#[allow(clippy::too_many_arguments)]
async fn run_session_task(
    mut ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    mut uplink_rx: mpsc::Receiver<Vec<u8>>,
    gate: Arc<AtomicBool>,
    mut stop_rx: watch::Receiver<bool>,
    backend: Arc<dyn SpeakerBackend>,
    manager: Arc<AudioSessionManager>,
    device_id: String,
    session_id: String,
    skill_id: String,
    duplex: AudioDuplex,
) {
    let mut out_handle: Option<PcmStreamHandle> = None;
    let mut out_cfg = OutputConfig::default();
    let mut normal_end = true;
    let result: Result<()> = async {
        loop {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        normal_end = false;
                        break Ok(());
                    }
                }
                maybe_uplink = uplink_rx.recv() => {
                    let Some(bytes) = maybe_uplink else { break Ok(()); };
                    if let Err(err) = ws.send(TungMsg::Binary(bytes.into())).await {
                        normal_end = false;
                        break Err(anyhow::anyhow!("发送音频上行到技能失败：{err}"));
                    }
                }
                incoming = ws.next() => {
                    match incoming {
                        Some(Ok(TungMsg::Text(body))) => {
                            let value: Value = match serde_json::from_str(&body) {
                                Ok(value) => value,
                                Err(_) => continue,
                            };
                            let msg_type = value["type"].as_str().unwrap_or("");
                            match msg_type {
                                "audio.output.config" => {
                                    let rate = value["sample_rate"].as_u64().unwrap_or(DEFAULT_OUTPUT_RATE as u64) as u32;
                                    let channels = value["channels"].as_u64().unwrap_or(1) as u8;
                                    let format = value["format"].as_str().unwrap_or("S16_LE").to_ascii_uppercase();
                                    if matches!(rate, 8000 | 12000 | 16000 | 24000 | 48000)
                                        && (1..=2).contains(&channels)
                                        && format == "S16_LE"
                                    {
                                        out_cfg = OutputConfig {
                                            sample_rate: rate,
                                            channels,
                                            format: encode_format(&format),
                                        };
                                        if out_handle.is_some() {
                                            warn!(device_id, skill_id, "audio.output.config ignored after stream start");
                                        }
                                    } else {
                                        warn!(device_id, skill_id, %rate, channels, %format, "invalid audio.output.config ignored");
                                    }
                                }
                                "audio.output.done" | "playback.done" => {
                                    finish_output(&mut out_handle, &gate, true).await;
                                }
                                "audio.output.cancel" | "playback.cancel" => {
                                    info!(
                                        %device_id,
                                        %skill_id,
                                        "音频会话收到取消播放，立即停止当前输出"
                                    );
                                    finish_output(&mut out_handle, &gate, false).await;
                                }
                                "session.end" | "session.stop" => {
                                    finish_output(&mut out_handle, &gate, true).await;
                                    break Ok(());
                                }
                                "error" => {
                                    warn!(device_id, skill_id, error = %value, "技能实时音频会话返回错误");
                                }
                                _ => {}
                            }
                        }
                        Some(Ok(TungMsg::Binary(bytes))) => {
                            let Some(pcm) = manager.process_downlink(&device_id, bytes.to_vec()).await else {
                                continue;
                            };
                            if pcm.is_empty() {
                                continue;
                            }
                            if out_handle.is_none() {
                                if duplex == AudioDuplex::Half {
                                    gate.store(true, Ordering::Relaxed);
                                }
                                let params = PcmStreamParams {
                                    sample_rate: out_cfg.sample_rate,
                                    channels: out_cfg.channels,
                                    format: out_cfg.format_str().to_string(),
                                    meta: RoutingMeta {
                                        dialog_id: None,
                                        playback_id: None,
                                        priority: 0,
                                    },
                                    interrupt_first: true,
                                };
                                match tokio::time::timeout(
                                    Duration::from_secs(5),
                                    backend.open_pcm_stream(params),
                                )
                                .await
                                {
                                    Ok(Ok(handle)) => out_handle = Some(handle),
                                    Ok(Err(err)) => {
                                        normal_end = false;
                                        break Err(anyhow::anyhow!("打开音箱 PCM 播放流失败：{err}"));
                                    }
                                    Err(_) => {
                                        normal_end = false;
                                        break Err(anyhow::anyhow!("打开音箱 PCM 播放流超时"));
                                    }
                                }
                            }
                            if let Some(handle) = out_handle.as_ref() {
                                if let Err(err) = handle.write_chunk(pcm).await {
                                    normal_end = false;
                                    break Err(anyhow::anyhow!("写入音箱 PCM 失败：{err}"));
                                }
                            }
                        }
                        Some(Ok(TungMsg::Close(_))) | None => {
                            finish_output(&mut out_handle, &gate, true).await;
                            break Ok(());
                        }
                        Some(Ok(_)) => {}
                        Some(Err(err)) => {
                            normal_end = false;
                            break Err(anyhow::anyhow!("技能实时音频 WebSocket 错误：{err}"));
                        }
                    }
                }
            }
        }
    }
    .await;

    finish_output(&mut out_handle, &gate, normal_end).await;
    let _ = ws.close(None).await;
    if let Err(err) = backend
        .set_indicator(xa_agent_protocol::IndicatorState::Idle)
        .await
    {
        debug!(device_id, session_id, error = %err, "重置音箱指示灯失败");
    }
    if let Err(err) = backend.audio_capture_stop(&session_id).await {
        warn!(device_id, session_id, error = %err, "停止音箱实时音频采集失败");
    }
    manager.remove_if(&device_id, &session_id);
    match result {
        Ok(()) => info!(
            category = "conversation",
            event_name = "audio_session.ended",
            %device_id,
            %session_id,
            %skill_id,
            "双向音频会话已结束"
        ),
        Err(err) => warn!(
            category = "conversation",
            event_name = "audio_session.error",
            %device_id,
            %session_id,
            %skill_id,
            error = %err,
            "双向音频会话异常结束"
        ),
    }
}
