mod agent_dist;
mod api;
mod audio_proxy;
mod config;
mod devices;
mod events;
mod log_hub;
mod playback;
mod skills;
mod speaker;
mod store;
mod voice_engine;
mod web;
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
use xa_skill_protocol::{priority, BackendKind, EventInvokeRequest, VoiceInvokeRequest};

use crate::api::{build_router, AppState};
use crate::config::{Cli, ServerConfig};
use crate::devices::SpeakerRegistry;
use crate::events::SseEvent;
use crate::log_hub::ServerLogHub;
use crate::playback::PlaybackCoordinator;
use crate::skills::SkillManager;
use crate::speaker::{AudioAction, SpeakerRuntime, TriggerSource};
use crate::store::PersistentStore;

#[tokio::main]
async fn main() -> Result<()> {
    let log_hub = ServerLogHub::new();
    let stdout_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let hub_filter = EnvFilter::new("info,xa_backend::cloud=debug,xa_server=debug");
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()));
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
    let speaker_runtime = Arc::new(SpeakerRuntime::with_playback(
        store.clone(),
        Some(playback.clone()),
    )?);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let state = AppState {
        audio_proxy: audio_proxy::AudioProxy::new(
            local_addr,
            std::env::var("XA_AUDIO_BASE_URL").ok(),
        )?,
        config: config.clone(),
        store: Arc::new(store),
        devices: devices.clone(),
        speaker_runtime: speaker_runtime.clone(),

        skills: skills.clone(),

        voice_engine: voice_engine.clone(),
        xiaomi_cloud: xiaomi_cloud.clone(),
        log_hub: log_hub.clone(),
        backend_event_tx,
        sse_tx: sse_tx.clone(),
        shutdown_rx: shutdown_rx.clone(),
    };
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

    info!("xa-server shutting down: stopping skills and device backends...");
    skills.shutdown_all().await;
    devices.shutdown_all();
    info!("xa-server stopped cleanly");
    Ok(())
}

async fn run_backend_event_loop(state: AppState, mut rx: broadcast::Receiver<BackendEvent>) {
    loop {
        match rx.recv().await {
            Ok(BackendEvent::Connected {
                device_id,
                info,
                source,
            }) => {
                let Some(backend) = state.devices.get_backend(&device_id) else {
                    continue;
                };
                if backend.mode() != source {
                    let _ = state.sse_tx.send(SseEvent::DeviceStatus {
                        device_id,
                        online: backend.is_online(),
                        playback_status: backend.playback_status(),
                    });
                    continue;
                }
                if source == BackendKind::Agent {
                    state.speaker_runtime.remove(&device_id).await;
                }
                info!(%device_id, model = %info.model, "speaker connected");
                let backend = state.devices.get_backend(&device_id);
                let status = backend
                    .as_ref()
                    .map(|d| d.playback_status())
                    .unwrap_or(PlaybackStatus::Idle);
                let _ = state.sse_tx.send(SseEvent::DeviceStatus {
                    device_id: device_id.clone(),
                    online: state
                        .devices
                        .get_backend(&device_id)
                        .is_some_and(|d| d.is_online()),
                    playback_status: status,
                });
                if let Some(drv) = backend {
                    let skills = state.skills.clone();
                    let saved_provider = state.devices.get_input_provider(&device_id);
                    tokio::spawn(async move {
                        if drv.mode() == BackendKind::Agent {
                            if let Err(err) = drv.activate().await {
                                tracing::warn!(%device_id,%err,"agent activation failed");
                                return;
                            }
                        }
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
            Ok(BackendEvent::Disconnected { device_id }) => {
                if state
                    .devices
                    .get_backend(&device_id)
                    .is_some_and(|d| d.mode() != BackendKind::Agent || d.is_online())
                {
                    continue;
                }
                info!(%device_id, "speaker offline");
                state.speaker_runtime.remove(&device_id).await;
                state.voice_engine.on_device_disconnected(&device_id);
                let _ = state.sse_tx.send(SseEvent::DeviceStatus {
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
                    continue;
                }
                let _ = state.sse_tx.send(SseEvent::DeviceStatus {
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
                wake_word: _,
                target_skill,
            }) => {
                let st = state.clone();
                let speaker = state.speaker_runtime.speaker(&device_id);
                speaker
                    .turn(
                        crate::skills::is_global_quiet_command(&text),
                        Box::pin(async move {
                            handle_voice_command(
                                st,
                                device_id,
                                dialog_id,
                                text,
                                voiceprint_name,
                                target_skill,
                            )
                            .await;
                        }),
                    )
                    .await;
            }
            Ok(BackendEvent::InputProviderStatus {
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
            Ok(BackendEvent::AudioUplinkStart {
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
            Ok(BackendEvent::AudioUplinkFrame {
                device_id,
                stream_id,
                payload,
            }) => {
                state
                    .voice_engine
                    .on_uplink_frame(&device_id, stream_id, &payload);
            }
            Ok(BackendEvent::AudioUplinkStop {
                device_id,
                stream_id,
            }) => {
                info!(%device_id, stream_id, "speaker audio uplink stopped");
                state.voice_engine.on_uplink_stop(&device_id, stream_id);
            }
            Ok(BackendEvent::PreemptEvent {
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
                warn!(dropped = n, "backend event loop lagged");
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
    let speaker = state.speaker_runtime.speaker(&device_id);
    let playback = state.speaker_runtime.focus(&device_id);
    let sessions = speaker.conversation.clone();
    let started = Instant::now();
    info!(%device_id, %dialog_id, %text, "routing voice command to skills");

    // Global built-in quiet/stop interception: immediately silence active music/TTS/factory audio
    // and revoke media focus + any active multi-turn voice session cleanly.
    if crate::skills::is_global_quiet_command(&text) {
        info!(%device_id, %dialog_id, %text, "handling global quiet/stop command in core");
        let backend = state.devices.get_backend(&device_id);
        sessions.clear(&device_id, backend.clone()).await;
        if let Some(ref drv) = backend {
            let _ = drv.dialog_claimed(dialog_id.clone()).await;
        }
        playback.on_global_stop(&device_id, backend.clone()).await;
        if let Some(ref drv) = backend {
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

    let backend = state.devices.get_backend(&device_id);

    // Resolve active multi-turn voice session (if any):
    // - If an explicit target_skill was provided (e.g. dedicated wake word), use it.
    // - Else if an active session exists on this device AND no other skill has a concrete
    //   trigger matching `text`, route directly to the session's skill with `in_session = true`.
    // - If another skill DOES have a concrete trigger match, exit the active session so the
    //   user can seamlessly switch tasks (e.g. "播放本地音乐..." while in a chat session).
    let active_session_skill = sessions.active_skill(&device_id);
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
            sessions.clear(&device_id, backend.clone()).await;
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
        if let Some(ref drv) = backend {
            let drv_clone = drv.clone();
            let dlg = dialog_id.clone();
            tokio::spawn(async move {
                let _ = drv_clone.dialog_claimed(dlg).await;
            });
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
    let (matched_skill, response) = dispatched
        .map(|(id, response)| (Some(id), response))
        .unwrap_or_default();
    let xa_skill_protocol::VoiceInvokeResponse {
        handled,
        mut reply,
        reply_audio,
        continue_session,
        session_timeout_secs,
        actions,
    } = response;
    let mixed = !actions.is_empty() && (reply.is_some() || reply_audio.is_some());
    let (audio, _lease) = match reply_audio {
        Some(clip) if handled && !mixed => match state.audio_proxy.register(clip) {
            Ok((url, lease)) => (
                Some(AudioAction::DialogAudio {
                    url,
                    dialog_id: dialog_id.clone(),
                }),
                lease,
            ),
            Err(err) => {
                warn!(%device_id,%err,"invalid skill audio");
                (None, None)
            }
        },
        _ => (None, None),
    };
    let idle_timeout = Duration::from_secs(session_timeout_secs.unwrap_or(60).clamp(5, 300));
    // Keep capture active while playing, with a bounded fallback if the turn is abandoned.
    let timeout = idle_timeout + Duration::from_secs(330);
    // Update multi-turn voice session state BEFORE speaking so capture-all is already active
    // if the user interrupts or speaks immediately.
    let session_gen = if handled && continue_session {
        if let Some(ref skill_id) = matched_skill {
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
            sessions.clear(&device_id, backend.clone()).await;
        }
        None
    };

    if let Some(backend) = backend {
        if handled {
            if !claimed_early {
                let _ = backend.dialog_claimed(dialog_id.clone()).await;
                playback
                    .begin_foreground_dialog(
                        &device_id,
                        dialog_id.clone(),
                        false,
                        Some(backend.clone()),
                    )
                    .await;
            }

            let action = audio.or_else(|| {
                reply
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|text| AudioAction::Speak {
                        text: text.to_owned(),
                        dialog_id: Some(dialog_id.clone()),
                        interrupt_first: backend.mode() == BackendKind::Cloud,
                    })
            });
            let mut reply_ok = action.is_some();
            if !actions.is_empty() {
                if mixed {
                    reply_ok = false;
                    warn!(%device_id,"actions cannot be combined with reply or reply_audio");
                } else {
                    let transcript = actions
                        .iter()
                        .filter_map(|a| match a {
                            xa_skill_protocol::VoiceAction::Speak { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    let has_output = actions.iter().any(|a| {
                        matches!(
                            a,
                            xa_skill_protocol::VoiceAction::Audio { .. }
                                | xa_skill_protocol::VoiceAction::Speak { .. }
                        )
                    });
                    let result = state
                        .speaker_runtime
                        .deliver_sequence(backend.clone(), &dialog_id, actions, &state.audio_proxy)
                        .await;
                    reply_ok = result.is_ok() && has_output;
                    if let Err(err) = result {
                        warn!(%device_id,%err,"voice action sequence failed");
                    } else if !transcript.is_empty() {
                        reply = Some(transcript);
                    }
                }
            } else if let Some(action) = action {
                if let Err(err) = state
                    .speaker_runtime
                    .submit(
                        backend.clone(),
                        action,
                        priority::VOICE,
                        TriggerSource::Voice,
                        false,
                    )
                    .await
                {
                    warn!(%device_id, error = %err, "failed to deliver skill reply");
                    reply_ok = false;
                }
            }
            drop(_lease);
            if !reply_ok
                && session_gen.is_some_and(|g| sessions.is_generation_current(&device_id, g))
            {
                sessions.clear(&device_id, Some(backend.clone())).await;
            }
            if let (true, Some(generation)) = (reply_ok, session_gen) {
                sessions.finish_audio_reply(&device_id, generation, idle_timeout, backend.clone());
            }
            let _ = backend.dialog_finished(dialog_id.clone(), true).await;
            let should_reopen_mic = reply_ok
                && continue_session
                && backend
                    .device_info()
                    .is_some_and(|i| i.speaker_caps.reopen_mic && i.mic_muted != Some(true))
                && session_gen
                    .map(|g| sessions.is_generation_current(&device_id, g))
                    .unwrap_or(false);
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
                            warn!(device_id = %dev_for_mic, error = %err, "failed to reopen mic for multi-turn follow-up");
                        }
                    }
                }
            } else {
                playback.end_foreground_dialog(&device_id, &dialog_id, Some(backend.clone()));
            }
        } else {
            let _ = backend.dialog_finished(dialog_id.clone(), false).await;
            if backend.mode() == BackendKind::Cloud {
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

async fn run_trigger_sync_loop(state: AppState, mut sse_rx: broadcast::Receiver<SseEvent>) {
    loop {
        match sse_rx.recv().await {
            Ok(SseEvent::SkillStatus {
                skill_id, status, ..
            }) => {
                if status != "running" {
                    state
                        .speaker_runtime
                        .clear_for_skill(&skill_id, &state.devices)
                        .await;
                }
                let (keywords, regex) = state.skills.collect_specific_preempt_triggers().await;
                let wake_routes = state.skills.collect_wake_word_routes().await;
                state.voice_engine.update_skill_wake_words(wake_routes);
                state.voice_engine.update_skill_hotwords(keywords.clone());
                for drv in state.devices.online_backends() {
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
