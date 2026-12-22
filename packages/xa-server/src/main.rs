mod agent_dist;
mod api;
mod audio_aec;
mod audio_pcm;
mod audio_bus;
mod audio_proxy;
mod audio_session;
mod config;
mod devices;
mod events;
mod log_hub;
mod playback;
mod skills;
mod speaker;
mod store;
mod tts;
mod voice_engine;
mod voice_plan;
mod web;
mod wyoming;
mod xiaomi_cloud;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;
use xa_agent_protocol::{DialogPhase, PlaybackStatus};
use xa_backend::BackendEvent;
use xa_skill_protocol::{
    BackendKind, EventInvokeRequest, VoiceInvokeRequest, VoiceInvokeResponse,
};

use crate::api::{build_router, AppState};
use crate::config::{Cli, ServerConfig};
use crate::devices::SpeakerRegistry;
use crate::events::{DeviceChange, SseEvent};
use crate::log_hub::ServerLogHub;
use crate::playback::PlaybackCoordinator;
use crate::skills::SkillManager;
use crate::speaker::SpeakerRuntime;
use crate::store::PersistentStore;

#[tokio::main]
async fn main() -> Result<()> {
    let log_hub = ServerLogHub::new();
    let stdout_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let hub_filter = EnvFilter::try_from_env("XA_LOG_FILTER")
        .unwrap_or_else(|_| EnvFilter::new("warn,xa_backend=debug,xa_server=debug"));
    let fmt_layer = xa_log::LogLayer(|record: xa_log::Record| record.print());
    tracing_subscriber::registry()
        .with(tracing_subscriber::Layer::with_filter(
            fmt_layer,
            stdout_filter,
        ))
        .with(tracing_subscriber::Layer::with_filter(
            log_hub.layer(),
            hub_filter,
        ))
        .init();

    let cli = Cli::parse();
    let config = Arc::new(ServerConfig::load(&cli)?);
    let store = PersistentStore::new(config.data_dir.clone())?;

    let (sse_tx, _) = broadcast::channel::<SseEvent>(256);
    let (backend_event_tx, backend_event_rx) = broadcast::channel::<BackendEvent>(1024);

    let devices = Arc::new(SpeakerRegistry::new(
        store.clone(),
        backend_event_tx.clone(),
    )?);
    let voice_engine = crate::voice_engine::VoiceEngineBridge::new(
        store.clone(),
        devices.clone(),
        backend_event_tx.clone(),
        sse_tx.clone(),
    )?;
    let audio_bus = Arc::new(crate::audio_bus::AudioBus::new());
    let xiaomi_cloud =
        crate::xiaomi_cloud::XiaomiCloudManager::new(store.clone(), devices.clone())?;

    // Bind TCP listener first so ephemeral port (e.g. `127.0.0.1:0`) is resolved
    // before spawning skills with `XA_CORE_API_URL`.
    let listener = TcpListener::bind(&config.bind_addr)
        .await
        .with_context(|| format!("failed to bind xa-server on {}", config.bind_addr))?;
    let local_addr = listener.local_addr()?;
    let core_api_url = derive_core_api_url(local_addr);

    let custom_skills_dir = config.resolved_custom_skills_dir();
    let skills = SkillManager::new(
        config.skills_dir.clone(),
        custom_skills_dir.clone(),
        core_api_url,
        store.clone(),
        sse_tx.clone(),
    )?;
    let playback = PlaybackCoordinator::new(skills.clone());
    let audio_sessions = Arc::new(crate::audio_session::AudioSessionRouter::new());
    audio_bus.register_consumer(audio_sessions.clone());
    audio_bus.register_consumer(Arc::new(crate::voice_engine::VoiceEngineBusConsumer(
        voice_engine.clone(),
    )));
    let audio_proxy = audio_proxy::AudioProxy::new(
        local_addr,
        store
            .load_server_settings()
            .ok()
            .map(|s| s.speaker_server_url)
            .filter(|v| !v.trim().is_empty()),
    )?;
    let speaker_runtime = Arc::new(
        SpeakerRuntime::with_playback(store.clone(), Some(playback.clone()))?
            .with_realtime_audio(audio_bus.clone(), audio_sessions.clone())
            .with_voice_tts(voice_engine.clone(), audio_proxy.clone()),
    );
    voice_engine.set_audio_proxy(audio_proxy.clone());

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    audio_proxy.spawn_expiry_reaper(shutdown_rx.clone());

    let state = AppState {
        agent_dist: Arc::new(agent_dist::Distribution::new(&config.data_dir)?),
        updates: Arc::new(api::updates::Updates::new(&store, &config.data_dir)),
        audio_proxy,
        config: config.clone(),
        store: Arc::new(store),
        devices: devices.clone(),
        speaker_runtime: speaker_runtime.clone(),

        skills: skills.clone(),

        voice_engine: voice_engine.clone(),
        audio_bus: audio_bus.clone(),
        xiaomi_cloud: xiaomi_cloud.clone(),
        log_hub: log_hub.clone(),
        backend_event_tx,
        sse_tx: sse_tx.clone(),
        shutdown_rx: shutdown_rx.clone(),
    };
    tokio::spawn(api::updates::scheduler(state.clone()));
    let app_context = Arc::new(state.clone());
    let _ = skills.app.set(Arc::downgrade(&app_context));
    let cron_worker = tokio::spawn(skills.clone().run_crons(shutdown_rx.clone()));
    voice_engine.spawn_worker(shutdown_rx.clone());

    // Spawn backend event dispatcher (VoiceCommand -> Skills -> Arbiter; PlaybackState -> SSE + Skills)
    let event_state = state.clone();
    tokio::spawn(async move {
        run_backend_event_loop(event_state, backend_event_rx).await;
    });

    // Keep online speakers' edge preempt triggers in sync whenever skills start/stop/update
    let sync_state = state.clone();
    let sync_sse_rx = sse_tx.subscribe();
    tokio::spawn(async move {
        run_trigger_sync_loop(sync_state, sync_sse_rx).await;
    });

    let app = build_router(state.clone());

    // Start skill scan after HTTP server begins accepting connections
    let skills_for_scan = skills.clone();
    tokio::spawn(async move {
        tokio::task::yield_now().await;
        if let Err(err) = skills_for_scan.scan_and_start().await {
            warn!(error = %err, "initial skill scan failed");
        }
    });

    info!(
        event_name="server.started", server_id = %config.server_id,
        bind = %local_addr,
        data_dir = ?config.data_dir,
        skills_dir = ?config.skills_dir,
        "服务已启动"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            let _ = shutdown_tx.send(true);
        })
        .await
        .context("xa-server HTTP server exited with error")?;

    info!("xa-server shutting down: stopping skills and device backends...");
    if let Err(error) = cron_worker.await {
        warn!(%error, "skill cron worker failed");
    }
    state.speaker_runtime.stop_all_realtime().await;
    skills.shutdown_all().await;
    devices.shutdown_all();
    info!("xa-server stopped cleanly");
    Ok(())
}

impl AppState {
    /// Reconciles the server-side connection binding with the currently active
    /// backend. This is the single path used by Connected/Disconnected events,
    /// mode switches and broadcast-lag recovery, so transport identity cannot
    /// diverge between AudioBus, SpeakerRuntime and the device actor. Agent
    /// activation and input/trigger configuration run under the same per-device
    /// binding lock, so an old background activation can never cross a mode
    /// switch and re-enable hardware after the device moved to Cloud.
    pub(crate) async fn reconcile_device_binding(&self, device_id: &str) {
        let lock = self.devices.binding_lock(device_id);
        let _guard = lock.lock().await;
        self.reconcile_device_binding_locked(device_id).await;
    }

    async fn reconcile_device_binding_locked(&self, device_id: &str) {
        let backend = self.devices.get_backend(device_id);
        let snapshot = backend.as_ref().map(|b| b.binding_snapshot());
        sync_backend_binding_locked(
            &self.audio_bus,
            &self.speaker_runtime,
            device_id,
            backend.as_ref(),
            snapshot.as_ref(),
        )
        .await;
        let Some(backend) = backend else {
            return;
        };
        let caps = backend.backend_capabilities();
        if !snapshot
            .as_ref()
            .is_some_and(|s| s.online && s.connection.is_some())
        {
            return;
        }
        if caps.managed_activation {
            if let Err(err) = backend.activate().await {
                tracing::warn!(
                    category = "connection",
                    backend = backend.mode().as_str(),
                    event_name = "agent.failed",
                    %device_id,
                    %err,
                    "音箱助手激活失败"
                );
                return;
            }
        }
        // The backend already chose its automatic local-transcript chain on
        // activation; only override when xa-voice audio forwarding is on.
        if caps.input_mode_control {
            self.voice_engine
                .apply_input_mode(backend.as_ref(), false)
                .await;
        }
        if caps.voice_triggers {
            let (keywords, regex) = self.skills.collect_specific_preempt_triggers().await;
            if let Err(err) = backend.sync_voice_triggers(keywords, regex).await {
                tracing::debug!(
                    %device_id,
                    error = %err,
                    "failed to sync voice triggers on connect"
                );
            }
        }
    }

    pub(crate) async fn reconcile_all_device_bindings(&self) {
        for device in self.devices.list_devices() {
            self.reconcile_device_binding(&device.device_id).await;
        }
    }

    /// Runs a full device mode switch as one serialized transaction. The task
    /// owns BeginModeSwitch/EndModeSwitch so dropping the HTTP request cannot
    /// leave the speaker actor switching forever; cleanup failures abort the
    /// switch and remain visible through the actor's recovery state.
    pub(crate) async fn switch_device_mode_transaction(
        &self,
        device_id: &str,
        target_mode: BackendKind,
    ) -> Result<xa_skill_protocol::CoreDeviceSummary> {
        let state = self.clone();
        let device_id = device_id.to_string();
        match tokio::spawn(async move {
            state
                .switch_device_mode_inner(&device_id, target_mode)
                .await
        })
        .await
        {
            Ok(result) => result,
            Err(err) => Err(anyhow::anyhow!("设备模式切换任务异常退出: {err}")),
        }
    }

    async fn switch_device_mode_inner(
        &self,
        device_id: &str,
        target_mode: BackendKind,
    ) -> Result<xa_skill_protocol::CoreDeviceSummary> {
        let lock = self.devices.binding_lock(device_id);
        let _guard = lock.lock().await;
        if let Some(current) = self
            .devices
            .get_summary(device_id)
            .filter(|d| d.mode == target_mode)
        {
            return Ok(current);
        }
        self.devices
            .validate_mode_switch(device_id, target_mode.clone())?;
        let begin = self.speaker_runtime.begin_device_switch(device_id).await;
        let result = match begin {
            Ok(()) => match self
                .devices
                .switch_device_mode(device_id, target_mode)
                .await
            {
                Ok(summary) => {
                    self.reconcile_device_binding_locked(device_id).await;
                    Ok(summary)
                }
                Err(err) => Err(err),
            },
            Err(err) => Err(err),
        };
        self.speaker_runtime.end_device_switch(device_id).await;
        result
    }

    async fn on_connected_lifecycle(
        &self,
        device_id: &str,
        source: BackendKind,
        connection_generation: xa_backend::ConnectionId,
    ) {
        let lock = self.devices.binding_lock(device_id);
        let _guard = lock.lock().await;
        let Some(backend) = self.devices.get_backend(device_id) else {
            return;
        };
        if backend.mode() != source || !backend.backend_capabilities().persistent_session {
            return;
        }
        let snapshot = backend.binding_snapshot();
        if !snapshot.online
            || !snapshot.connection.is_some()
            || snapshot.connection != connection_generation
        {
            return;
        }
        self.reconcile_device_binding_locked(device_id).await;
    }
}

#[cfg(test)]
async fn sync_backend_binding(
    audio_bus: &crate::audio_bus::AudioBus,
    speaker_runtime: &SpeakerRuntime,
    device_id: &str,
    backend: Option<Arc<dyn xa_backend::SpeakerBackend>>,
) -> Option<xa_backend::ConnectionId> {
    let snapshot = backend.as_ref().map(|b| b.binding_snapshot());
    sync_backend_binding_locked(
        audio_bus,
        speaker_runtime,
        device_id,
        backend.as_ref(),
        snapshot.as_ref(),
    )
    .await
}

async fn sync_backend_binding_locked(
    audio_bus: &crate::audio_bus::AudioBus,
    speaker_runtime: &SpeakerRuntime,
    device_id: &str,
    backend: Option<&Arc<dyn xa_backend::SpeakerBackend>>,
    snapshot: Option<&xa_backend::BackendBindingSnapshot>,
) -> Option<xa_backend::ConnectionId> {
    if backend.is_none() {
        audio_bus.on_device_disconnected(device_id, None);
        speaker_runtime.disconnect_device(device_id).await;
        return None;
    }
    if let Some(snapshot) = snapshot.filter(|s| s.online && s.connection.is_some()) {
        audio_bus.on_device_connected(device_id, snapshot.connection);
        audio_bus.reconcile_uplink(device_id, snapshot.connection, &snapshot.uplink);
        speaker_runtime
            .connection_established(device_id, snapshot.connection)
            .await;
        return Some(snapshot.connection);
    }
    audio_bus.on_device_disconnected(device_id, None);
    speaker_runtime.disconnect_device(device_id).await;
    None
}

fn refresh_device_status(state: &AppState, device_id: String) {
    let backend = state.devices.get_backend(&device_id);
    let _ = state.sse_tx.send(SseEvent::DeviceStatus {
        change: DeviceChange::Refresh,
        device_id,
        online: backend.as_ref().is_some_and(|d| d.is_online()),
        playback_status: backend
            .as_ref()
            .map_or(PlaybackStatus::Idle, |d| d.playback_status()),
    });
}

async fn run_backend_event_loop(state: AppState, mut rx: broadcast::Receiver<BackendEvent>) {
    loop {
        match rx.recv().await {
            Ok(BackendEvent::Connected {
                device_id,
                info,
                source,
                connection_generation,
            }) => {
                let Some(backend) = state.devices.get_backend(&device_id) else {
                    continue;
                };
                if backend.mode() != source {
                    let _ = state.sse_tx.send(SseEvent::DeviceStatus {
                        change: DeviceChange::Refresh,
                        device_id,
                        online: backend.is_online(),
                        playback_status: backend.playback_status(),
                    });
                    continue;
                }
                let caps = backend.backend_capabilities();
                if backend.connection_id() != connection_generation
                    || (caps.persistent_session && !backend.is_online())
                {
                    // A newer connection already replaced this event, or the
                    // session has not completed Hello yet.
                    continue;
                }
                info!(category="connection",event_name="speaker.connected",backend=source.as_str(),%device_id, model = %info.model, "音箱已连接");
                let backend = state.devices.get_backend(&device_id);
                let status = backend
                    .as_ref()
                    .map(|d| d.playback_status())
                    .unwrap_or(PlaybackStatus::Idle);
                let _ = state.sse_tx.send(SseEvent::DeviceStatus {
                    change: DeviceChange::Connection,
                    device_id: device_id.clone(),
                    online: state
                        .devices
                        .get_backend(&device_id)
                        .is_some_and(|d| d.is_online()),
                    playback_status: status,
                });
                let lifecycle_state = state.clone();
                let lifecycle_device = device_id.clone();
                tokio::spawn(async move {
                    lifecycle_state
                        .on_connected_lifecycle(&lifecycle_device, source, connection_generation)
                        .await;
                });
            }
            Ok(BackendEvent::CapabilitiesUpdated {
                device_id,
                speaker_caps,
                echo_probe,
            }) => {
                info!(
                    category = "connection",
                    event_name = "speaker.capabilities_updated",
                    %device_id,
                    audio_session = ?speaker_caps.audio_session,
                    echo_probe = ?echo_probe,
                    "音箱能力状态已更新"
                );
                refresh_device_status(&state, device_id);
            }
            Ok(BackendEvent::MicState { device_id, muted }) => {
                info!(
                    category = "connection",
                    event_name = "speaker.mic_state",
                    %device_id,
                    muted,
                    "音箱麦克风状态已更新"
                );
                refresh_device_status(&state, device_id);
            }
            Ok(BackendEvent::Disconnected {
                source,
                device_id,
                connection_generation,
            }) => {
                let backend = state.devices.get_backend(&device_id);
                if let Some(current) = backend.as_ref() {
                    let caps = current.backend_capabilities();
                    if current.mode() != source || !caps.persistent_session {
                        continue;
                    }
                    let current_generation = current.connection_id();
                    if current_generation.is_some() && current_generation != connection_generation {
                        // A newer connection already replaced this one; its
                        // Connected event owns lifecycle reset.
                        continue;
                    }
                }
                info!(category="connection",event_name="speaker.offline",backend=source.as_str(),%device_id, "音箱已离线");
                let lifecycle_state = state.clone();
                let lifecycle_device = device_id.clone();
                tokio::spawn(async move {
                    lifecycle_state
                        .reconcile_device_binding(&lifecycle_device)
                        .await;
                });
                let _ = state.sse_tx.send(SseEvent::DeviceStatus {
                    change: DeviceChange::Connection,
                    device_id,
                    online: false,
                    playback_status: PlaybackStatus::Idle,
                });
            }
            Ok(BackendEvent::PlaybackState {
                playback_id,
                device_id,
                status,
                event,
                position_ms,
                duration_ms,
            }) => {
                if !state
                    .speaker_runtime
                    .focus(&device_id)
                    .accepts_event(&device_id, playback_id.as_deref())
                {
                    tracing::debug!(category="playback",event_name="playback.stale",%device_id,playback_id=playback_id.as_deref().unwrap_or_default(),"忽略不属于当前播放的事件");
                    continue;
                }
                let _ = state.sse_tx.send(SseEvent::DeviceStatus {
                    change: DeviceChange::Playback,
                    device_id: device_id.clone(),
                    online: state
                        .devices
                        .get_backend(&device_id)
                        .is_some_and(|d| d.is_online()),
                    playback_status: status,
                });
                let playback = state.speaker_runtime.focus(&device_id);
                let backend = state.devices.get_backend(&device_id);
                let skills = state.skills.clone();
                state
                    .speaker_runtime
                    .speaker(&device_id)
                    .event(Box::pin(async move {
                        if !playback.accepts_event(&device_id, playback_id.as_deref()) {
                            return;
                        }
                        playback
                            .on_playback_state(
                                &device_id,
                                status,
                                event,
                                position_ms,
                                duration_ms,
                                backend,
                            )
                            .await;
                        tokio::spawn(async move {
                            skills
                                .dispatch_event(EventInvokeRequest {
                                    device_id,
                                    event,
                                    status,
                                })
                                .await;
                        });
                    }))
                    .await;
            }
            Ok(BackendEvent::DialogEvent {
                device_id,
                dialog_id,
                phase,
                is_factory,
                estimated_tts_ms,
            }) => {
                let playback = state.speaker_runtime.focus(&device_id);
                let backend = state.devices.get_backend(&device_id);
                state
                    .speaker_runtime
                    .speaker(&device_id)
                    .event(Box::pin(async move {
                        match phase {
                            DialogPhase::Started => {
                                if is_factory {
                                    info!(category="conversation",event_name="factory.dialog.started",%device_id,%dialog_id,"原厂对话开始");
                                    if playback.foreground_active(&device_id) {
                                        info!(category="conversation",event_name="playback.interrupted",%device_id,%dialog_id,reason="factory_dialog","原厂对话打断当前前台播放");
                                        if let Some(ref drv) = backend {
                                            if let Err(err) = drv
                                                .interrupt(
                                                    Some(dialog_id.clone()),
                                                    xa_agent_protocol::InterruptMode::Soft,
                                                )
                                                .await
                                            {
                                                warn!(category="conversation",event_name="dialog.interrupt_failed",%device_id,%dialog_id,error=%err,"打断前台播放失败");
                                            }
                                        }
                                    }
                                    playback
                                        .begin_foreground_dialog(&device_id, dialog_id, true, None)
                                        .await;
                                }
                            }
                            DialogPhase::Finished => {
                                if is_factory {
                                    info!(category="conversation",event_name="factory.dialog.finished",%device_id,%dialog_id,estimated_tts_ms=estimated_tts_ms.unwrap_or(0),"原厂对话结束");
                                    let extra = estimated_tts_ms
                                        .filter(|&ms| ms > 0)
                                        .map(std::time::Duration::from_millis);
                                    playback.end_foreground_dialog_with_delay(
                                        &device_id, &dialog_id, backend, extra,
                                    );
                                }
                            }
                        }
                    }))
                    .await;
            }
            Ok(BackendEvent::FactoryMediaStarted {
                device_id,
                dialog_id,
            }) => {
                info!(category="playback",event_name="factory.media.started",%device_id,%dialog_id,"原厂媒体播放开始");
                let playback = state.speaker_runtime.focus(&device_id);
                state
                    .speaker_runtime
                    .speaker(&device_id)
                    .event(Box::pin(async move {
                        playback
                            .on_factory_media_started(&device_id, &dialog_id)
                            .await;
                    }))
                    .await;
            }
            Ok(BackendEvent::VoiceCommand {
                device_id,
                dialog_id,
                text,
                voiceprint_name,
                wake_word,
                target_skill,
            }) => {
                let st = state.clone();
                let speaker = state.speaker_runtime.speaker(&device_id);
                speaker
                    .turn(
                        crate::skills::is_global_quiet_command(&text),
                        Box::pin(async move {
                            xa_log::scope(
                                Default::default(),
                                handle_voice_command(
                                    st,
                                    device_id,
                                    dialog_id,
                                    text,
                                    voiceprint_name,
                                    wake_word,
                                    target_skill,
                                ),
                            )
                            .await;
                        }),
                    )
                    .await;
            }
            Ok(BackendEvent::InputModeStatus {
                device_id,
                mode,
                detail,
            }) => {
                tracing::debug!(category="connection",event_name="input.status",backend="agent",
                    %device_id,
                    ?mode,
                    %detail,
                    "speaker voice input mode updated"
                );
                state.devices.set_live_input_mode(&device_id, mode);
                refresh_device_status(&state, device_id);
            }
            Ok(BackendEvent::AudioUplinkStart {
                device_id,
                connection_generation,
                uplink_revision,
                stream_generation,
                stream_id,
                sample_rate,
                channels,
                format,
                s32_shift,
                echo_reference,
            }) => {
                info!(category="conversation",
                    %device_id,
                    stream_id,
                    sample_rate,
                    channels,
                    %format,
                    ?echo_reference,
                    "speaker audio uplink started"
                );
                state.audio_bus.on_uplink_start_with_revision(
                    &device_id,
                    connection_generation,
                    uplink_revision,
                    stream_generation,
                    stream_id,
                    sample_rate,
                    channels,
                    format.clone(),
                    s32_shift,
                    echo_reference,
                );
                refresh_device_status(&state, device_id);
            }
            Ok(BackendEvent::AudioUplinkFrame {
                device_id,
                connection_generation,
                stream_generation,
                stream_id,
                payload,
            }) => {
                state.audio_bus.submit_uplink_frame(
                    &device_id,
                    connection_generation,
                    stream_generation,
                    stream_id,
                    payload,
                );
            }
            Ok(BackendEvent::AudioUplinkStop {
                device_id,
                connection_generation,
                uplink_revision,
                stream_generation,
                stream_id,
            }) => {
                info!(category="conversation",%device_id, stream_id, "speaker audio uplink stopped");
                state.audio_bus.on_uplink_stop_with_revision(
                    &device_id,
                    connection_generation,
                    uplink_revision,
                    stream_id,
                    stream_generation,
                );
                refresh_device_status(&state, device_id);
            }
            Ok(BackendEvent::PreemptEvent {
                counts,
                device_id,
                stage,
                dialog_id,
                namespace,
                name,
                detail,
            }) => {
                match stage.as_str() {
                    "dialog_finish" => {
                        if let Some(c) = counts {
                            let total =
                                u64::from(c.speech) + u64::from(c.display) + u64::from(c.other);
                            tracing::debug!(category="conversation",event_name="preempt.summary",%device_id,%dialog_id,
                                total, speech=c.speech, display=c.display, other=c.other,
                                "小爱原厂对话结束，已拦截 {total} 条指令（语音 {}，展示 {}，其他 {}）", c.speech, c.display, c.other);
                        }
                        continue;
                    }
                    "fallback_mute" | "fallback_stop" => {
                        tracing::debug!(category="conversation",event_name="preempt.fallback",%device_id,%dialog_id,%stage,%namespace,%name,"通过备用方式拦截小爱回复");
                        continue;
                    }
                    "hook_ready" => {
                        info!(category="connection",event_name="preempt.ready",%device_id,%name,"语音拦截已就绪")
                    }
                    "suppressed" => {
                        info!(category="conversation",event_name="preempt.suppressed",%device_id,%dialog_id,"已接管小爱对话")
                    }
                    _ => {
                        warn!(category="conversation",event_name="preempt.error",%device_id,%dialog_id,%stage,%namespace,%name,"语音拦截异常")
                    }
                }
                let _ = state.sse_tx.send(SseEvent::PreemptEvent {
                    device_id,
                    stage,
                    dialog_id,
                    namespace,
                    name,
                    detail,
                });
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                warn!(
                    dropped = n,
                    "backend event loop lagged; reconciling device connections from backend state"
                );
                let reconcile_state = state.clone();
                tokio::spawn(async move {
                    reconcile_state.reconcile_all_device_bindings().await;
                });
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

// Dropping a pending turn is how the actor handles interruption or disconnect.
struct TurnLog(Option<xa_log::Fields>);
impl Drop for TurnLog {
    fn drop(&mut self) {
        if let Some(fields) = self.0.take() {
            xa_log::with_fields(fields, || {
                info!(
                    category = "conversation",
                    event_name = "dialog.cancelled",
                    "本轮对话已中断"
                )
            });
        }
    }
}

async fn handle_voice_command(
    state: AppState,
    device_id: String,
    dialog_id: String,
    text: String,
    voiceprint_name: String,
    wake_word: Option<String>,
    target_skill: Option<String>,
) {
    let speaker = state.speaker_runtime.speaker(&device_id);
    let playback = state.speaker_runtime.focus(&device_id);
    let sessions = speaker.conversation.clone();
    let started = Instant::now();
    xa_log::set("device_id", device_id.clone());
    xa_log::set("dialog_id", dialog_id.clone());
    if let Some(ww) = wake_word.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        xa_log::set("wake_word", ww.to_string());
    }
    let backend = state.devices.get_backend(&device_id);
    if let Some(drv) = &backend {
        xa_log::set("backend", drv.mode().as_str());
    }
    let active_session_skill = sessions.active_skill(&device_id);
    let mut session_id = active_session_skill
        .as_ref()
        .and_then(|_| sessions.session_id())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    xa_log::set("session_id", session_id.clone());

    let notify_received = |session_id: &str| {
        let _ = state.sse_tx.send(SseEvent::VoiceReceived {
            session_id: session_id.to_owned(),
            device_id: device_id.clone(),
            dialog_id: dialog_id.clone(),
            text: text.clone(),
        });
    };

    // Global built-in quiet/stop interception: immediately silence active music/TTS/factory audio
    // and revoke media focus + any active multi-turn voice session cleanly.
    if crate::skills::is_global_quiet_command(&text) {
        notify_received(&session_id);
        info!(category="conversation", event_name="dialog.stopped",%text,%voiceprint_name,"用户已停止播放");
        sessions.end(&device_id, backend.clone(), "user_stop").await;
        if let Some(ref drv) = backend {
            let _ = drv.dialog_claimed(dialog_id.clone()).await;
        }
        playback.on_global_stop(&device_id, backend.clone()).await;
        if let Some(ref drv) = backend {
            let _ = drv.dialog_finished(dialog_id.clone(), true).await;
        }

        let elapsed_ms = started.elapsed().as_millis() as u64;
        let _ = state.sse_tx.send(SseEvent::VoiceActivity {
            failed: false,
            session_id,
            device_id,
            dialog_id,
            text,
            voiceprint_name,
            matched_skill: Some("core:quiet".to_string()),
            handled: true,
            reply: None,
            elapsed_ms,
        });
        return;
    }

    // Resolve active multi-turn voice session (if any):
    // - If an explicit target_skill was provided (e.g. dedicated wake word), use it.
    // - Else if an active session exists on this device AND no other skill has a concrete
    //   trigger matching `text`, route directly to the session's skill with `in_session = true`.
    // - If another skill DOES have a concrete trigger match, exit the active session so the
    //   user can seamlessly switch tasks (e.g. "播放本地音乐..." while in a chat session).
    let (effective_target_skill, in_session) = if target_skill.is_some() {
        (target_skill, false)
    } else if let Some(ref sess_skill) = active_session_skill {
        if state
            .skills
            .has_specific_voice_match_excluding(&text, Some(sess_skill.as_str()))
            .await
        {
            info!(category="conversation",
                %device_id,
                session_skill = %sess_skill,
                %text,
                "explicit trigger from another skill preempted active voice session"
            );
            sessions.end(&device_id, backend.clone(), "preempted").await;
            (None, false)
        } else {
            (Some(sess_skill.clone()), true)
        }
    } else {
        (None, false)
    };

    if !in_session && active_session_skill.is_some() {
        session_id = uuid::Uuid::new_v4().to_string();
        xa_log::set("session_id", session_id.clone());
    }
    notify_received(&session_id);
    info!(category="conversation",event_name="dialog.started",in_session,%text,%voiceprint_name,"收到语音指令");
    let mut turn = TurnLog(Some(xa_log::current()));
    // Notify speaker early when a concrete skill trigger or active session matches (each platform
    // decides internally whether any edge preemption is needed; server stays vendor-agnostic).
    let claimed_early = if effective_target_skill.is_some()
        || state.skills.has_specific_voice_match(&text).await
    {
        if let Some(ref drv) = backend {
            let drv_clone = drv.clone();
            let dlg = dialog_id.clone();
            tokio::spawn(async move {
                let _ = drv_clone.dialog_claimed(dlg).await;
            });
            // Interrupt any active foreground audio (proactive TTS, previous reply, factory
            // response, or PCM stream) before this turn takes over.
            if playback.foreground_active(&device_id) {
                info!(category="conversation",event_name="playback.interrupted",%device_id,%dialog_id,reason="voice_claim","语音指令打断当前前台播放");
                if let Err(err) = drv
                    .interrupt(Some(dialog_id.clone()), state.config.voice_interrupt_mode)
                    .await
                {
                    warn!(category="conversation",event_name="dialog.interrupt_failed",%device_id,%dialog_id,error=%err,"打断前台播放失败");
                }
            }
            // Suspend background media immediately so LLM thinking / skill execution never collides with music.
            playback
                .begin_foreground_dialog(&device_id, dialog_id.clone(), false, Some(drv.clone()))
                .await;
            true
        } else {
            false
        }
    } else {
        false
    };

    let req = VoiceInvokeRequest {
        backend: backend.as_ref().map(|b| b.mode()),
        session_id: session_id.clone(),
        device_id: device_id.clone(),
        dialog_id: dialog_id.clone(),
        text: text.clone(),
        voiceprint_name: voiceprint_name.clone(),
        in_session,
    };

    let req_for_expand = req.clone();
    let dispatched = state
        .skills
        .dispatch_voice(req, effective_target_skill.as_deref())
        .await;
    let (access, response) = dispatched.map(|(a, r)| (Some(a), r)).unwrap_or_default();
    let matched_skill = access.as_ref().map(|a| a.id.clone());
    if let Some(skill) = &matched_skill {
        xa_log::set("skill_id", skill.clone());
        turn.0 = Some(xa_log::current());
    }
    let mut reply = None;
    let mut failed = false;
    let VoiceInvokeResponse { handled, actions } = response;
    let plan = if handled && !actions.is_empty() {
        match access.as_ref() {
            Some(caller) => match crate::voice_plan::VoicePlan::prepare(
                &state.skills,
                caller,
                actions,
                &req_for_expand,
            )
            .await
            {
                Ok(plan) => plan,
                Err(err) => {
                    failed = true;
                    warn!(
                        category = "conversation",
                        event_name = "dialog.error",
                        %device_id,
                        %dialog_id,
                        error = %format!("{err:#}"),
                        "技能编排展开失败"
                    );
                    crate::voice_plan::VoicePlan::Actions(Vec::new())
                }
            },
            None => {
                failed = true;
                warn!(
                    category = "conversation",
                    event_name = "dialog.error",
                    %device_id,
                    %dialog_id,
                    "技能动作缺少调用方身份"
                );
                crate::voice_plan::VoicePlan::Actions(Vec::new())
            }
        }
    } else {
        crate::voice_plan::VoicePlan::Actions(Vec::new())
    };
    let steps = match plan {
        crate::voice_plan::VoicePlan::Realtime { owner } => {
            let result = match backend.as_ref() {
                Some(backend) if owner.allows("realtime_audio") => {
                    speaker
                        .realtime_start(crate::audio_session::RealtimeSessionRequest {
                            device_id: device_id.clone(),
                            dialog_id: Some(dialog_id.clone()),
                            session_id: session_id.clone(),
                            skill: owner,
                            backend: backend.clone(),
                        })
                        .await
                }
                Some(_) => Err(anyhow::anyhow!(
                    "技能 `{}` 缺少 realtime_audio 权限，请在设备权限设置中授权",
                    owner.id
                )),
                None => Err(anyhow::anyhow!("音箱不在线")),
            };
            match result {
                Ok(()) => {
                    sessions
                        .end(&device_id, backend.clone(), "audio_session")
                        .await;
                    if let Some(drv) = backend.as_ref() {
                        let _ = drv.dialog_finished(dialog_id.clone(), true).await;
                    }
                    info!(
                        category = "conversation",
                        event_name = "dialog.audio_session",
                        %device_id,
                        %session_id,
                        %dialog_id,
                        "技能已开启双向音频会话"
                    );
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let _ = state.sse_tx.send(SseEvent::VoiceActivity {
                        failed: false,
                        session_id,
                        device_id,
                        dialog_id,
                        text,
                        voiceprint_name,
                        matched_skill,
                        handled: true,
                        reply: None,
                        elapsed_ms,
                    });
                }
                Err(err) => {
                    // Startup may fail after early claim paused background media.
                    if let Some(drv) = backend.as_ref() {
                        playback.end_foreground_dialog(
                            &device_id,
                            &dialog_id,
                            Some(drv.clone()),
                        );
                    }
                    warn!(
                        category = "conversation",
                        event_name = "dialog.error",
                        %device_id,
                        error = %err,
                        "开启双向音频会话失败"
                    );
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let _ = state.sse_tx.send(SseEvent::VoiceActivity {
                        failed: true,
                        session_id,
                        device_id,
                        dialog_id,
                        text,
                        voiceprint_name,
                        matched_skill,
                        handled: true,
                        reply: Some(format!("无法开启实时音频会话：{err}")),
                        elapsed_ms,
                    });
                }
            }
            return;
        }
        crate::voice_plan::VoicePlan::Actions(steps) => steps,
    };
    let expect_reply = steps
        .last()
        .and_then(|step| step.action.reply_options())
        .cloned();
    let awaiting_reply = expect_reply.is_some();
    let followup_skill = if awaiting_reply {
        steps.last().map(|step| step.access.id.clone())
    } else {
        None
    };
    let idle_timeout = Duration::from_secs(
        expect_reply
            .and_then(|e| e.timeout_secs)
            .unwrap_or(10)
            .clamp(5, 300),
    );
    // Keep capture active while playing, with a bounded fallback if the turn is abandoned.
    let timeout = idle_timeout + Duration::from_secs(330);
    // Update multi-turn voice session state BEFORE speaking so capture-all is already active
    // if the user interrupts or speaks immediately.
    let session_gen = if handled && awaiting_reply {
        if let Some(ref skill_id) = followup_skill {
            Some(
                sessions
                    .activate(
                        device_id.clone(),
                        skill_id.clone(),
                        timeout,
                        backend.clone(),
                    )
                    .await,
            )
        } else {
            None
        }
    } else {
        if in_session || active_session_skill.is_some() {
            sessions
                .end(
                    &device_id,
                    backend.clone(),
                    if handled { "final_reply" } else { "unhandled" },
                )
                .await;
        }
        None
    };

    if let Some(backend) = backend {
        if handled {
            if !claimed_early {
                let _ = backend.dialog_claimed(dialog_id.clone()).await;
                if playback.foreground_active(&device_id) {
                    info!(category="conversation",event_name="playback.interrupted",%device_id,%dialog_id,reason="voice_claim","语音指令打断当前前台播放");
                    if let Err(err) = backend
                        .interrupt(Some(dialog_id.clone()), state.config.voice_interrupt_mode)
                        .await
                    {
                        warn!(category="conversation",event_name="dialog.interrupt_failed",%device_id,%dialog_id,error=%err,"打断前台播放失败");
                    }
                }
                playback
                    .begin_foreground_dialog(
                        &device_id,
                        dialog_id.clone(),
                        false,
                        Some(backend.clone()),
                    )
                    .await;
            }

            let mut reply_ok = false;
            if !steps.is_empty() {
                match state
                    .speaker_runtime
                    .deliver_sequence_steps(
                        &state.devices,
                        backend.clone(),
                        speaker::Invocation::Voice(&dialog_id),
                        steps,
                        &state.audio_proxy,
                    )
                    .await
                {
                    Ok(summary) => {
                        reply_ok = summary.had_output;
                        if !summary.transcript.is_empty() {
                            reply = Some(summary.transcript);
                        }
                    }
                    Err(err) => {
                        failed = true;
                        warn!(category="conversation",event_name="dialog.error",%device_id,%err,"技能动作执行失败");
                    }
                }
            }
            if !reply_ok
                && session_gen.is_some_and(|g| sessions.is_generation_current(&device_id, g))
            {
                sessions
                    .end(&device_id, Some(backend.clone()), "delivery_failed")
                    .await;
            }
            if let (true, Some(generation)) = (reply_ok, session_gen) {
                sessions.finish_audio_reply(&device_id, generation, idle_timeout, backend.clone());
            }
            let _ = backend.dialog_finished(dialog_id.clone(), true).await;
            let mic_skip_reason = match backend.device_info() {
                None => Some("未获取到音箱信息"),
                Some(info) if !info.speaker_caps.reopen_mic => Some("音箱不支持自动开麦"),
                Some(info) if info.mic_muted == Some(true) => Some("麦克风已静音"),
                _ if !session_gen
                    .is_some_and(|g| sessions.is_generation_current(&device_id, g)) =>
                {
                    Some("会话已失效")
                }
                _ => None,
            };
            let should_reopen_mic = reply_ok && awaiting_reply && mic_skip_reason.is_none();
            if should_reopen_mic {
                // Hold media for the actual follow-up deadline.
                playback.end_foreground_dialog_with_delay(
                    &device_id,
                    &dialog_id,
                    Some(backend.clone()),
                    Some(idle_timeout.saturating_sub(playback::DEFAULT_CONTINUOUS_GRACE)),
                );
                let drv_mic = backend.clone();
                let sessions = sessions.clone();
                let dev_for_mic = device_id.clone();
                let expected_gen = session_gen.unwrap_or(0);
                {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    if sessions.is_generation_current(&dev_for_mic, expected_gen) {
                        if let Err(err) = drv_mic.reopen_mic().await {
                            failed = true;
                            warn!(category="conversation",event_name="dialog.error",device_id = %dev_for_mic, error = %err, "重新开麦失败");
                        } else {
                            info!(
                                category = "conversation",
                                event_name = "mic.opened",
                                "已重新开麦"
                            );
                            let _ = state.sse_tx.send(SseEvent::MicOpened {
                                session_id: session_id.clone(),
                                device_id: device_id.clone(),
                                dialog_id: dialog_id.clone(),
                            });
                        }
                    }
                }
            } else {
                if awaiting_reply && reply_ok {
                    info!(
                        category = "conversation",
                        event_name = "mic.skipped",
                        "未自动开麦，{}",
                        mic_skip_reason.unwrap_or_default()
                    );
                }
                playback.end_foreground_dialog(&device_id, &dialog_id, Some(backend.clone()));
            }
        } else {
            let _ = backend.dialog_finished(dialog_id.clone(), false).await;
            if backend.backend_capabilities().factory_dialog_window {
                if playback.foreground_active(&device_id) {
                    info!(category="conversation",event_name="playback.interrupted",%device_id,%dialog_id,reason="factory_dialog","原厂对话打断当前前台播放");
                    if let Err(err) = backend
                        .interrupt(Some(dialog_id.clone()), state.config.voice_interrupt_mode)
                        .await
                    {
                        warn!(category="conversation",event_name="dialog.interrupt_failed",%device_id,%dialog_id,error=%err,"打断前台播放失败");
                    }
                }
                playback
                    .begin_cloud_factory_dialog(
                        &device_id,
                        dialog_id.clone(),
                        backend.clone(),
                        crate::playback::DEFAULT_CLOUD_FACTORY_DIALOG_WINDOW,
                    )
                    .await;
            } else if claimed_early {
                // Early-claimed utterance turned out unhandled -> hand back to factory dialog tracking
                playback
                    .begin_foreground_dialog(&device_id, dialog_id.clone(), true, None)
                    .await;
            }
        }
        if dialog_id.starts_with("xv-") {
            let _ = backend
                .set_indicator(xa_agent_protocol::IndicatorState::Idle)
                .await;
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    turn.0 = None;
    info!(
        category = "conversation",
        event_name = "dialog.finished",
        elapsed_ms,
        handled,
        failed,
        awaiting_reply = awaiting_reply && sessions.active_skill(&device_id).is_some(),
        "本轮处理结束"
    );
    let _ = state.sse_tx.send(SseEvent::VoiceActivity {
        failed,
        session_id,
        device_id,
        dialog_id,
        text,
        voiceprint_name,
        matched_skill,
        handled,
        reply,
        elapsed_ms,
    });
}

async fn run_trigger_sync_loop(state: AppState, mut sse_rx: broadcast::Receiver<SseEvent>) {
    loop {
        match sse_rx.recv().await {
            Ok(SseEvent::SkillStatus {
                skill_id, status, ..
            }) => {
                if status != "running" {
                    state
                        .speaker_runtime
                        .stop_realtime_for_skill(&skill_id)
                        .await;
                    state
                        .speaker_runtime
                        .clear_for_skill(&skill_id, &state.devices)
                        .await;
                }
                let (keywords, regex) = state.skills.collect_specific_preempt_triggers().await;
                let wake_routes = state.skills.collect_wake_word_routes().await;
                state.voice_engine.update_skill_wake_words(wake_routes);
                state.voice_engine.update_skill_hotwords(keywords.clone());
                let device_ids: Vec<String> = state
                    .devices
                    .list_devices()
                    .into_iter()
                    .map(|device| device.device_id)
                    .collect();
                for device_id in device_ids {
                    let sync_state = state.clone();
                    let kw = keywords.clone();
                    let re = regex.clone();
                    tokio::spawn(async move {
                        let lock = sync_state.devices.binding_lock(&device_id);
                        let _guard = lock.lock().await;
                        let Some(drv) = sync_state.devices.get_backend(&device_id) else {
                            return;
                        };
                        if !drv.backend_capabilities().voice_triggers || !drv.is_online() {
                            return;
                        }
                        let _ = drv.sync_voice_triggers(kw, re).await;
                    });
                }
            }
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

fn derive_core_api_url(local_addr: SocketAddr) -> String {
    let port = local_addr.port();
    match local_addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => format!("http://127.0.0.1:{port}/internal/v1"),
        IpAddr::V4(v4) => format!("http://{v4}:{port}/internal/v1"),
        IpAddr::V6(v6) if v6.is_unspecified() => format!("http://[::1]:{port}/internal/v1"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}/internal/v1"),
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use async_trait::async_trait;
    use xa_backend::{
        BackendResult, ConnectionId, PcmStreamHandle, PcmStreamParams, PlayUrlCmd, SpeakCmd,
        UplinkStreamState,
    };
    use xa_agent_protocol::{AudioDuplex, DeviceInfo, InterruptMode, PlaybackAction, PlaybackStatus};
    use xa_skill_protocol::{BackendKind, VoiceInputMode};

    struct BindingBackend {
        agent_mode: AtomicBool,
        online: AtomicBool,
        connection: AtomicU64,
        uplink: std::sync::Mutex<Option<UplinkStreamState>>,
    }

    impl BindingBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                agent_mode: AtomicBool::new(false),
                online: AtomicBool::new(true),
                connection: AtomicU64::new(0),
                uplink: std::sync::Mutex::new(None),
            })
        }
        fn switch_to_agent(&self, connection: ConnectionId) {
            self.agent_mode.store(true, Ordering::SeqCst);
            self.connection.store(connection.get(), Ordering::SeqCst);
            *self.uplink.lock().unwrap() = Some(UplinkStreamState {
                connection_generation: connection,
                stream_generation: 1,
                stream_id: 55,
                sample_rate: 16_000,
                channels: 1,
                format: "S16_LE".into(),
                s32_shift: 0,
                echo_reference: None,
            });
        }
    }

    #[async_trait]
    impl xa_backend::SpeakerBackend for BindingBackend {
        fn device_id(&self) -> &str {
            "dev"
        }
        fn mode(&self) -> BackendKind {
            if self.agent_mode.load(Ordering::SeqCst) {
                BackendKind::Agent
            } else {
                BackendKind::Cloud
            }
        }
        fn is_online(&self) -> bool {
            self.online.load(Ordering::SeqCst)
        }
        fn connection_id(&self) -> ConnectionId {
            ConnectionId(self.connection.load(Ordering::SeqCst))
        }
        fn current_uplink(&self) -> Option<UplinkStreamState> {
            self.uplink.lock().unwrap().clone()
        }
        fn device_info(&self) -> Option<DeviceInfo> {
            None
        }
        fn playback_status(&self) -> PlaybackStatus {
            PlaybackStatus::Idle
        }
        async fn speak(&self, _cmd: SpeakCmd) -> BackendResult<()> {
            Ok(())
        }
        async fn play_url(&self, _cmd: PlayUrlCmd) -> BackendResult<()> {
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
        async fn open_pcm_stream(
            &self,
            _params: PcmStreamParams,
        ) -> BackendResult<PcmStreamHandle> {
            Err(xa_backend::BackendError::Unsupported("pcm".into()))
        }
        async fn audio_capture_start(
            &self,
            session_id: &str,
            duplex: Option<AudioDuplex>,
        ) -> BackendResult<xa_agent_protocol::AudioCaptureStarted> {
            Ok(xa_agent_protocol::AudioCaptureStarted {
                session_id: session_id.to_string(),
                stream_id: 55,
                effective_duplex: duplex.unwrap_or(AudioDuplex::Half),
                echo_reference: false,
            })
        }
        async fn set_input_mode(&self, _mode: VoiceInputMode) -> BackendResult<()> {
            Ok(())
        }
        fn shutdown(&self) {}
    }

    #[tokio::test]
    async fn cloud_to_agent_binding_switch_registers_connection_and_stream() {
        let root = std::env::temp_dir().join(format!(
            "xa-buddy-binding-test-{}",
            uuid::Uuid::new_v4()
        ));
        let store = PersistentStore::new(root).unwrap();
        let playback = PlaybackCoordinator::new(Arc::new(NoopMediaEvents));
        let bus = Arc::new(crate::audio_bus::AudioBus::new());
        let runtime = SpeakerRuntime::with_playback(store, Some(playback))
            .unwrap()
            .with_realtime_audio(
                bus.clone(),
                Arc::new(crate::audio_session::AudioSessionRouter::new()),
            );
        let backend = BindingBackend::new();
        let trait_backend: Arc<dyn xa_backend::SpeakerBackend> = backend.clone();

        // Cloud mode clears any agent binding.
        sync_backend_binding(&bus, &runtime, "dev", Some(trait_backend.clone())).await;
        assert!(bus
            .current_uplink_subscription("dev", ConnectionId(7))
            .is_none());

        // Switching the same backend object to Agent (as Cloud->Agent does
        // without a new WebSocket Hello) must register its connection and
        // rebuild the active uplink stream so PCM is accepted immediately.
        backend.switch_to_agent(ConnectionId(7));
        sync_backend_binding(&bus, &runtime, "dev", Some(trait_backend)).await;
        assert_eq!(runtime.tracked_connection("dev"), Some(ConnectionId(7)));
        let (stream, _) = bus
            .current_uplink_subscription("dev", ConnectionId(7))
            .expect("active uplink stream must be rebuilt");
        assert_eq!(stream.stream_id, 55);
        assert!(bus
            .process_uplink_frame("dev", 55, &[1, 0, 2, 0])
            .await
            .is_some());
    }

    struct NoopMediaEvents;

    #[async_trait]
    impl crate::playback::MediaEventSink for NoopMediaEvents {
        async fn send_media_event(
            &self,
            _skill_id: &str,
            _event: xa_skill_protocol::MediaEventRequest,
        ) {
        }
    }
}
