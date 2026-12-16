mod agent_dist;
mod api;
mod arbiter;
mod config;
mod devices;
mod events;
mod log_hub;
mod playback;
mod skills;
mod store;
mod voice_engine;
mod web;
mod xiaomi_cloud;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use xa_driver::DriverEvent;
use xa_protocol::{DialogPhase, PlaybackStatus};
use xa_protocol::skill::{DriverMode, EventInvokeRequest, VoiceInvokeRequest, priority};

use crate::api::{AppState, build_router};
use crate::arbiter::{AudioAction, AudioArbiter, TriggerSource};
use crate::config::{Cli, ServerConfig};
use crate::devices::DeviceManager;
use crate::events::SseEvent;
use crate::log_hub::ServerLogHub;
use crate::playback::PlaybackCoordinator;
use crate::skills::SkillManager;
use crate::store::{DeviceRecord, PersistentStore};

#[tokio::main]
async fn main() -> Result<()> {
    let log_hub = ServerLogHub::new();
    let stdout_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let hub_filter = EnvFilter::new("info,xa_driver::cloud=debug,xa_server=debug");
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()));
    tracing_subscriber::registry()
        .with(tracing_subscriber::Layer::with_filter(fmt_layer, stdout_filter))
        .with(tracing_subscriber::Layer::with_filter(log_hub.layer(), hub_filter))
        .init();

    let cli = Cli::parse();
    let config = Arc::new(ServerConfig::load(&cli)?);
    let store = PersistentStore::new(config.data_dir.clone())?;

    let (sse_tx, _) = broadcast::channel::<SseEvent>(256);
    let (driver_event_tx, driver_event_rx) = broadcast::channel::<DriverEvent>(1024);

    let devices = Arc::new(DeviceManager::new(
        config.server_id.clone(),
        store.clone(),
        driver_event_tx.clone(),
    )?);
    let voice_engine = crate::voice_engine::VoiceEngineBridge::new(
        store.clone(),
        devices.clone(),
        driver_event_tx.clone(),
        sse_tx.clone(),
    )?;
    let xiaomi_cloud = crate::xiaomi_cloud::XiaomiCloudManager::new(
        store.clone(),
        devices.clone(),
    )?;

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
    let arbiter = Arc::new(AudioArbiter::with_playback(
        store.clone(),
        Some(playback.clone()),
    )?);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let voice_sessions = Arc::new(crate::skills::VoiceSessionManager::new());

    let state = AppState {
        config: config.clone(),
        store: Arc::new(store),
        devices: devices.clone(),
        arbiter: arbiter.clone(),
        playback: playback.clone(),
        skills: skills.clone(),
        voice_sessions: voice_sessions.clone(),
        voice_engine: voice_engine.clone(),
        xiaomi_cloud: xiaomi_cloud.clone(),
        log_hub: log_hub.clone(),
        driver_event_tx,
        sse_tx: sse_tx.clone(),
        shutdown_rx: shutdown_rx.clone(),
    };
    voice_engine.spawn_worker(shutdown_rx.clone());

    // Spawn driver event dispatcher (VoiceCommand -> Skills -> Arbiter; PlaybackState -> SSE + Skills)
    let event_state = state.clone();
    tokio::spawn(async move {
        run_driver_event_loop(event_state, driver_event_rx).await;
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

    // Optional explicit `--agent-ip` direct binding on startup
    if let Some(host) = cli.agent_ip.clone() {
        let devices_for_bind = devices.clone();
        let fallback_port = cli.ws_port;
        let fallback_secret = cli.secret.clone();
        let id = format!("speaker-{}", host.replace('.', "-"));
        if !devices_for_bind.has_device(&id) {
            info!(%host, ws_port = fallback_port, "binding --agent-ip directly");
            let record = DeviceRecord {
                device_id: id,
                name: host.clone(),
                mode: DriverMode::EnhancedLan,
                host: Some(host),
                ws_port: fallback_port,
                secret: fallback_secret,
                model: String::new(),
                input_provider_id: None,
                input_provider_params: serde_json::Value::Null,
                sn: None,
                cloud_device: None,
                cloud_account_id: None,
                has_reverse: false,
                hidden: false,
            };
            if let Err(err) = devices_for_bind.bind_device(record) {
                warn!(error = %err, "failed to bind --agent-ip speaker");
            }
        }
    }

    info!(
        server_id = %config.server_id,
        bind = %local_addr,
        data_dir = ?config.data_dir,
        skills_dir = ?config.skills_dir,
        "xa-server microkernel started"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            let _ = shutdown_tx.send(true);
        })
        .await
        .context("xa-server HTTP server exited with error")?;

    info!("xa-server shutting down: stopping skills and device drivers...");
    skills.shutdown_all().await;
    devices.shutdown_all();
    info!("xa-server stopped cleanly");
    Ok(())
}

async fn run_driver_event_loop(
    state: AppState,
    mut rx: broadcast::Receiver<DriverEvent>,
) {
    loop {
        match rx.recv().await {
            Ok(DriverEvent::Connected { device_id, info }) => {
                info!(%device_id, model = %info.model, "speaker online");
                let driver = state.devices.get_driver(&device_id);
                let status = driver
                    .as_ref()
                    .map(|d| d.playback_status())
                    .unwrap_or(PlaybackStatus::Idle);
                let _ = state.sse_tx.send(SseEvent::DeviceStatus {
                    device_id: device_id.clone(),
                    online: true,
                    playback_status: status,
                });
                if let Some(drv) = driver {
                    let skills = state.skills.clone();
                    let saved_provider = state.devices.get_input_provider(&device_id);
                    tokio::spawn(async move {
                        if let Some((provider_id, params)) = saved_provider {
                            if let Err(err) = drv.set_input_provider(provider_id, params).await {
                                tracing::debug!(
                                    %device_id,
                                    error = %err,
                                    "failed to push saved input provider on connect"
                                );
                            }
                        }
                        let (keywords, regex) = skills.collect_specific_preempt_triggers().await;
                        if let Err(err) = drv.sync_voice_triggers(keywords, regex).await {
                            tracing::debug!(
                                %device_id,
                                error = %err,
                                "failed to sync voice triggers on connect"
                            );
                        }
                    });
                }
            }
            Ok(DriverEvent::Disconnected { device_id }) => {
                info!(%device_id, "speaker offline");
                state.voice_engine.on_device_disconnected(&device_id);
                state.voice_sessions.clear(&device_id, None).await;
                let playback = state.playback.clone();
                let dev_id = device_id.clone();
                tokio::spawn(async move {
                    playback.on_device_offline(&dev_id).await;
                });
                let _ = state.sse_tx.send(SseEvent::DeviceStatus {
                    device_id,
                    online: false,
                    playback_status: PlaybackStatus::Idle,
                });
            }
            Ok(DriverEvent::PlaybackState {
                device_id,
                status,
                event,
                position_ms,
                duration_ms,
            }) => {
                let _ = state.sse_tx.send(SseEvent::DeviceStatus {
                    device_id: device_id.clone(),
                    online: true,
                    playback_status: status,
                });
                let playback = state.playback.clone();
                let driver = state.devices.get_driver(&device_id);
                let skills = state.skills.clone();
                tokio::spawn(async move {
                    playback
                        .on_playback_state(
                            &device_id,
                            status,
                            event,
                            position_ms,
                            duration_ms,
                            driver,
                        )
                        .await;
                    skills
                        .dispatch_event(EventInvokeRequest {
                            device_id,
                            event,
                            status,
                        })
                        .await;
                });
            }
            Ok(DriverEvent::DialogEvent {
                device_id,
                dialog_id,
                phase,
                is_factory,
                estimated_tts_ms,
            }) => {
                let playback = state.playback.clone();
                let driver = state.devices.get_driver(&device_id);
                tokio::spawn(async move {
                    match phase {
                        DialogPhase::Started => {
                            if is_factory {
                                playback
                                    .begin_foreground_dialog(&device_id, dialog_id, true, None)
                                    .await;
                            }
                        }
                        DialogPhase::Finished => {
                            if is_factory {
                                let extra = estimated_tts_ms
                                    .filter(|&ms| ms > 0)
                                    .map(std::time::Duration::from_millis);
                                playback.end_foreground_dialog_with_delay(
                                    &device_id,
                                    &dialog_id,
                                    driver,
                                    extra,
                                );
                            }
                        }
                    }
                });
            }
            Ok(DriverEvent::FactoryMediaStarted {
                device_id,
                dialog_id,
            }) => {
                let playback = state.playback.clone();
                tokio::spawn(async move {
                    playback
                        .on_factory_media_started(&device_id, &dialog_id)
                        .await;
                });
            }
            Ok(DriverEvent::VoiceCommand {
                device_id,
                dialog_id,
                text,
                voiceprint_name,
                wake_word: _,
                target_skill,
            }) => {
                let st = state.clone();
                tokio::spawn(async move {
                    handle_voice_command(
                        st,
                        device_id,
                        dialog_id,
                        text,
                        voiceprint_name,
                        target_skill,
                    )
                    .await;
                });
            }
            Ok(DriverEvent::InputProviderStatus {
                device_id,
                requested,
                active,
                detail,
            }) => {
                info!(
                    %device_id,
                    %requested,
                    %active,
                    %detail,
                    "speaker input provider status updated"
                );
                state
                    .devices
                    .set_live_input_provider(&device_id, active.clone(), detail.clone());
                let _ = state.sse_tx.send(SseEvent::InputProviderStatus {
                    device_id,
                    requested,
                    active,
                    detail,
                });
            }
            Ok(DriverEvent::AudioUplinkStart {
                device_id,
                stream_id,
                sample_rate,
                channels,
                format,
                s32_shift,
            }) => {
                info!(
                    %device_id,
                    stream_id,
                    sample_rate,
                    channels,
                    %format,
                    "speaker audio uplink started"
                );
                state.voice_engine.on_uplink_start(
                    device_id,
                    stream_id,
                    sample_rate,
                    channels,
                    format,
                    s32_shift,
                );
            }
            Ok(DriverEvent::AudioUplinkFrame {
                device_id,
                stream_id,
                payload,
            }) => {
                state
                    .voice_engine
                    .on_uplink_frame(&device_id, stream_id, &payload);
            }
            Ok(DriverEvent::AudioUplinkStop {
                device_id,
                stream_id,
            }) => {
                info!(%device_id, stream_id, "speaker audio uplink stopped");
                state.voice_engine.on_uplink_stop(&device_id, stream_id);
            }
            Ok(DriverEvent::PreemptEvent {
                device_id,
                stage,
                dialog_id,
                namespace,
                name,
                detail,
            }) => {
                info!(
                    %device_id,
                    %stage,
                    %dialog_id,
                    %namespace,
                    %name,
                    %detail,
                    "speaker preempt event"
                );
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
                warn!(dropped = n, "driver event loop lagged");
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

async fn handle_voice_command(
    state: AppState,
    device_id: String,
    dialog_id: String,
    text: String,
    voiceprint_name: String,
    target_skill: Option<String>,
) {
    let started = Instant::now();
    info!(%device_id, %dialog_id, %text, "routing voice command to skills");

    // Global built-in quiet/stop interception: immediately silence active music/TTS/factory audio
    // and revoke media focus + any active multi-turn voice session cleanly.
    if crate::skills::is_global_quiet_command(&text) {
        info!(%device_id, %dialog_id, %text, "handling global quiet/stop command in core");
        let driver = state.devices.get_driver(&device_id);
        state.voice_sessions.clear(&device_id, driver.clone()).await;
        if let Some(ref drv) = driver {
            let _ = drv.dialog_claimed(dialog_id.clone()).await;
        }
        state.playback.on_global_stop(&device_id, driver.clone()).await;
        if let Some(ref drv) = driver {
            let _ = drv.dialog_finished(dialog_id.clone(), true).await;
        }

        let elapsed_ms = started.elapsed().as_millis() as u64;
        let _ = state.sse_tx.send(SseEvent::VoiceActivity {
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

    let driver = state.devices.get_driver(&device_id);

    // Resolve active multi-turn voice session (if any):
    // - If an explicit target_skill was provided (e.g. dedicated wake word), use it.
    // - Else if an active session exists on this device AND no other skill has a concrete
    //   trigger matching `text`, route directly to the session's skill with `in_session = true`.
    // - If another skill DOES have a concrete trigger match, exit the active session so the
    //   user can seamlessly switch tasks (e.g. "播放本地音乐..." while in a chat session).
    let active_session_skill = state.voice_sessions.active_skill(&device_id);
    let (effective_target_skill, in_session) = if target_skill.is_some() {
        (target_skill, false)
    } else if let Some(ref sess_skill) = active_session_skill {
        if state
            .skills
            .has_specific_voice_match_excluding(&text, Some(sess_skill.as_str()))
            .await
        {
            info!(
                %device_id,
                session_skill = %sess_skill,
                %text,
                "explicit trigger from another skill preempted active voice session"
            );
            state.voice_sessions.clear(&device_id, driver.clone()).await;
            (None, false)
        } else {
            (Some(sess_skill.clone()), true)
        }
    } else {
        (None, false)
    };

    // Notify speaker early when a concrete skill trigger or active session matches (each platform
    // decides internally whether any edge preemption is needed; server stays vendor-agnostic).
    let claimed_early = if effective_target_skill.is_some()
        || state.skills.has_specific_voice_match(&text).await
    {
        if let Some(ref drv) = driver {
            let drv_clone = drv.clone();
            let dlg = dialog_id.clone();
            tokio::spawn(async move {
                let _ = drv_clone.dialog_claimed(dlg).await;
            });
            // Suspend background media immediately so LLM thinking / skill execution never collides with music.
            state
                .playback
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
        device_id: device_id.clone(),
        dialog_id: dialog_id.clone(),
        text: text.clone(),
        voiceprint_name: voiceprint_name.clone(),
        in_session,
    };

    let dispatched = state
        .skills
        .dispatch_voice(req, effective_target_skill.as_deref())
        .await;
    let (matched_skill, handled, reply, continue_session, session_timeout_secs) = match dispatched {
        Some((skill_id, resp)) => (
            Some(skill_id),
            resp.handled,
            resp.reply,
            resp.continue_session,
            resp.session_timeout_secs,
        ),
        None => (None, false, None, false, None),
    };

    // Update multi-turn voice session state BEFORE speaking so capture-all is already active
    // if the user interrupts or speaks immediately.
    let session_gen = if handled && continue_session {
        if let Some(ref skill_id) = matched_skill {
            let timeout = std::time::Duration::from_secs(
                session_timeout_secs.unwrap_or(60).clamp(5, 300),
            );
            Some(
                state
                    .voice_sessions
                    .activate(
                        device_id.clone(),
                        skill_id.clone(),
                        timeout,
                        driver.clone(),
                    )
                    .await,
            )
        } else {
            None
        }
    } else {
        if in_session || active_session_skill.is_some() {
            state.voice_sessions.clear(&device_id, driver.clone()).await;
        }
        None
    };

    if let Some(driver) = driver {
        if handled {
            if !claimed_early {
                let _ = driver.dialog_claimed(dialog_id.clone()).await;
                state
                    .playback
                    .begin_foreground_dialog(&device_id, dialog_id.clone(), false, Some(driver.clone()))
                    .await;
            }
            if let Some(reply_text) = reply.as_deref().filter(|s| !s.trim().is_empty()) {
                if let Err(err) = state
                    .arbiter
                    .submit(
                        driver.clone(),
                        AudioAction::Speak {
                            text: reply_text.to_string(),
                            dialog_id: Some(dialog_id.clone()),
                            interrupt_first: driver.mode() == DriverMode::Cloud,
                        },
                        priority::VOICE,
                        TriggerSource::Voice,
                        false,
                    )
                    .await
                {
                    warn!(%device_id, error = %err, "failed to speak skill reply");
                }
            }
            let _ = driver.dialog_finished(dialog_id.clone(), true).await;
            let should_reopen_mic = continue_session
                && session_gen
                    .map(|g| state.voice_sessions.is_generation_current(&device_id, g))
                    .unwrap_or(false);
            if should_reopen_mic {
                // Delay background media resume past the hands-free mic-open window (~6s).
                state.playback.end_foreground_dialog_with_delay(
                    &device_id,
                    &dialog_id,
                    Some(driver.clone()),
                    Some(std::time::Duration::from_secs(6)),
                );
                let drv_mic = driver.clone();
                let sessions = state.voice_sessions.clone();
                let dev_for_mic = device_id.clone();
                let expected_gen = session_gen.unwrap_or(0);
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    if sessions.is_generation_current(&dev_for_mic, expected_gen) {
                        if let Err(err) = drv_mic.reopen_mic().await {
                            warn!(device_id = %dev_for_mic, error = %err, "failed to reopen mic for multi-turn follow-up");
                        }
                    }
                });
            } else {
                state
                    .playback
                    .end_foreground_dialog(&device_id, &dialog_id, Some(driver.clone()));
            }
        } else {
            let _ = driver.dialog_finished(dialog_id.clone(), false).await;
            if driver.mode() == DriverMode::Cloud {
                state
                    .playback
                    .begin_cloud_factory_dialog(
                        &device_id,
                        dialog_id.clone(),
                        driver.clone(),
                        crate::playback::DEFAULT_CLOUD_FACTORY_DIALOG_WINDOW,
                    )
                    .await;
            } else if claimed_early {
                // Early-claimed utterance turned out unhandled -> hand back to factory dialog tracking
                state
                    .playback
                    .begin_foreground_dialog(&device_id, dialog_id.clone(), true, None)
                    .await;
            }
        }
        if dialog_id.starts_with("xv-") {
            let _ = driver
                .set_indicator(xa_protocol::IndicatorState::Idle)
                .await;
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let _ = state.sse_tx.send(SseEvent::VoiceActivity {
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

async fn run_trigger_sync_loop(
    state: AppState,
    mut sse_rx: broadcast::Receiver<SseEvent>,
) {
    loop {
        match sse_rx.recv().await {
            Ok(SseEvent::SkillStatus {
                skill_id,
                status,
                ..
            }) => {
                if status != "running" {
                    state
                        .voice_sessions
                        .clear_for_skill(&skill_id, &state.devices)
                        .await;
                }
                let (keywords, regex) = state.skills.collect_specific_preempt_triggers().await;
                let wake_routes = state.skills.collect_wake_word_routes().await;
                state.voice_engine.update_skill_wake_words(wake_routes);
                state.voice_engine.update_skill_hotwords(keywords.clone());
                for drv in state.devices.online_drivers() {
                    let kw = keywords.clone();
                    let re = regex.clone();
                    tokio::spawn(async move {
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
