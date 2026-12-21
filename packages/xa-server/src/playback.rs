use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{oneshot, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};
use xa_agent_protocol::{
    InterruptMode, PlaybackAction, PlaybackEvent, PlaybackStatus, RoutingMeta,
};
use xa_backend::{PlayUrlCmd, RealtimeAudioEndpoint, SpeakerBackend};
use xa_skill_protocol::{
    priority, ActiveMediaSummary, FocusLossReason, MediaEventKind, MediaEventRequest,
};

/// Default silence grace window after `Dialog.Finish` before requesting background media resume.
pub const DEFAULT_CONTINUOUS_GRACE: Duration = Duration::from_millis(2_500);
/// Extra margin added to `duration_sec` for the server-side EOF watchdog.
pub const WATCHDOG_EXTRA: Duration = Duration::from_secs(2);
/// Ignore hardware `PlaybackEvent::Finished` glitches during URL load/buffering startup.
const STARTUP_EOF_GRACE: Duration = Duration::from_secs(3);
/// Fallback resume delay if wake-up stops media prematurely but no ASR dialog follows (false wake).
const PREMATURE_EOF_FALLBACK: Duration = Duration::from_secs(10);
/// Fallback window in Cloud mode (no `Dialog.Finish` hook) to wait for a factory Q&A TTS.
pub const DEFAULT_CLOUD_FACTORY_DIALOG_WINDOW: Duration = Duration::from_secs(6);

/// Targeted media event delivery sink (implemented by `SkillManager` in production and mocked in tests).
#[async_trait]
pub trait MediaEventSink: Send + Sync {
    async fn send_media_event(&self, skill_id: &str, event: MediaEventRequest);
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MediaOwner {
    None,
    Skill {
        skill_id: String,
        session_id: String,
        title: String,
        duration_sec: Option<u64>,
        resumable: bool,
        position_ms: u64,
        playing_since: Option<Instant>,
        watchdog_remaining: Option<Duration>,
    },
    Factory,
}

impl MediaOwner {
    fn resume_request(&self, device_id: &str) -> Option<(String, MediaEventRequest)> {
        let Self::Skill {
            skill_id,
            session_id,
            resumable: true,
            position_ms,
            ..
        } = self
        else {
            return None;
        };
        Some((
            skill_id.clone(),
            MediaEventRequest {
                device_id: device_id.to_owned(),
                session_id: session_id.clone(),
                kind: MediaEventKind::ResumeRequested {
                    position_ms: (*position_ms > 0).then_some(*position_ms),
                },
            },
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaState {
    Idle,
    Playing,
    Starting,
    AwaitingNextTrack,
    PausedByUser,
    Suspended(SuspendReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuspendReason {
    Dialog,
    Announcement,
    PcmStream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogStage {
    Active,
    TtsTail,
    Grace,
}

#[derive(Debug)]
enum ForegroundState {
    None,
    Dialog {
        dialog_id: String,
        is_factory: bool,
        stage: DialogStage,
        factory_media_started: bool,
        // Dropping this sender cancels the wait on stop, disconnect or preemption.
        audio_reply: Option<oneshot::Sender<()>>,
        // Dropping this sender cancels an active server-pushed PCM reply.
        pcm_cancel: Option<oneshot::Sender<()>>,
    },
    Announcement {
        seq: u64,
        wait_for_eof: bool,
    },
    PcmStream {
        stream_id: u32,
    },
    Realtime {
        session_id: String,
    },
}

// Keep the originating turn with the track, including events arriving after the HTTP response.
struct MediaLog {
    fields: xa_log::Fields,
    requested: Instant,
    reported_playing: bool,
    early_finish: bool,
}

impl MediaLog {
    fn observe(&mut self, status: PlaybackStatus, event: PlaybackEvent, startup: bool) {
        let elapsed_ms = self.requested.elapsed().as_millis() as u64;
        if event == PlaybackEvent::Finished && startup && !self.early_finish {
            self.early_finish = true;
            xa_log::with_fields(self.fields.clone(), || {
                warn!(
                    event_name = "media.early_finish",
                    elapsed_ms,
                    reported_playing = self.reported_playing,
                    "启动阶段收到播放结束信号，暂不切歌"
                );
            });
        } else if event != PlaybackEvent::Finished
            && status == PlaybackStatus::Playing
            && (!self.reported_playing || self.early_finish)
        {
            self.reported_playing = true;
            self.early_finish = false;
            xa_log::with_fields(self.fields.clone(), || {
                info!(event_name = "media.started", elapsed_ms, "音箱上报正在播放");
            });
        }
    }
}

struct DevicePlaybackState {
    media_log: Option<MediaLog>,
    media_lease: Option<crate::audio_proxy::Lease>,
    owner: MediaOwner,
    media_state: MediaState,
    foreground: ForegroundState,
    playback_id: Option<String>,
    clip_lease: Option<crate::audio_proxy::Lease>,
    track_started: Instant,
    timer_gen: u64,
    watchdog_task: Option<JoinHandle<()>>,
    grace_task: Option<JoinHandle<()>>,
    cloud_resume_task: Option<JoinHandle<()>>,
    pending_announcements: usize,
    dialog_idle_notify: Arc<Notify>,
}

impl DevicePlaybackState {
    fn new() -> Self {
        Self {
            media_log: None,
            media_lease: None,
            owner: MediaOwner::None,
            media_state: MediaState::Idle,
            foreground: ForegroundState::None,
            playback_id: None,
            clip_lease: None,
            track_started: Instant::now(),
            timer_gen: 0,
            watchdog_task: None,
            grace_task: None,
            cloud_resume_task: None,
            pending_announcements: 0,
            dialog_idle_notify: Arc::new(Notify::new()),
        }
    }

    fn next_gen(&mut self) -> u64 {
        self.timer_gen = self.timer_gen.wrapping_add(1);
        self.timer_gen
    }

    fn abort_watchdog(&mut self) {
        if let Some(h) = self.watchdog_task.take() {
            h.abort();
        }
    }

    fn abort_grace(&mut self) {
        if let Some(h) = self.grace_task.take() {
            h.abort();
        }
    }

    fn abort_cloud_resume(&mut self) {
        if let Some(h) = self.cloud_resume_task.take() {
            h.abort();
        }
    }

    fn abort_all_timers(&mut self) {
        self.abort_watchdog();
        self.abort_grace();
        self.abort_cloud_resume();
    }

    /// Freezes elapsed playback progress & remaining EOF watchdog duration when leaving `Playing`.
    fn freeze_progress(&mut self) {
        self.abort_watchdog();
        if let MediaOwner::Skill {
            position_ms,
            playing_since,
            watchdog_remaining,
            ..
        } = &mut self.owner
        {
            if let Some(started) = playing_since.take() {
                let elapsed = started.elapsed();
                *position_ms = position_ms.saturating_add(elapsed.as_millis() as u64);
                if let Some(rem) = watchdog_remaining.as_mut() {
                    *rem = rem.saturating_sub(elapsed);
                }
            }
        }
    }

    fn summary(&self) -> Option<ActiveMediaSummary> {
        let state_str = match self.media_state {
            MediaState::Idle => "idle",
            MediaState::Starting => "starting",
            MediaState::AwaitingNextTrack => "awaiting_next_track",
            MediaState::Playing => "playing",
            MediaState::PausedByUser => "paused_by_user",
            MediaState::Suspended(_) => "suspended",
        };
        match &self.owner {
            MediaOwner::None => None,
            MediaOwner::Skill {
                skill_id,
                title,
                resumable,
                ..
            } => Some(ActiveMediaSummary {
                owner_kind: "skill".to_string(),
                owner_id: Some(skill_id.clone()),
                title: title.clone(),
                state: state_str.to_string(),
                resumable: *resumable,
            }),
            MediaOwner::Factory => Some(ActiveMediaSummary {
                owner_kind: "factory".to_string(),
                owner_id: None,
                title: String::new(),
                state: state_str.to_string(),
                resumable: true,
            }),
        }
    }
}

/// Business-agnostic per-device 2-channel Audio Focus coordinator.
///
/// Manages:
/// - Background **Media Channel**: at most 1 active owner (`skill:<id>` or `factory`).
/// - Foreground **Transient Channel**: dialogs (single/multi-turn), proactive announcements,
///   transient URL audio, and PCM streams.
/// - Generic server-side EOF watchdog (whenever a skill supplies `duration_sec > 0`).
pub struct PlaybackCoordinator {
    state: Mutex<Option<DevicePlaybackState>>,
    sink: Arc<dyn MediaEventSink>,

    next_announcement_seq: AtomicU64,
    continuous_grace: Duration,
    resume_after_interrupt: AtomicBool,
}

#[derive(Clone)]
enum PlaybackBackend {
    Device(Arc<dyn SpeakerBackend>),
    Realtime(Arc<dyn RealtimeAudioEndpoint>),
}

impl PlaybackBackend {
    async fn playback_ctrl(&self, action: PlaybackAction) -> xa_backend::BackendResult<()> {
        match self {
            Self::Device(backend) => backend.playback_ctrl(action).await,
            Self::Realtime(endpoint) => endpoint.playback_ctrl(action).await,
        }
    }
}

impl PlaybackCoordinator {
    pub fn new(sink: Arc<dyn MediaEventSink>) -> Arc<Self> {
        Self::with_grace(sink, DEFAULT_CONTINUOUS_GRACE)
    }

    pub fn with_grace(sink: Arc<dyn MediaEventSink>, continuous_grace: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(None),
            sink,

            next_announcement_seq: AtomicU64::new(1),
            continuous_grace,
            resume_after_interrupt: AtomicBool::new(true),
        })
    }

    pub fn for_speaker(&self) -> Arc<Self> {
        let local = Self::with_grace(self.sink.clone(), self.continuous_grace);
        local.set_resume_after_interrupt(self.resume_after_interrupt());
        local
    }

    pub fn set_resume_after_interrupt(&self, enabled: bool) {
        self.resume_after_interrupt
            .store(enabled, Ordering::Release);
    }

    pub fn resume_after_interrupt(&self) -> bool {
        self.resume_after_interrupt.load(Ordering::Acquire)
    }

    pub fn active_media_summary(&self, _device_id: &str) -> Option<ActiveMediaSummary> {
        let map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        map.as_ref().and_then(|d| d.summary())
    }

    pub fn accepts_event(&self, _device: &str, id: Option<&str>) -> bool {
        let map = self.state.lock().unwrap();
        let Some(dev) = map.as_ref() else {
            return id.is_none();
        };
        if dev.clip_lease.is_some() {
            return id.is_some() && id == dev.playback_id.as_deref();
        }
        match &dev.foreground {
            ForegroundState::Dialog {
                audio_reply,
                pcm_cancel,
                ..
            } if audio_reply.is_some() || pcm_cancel.is_some() => {
                id.is_some() && id == dev.playback_id.as_deref()
            }
            _ => id.is_none() || id == dev.playback_id.as_deref(),
        }
    }

    pub fn busy(&self, _id: &str) -> bool {
        self.state.lock().unwrap().as_ref().is_some_and(|d| {
            matches!(
                d.foreground,
                ForegroundState::Dialog {
                    stage: DialogStage::Active | DialogStage::TtsTail,
                    ..
                } | ForegroundState::Announcement { .. }
                    | ForegroundState::PcmStream { .. }
                    | ForegroundState::Realtime { .. }
            )
        })
    }

    /// True when any foreground audio owner is present, including a dialog in
    /// its post-finish grace/estimate window whose TTS tail may still be playing.
    pub fn foreground_active(&self, _id: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|d| !matches!(d.foreground, ForegroundState::None))
    }

    pub fn start_clip(&self, id: String, lease: Option<crate::audio_proxy::Lease>) {
        let mut state = self.state.lock().unwrap();
        let dev = state.get_or_insert_with(DevicePlaybackState::new);
        dev.playback_id = Some(id);
        dev.clip_lease = lease;
    }

    pub fn cancel_clip(&self, id: &str) {
        if let Some(dev) = self
            .state
            .lock()
            .unwrap()
            .as_mut()
            .filter(|d| d.playback_id.as_deref() == Some(id))
        {
            dev.clip_lease = None;
            dev.playback_id = None;
        }
    }

    pub fn media_ticket(&self) -> u64 {
        self.state
            .lock()
            .unwrap()
            .as_ref()
            .map(|d| d.timer_gen)
            .unwrap_or_default()
    }
    pub fn release_if_current(&self, owner: &str, session: &str, ticket: u64) {
        let mut state = self.state.lock().unwrap();
        let Some(dev) = state.as_mut() else { return };
        if dev.timer_gen == ticket
            && matches!(&dev.owner,MediaOwner::Skill{skill_id,session_id,..} if skill_id==owner && session_id==session)
        {
            dev.abort_watchdog();
            dev.next_gen();
            dev.media_state = MediaState::Idle;
            dev.media_lease = None;
            dev.media_log = None;
            dev.owner = MediaOwner::None;
            dev.playback_id = None;
        }
    }

    #[cfg(test)]
    async fn play_media(
        self: &Arc<Self>,
        skill_id: &str,
        backend: Arc<dyn SpeakerBackend>,
        req: CoreMediaPlayRequest,
    ) -> Result<CoreMediaPlayOutcome, String> {
        self.play_bound(
            skill_id,
            backend,
            req,
            format!("ms-{}", uuid::Uuid::new_v4()),
            None,
            None,
        )
        .await
    }

    pub async fn play_bound(
        self: &Arc<Self>,
        skill_id: &str,
        backend: Arc<dyn SpeakerBackend>,
        req: CoreMediaPlayRequest,
        reserved_id: String,
        ticket: Option<u64>,
        lease: Option<crate::audio_proxy::Lease>,
    ) -> Result<CoreMediaPlayOutcome, String> {
        let device_id = backend.device_id().to_string();
        let playback_id = format!("track-{}", uuid::Uuid::new_v4());
        let initial_pos_ms = req.seek_ms.unwrap_or(0);
        let watchdog_remaining = req.duration_sec.filter(|&d| d > 0).map(|d| {
            Duration::from_secs(d)
                .saturating_sub(Duration::from_millis(initial_pos_ms))
                .saturating_add(WATCHDOG_EXTRA)
        });

        let (session_id, revoked_event, watchdog_gen, log_fields) = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map.get_or_insert_with(DevicePlaybackState::new);

            // Validate existing session_id if supplied (prevents track-advance races).
            let (sid, revoked) = if let Some(req_sid) = req.session_id.as_deref() {
                let matches = matches!(
                    &dev.owner,
                    MediaOwner::Skill {
                        skill_id: cur_skill,
                        session_id: cur_sid,
                        ..
                    } if cur_skill == skill_id && cur_sid == req_sid
                );
                if !matches || ticket.is_some_and(|expected| expected != dev.timer_gen) {
                    info!(event_name="media.rejected",%device_id,%skill_id,media_session_id=%req_sid,
                        title=%req.title,reason="stale_session","媒体会话已失效，未播放");
                    return Ok(CoreMediaPlayOutcome {
                        accepted: false,
                        session_id: Some(req_sid.to_string()),
                        skipped_reason: Some("stale_session".to_string()),
                    });
                }
                (req_sid.to_string(), None)
            } else {
                let new_sid = reserved_id;
                let revoked = match &dev.owner {
                    MediaOwner::Skill {
                        skill_id: old_skill,
                        session_id: old_sid,
                        ..
                    } if old_skill != skill_id => Some((
                        old_skill.clone(),
                        MediaEventRequest {
                            device_id: device_id.clone(),
                            session_id: old_sid.clone(),
                            kind: MediaEventKind::FocusLost {
                                reason: FocusLossReason::ReplacedBySkill(skill_id.to_string()),
                            },
                        },
                    )),
                    _ => None,
                };
                (new_sid, revoked)
            };

            dev.abort_all_timers();
            if matches!(
                dev.foreground,
                ForegroundState::Dialog {
                    stage: DialogStage::TtsTail | DialogStage::Grace,
                    ..
                }
            ) {
                dev.foreground = ForegroundState::None;
                dev.dialog_idle_notify.notify_waiters();
            }

            dev.owner = MediaOwner::Skill {
                skill_id: skill_id.to_string(),
                session_id: sid.clone(),
                title: req.title.clone(),
                duration_sec: req.duration_sec,
                resumable: req.resumable,
                position_ms: initial_pos_ms,
                playing_since: Some(Instant::now()),
                watchdog_remaining,
            };
            let mut fields = xa_log::current();
            for (key, value) in [
                ("device_id", device_id.as_str()),
                ("skill_id", skill_id),
                ("backend", backend.mode().as_str()),
                ("playback_id", playback_id.as_str()),
                ("media_session_id", sid.as_str()),
                ("title", req.title.as_str()),
            ] {
                fields.insert(key.into(), value.into());
            }
            fields.insert("duration_sec".into(), req.duration_sec.into());
            fields.insert("seek_ms".into(), req.seek_ms.into());
            dev.media_log = Some(MediaLog {
                fields: fields.clone(),
                requested: Instant::now(),
                reported_playing: false,
                early_finish: false,
            });
            dev.media_lease = lease;
            dev.media_state = MediaState::Starting;
            dev.clip_lease = None;
            dev.playback_id = Some(playback_id.clone());
            let gen = dev.next_gen();

            (sid, revoked, gen, fields)
        };

        if let Some((old_skill, ev)) = revoked_event {
            info!(
                %device_id,
                old_skill = %old_skill,
                new_skill = %skill_id,
                "media focus transferred between skills"
            );
            self.sink.send_media_event(&old_skill, ev).await;
        }

        if !self.accepts_event(&device_id, Some(&playback_id)) {
            return Err("superseded playback".into());
        }
        xa_log::with_fields(log_fields.clone(), || {
            info!(event_name="media.requested",url=%req.url,resumable=req.resumable,"请求播放媒体");
        });
        // Dispatch actual audio URL to the speaker backend.
        if let Err(err) = backend
            .play_url(PlayUrlCmd {
                url: req.url,
                meta: RoutingMeta {
                    dialog_id: req.dialog_id,
                    playback_id: Some(playback_id.clone()),
                    priority: priority::MUSIC,
                },
                interrupt_first: true,
                seek_ms: req.seek_ms,
            })
            .await
        {
            xa_log::with_fields(
                log_fields.clone(),
                || warn!(event_name="media.command_failed",error=%err,"音箱播放指令执行失败"),
            );
            let mut map = self.state.lock().unwrap();
            if let Some(d) = map
                .as_mut()
                .filter(|d| d.playback_id.as_ref() == Some(&playback_id))
            {
                d.media_state = MediaState::Idle;
                d.media_lease = None;
                d.owner = MediaOwner::None;
                d.playback_id = None;
            }
            return Err(err.to_string());
        }
        {
            let mut map = self.state.lock().unwrap();
            let Some(d) = map.as_mut().filter(|d| {
                d.timer_gen == watchdog_gen && d.playback_id.as_ref() == Some(&playback_id)
            }) else {
                return Err("superseded playback".into());
            };
            d.media_state = MediaState::Playing;
            d.track_started = Instant::now();
            if let MediaOwner::Skill { playing_since, .. } = &mut d.owner {
                *playing_since = Some(d.track_started)
            }
        }

        if let Some(wait_dur) = watchdog_remaining {
            self.arm_watchdog(&device_id, &session_id, skill_id, watchdog_gen, wait_dur);
        }

        xa_log::with_fields(log_fields, || {
            info!(event_name = "media.ack", "音箱已接受播放请求")
        });

        Ok(CoreMediaPlayOutcome {
            accepted: true,
            session_id: Some(session_id),
            skipped_reason: None,
        })
    }

    /// Marks the current media as explicitly paused by the user (never auto-resumed).
    pub fn user_pause(&self, device_id: &str) {
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dev) = map.as_mut() {
            if matches!(
                dev.media_state,
                MediaState::Playing | MediaState::Suspended(_)
            ) {
                dev.freeze_progress();
                dev.abort_grace();
                dev.abort_cloud_resume();
                dev.next_gen();
                dev.media_state = MediaState::PausedByUser;
                info!(%device_id, "media marked PausedByUser");
            }
        }
    }

    /// The Web control can pause native media already playing before focus was observed.
    /// Only use after pausing confirmed hardware playback; never infer an owner from idle/paused telemetry.
    pub fn user_pause_untracked_native(&self, device_id: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dev = state.get_or_insert_with(DevicePlaybackState::new);
        if matches!(dev.owner, MediaOwner::None) && matches!(dev.foreground, ForegroundState::None)
        {
            dev.owner = MediaOwner::Factory;
            dev.media_state = MediaState::PausedByUser;
        }
        drop(state);
        self.user_pause(device_id);
    }

    /// Marks a user-paused media session as playing again and re-arms the EOF watchdog if applicable.
    pub fn user_resume(self: &Arc<Self>, device_id: &str) {
        let arm_info = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.as_mut() else {
                return;
            };
            if !matches!(
                dev.media_state,
                MediaState::PausedByUser | MediaState::Suspended(_)
            ) {
                return;
            }
            dev.media_state = MediaState::Playing;
            let gen = dev.next_gen();
            if let MediaOwner::Skill {
                skill_id,
                session_id,
                playing_since,
                watchdog_remaining,
                ..
            } = &mut dev.owner
            {
                *playing_since = Some(Instant::now());
                watchdog_remaining.map(|rem| (session_id.clone(), skill_id.clone(), gen, rem))
            } else {
                None
            }
        };

        if let Some((sid, skill_id, gen, rem)) = arm_info {
            self.arm_watchdog(device_id, &sid, &skill_id, gen, rem);
        }
    }

    /// The player's current URL may be a short reply. Ask the media owner
    /// to restore the original stream and position instead of replaying it.
    pub async fn request_skill_resume(&self, device_id: &str) -> bool {
        let (skill, event) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = state.as_mut() else {
                return false;
            };
            if !matches!(
                dev.media_state,
                MediaState::PausedByUser | MediaState::Suspended(_)
            ) {
                return false;
            }
            let Some(request) = dev.owner.resume_request(device_id) else {
                return false;
            };
            // Avoid a second automatic or manual resume while the callback is pending.
            dev.media_state = MediaState::Starting;
            request
        };
        self.sink.send_media_event(&skill, event).await;
        true
    }

    /// Enters a foreground dialog and suspends background playback.
    pub async fn begin_foreground_dialog(
        &self,
        device_id: &str,
        dialog_id: String,
        is_factory: bool,
        backend: Option<Arc<dyn SpeakerBackend>>,
    ) {
        let should_pause_backend = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map.get_or_insert_with(DevicePlaybackState::new);

            dev.abort_grace();
            dev.abort_cloud_resume();
            dev.next_gen();

            let mut pause_drv = false;
            if dev.media_state == MediaState::Playing {
                dev.freeze_progress();
                dev.media_state = MediaState::Suspended(SuspendReason::Dialog);
                // For local skill dialogs (e.g. LLM thinking), explicitly pause background audio
                // right away; for factory dialogs, Xiaomi firmware already ducks/pauses audio.
                if !is_factory {
                    pause_drv = true;
                }
            }

            dev.clip_lease = None;
            dev.foreground = ForegroundState::Dialog {
                dialog_id: dialog_id.clone(),
                is_factory,
                stage: DialogStage::Active,
                factory_media_started: false,
                audio_reply: None,
                pcm_cancel: None,
            };
            pause_drv
        };

        debug!(%device_id, %dialog_id, is_factory, should_pause_backend, "foreground dialog started");

        if should_pause_backend {
            if let Some(drv) = backend {
                if let Err(err) = drv.playback_ctrl(PlaybackAction::Pause).await {
                    debug!(%device_id, error = %err, "pause before local dialog failed");
                }
            }
        }
    }

    /// Enters a realtime audio session foreground ownership and suspends background media.
    pub async fn begin_realtime_session(
        &self,
        device_id: &str,
        session_id: String,
        backend: Option<Arc<dyn RealtimeAudioEndpoint>>,
    ) {
        let should_pause_backend = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map.get_or_insert_with(DevicePlaybackState::new);
            dev.abort_grace();
            dev.abort_cloud_resume();
            dev.next_gen();
            let mut pause_drv = false;
            if dev.media_state == MediaState::Playing {
                dev.freeze_progress();
                dev.media_state = MediaState::Suspended(SuspendReason::Dialog);
                pause_drv = true;
            }
            dev.clip_lease = None;
            dev.foreground = ForegroundState::Realtime { session_id };
            pause_drv
        };
        if should_pause_backend {
            if let Some(drv) = backend {
                if let Err(err) = drv.playback_ctrl(PlaybackAction::Pause).await {
                    debug!(%device_id, error = %err, "pause before realtime session failed");
                }
            }
        }
    }

    /// Releases realtime session ownership and resumes suspended background media
    /// after the continuous grace window.
    pub fn end_realtime_session(
        self: &Arc<Self>,
        device_id: &str,
        session_id: &str,
        backend: Option<Arc<dyn RealtimeAudioEndpoint>>,
    ) {
        let schedule_grace_gen = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.as_mut() else {
                return;
            };
            if !matches!(
                &dev.foreground,
                ForegroundState::Realtime { session_id: current } if current == session_id
            ) {
                return;
            }
            dev.foreground = ForegroundState::None;
            dev.dialog_idle_notify.notify_waiters();
            if dev.pending_announcements > 0
                || !matches!(dev.media_state, MediaState::Suspended(_))
            {
                None
            } else {
                dev.abort_grace();
                Some(dev.next_gen())
            }
        };

        let Some(gen) = schedule_grace_gen else {
            return;
        };
        let coord = self.clone();
        let dev_id = device_id.to_string();
        let grace = self.continuous_grace;
        let handle = tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            coord
                .on_grace_expired(&dev_id, gen, backend.map(PlaybackBackend::Realtime))
                .await;
        });
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dev) = map.as_mut() {
            if dev.timer_gen == gen {
                dev.grace_task = Some(handle);
            } else {
                handle.abort();
            }
        } else {
            handle.abort();
        }
    }

    /// Register before sending PlayUrl so even EOF arriving before the ACK is retained.
    pub fn watch_dialog_audio(
        &self,
        _device_id: &str,
        dialog_id: &str,
        playback_id: String,
    ) -> Option<oneshot::Receiver<()>> {
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dev = map.as_mut()?;
        match &mut dev.foreground {
            ForegroundState::Dialog {
                dialog_id: current,
                is_factory: false,
                stage: DialogStage::Active,
                audio_reply,
                ..
            } if current == dialog_id => {
                let (tx, rx) = oneshot::channel();
                dev.clip_lease = None;
                dev.playback_id = Some(playback_id);
                *audio_reply = Some(tx);
                Some(rx)
            }
            _ => None,
        }
    }

    /// Register a server-pushed PCM reply for the active dialog. Dropping the
    /// returned cancellation sender (on preemption, stop or disconnect) cancels the
    /// PCM writer loop and sends `StreamCancel` to the speaker.
    pub fn watch_dialog_pcm(
        &self,
        _device_id: &str,
        dialog_id: &str,
        playback_id: String,
    ) -> Option<oneshot::Receiver<()>> {
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let dev = map.as_mut()?;
        match &mut dev.foreground {
            ForegroundState::Dialog {
                dialog_id: current,
                is_factory: false,
                stage: DialogStage::Active,
                pcm_cancel,
                ..
            } if current == dialog_id => {
                let (tx, rx) = oneshot::channel();
                dev.clip_lease = None;
                dev.playback_id = Some(playback_id);
                *pcm_cancel = Some(tx);
                Some(rx)
            }
            _ => None,
        }
    }

    pub fn clear_dialog_pcm(&self, _device_id: &str, dialog_id: &str, playback_id: &str) {
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(dev) = map.as_mut() else {
            return;
        };
        if dev.playback_id.as_deref() != Some(playback_id) {
            return;
        }
        if let ForegroundState::Dialog {
            dialog_id: current,
            pcm_cancel,
            ..
        } = &mut dev.foreground
        {
            if current == dialog_id {
                *pcm_cancel = None;
            }
        }
    }

    /// Signals that a foreground dialog has finished (`Dialog.Finish` or local skill reply done).
    ///
    /// - If `FactoryMediaStarted` occurred during the dialog, does NOT resume old media.
    /// - If a proactive announcement is waiting, hands foreground directly to it without flashing media.
    /// - Otherwise starts the `continuous_grace` timer before emitting `ResumeRequested`.
    pub fn end_foreground_dialog(
        self: &Arc<Self>,
        device_id: &str,
        dialog_id: &str,
        backend: Option<Arc<dyn SpeakerBackend>>,
    ) {
        self.end_foreground_dialog_with_delay(device_id, dialog_id, backend, None);
    }

    /// Signals that a foreground dialog has finished, optionally waiting an additional
    /// `extra_tts_wait` (e.g. estimated native `SpeakStream` audio duration after `Dialog.Finish`)
    /// plus `continuous_grace` before requesting background media resume.
    pub fn end_foreground_dialog_with_delay(
        self: &Arc<Self>,
        device_id: &str,
        dialog_id: &str,
        backend: Option<Arc<dyn SpeakerBackend>>,
        extra_tts_wait: Option<Duration>,
    ) {
        let tts_wait = extra_tts_wait.unwrap_or_default();
        let schedule_grace_gen = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.as_mut() else {
                return;
            };

            let (factory_media_started, matches_id, stage) = match &dev.foreground {
                ForegroundState::Dialog {
                    dialog_id: cur_id,
                    stage,
                    factory_media_started,
                    ..
                } => (
                    *factory_media_started,
                    dialog_id.is_empty() || cur_id == dialog_id,
                    *stage,
                ),
                _ => return,
            };

            if !matches_id || stage != DialogStage::Active {
                return;
            }

            if factory_media_started {
                dev.foreground = ForegroundState::None;
                dev.dialog_idle_notify.notify_waiters();
                return;
            }

            if !tts_wait.is_zero() {
                // Dialog.Finish is a protocol event, not audible TTS completion.
                // Keep foreground ownership even without suspended background media,
                // and do not let proactive announcements interrupt the TTS tail.
                if let ForegroundState::Dialog { stage, .. } = &mut dev.foreground {
                    *stage = DialogStage::TtsTail;
                }
                dev.abort_grace();
                Some(dev.next_gen())
            } else if dev.pending_announcements > 0 {
                // Hand off foreground immediately to queued announcement without resuming media in between.
                dev.foreground = ForegroundState::None;
                dev.dialog_idle_notify.notify_waiters();
                return;
            } else if matches!(dev.media_state, MediaState::Suspended(_)) {
                if let ForegroundState::Dialog { stage, .. } = &mut dev.foreground {
                    *stage = DialogStage::Grace;
                }
                dev.abort_grace();
                Some(dev.next_gen())
            } else {
                dev.foreground = ForegroundState::None;
                dev.dialog_idle_notify.notify_waiters();
                None
            }
        };

        if let Some(gen) = schedule_grace_gen {
            let coord = self.clone();
            let dev_id = device_id.to_string();
            let tail_deadline = Instant::now() + tts_wait;
            let grace_deadline = tail_deadline + self.continuous_grace;
            let handle = tokio::spawn(async move {
                if !tts_wait.is_zero() {
                    tokio::time::sleep_until(tail_deadline).await;
                    if !coord.on_tts_tail_expired(gen) {
                        return;
                    }
                }
                tokio::time::sleep_until(grace_deadline).await;
                coord
                        .on_grace_expired(&dev_id, gen, backend.map(PlaybackBackend::Device))
                        .await;
            });

            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(dev) = map.as_mut() {
                if dev.timer_gen == gen {
                    dev.grace_task = Some(handle);
                } else {
                    handle.abort();
                }
            } else {
                handle.abort();
            }
        }
    }

    /// Transition from the estimated audible tail to the non-blocking silence grace.
    /// Returns false when the dialog was replaced or a waiting announcement takes over.
    fn on_tts_tail_expired(&self, expected_gen: u64) -> bool {
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(dev) = map.as_mut() else {
            return false;
        };
        if dev.timer_gen != expected_gen {
            return false;
        }
        let ForegroundState::Dialog { stage, .. } = &mut dev.foreground else {
            return false;
        };
        if *stage != DialogStage::TtsTail {
            return false;
        }
        if dev.pending_announcements > 0 {
            dev.foreground = ForegroundState::None;
            dev.grace_task = None;
            dev.dialog_idle_notify.notify_waiters();
            false
        } else {
            *stage = DialogStage::Grace;
            true
        }
    }

    async fn on_grace_expired(
        &self,
        device_id: &str,
        expected_gen: u64,
        backend: Option<PlaybackBackend>,
    ) {
        let should_resume = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.as_mut() else {
                return;
            };
            if dev.timer_gen != expected_gen {
                return;
            }
            dev.grace_task = None;
            dev.foreground = ForegroundState::None;
            dev.dialog_idle_notify.notify_waiters();

            if dev.pending_announcements > 0 {
                false
            } else {
                matches!(dev.media_state, MediaState::Suspended(_))
            }
        };

        if should_resume {
            self.dispatch_resume(device_id, backend).await;
        }
    }

    /// Cloud-mode fallback for unmatched factory utterances (no `Dialog.Finish` / `AudioPlayer.Play` hooks).
    ///
    /// Suspends active skill media for `window`, then probes `GetStatus` to distinguish a short
    /// factory Q&A (status != Playing -> resume skill) from persistent factory media (status == Playing
    /// -> switch owner to `Factory` and send `FocusLost(ReplacedByFactory)`).
    pub async fn begin_cloud_factory_dialog(
        self: &Arc<Self>,
        device_id: &str,
        dialog_id: String,
        backend: Arc<dyn SpeakerBackend>,
        window: Duration,
    ) {
        self.begin_foreground_dialog(device_id, dialog_id.clone(), true, None)
            .await;

        let gen = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.as_mut() else {
                return;
            };
            dev.abort_cloud_resume();
            dev.next_gen()
        };

        let coord = self.clone();
        let dev_id = device_id.to_string();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(window).await;
            // Verify still the active cloud dialog generation.
            {
                let map = coord.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(dev) = map.as_ref() else {
                    return;
                };
                if dev.timer_gen != gen {
                    return;
                }
            }
            let _ = backend.playback_ctrl(PlaybackAction::GetStatus).await;
            if backend.playback_status() == PlaybackStatus::Playing {
                coord.on_factory_media_started(&dev_id, &dialog_id).await;
            } else {
                coord.end_foreground_dialog(&dev_id, &dialog_id, Some(backend));
            }
        });

        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dev) = map.as_mut() {
            if dev.timer_gen == gen {
                dev.cloud_resume_task = Some(handle);
            } else {
                handle.abort();
            }
        } else {
            handle.abort();
        }
    }

    /// Called when native Xiaomi firmware starts persistent media (`AudioPlayer.Play`).
    /// Transfers media focus to `Factory` and revokes any prior skill owner.
    pub async fn on_factory_media_started(&self, device_id: &str, dialog_id: &str) {
        let revoked = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map.get_or_insert_with(DevicePlaybackState::new);

            dev.abort_all_timers();
            dev.next_gen();

            if let ForegroundState::Dialog {
                factory_media_started,
                ..
            } = &mut dev.foreground
            {
                *factory_media_started = true;
            }

            let revoked = match &dev.owner {
                MediaOwner::Skill {
                    skill_id,
                    session_id,
                    ..
                } => Some((
                    skill_id.clone(),
                    MediaEventRequest {
                        device_id: device_id.to_string(),
                        session_id: session_id.clone(),
                        kind: MediaEventKind::FocusLost {
                            reason: FocusLossReason::ReplacedByFactory,
                        },
                    },
                )),
                _ => None,
            };

            dev.media_lease = None;
            dev.owner = MediaOwner::Factory;
            dev.media_state = MediaState::Playing;
            dev.foreground = ForegroundState::None;
            dev.dialog_idle_notify.notify_waiters();
            revoked
        };

        if let Some((old_skill, ev)) = revoked {
            info!(
                category = "playback",
                event_name = "media.focus_lost",
                %device_id,
                %dialog_id,
                skill_id = %old_skill,
                media_session_id = %ev.session_id,
                reason = "replaced_by_factory",
                "factory media started; revoking skill media focus"
            );
            self.sink.send_media_event(&old_skill, ev).await;
        }
    }

    /// Enters a foreground announcement (proactive TTS or transient foreground `play_url`).
    ///
    /// If an active voice dialog is currently running, waits until that dialog finishes so the
    /// announcement never interrupts the user mid-conversation.
    pub async fn begin_announcement(
        &self,
        device_id: &str,
        backend: Arc<dyn SpeakerBackend>,
        wait_for_eof: bool,
    ) -> u64 {
        loop {
            let wait_notify = {
                let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let dev = map.get_or_insert_with(DevicePlaybackState::new);

                if matches!(
                    dev.foreground,
                    ForegroundState::Dialog {
                        stage: DialogStage::Active | DialogStage::TtsTail,
                        ..
                    } | ForegroundState::Realtime { .. }
                ) {
                    dev.pending_announcements += 1;
                    Some(dev.dialog_idle_notify.clone().notified_owned())
                } else {
                    None
                }
            };

            let Some(notify) = wait_notify else {
                break;
            };
            notify.await;
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(dev) = map.as_mut() {
                dev.pending_announcements = dev.pending_announcements.saturating_sub(1);
            }
        }

        let seq = self.next_announcement_seq.fetch_add(1, Ordering::Relaxed);
        let should_pause_backend = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map.get_or_insert_with(DevicePlaybackState::new);

            dev.abort_grace();
            dev.abort_cloud_resume();
            dev.next_gen();

            let mut pause_drv = false;
            if dev.media_state == MediaState::Playing {
                dev.freeze_progress();
                dev.media_state = MediaState::Suspended(SuspendReason::Announcement);
                pause_drv = true;
            }
            // Note: PausedByUser is intentionally NOT changed to Suspended!

            dev.foreground = ForegroundState::Announcement { seq, wait_for_eof };
            pause_drv
        };

        if should_pause_backend {
            if let Err(err) = backend.playback_ctrl(PlaybackAction::Pause).await {
                debug!(%device_id, error = %err, "pause before announcement failed");
            }
        }

        seq
    }

    /// Ends a foreground announcement started by `begin_announcement`.
    ///
    /// For synchronous announcements (Enhanced TTS), pass `delayed_resume = None` to immediately
    /// resume suspended background media. For asynchronous Cloud TTS, pass `Some(estimated_dur)`.
    pub async fn end_announcement(
        self: &Arc<Self>,
        device_id: &str,
        seq: u64,
        backend: Option<Arc<dyn SpeakerBackend>>,
        delayed_resume: Option<Duration>,
    ) {
        let (should_resume, gen) = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.as_mut() else {
                return;
            };
            let matches = matches!(
                dev.foreground,
                ForegroundState::Announcement { seq: cur_seq, .. } if cur_seq == seq
            );
            if !matches {
                return;
            }
            dev.foreground = ForegroundState::None;
            let gen = dev.next_gen();
            let should_resume = matches!(dev.media_state, MediaState::Suspended(_))
                && dev.pending_announcements == 0;
            (should_resume, gen)
        };

        if !should_resume {
            return;
        }

        if let Some(delay) = delayed_resume {
            let coord = self.clone();
            let dev_id = device_id.to_string();
            let handle = tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let still_valid = {
                    let map = coord.state.lock().unwrap_or_else(|e| e.into_inner());
                    map.as_ref()
                        .map(|d| {
                            d.timer_gen == gen
                                && matches!(d.foreground, ForegroundState::None)
                                && matches!(d.media_state, MediaState::Suspended(_))
                        })
                        .unwrap_or(false)
                };
                if still_valid {
                    coord
                        .dispatch_resume(&dev_id, backend.map(PlaybackBackend::Device))
                        .await;
                }
            });

            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(dev) = map.as_mut() {
                if dev.timer_gen == gen {
                    dev.cloud_resume_task = Some(handle);
                } else {
                    handle.abort();
                }
            } else {
                handle.abort();
            }
        } else {
            self.dispatch_resume(device_id, backend.map(PlaybackBackend::Device)).await;
        }
    }

    /// Enters a foreground PCM stream (suspends background media without revoking focus).
    pub async fn begin_pcm_stream(
        &self,
        _device_id: &str,
        stream_id: u32,
        backend: Option<Arc<dyn SpeakerBackend>>,
    ) {
        let should_pause = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map.get_or_insert_with(DevicePlaybackState::new);
            dev.abort_grace();
            dev.abort_cloud_resume();
            dev.next_gen();
            let mut pause_drv = false;
            if dev.media_state == MediaState::Playing {
                dev.freeze_progress();
                dev.media_state = MediaState::Suspended(SuspendReason::PcmStream);
                pause_drv = true;
            }
            dev.foreground = ForegroundState::PcmStream { stream_id };
            pause_drv
        };

        if should_pause {
            if let Some(drv) = backend {
                let _ = drv.playback_ctrl(PlaybackAction::Pause).await;
            }
        }
    }

    /// Ends a foreground PCM stream and resumes suspended background media if any.
    pub async fn end_pcm_stream(
        &self,
        device_id: &str,
        stream_id: u32,
        backend: Option<Arc<dyn SpeakerBackend>>,
    ) {
        let should_resume = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.as_mut() else {
                return;
            };
            if !matches!(dev.foreground, ForegroundState::PcmStream { stream_id: id } if id == stream_id)
            {
                return;
            }
            dev.foreground = ForegroundState::None;
            matches!(dev.media_state, MediaState::Suspended(_))
        };

        if should_resume {
            self.dispatch_resume(device_id, backend.map(PlaybackBackend::Device)).await;
        }
    }

    /// Processes speaker playback telemetry (`PlaybackState` from `xa-agent` or `cloud.rs`).
    pub async fn on_playback_state(
        self: &Arc<Self>,
        device_id: &str,
        status: PlaybackStatus,
        event: PlaybackEvent,
        position_ms: Option<u64>,
        _duration_ms: Option<u64>,
        backend: Option<Arc<dyn SpeakerBackend>>,
    ) {
        enum Action {
            None,
            ResumeBackground,
            EmitTrackFinished(String, MediaEventRequest),
            SchedulePrematureFallback(u64),
        }

        let action = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.as_mut() else {
                return;
            };

            if matches!(dev.media_state, MediaState::Starting | MediaState::Playing) {
                if let Some(log) = dev.media_log.as_mut().filter(|log| {
                    log.fields.get("playback_id").and_then(|v| v.as_str())
                        == dev.playback_id.as_deref()
                }) {
                    log.observe(
                        status,
                        event,
                        dev.media_state == MediaState::Starting
                            || dev.track_started.elapsed() < STARTUP_EOF_GRACE,
                    );
                }
            }

            if event == PlaybackEvent::Finished {
                dev.clip_lease = None;
                if let ForegroundState::Dialog { audio_reply, .. } = &mut dev.foreground {
                    if let Some(tx) = audio_reply.take() {
                        let _ = tx.send(());
                    }
                    return;
                }
                if matches!(
                    dev.foreground,
                    ForegroundState::Announcement {
                        wait_for_eof: true,
                        ..
                    }
                ) {
                    // Transient foreground play_url finished -> restore suspended background media.
                    dev.foreground = ForegroundState::None;
                    if matches!(dev.media_state, MediaState::Suspended(_)) {
                        Action::ResumeBackground
                    } else {
                        Action::None
                    }
                } else if matches!(dev.foreground, ForegroundState::None)
                    && dev.media_state == MediaState::Playing
                {
                    if let MediaOwner::Skill {
                        skill_id,
                        session_id,
                        duration_sec,
                        position_ms: tracked_pos_ms,
                        playing_since,
                        ..
                    } = &dev.owner
                    {
                        let elapsed_since_start =
                            playing_since.map(|t| t.elapsed()).unwrap_or(Duration::ZERO);
                        let total_played_sec = tracked_pos_ms
                            .saturating_add(elapsed_since_start.as_millis() as u64)
                            / 1000;

                        if dev.track_started.elapsed() < STARTUP_EOF_GRACE {
                            Action::None
                        } else if let Some(dur) = *duration_sec {
                            let tolerance = (dur / 10).clamp(10, 20);
                            if dur > 0 && total_played_sec.saturating_add(tolerance) < dur {
                                // Hardware stopped media well before track end (e.g. wake word "小爱同学"
                                // ducking/stopping mediaplayer seconds before RecognizeResult arrives).
                                // Freeze progress and wait for DialogEvent(Started) or false-wake fallback.
                                info!(
                                    %device_id,
                                    %skill_id,
                                    played_sec = total_played_sec,
                                    duration_sec = dur,
                                    "premature PlaybackEvent::Finished (likely wake-up); suspending media instead of skipping track"
                                );
                                dev.freeze_progress();
                                dev.media_state = MediaState::Suspended(SuspendReason::Dialog);
                                dev.abort_grace();
                                Action::SchedulePrematureFallback(dev.next_gen())
                            } else {
                                let sk = skill_id.clone();
                                let sid = session_id.clone();
                                dev.abort_watchdog();
                                dev.media_state = MediaState::AwaitingNextTrack;
                                Action::EmitTrackFinished(
                                    sk,
                                    MediaEventRequest {
                                        device_id: device_id.to_string(),
                                        session_id: sid,
                                        kind: MediaEventKind::TrackFinished,
                                    },
                                )
                            }
                        } else {
                            let sk = skill_id.clone();
                            let sid = session_id.clone();
                            dev.abort_watchdog();
                            dev.media_state = MediaState::AwaitingNextTrack;
                            Action::EmitTrackFinished(
                                sk,
                                MediaEventRequest {
                                    device_id: device_id.to_string(),
                                    session_id: sid,
                                    kind: MediaEventKind::TrackFinished,
                                },
                            )
                        }
                    } else {
                        Action::None
                    }
                } else {
                    Action::None
                }
            } else {
                // Keep tracked playback position locked to live hardware telemetry while Playing.
                if status == PlaybackStatus::Playing
                    && dev.media_state == MediaState::Playing
                    && matches!(dev.foreground, ForegroundState::None)
                {
                    if let (
                        Some(pos),
                        MediaOwner::Skill {
                            position_ms: tracked,
                            duration_sec,
                            watchdog_remaining,
                            playing_since,
                            ..
                        },
                    ) = (position_ms, &mut dev.owner)
                    {
                        *tracked = pos;
                        *watchdog_remaining = duration_sec.filter(|d| *d > 0).map(|d| {
                            (Duration::from_secs(d).saturating_sub(Duration::from_millis(pos)))
                                .saturating_add(WATCHDOG_EXTRA)
                        });
                        *playing_since = Some(Instant::now());
                    }
                }
                Action::None
            }
        };

        match action {
            Action::None => {}
            Action::ResumeBackground => {
                self.dispatch_resume(device_id, backend.map(PlaybackBackend::Device)).await;
            }
            Action::EmitTrackFinished(skill_id, req) => {
                info!(event_name="media.finished",%device_id, %skill_id, media_session_id = %req.session_id, "媒体自然播放结束，通知技能");
                self.sink.send_media_event(&skill_id, req).await;
            }
            Action::SchedulePrematureFallback(gen) => {
                let coord = self.clone();
                let dev_id = device_id.to_string();
                let handle = tokio::spawn(async move {
                    tokio::time::sleep(PREMATURE_EOF_FALLBACK).await;
                    coord
                        .on_grace_expired(&dev_id, gen, backend.map(PlaybackBackend::Device))
                        .await;
                });
                let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(dev) = map.as_mut() {
                    if dev.timer_gen == gen {
                        dev.grace_task = Some(handle);
                    } else {
                        handle.abort();
                    }
                } else {
                    handle.abort();
                }
            }
        }
    }

    /// Global stop ("安静 / 停止 / 别放了"): cancels all timers & focus, notifies current skill.
    pub async fn on_global_stop(&self, device_id: &str, backend: Option<Arc<dyn SpeakerBackend>>) {
        let revoked = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map.get_or_insert_with(DevicePlaybackState::new);

            dev.abort_all_timers();
            dev.next_gen();
            dev.foreground = ForegroundState::None;
            dev.dialog_idle_notify.notify_waiters();

            let revoked = match &dev.owner {
                MediaOwner::Skill {
                    skill_id,
                    session_id,
                    ..
                } => Some((
                    skill_id.clone(),
                    MediaEventRequest {
                        device_id: device_id.to_string(),
                        session_id: session_id.clone(),
                        kind: MediaEventKind::FocusLost {
                            reason: FocusLossReason::StoppedByUser,
                        },
                    },
                )),
                _ => None,
            };

            dev.clip_lease = None;
            dev.playback_id = None;
            dev.media_lease = None;
            dev.owner = MediaOwner::None;
            dev.media_state = MediaState::Idle;
            revoked
        };

        if let Some(drv) = backend {
            let _ = drv.interrupt(None, InterruptMode::Soft).await;
            let _ = drv.playback_ctrl(PlaybackAction::Pause).await;
        }

        if let Some((skill_id, ev)) = revoked {
            info!(
                category = "playback",
                event_name = "media.focus_lost",
                %device_id,
                %skill_id,
                media_session_id = %ev.session_id,
                reason = "stopped_by_user",
                "global stop -> focus_lost(stopped_by_user)"
            );
            self.sink.send_media_event(&skill_id, ev).await;
        }
    }

    /// Device disconnected / went offline: clears timers & focus and notifies current skill.
    pub async fn on_device_offline(&self, device_id: &str) {
        let revoked = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.as_mut() else {
                return;
            };
            dev.abort_all_timers();
            dev.next_gen();
            dev.foreground = ForegroundState::None;
            dev.dialog_idle_notify.notify_waiters();

            let revoked = match &dev.owner {
                MediaOwner::Skill {
                    skill_id,
                    session_id,
                    ..
                } => Some((
                    skill_id.clone(),
                    MediaEventRequest {
                        device_id: device_id.to_string(),
                        session_id: session_id.clone(),
                        kind: MediaEventKind::FocusLost {
                            reason: FocusLossReason::DeviceOffline,
                        },
                    },
                )),
                _ => None,
            };
            dev.clip_lease = None;
            dev.playback_id = None;
            dev.media_lease = None;
            dev.owner = MediaOwner::None;
            dev.media_state = MediaState::Idle;
            revoked
        };

        if let Some((skill_id, ev)) = revoked {
            info!(%device_id, %skill_id, "device offline -> focus_lost(device_offline)");
            self.sink.send_media_event(&skill_id, ev).await;
        }
    }

    fn arm_watchdog(
        self: &Arc<Self>,
        device_id: &str,
        session_id: &str,
        skill_id: &str,
        expected_gen: u64,
        wait_dur: Duration,
    ) {
        let coord = self.clone();
        let dev_id = device_id.to_string();
        let sid = session_id.to_string();
        let sk = skill_id.to_string();

        let handle = tokio::spawn(async move {
            tokio::time::sleep(wait_dur).await;
            let should_emit = {
                let mut map = coord.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(dev) = map.as_mut() else {
                    return;
                };
                if dev.timer_gen != expected_gen {
                    return;
                }
                dev.watchdog_task = None;
                let emit = dev.media_state == MediaState::Playing
                    && matches!(dev.foreground, ForegroundState::None)
                    && matches!(
                        &dev.owner,
                        MediaOwner::Skill {
                            skill_id: cur_sk,
                            session_id: cur_sid,
                            ..
                        } if cur_sk == &sk && cur_sid == &sid
                    );
                if emit {
                    dev.media_state = MediaState::AwaitingNextTrack;
                }
                emit
            };

            if should_emit {
                info!(device_id = %dev_id, skill_id = %sk, media_session_id = %sid, "EOF watchdog fired -> track_finished");
                coord
                    .sink
                    .send_media_event(
                        &sk,
                        MediaEventRequest {
                            device_id: dev_id,
                            session_id: sid,
                            kind: MediaEventKind::TrackFinished,
                        },
                    )
                    .await;
            }
        });

        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dev) = map.as_mut() {
            if dev.timer_gen == expected_gen {
                dev.abort_watchdog();
                dev.watchdog_task = Some(handle);
            } else {
                handle.abort();
            }
        } else {
            handle.abort();
        }
    }

    async fn dispatch_resume(&self, device_id: &str, backend: Option<PlaybackBackend>) {
        if !self.resume_after_interrupt() {
            debug!(%device_id, "skipping media resume because resume_after_interrupt is disabled");
            return;
        }

        enum ResumeAction {
            None,
            NotifySkill(String, MediaEventRequest),
            PlayFactory,
        }

        let action = {
            let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.as_mut() else {
                return;
            };
            if !matches!(dev.media_state, MediaState::Suspended(_)) {
                return;
            }
            match &dev.owner {
                MediaOwner::Skill { .. } => {
                    if let Some((skill, event)) = dev.owner.resume_request(device_id) {
                        ResumeAction::NotifySkill(skill, event)
                    } else {
                        dev.media_lease = None;
                        dev.owner = MediaOwner::None;
                        dev.media_state = MediaState::Idle;
                        ResumeAction::None
                    }
                }
                MediaOwner::Factory => {
                    dev.media_state = MediaState::Playing;
                    ResumeAction::PlayFactory
                }
                MediaOwner::None => ResumeAction::None,
            }
        };

        match action {
            ResumeAction::None => {}
            ResumeAction::NotifySkill(skill_id, req) => {
                info!(
                    category = "playback",
                    event_name = "media.resume.requested",
                    %device_id,
                    %skill_id,
                    media_session_id = %req.session_id,
                    kind = ?req.kind,
                    "dispatching resume_requested to media owner"
                );
                self.sink.send_media_event(&skill_id, req).await;
            }
            ResumeAction::PlayFactory => {
                if let Some(drv) = backend {
                    let _ = drv.playback_ctrl(PlaybackAction::Play).await;
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreMediaPlayRequest {
    /// Optional existing session ID when advancing tracks or resuming an active session.
    /// If provided and no longer current, Core rejects with `skipped_reason = "stale_session"`.
    pub session_id: Option<String>,
    pub url: String,
    pub title: String,
    /// Optional track duration in seconds; when set (> 0), Core manages an EOF watchdog.
    pub duration_sec: Option<u64>,
    /// Optional resume offset in milliseconds (applied by drivers that support seek).
    pub seek_ms: Option<u64>,
    /// Whether Core should send `resume_requested` after transient interruptions finish.
    pub resumable: bool,
    pub dialog_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreMediaPlayOutcome {
    pub accepted: bool,
    pub session_id: Option<String>,
    pub skipped_reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use xa_agent_protocol::DeviceInfo;
    use xa_backend::{
        BackendResult, ConnectionId, PcmStreamHandle, PcmStreamParams, RealtimeAudioEndpoint,
        SpeakCmd,
    };
    use xa_skill_protocol::BackendKind;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum BackendCall {
        PlayUrl { url: String, seek_ms: Option<u64> },
        Speak(String),
        Pause,
        Play,
        Interrupt,
    }

    struct MockBackend {
        device_id: String,
        mode: BackendKind,
        status: Mutex<PlaybackStatus>,
        calls: Mutex<Vec<BackendCall>>,
    }

    impl MockBackend {
        fn new(device_id: &str, mode: BackendKind) -> Arc<Self> {
            Arc::new(Self {
                device_id: device_id.to_string(),
                mode,
                status: Mutex::new(PlaybackStatus::Idle),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> Vec<BackendCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SpeakerBackend for MockBackend {
        fn device_id(&self) -> &str {
            &self.device_id
        }
        fn mode(&self) -> BackendKind {
            self.mode.clone()
        }
        fn is_online(&self) -> bool {
            true
        }
        fn device_info(&self) -> Option<DeviceInfo> {
            None
        }
        fn playback_status(&self) -> PlaybackStatus {
            *self.status.lock().unwrap()
        }
        async fn speak(&self, cmd: SpeakCmd) -> BackendResult<()> {
            self.calls
                .lock()
                .unwrap()
                .push(BackendCall::Speak(cmd.text));
            Ok(())
        }
        async fn play_url(&self, cmd: PlayUrlCmd) -> BackendResult<()> {
            *self.status.lock().unwrap() = PlaybackStatus::Playing;
            self.calls.lock().unwrap().push(BackendCall::PlayUrl {
                url: cmd.url,
                seek_ms: cmd.seek_ms,
            });
            Ok(())
        }
        async fn interrupt(
            &self,
            _dialog_id: Option<String>,
            _mode: InterruptMode,
        ) -> BackendResult<()> {
            *self.status.lock().unwrap() = PlaybackStatus::Idle;
            self.calls.lock().unwrap().push(BackendCall::Interrupt);
            Ok(())
        }
        async fn playback_ctrl(&self, action: PlaybackAction) -> BackendResult<()> {
            match action {
                PlaybackAction::Pause => {
                    *self.status.lock().unwrap() = PlaybackStatus::Paused;
                    self.calls.lock().unwrap().push(BackendCall::Pause);
                }
                PlaybackAction::Play => {
                    *self.status.lock().unwrap() = PlaybackStatus::Playing;
                    self.calls.lock().unwrap().push(BackendCall::Play);
                }
                PlaybackAction::GetStatus | PlaybackAction::SetVolume { .. } => {}
            }
            Ok(())
        }
        async fn open_pcm_stream(
            &self,
            _params: PcmStreamParams,
        ) -> BackendResult<PcmStreamHandle> {
            Err(xa_backend::BackendError::Unsupported("mock".into()))
        }
        fn shutdown(&self) {}
    }

    #[async_trait]
    impl RealtimeAudioEndpoint for MockBackend {
        fn connection_id(&self) -> ConnectionId {
            ConnectionId::NONE
        }
        fn device_id(&self) -> &str {
            &self.device_id
        }
        fn capabilities(&self) -> xa_agent_protocol::AudioSessionCapability {
            Default::default()
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn closed(&self) -> tokio::sync::watch::Receiver<bool> {
            tokio::sync::watch::channel(false).1
        }
        async fn audio_capture_start(
            &self,
            session_id: &str,
            duplex: Option<xa_agent_protocol::AudioDuplex>,
        ) -> BackendResult<xa_agent_protocol::AudioCaptureStarted> {
            Ok(xa_agent_protocol::AudioCaptureStarted {
                session_id: session_id.to_string(),
                stream_id: 1,
                effective_duplex: duplex.unwrap_or(xa_agent_protocol::AudioDuplex::Half),
                echo_reference: false,
            })
        }
        async fn audio_capture_stop(&self, _session_id: &str) -> BackendResult<()> {
            Ok(())
        }
        async fn open_pcm_stream(
            &self,
            params: PcmStreamParams,
        ) -> BackendResult<PcmStreamHandle> {
            <Self as SpeakerBackend>::open_pcm_stream(self, params).await
        }
        async fn set_indicator(
            &self,
            _state: xa_agent_protocol::IndicatorState,
        ) -> BackendResult<()> {
            Ok(())
        }
        async fn playback_ctrl(&self, action: PlaybackAction) -> BackendResult<()> {
            <Self as SpeakerBackend>::playback_ctrl(self, action).await
        }
    }

    #[derive(Default)]
    struct MockMediaSink {
        events: Mutex<Vec<(String, MediaEventRequest)>>,
    }

    impl MockMediaSink {
        fn take_events(&self) -> Vec<(String, MediaEventRequest)> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }

        fn events(&self) -> Vec<(String, MediaEventRequest)> {
            self.events.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl MediaEventSink for MockMediaSink {
        async fn send_media_event(&self, skill_id: &str, event: MediaEventRequest) {
            self.events
                .lock()
                .unwrap()
                .push((skill_id.to_string(), event));
        }
    }

    fn media_req(
        _device_id: &str,
        url: &str,
        duration_sec: Option<u64>,
        session_id: Option<&str>,
    ) -> CoreMediaPlayRequest {
        CoreMediaPlayRequest {
            session_id: session_id.map(String::from),
            url: url.to_string(),
            title: "Track".to_string(),
            duration_sec,
            seek_ms: None,
            resumable: true,
            dialog_id: None,
        }
    }

    async fn advance_and_settle(dur: Duration) {
        // Yield first so any newly spawned timer tasks register their Sleep deadlines
        // before virtual time advances.
        tokio::task::yield_now().await;
        tokio::time::advance(dur).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dialog_audio_waits_for_eof_or_watchdog_and_cancels_on_stop() {
        use crate::speaker::{SpeakerRuntime, TriggerSource};
        use crate::store::PersistentStore;

        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let tmp = std::env::temp_dir().join(format!("xa-reply-{}", uuid::Uuid::new_v4()));
        let store = PersistentStore::new(tmp.clone()).unwrap();
        let speaker_runtime =
            Arc::new(SpeakerRuntime::with_playback(store, Some(coord.clone())).unwrap());
        for (id, mode) in [
            ("eof", BackendKind::Agent),
            ("timeout", BackendKind::Cloud),
            ("stop", BackendKind::Agent),
        ] {
            let coord = speaker_runtime.focus(id);
            let backend = MockBackend::new(id, mode);
            coord
                .begin_foreground_dialog(id, "d".into(), false, None)
                .await;
            let action = crate::speaker::AudioAction::DialogAudio {
                clip: crate::speaker::Clip::Direct("http://example.local/a.mp3".into()),
                dialog_id: "d".into(),
            };
            let queue = speaker_runtime.clone();
            let drv = backend.clone();
            let task = tokio::spawn(async move {
                queue
                    .submit(drv, action, priority::VOICE, TriggerSource::Voice, false)
                    .await
            });
            advance_and_settle(Duration::from_millis(100)).await;
            assert!(matches!(
                backend.calls().as_slice(),
                [BackendCall::PlayUrl { .. }]
            ));
            assert!(!coord.accepts_event(id, Some("previous")));
            assert!(!task.is_finished(), "ACK ended the reply");
            match id {
                "eof" => {
                    coord
                        .on_playback_state(
                            id,
                            PlaybackStatus::Idle,
                            PlaybackEvent::Finished,
                            None,
                            None,
                            None,
                        )
                        .await
                }
                "stop" => coord.on_global_stop(id, Some(backend)).await,
                _ => advance_and_settle(Duration::from_secs(301)).await,
            }
            advance_and_settle(Duration::ZERO).await;
            assert!(task.is_finished());
            assert_eq!(task.await.unwrap().is_ok(), id == "eof");
        }
        assert!(sink.events().is_empty());
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn audio_idle_timeout_starts_after_playback_and_respects_new_turns() {
        let sessions = Arc::new(crate::speaker::conversation::Conversation::new());
        let backend = MockBackend::new("dev", BackendKind::Agent);
        let generation = sessions
            .activate("dev".into(), "demo".into(), Duration::from_secs(60), None)
            .await;
        advance_and_settle(Duration::from_secs(10)).await;
        sessions.finish_audio_reply("dev", generation, Duration::from_secs(5), backend.clone());
        advance_and_settle(Duration::from_secs(4)).await;
        assert!(sessions.is_generation_current("dev", generation));
        advance_and_settle(Duration::from_secs(2)).await;
        assert!(sessions.active_skill("dev").is_none());
        let next = sessions
            .activate("dev".into(), "other".into(), Duration::from_secs(20), None)
            .await;
        sessions.finish_audio_reply("dev", generation, Duration::from_secs(5), backend);
        advance_and_settle(Duration::from_secs(6)).await;
        assert!(sessions.is_generation_current("dev", next));
    }

    // 1. Natural EOF (Enhanced) + duration_sec+2s watchdog EOF (Cloud)
    #[tokio::test(start_paused = true)]
    async fn test_continuous_playlist_natural_and_watchdog_eof() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv_enh = MockBackend::new("dev-enh", BackendKind::Agent);
        let drv_cloud = MockBackend::new("dev-cloud", BackendKind::Cloud);

        // Enhanced: natural PlaybackEvent::Finished arrives at 55s of a 60s track before 62s watchdog
        let out_enh = coord
            .play_media(
                "music",
                drv_enh.clone(),
                media_req("dev-enh", "http://a/1.mp3", Some(60), None),
            )
            .await
            .unwrap();
        assert!(out_enh.accepted);
        advance_and_settle(Duration::from_secs(55)).await;
        coord
            .on_playback_state(
                "dev-enh",
                PlaybackStatus::Idle,
                PlaybackEvent::Finished,
                None,
                None,
                Some(drv_enh.clone()),
            )
            .await;

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "music");
        assert_eq!(Some(evs[0].1.session_id.clone()), out_enh.session_id);
        assert_eq!(evs[0].1.kind, MediaEventKind::TrackFinished);

        // Advancing past 62s must NOT fire a duplicate watchdog TrackFinished
        advance_and_settle(Duration::from_secs(40)).await;
        assert!(sink.events().is_empty());

        // Cloud: no PlaybackEvent::Finished arrives -> watchdog fires at duration_sec + 2s (12s)
        let out_cloud = coord
            .play_media(
                "music",
                drv_cloud.clone(),
                media_req("dev-cloud", "http://a/2.mp3", Some(10), None),
            )
            .await
            .unwrap();
        assert!(out_cloud.accepted);
        advance_and_settle(Duration::from_secs(11)).await;
        assert!(sink.events().is_empty());

        advance_and_settle(Duration::from_secs(2)).await;
        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "music");
        assert_eq!(Some(evs[0].1.session_id.clone()), out_cloud.session_id);
        assert_eq!(evs[0].1.kind, MediaEventKind::TrackFinished);
    }

    // 2. Multi-turn factory dialog keeps music suspended then resumes with seek position_ms
    #[tokio::test(start_paused = true)]
    async fn test_multi_turn_factory_dialog_keeps_music_suspended_then_resumes_with_seek() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);

        let out = coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(200), None),
            )
            .await
            .unwrap();

        // Telemetry reports 42s played
        coord
            .on_playback_state(
                "dev-1",
                PlaybackStatus::Playing,
                PlaybackEvent::StateChanged,
                Some(42_000),
                Some(200_000),
                None,
            )
            .await;

        // Turn 1 starts -> suspends music
        coord
            .begin_foreground_dialog("dev-1", "d1".into(), true, None)
            .await;
        // Turn 1 finishes -> enters 2.5s grace window
        coord.end_foreground_dialog("dev-1", "d1", Some(drv.clone()));
        advance_and_settle(Duration::from_millis(1_500)).await;
        assert!(
            sink.events().is_empty(),
            "must not resume inside 2.5s grace window"
        );

        // Turn 2 starts inside grace window -> cancels grace timer!
        coord
            .begin_foreground_dialog("dev-1", "d2".into(), true, None)
            .await;
        advance_and_settle(Duration::from_secs(5)).await;
        assert!(
            sink.events().is_empty(),
            "must stay suspended throughout turn 2"
        );

        // Turn 2 finishes -> wait full 2.5s grace window
        coord.end_foreground_dialog("dev-1", "d2", Some(drv.clone()));
        advance_and_settle(Duration::from_millis(2_600)).await;

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "music");
        assert_eq!(Some(evs[0].1.session_id.clone()), out.session_id);
        assert_eq!(
            evs[0].1.kind,
            MediaEventKind::ResumeRequested {
                position_ms: Some(42_000)
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn factory_tts_tail_retains_foreground_without_background_media() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        coord
            .begin_foreground_dialog("dev-1", "factory".into(), true, None)
            .await;
        coord.end_foreground_dialog_with_delay(
            "dev-1",
            "factory",
            None,
            Some(Duration::from_secs(10)),
        );

        assert!(coord.foreground_active("dev-1"));
        assert!(coord.busy("dev-1"));
        assert!(coord.active_media_summary("dev-1").is_none());

        advance_and_settle(Duration::from_secs(5)).await;
        // Duplicate completion must not shorten or extend the existing tail.
        coord.end_foreground_dialog("dev-1", "factory", None);
        assert!(coord.foreground_active("dev-1"));
        assert!(coord.busy("dev-1"));

        advance_and_settle(Duration::from_secs(5)).await;
        assert!(coord.foreground_active("dev-1"));
        assert!(!coord.busy("dev-1"));
        advance_and_settle(DEFAULT_CONTINUOUS_GRACE + Duration::from_millis(1)).await;
        assert!(!coord.foreground_active("dev-1"));
        assert!(sink.events().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn factory_tts_tail_cannot_clear_preempting_dialog() {
        let coord = PlaybackCoordinator::new(Arc::new(MockMediaSink::default()));
        coord
            .begin_foreground_dialog("dev-1", "factory".into(), true, None)
            .await;
        coord.end_foreground_dialog_with_delay(
            "dev-1",
            "factory",
            None,
            Some(Duration::from_secs(10)),
        );
        advance_and_settle(Duration::from_secs(3)).await;

        // A local voice claim sees the old foreground and takes it over.
        assert!(coord.foreground_active("dev-1"));
        coord
            .begin_foreground_dialog("dev-1", "local".into(), false, None)
            .await;
        coord.end_foreground_dialog("dev-1", "factory", None);
        advance_and_settle(Duration::from_secs(20)).await;
        assert!(coord.busy("dev-1"));

        coord.end_foreground_dialog("dev-1", "local", None);
        assert!(!coord.foreground_active("dev-1"));
    }

    #[tokio::test(start_paused = true)]
    async fn factory_tts_tail_delays_announcement_without_resuming_music() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);
        coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(200), None),
            )
            .await
            .unwrap();
        coord
            .begin_foreground_dialog("dev-1", "factory".into(), true, None)
            .await;

        let ann_coord = coord.clone();
        let ann_drv = drv.clone();
        let announcement =
            tokio::spawn(
                async move { ann_coord.begin_announcement("dev-1", ann_drv, false).await },
            );
        tokio::task::yield_now().await;
        coord.end_foreground_dialog_with_delay(
            "dev-1",
            "factory",
            Some(drv.clone()),
            Some(Duration::from_secs(10)),
        );

        advance_and_settle(Duration::from_secs(9)).await;
        assert!(!announcement.is_finished());
        assert!(sink.events().is_empty());
        advance_and_settle(Duration::from_secs(1)).await;
        assert!(announcement.is_finished());
        let seq = announcement.await.unwrap();
        assert!(sink.events().is_empty());
        coord.end_announcement("dev-1", seq, Some(drv), None).await;
        assert_eq!(sink.take_events().len(), 1);
        advance_and_settle(Duration::from_secs(5)).await;
        assert!(sink.events().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn factory_tts_tail_respects_resume_grace_and_global_stop() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);
        coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(200), None),
            )
            .await
            .unwrap();
        coord
            .begin_foreground_dialog("dev-1", "factory".into(), true, None)
            .await;
        coord.end_foreground_dialog_with_delay(
            "dev-1",
            "factory",
            Some(drv.clone()),
            Some(Duration::from_secs(10)),
        );
        advance_and_settle(Duration::from_secs(10)).await;
        assert!(sink.events().is_empty());
        advance_and_settle(DEFAULT_CONTINUOUS_GRACE + Duration::from_millis(1)).await;
        assert!(matches!(
            sink.take_events().as_slice(),
            [(
                _,
                MediaEventRequest {
                    kind: MediaEventKind::ResumeRequested { .. },
                    ..
                }
            )]
        ));

        coord
            .begin_foreground_dialog("dev-1", "factory-2".into(), true, None)
            .await;
        coord.end_foreground_dialog_with_delay(
            "dev-1",
            "factory-2",
            Some(drv.clone()),
            Some(Duration::from_secs(10)),
        );
        coord.on_global_stop("dev-1", Some(drv)).await;
        assert!(!coord.foreground_active("dev-1"));
        assert!(matches!(
            sink.take_events().as_slice(),
            [(
                _,
                MediaEventRequest {
                    kind: MediaEventKind::FocusLost {
                        reason: FocusLossReason::StoppedByUser
                    },
                    ..
                }
            )]
        ));
        advance_and_settle(Duration::from_secs(20)).await;
        assert!(sink.events().is_empty());
    }

    // 3. Multi-turn LLM thinking (5s) + long reply (20s) + follow-up never interrupted
    #[tokio::test(start_paused = true)]
    async fn test_multi_turn_llm_thinking_and_long_reply_never_interrupted() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);

        let out = coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(180), None),
            )
            .await
            .unwrap();

        // LLM turn 1 starts -> pauses speaker & suspends music
        coord
            .begin_foreground_dialog("dev-1", "llm-1".into(), false, Some(drv.clone()))
            .await;
        assert!(drv.calls().contains(&BackendCall::Pause));

        // 5s thinking + 20s long TTS reply -> 0 resume events
        advance_and_settle(Duration::from_secs(25)).await;
        assert!(sink.events().is_empty());

        // Turn 1 ends, user follows up 1s later
        coord.end_foreground_dialog("dev-1", "llm-1", Some(drv.clone()));
        advance_and_settle(Duration::from_secs(1)).await;
        coord
            .begin_foreground_dialog("dev-1", "llm-2".into(), false, Some(drv.clone()))
            .await;
        advance_and_settle(Duration::from_secs(10)).await;
        assert!(sink.events().is_empty());

        // Turn 2 ends -> after 2.5s grace, music receives single ResumeRequested
        coord.end_foreground_dialog("dev-1", "llm-2", Some(drv.clone()));
        advance_and_settle(Duration::from_millis(2_600)).await;

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "music");
        assert_eq!(Some(evs[0].1.session_id.clone()), out.session_id);
        assert!(matches!(
            evs[0].1.kind,
            MediaEventKind::ResumeRequested { .. }
        ));
    }

    // 4. Skill switch (music -> radio) immediately revokes music focus; subsequent Q&A only resumes radio
    #[tokio::test(start_paused = true)]
    async fn test_skill_switch_music_to_radio_revokes_music_focus() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);

        let music_out = coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(180), None),
            )
            .await
            .unwrap();

        let radio_out = coord
            .play_media(
                "radio",
                drv.clone(),
                media_req("dev-1", "http://radio/live.m3u8", None, None),
            )
            .await
            .unwrap();
        assert!(radio_out.accepted);

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "music");
        assert_eq!(Some(evs[0].1.session_id.clone()), music_out.session_id);
        assert_eq!(
            evs[0].1.kind,
            MediaEventKind::FocusLost {
                reason: FocusLossReason::ReplacedBySkill("radio".into())
            }
        );

        // Factory weather Q&A happens -> resumes ONLY radio, music gets 0 events
        coord
            .begin_foreground_dialog("dev-1", "weather-1".into(), true, None)
            .await;
        coord.end_foreground_dialog("dev-1", "weather-1", Some(drv.clone()));
        advance_and_settle(Duration::from_millis(2_600)).await;

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "radio");
        assert_eq!(Some(evs[0].1.session_id.clone()), radio_out.session_id);
        assert!(matches!(
            evs[0].1.kind,
            MediaEventKind::ResumeRequested { .. }
        ));
    }

    // 5. Factory AudioPlayer.Play takeover revokes music focus; dialog finish never revives music
    #[tokio::test(start_paused = true)]
    async fn test_factory_audio_player_takeover_revokes_music_focus() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);

        let music_out = coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(180), None),
            )
            .await
            .unwrap();

        coord
            .begin_foreground_dialog("dev-1", "d-jay".into(), true, None)
            .await;
        coord.on_factory_media_started("dev-1", "d-jay").await;

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "music");
        assert_eq!(Some(evs[0].1.session_id.clone()), music_out.session_id);
        assert_eq!(
            evs[0].1.kind,
            MediaEventKind::FocusLost {
                reason: FocusLossReason::ReplacedByFactory
            }
        );

        // Dialog finishes -> wait 10s -> music must NEVER be resumed
        coord.end_foreground_dialog("dev-1", "d-jay", Some(drv.clone()));
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert!(sink.events().is_empty());
        assert_eq!(
            coord.active_media_summary("dev-1").unwrap().owner_kind,
            "factory"
        );
    }

    // 6. Announcement queues behind active dialog and resumes background media exactly once
    #[tokio::test(start_paused = true)]
    async fn test_announcement_queues_behind_active_dialog_and_resumes_once() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);

        coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(180), None),
            )
            .await
            .unwrap();

        // Dialog starts
        coord
            .begin_foreground_dialog("dev-1", "d1".into(), true, None)
            .await;

        // Spawn schedule announcement while dialog is active
        let coord_ann = coord.clone();
        let drv_ann = drv.clone();
        let ann_started = Arc::new(AtomicBool::new(false));
        let ann_started_clone = ann_started.clone();
        let ann_task = tokio::spawn(async move {
            let seq = coord_ann
                .begin_announcement("dev-1", drv_ann.clone(), false)
                .await;
            ann_started_clone.store(true, Ordering::Release);
            tokio::time::sleep(Duration::from_secs(3)).await;
            coord_ann
                .end_announcement("dev-1", seq, Some(drv_ann), None)
                .await;
        });

        tokio::task::yield_now().await;
        assert!(
            !ann_started.load(Ordering::Acquire),
            "announcement must wait for active dialog"
        );

        // Dialog finishes -> announcement acquires foreground immediately without resuming music in between
        coord.end_foreground_dialog("dev-1", "d1", Some(drv.clone()));
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(ann_started.load(Ordering::Acquire));
        assert!(
            sink.events().is_empty(),
            "music must not flash before announcement finishes"
        );

        // Advance 3s for announcement to complete
        tokio::time::advance(Duration::from_secs(3)).await;
        ann_task.await.unwrap();

        let evs = sink.take_events();
        assert_eq!(
            evs.len(),
            1,
            "music must receive exactly one ResumeRequested"
        );
        assert_eq!(evs[0].0, "music");
        assert!(matches!(
            evs[0].1.kind,
            MediaEventKind::ResumeRequested { .. }
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_resume_then_stop_targets_original_skill_session() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);
        let media = coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/music.mp3", Some(180), None),
            )
            .await
            .unwrap();
        coord
            .begin_foreground_dialog("dev-1", "turn".into(), false, Some(drv.clone()))
            .await;
        let finished = coord
            .watch_dialog_audio("dev-1", "turn", "clip".into())
            .unwrap();
        coord
            .on_playback_state(
                "dev-1",
                PlaybackStatus::Idle,
                PlaybackEvent::Finished,
                None,
                None,
                Some(drv.clone()),
            )
            .await;
        finished.await.unwrap();
        assert!(coord.request_skill_resume("dev-1").await);
        coord.end_foreground_dialog("dev-1", "turn", Some(drv.clone()));
        tokio::time::advance(Duration::from_secs(10)).await;
        let events = sink.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(Some(events[0].1.session_id.clone()), media.session_id);
        assert!(matches!(
            events[0].1.kind,
            MediaEventKind::ResumeRequested { .. }
        ));
        coord.on_global_stop("dev-1", Some(drv)).await;
        assert!(!coord.request_skill_resume("dev-1").await);
        assert!(matches!(
            sink.take_events()[0].1.kind,
            MediaEventKind::FocusLost {
                reason: FocusLossReason::StoppedByUser
            }
        ));
    }

    #[tokio::test]
    async fn manually_paused_native_media_can_resume_until_global_stop() {
        let coord = PlaybackCoordinator::new(Arc::new(MockMediaSink::default()));
        coord.user_pause_untracked_native("dev-1");
        let media = coord.active_media_summary("dev-1").unwrap();
        assert_eq!(media.owner_kind, "factory");
        assert_eq!(media.state, "paused_by_user");
        assert!(media.resumable);
        coord.user_resume("dev-1");
        assert_eq!(
            coord.active_media_summary("dev-1").unwrap().state,
            "playing"
        );
        coord.on_global_stop("dev-1", None).await;
        assert!(coord.active_media_summary("dev-1").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn resume_requires_recoverable_media_and_only_requests_once() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);
        assert!(!coord.request_skill_resume("dev-1").await);
        let mut req = media_req("dev-1", "http://a/1.mp3", None, None);
        req.resumable = false;
        coord.play_media("radio", drv.clone(), req).await.unwrap();
        coord.user_pause("dev-1");
        assert!(!coord.active_media_summary("dev-1").unwrap().resumable);
        assert!(!coord.request_skill_resume("dev-1").await);

        coord
            .play_media(
                "music",
                drv,
                media_req("dev-1", "http://a/2.mp3", Some(180), None),
            )
            .await
            .unwrap();
        sink.take_events();
        coord.user_pause("dev-1");
        assert!(coord.active_media_summary("dev-1").unwrap().resumable);
        assert!(coord.request_skill_resume("dev-1").await);
        assert_eq!(
            coord.active_media_summary("dev-1").unwrap().state,
            "starting"
        );
        assert!(!coord.request_skill_resume("dev-1").await);
        assert_eq!(sink.take_events().len(), 1);
    }

    // 7. Foreground transient play_url suspends & resumes background media
    #[tokio::test(start_paused = true)]
    async fn test_transient_play_url_resumes_background_media() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);

        let music_out = coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(180), None),
            )
            .await
            .unwrap();

        // A skill plays a transient 8s audio clip
        let _seq = coord.begin_announcement("dev-1", drv.clone(), true).await;
        assert!(
            sink.events().is_empty(),
            "transient audio must not revoke music focus"
        );

        // 8s later, speaker reports PlaybackEvent::Finished for the transient clip
        tokio::time::advance(Duration::from_secs(8)).await;
        coord
            .on_playback_state(
                "dev-1",
                PlaybackStatus::Idle,
                PlaybackEvent::Finished,
                None,
                None,
                Some(drv.clone()),
            )
            .await;

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "music");
        assert_eq!(Some(evs[0].1.session_id.clone()), music_out.session_id);
        assert!(matches!(
            evs[0].1.kind,
            MediaEventKind::ResumeRequested { .. }
        ));
    }

    // 8. User-paused media never auto-resumes after proactive announcement
    #[tokio::test(start_paused = true)]
    async fn test_user_paused_media_never_auto_resumes_after_announcement() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);

        coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(180), None),
            )
            .await
            .unwrap();

        // User explicitly pauses
        coord.user_pause("dev-1");

        // Schedule announcement runs and finishes
        let seq = coord.begin_announcement("dev-1", drv.clone(), false).await;
        coord
            .end_announcement("dev-1", seq, Some(drv.clone()), None)
            .await;

        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert!(
            sink.events().is_empty(),
            "PausedByUser must never auto-resume"
        );
    }

    // 9. Stale session_id rejected on track-advance race
    #[tokio::test(start_paused = true)]
    async fn test_stale_session_id_rejected_on_track_advance_race() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);

        let music_out = coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(180), None),
            )
            .await
            .unwrap();

        // Radio takes over focus
        let radio_out = coord
            .play_media(
                "radio",
                drv.clone(),
                media_req("dev-1", "http://radio/1.m3u8", None, None),
            )
            .await
            .unwrap();
        assert!(radio_out.accepted);
        let _ = sink.take_events();

        // Delayed track-advance from music carrying stale session_id must be rejected
        let stale = coord
            .play_media(
                "music",
                drv.clone(),
                media_req(
                    "dev-1",
                    "http://a/2.mp3",
                    Some(180),
                    music_out.session_id.as_deref(),
                ),
            )
            .await
            .unwrap();
        assert!(!stale.accepted);
        assert_eq!(stale.skipped_reason.as_deref(), Some("stale_session"));

        // Radio must still be the active owner
        let summary = coord.active_media_summary("dev-1").unwrap();
        assert_eq!(summary.owner_kind, "skill");
        assert_eq!(summary.owner_id.as_deref(), Some("radio"));
    }

    #[tokio::test(start_paused = true)]
    async fn callback_may_advance_same_session_only_once() {
        let coord = PlaybackCoordinator::new(Arc::new(MockMediaSink::default()));
        let driver = MockBackend::new("speaker", BackendKind::Agent);
        let first = coord
            .play_media(
                "music",
                driver.clone(),
                media_req("speaker", "http://example.local/first", Some(5), None),
            )
            .await
            .unwrap();
        let session = first.session_id.unwrap();
        advance_and_settle(Duration::from_secs(8)).await;
        let ticket = coord.media_ticket();
        let next = || {
            coord.play_bound(
                "music",
                driver.clone(),
                media_req(
                    "speaker",
                    "http://example.local/next",
                    Some(5),
                    Some(&session),
                ),
                String::new(),
                Some(ticket),
                None,
            )
        };
        assert!(next().await.unwrap().accepted);
        assert!(!next().await.unwrap().accepted);
        coord.release_if_current("music", &session, ticket);
        assert!(coord.active_media_summary("speaker").is_some());
        coord.release_if_current("music", &session, coord.media_ticket());
        assert!(coord.active_media_summary("speaker").is_none());
    }

    // 10. Global stop cancels all timers and focus
    #[tokio::test(start_paused = true)]
    async fn test_global_stop_cancels_all_timers_and_focus() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);

        let music_out = coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(20), None),
            )
            .await
            .unwrap();

        // Start a dialog and enter grace window, then user says "安静"
        coord
            .begin_foreground_dialog("dev-1", "d1".into(), true, None)
            .await;
        coord.end_foreground_dialog("dev-1", "d1", Some(drv.clone()));

        coord.on_global_stop("dev-1", Some(drv.clone())).await;

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "music");
        assert_eq!(Some(evs[0].1.session_id.clone()), music_out.session_id);
        assert_eq!(
            evs[0].1.kind,
            MediaEventKind::FocusLost {
                reason: FocusLossReason::StoppedByUser
            }
        );

        // Fast-forward 60s -> 0 resumes, 0 track_finished
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::task::yield_now().await;
        assert!(sink.events().is_empty());
        assert!(coord.active_media_summary("dev-1").is_none());
    }

    // 11. Hardware startup glitch (592ms) and wake-up premature EOF (73s/119s) must NOT skip tracks
    #[tokio::test(start_paused = true)]
    async fn test_startup_glitch_and_wakeup_premature_eof_do_not_skip_track() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);

        let out = coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(120), None),
            )
            .await
            .unwrap();

        // Warn about a startup finish without advancing the queue.
        advance_and_settle(Duration::from_millis(600)).await;
        coord
            .on_playback_state(
                "dev-1",
                PlaybackStatus::Idle,
                PlaybackEvent::Finished,
                None,
                None,
                Some(drv.clone()),
            )
            .await;
        assert!(sink.events().is_empty());

        // 50s later, wake word stops mediaplayer -> premature Finished suspends media (does NOT emit TrackFinished)
        advance_and_settle(Duration::from_secs(50)).await;
        coord
            .on_playback_state(
                "dev-1",
                PlaybackStatus::Idle,
                PlaybackEvent::Finished,
                None,
                None,
                Some(drv.clone()),
            )
            .await;
        assert!(
            sink.events().is_empty(),
            "premature wake-up EOF must not skip track"
        );

        // 3s later, factory dialog starts and finishes -> resumes same track with ~50s position_ms
        advance_and_settle(Duration::from_secs(3)).await;
        coord
            .begin_foreground_dialog("dev-1", "d-wake".into(), true, None)
            .await;
        coord.end_foreground_dialog("dev-1", "d-wake", Some(drv.clone()));
        advance_and_settle(Duration::from_millis(2_600)).await;

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "music");
        assert_eq!(Some(evs[0].1.session_id.clone()), out.session_id);
        assert!(matches!(
            evs[0].1.kind,
            MediaEventKind::ResumeRequested { position_ms: Some(ms) } if ms >= 50_000
        ));
    }

    #[tokio::test]
    async fn dialog_pcm_cancel_fires_on_stop_and_respects_playback_id() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink);
        coord
            .begin_foreground_dialog("dev-1", "dlg-1".into(), false, None)
            .await;
        let mut cancel = coord
            .watch_dialog_pcm("dev-1", "dlg-1", "reply-pcm".into())
            .expect("register pcm dialog");
        assert!(coord.accepts_event("dev-1", Some("reply-pcm")));
        assert!(!coord.accepts_event("dev-1", None));
        assert!(!coord.accepts_event("dev-1", Some("reply-other")));

        coord.clear_dialog_pcm("dev-1", "dlg-1", "reply-pcm");
        assert!(coord.accepts_event("dev-1", None));

        let mut cancel_after_stop = coord
            .watch_dialog_pcm("dev-1", "dlg-1", "reply-pcm-2".into())
            .expect("re-register pcm dialog");
        coord.on_global_stop("dev-1", None).await;
        assert!((&mut cancel_after_stop).await.is_err());
        // The earlier receiver was cancelled when the registration was cleared.
        assert!((&mut cancel).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn realtime_session_owns_foreground_and_resumes_media_after_grace() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockBackend::new("dev-1", BackendKind::Agent);
        coord
            .play_media(
                "music",
                drv.clone(),
                media_req("dev-1", "http://a/1.mp3", Some(200), None),
            )
            .await
            .unwrap();
        coord
            .begin_realtime_session("dev-1", "rt-1".into(), Some(drv.clone()))
            .await;
        assert!(coord.foreground_active("dev-1"));
        assert!(coord.busy("dev-1"));
        assert!(drv.calls().contains(&BackendCall::Pause));

        coord.end_realtime_session("dev-1", "rt-1", Some(drv.clone()));
        assert!(!coord.foreground_active("dev-1"));
        advance_and_settle(DEFAULT_CONTINUOUS_GRACE + Duration::from_millis(100)).await;
        let events = sink.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "music");
        assert!(matches!(
            events[0].1.kind,
            MediaEventKind::ResumeRequested { .. }
        ));
    }
}
