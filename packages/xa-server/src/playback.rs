use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};
use xa_driver::{PlayUrlCmd, SpeakerDriver};
use xa_protocol::skill::{
    ActiveMediaSummary, CoreMediaPlayOutcome, CoreMediaPlayRequest, CoreMediaStopRequest,
    FocusLossReason, MediaEventKind, MediaEventRequest, priority,
};
use xa_protocol::{InterruptMode, PlaybackAction, PlaybackEvent, PlaybackStatus, RoutingMeta};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaState {
    Idle,
    Playing,
    PausedByUser,
    Suspended(SuspendReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuspendReason {
    Dialog,
    Announcement,
    PcmStream,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ForegroundState {
    None,
    Dialog {
        dialog_id: String,
        is_factory: bool,
        in_grace: bool,
        factory_media_started: bool,
    },
    Announcement {
        seq: u64,
        wait_for_eof: bool,
    },
    PcmStream {
        stream_id: u32,
    },
}

struct DevicePlaybackState {
    owner: MediaOwner,
    media_state: MediaState,
    foreground: ForegroundState,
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
            owner: MediaOwner::None,
            media_state: MediaState::Idle,
            foreground: ForegroundState::None,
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
            MediaState::Playing => "playing",
            MediaState::PausedByUser => "paused_by_user",
            MediaState::Suspended(_) => "suspended",
        };
        match &self.owner {
            MediaOwner::None => None,
            MediaOwner::Skill {
                skill_id, title, ..
            } => Some(ActiveMediaSummary {
                owner_kind: "skill".to_string(),
                owner_id: Some(skill_id.clone()),
                title: title.clone(),
                state: state_str.to_string(),
            }),
            MediaOwner::Factory => Some(ActiveMediaSummary {
                owner_kind: "factory".to_string(),
                owner_id: None,
                title: String::new(),
                state: state_str.to_string(),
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
    devices: Arc<Mutex<HashMap<String, DevicePlaybackState>>>,
    sink: Arc<dyn MediaEventSink>,
    next_session_id: AtomicU64,
    next_announcement_seq: AtomicU64,
    continuous_grace: Duration,
    resume_after_interrupt: AtomicBool,
}

impl PlaybackCoordinator {
    pub fn new(sink: Arc<dyn MediaEventSink>) -> Arc<Self> {
        Self::with_grace(sink, DEFAULT_CONTINUOUS_GRACE)
    }

    pub fn with_grace(sink: Arc<dyn MediaEventSink>, continuous_grace: Duration) -> Arc<Self> {
        Arc::new(Self {
            devices: Arc::new(Mutex::new(HashMap::new())),
            sink,
            next_session_id: AtomicU64::new(1),
            next_announcement_seq: AtomicU64::new(1),
            continuous_grace,
            resume_after_interrupt: AtomicBool::new(true),
        })
    }

    pub fn set_resume_after_interrupt(&self, enabled: bool) {
        self.resume_after_interrupt
            .store(enabled, Ordering::Release);
    }

    pub fn resume_after_interrupt(&self) -> bool {
        self.resume_after_interrupt.load(Ordering::Acquire)
    }

    pub fn active_media_summary(&self, device_id: &str) -> Option<ActiveMediaSummary> {
        let map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        map.get(device_id).and_then(|d| d.summary())
    }

    /// Requests persistent background media playback for `skill_id`.
    ///
    /// - If `req.session_id` is `Some(sid)`, validates that `(skill_id, sid)` still owns focus;
    ///   otherwise rejects with `stale_session`.
    /// - If `req.session_id` is `None`, allocates a fresh `session_id` and revokes any prior
    ///   skill owner via `FocusLost(ReplacedBySkill)`.
    pub async fn play_media(
        self: &Arc<Self>,
        skill_id: &str,
        driver: Arc<dyn SpeakerDriver>,
        req: CoreMediaPlayRequest,
    ) -> Result<CoreMediaPlayOutcome, String> {
        let device_id = driver.device_id().to_string();
        let initial_pos_ms = req.seek_ms.unwrap_or(0);
        let watchdog_remaining = req.duration_sec.filter(|&d| d > 0).map(|d| {
            Duration::from_secs(d)
                .saturating_sub(Duration::from_millis(initial_pos_ms))
                .saturating_add(WATCHDOG_EXTRA)
        });

        let (session_id, revoked_event, watchdog_gen) = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map
                .entry(device_id.clone())
                .or_insert_with(DevicePlaybackState::new);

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
                if !matches {
                    debug!(
                        %device_id,
                        %skill_id,
                        requested_session = %req_sid,
                        "rejecting stale media/play session"
                    );
                    return Ok(CoreMediaPlayOutcome {
                        accepted: false,
                        session_id: Some(req_sid.to_string()),
                        skipped_reason: Some("stale_session".to_string()),
                    });
                }
                (req_sid.to_string(), None)
            } else {
                let new_sid = format!(
                    "ms-{}",
                    self.next_session_id.fetch_add(1, Ordering::Relaxed)
                );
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
                ForegroundState::Dialog { in_grace: true, .. }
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
            dev.media_state = MediaState::Playing;
            let gen = dev.next_gen();

            (sid, revoked, gen)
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

        // Dispatch actual audio URL to the speaker driver.
        if let Err(err) = driver
            .play_url(PlayUrlCmd {
                url: req.url,
                meta: RoutingMeta {
                    dialog_id: req.dialog_id,
                    server_id: None,
                    priority: priority::MUSIC,
                },
                interrupt_first: true,
                seek_ms: req.seek_ms,
            })
            .await
        {
            warn!(%device_id, %skill_id, error = %err, "driver play_url failed during media/play");
            return Err(err.to_string());
        }

        if let Some(wait_dur) = watchdog_remaining {
            self.arm_watchdog(&device_id, &session_id, skill_id, watchdog_gen, wait_dur);
        }

        info!(
            %device_id,
            %skill_id,
            %session_id,
            duration_sec = ?req.duration_sec,
            seek_ms = ?req.seek_ms,
            resumable = req.resumable,
            "media/play started"
        );

        Ok(CoreMediaPlayOutcome {
            accepted: true,
            session_id: Some(session_id),
            skipped_reason: None,
        })
    }

    /// Stops background media for `device_id` (optionally scoped to `req.session_id`).
    pub async fn stop_media(
        &self,
        device_id: &str,
        req: CoreMediaStopRequest,
        driver: Option<Arc<dyn SpeakerDriver>>,
    ) {
        let should_pause = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.get_mut(device_id) else {
                return;
            };
            let matches = match (&dev.owner, req.session_id.as_deref()) {
                (MediaOwner::Skill { session_id, .. }, Some(req_sid)) => session_id == req_sid,
                (MediaOwner::None, _) => false,
                (_, None) => true,
                (MediaOwner::Factory, Some(_)) => false,
            };
            if !matches {
                return;
            }
            dev.abort_all_timers();
            dev.next_gen();
            dev.owner = MediaOwner::None;
            dev.media_state = MediaState::Idle;
            true
        };

        if should_pause {
            if let Some(drv) = driver {
                let _ = drv.playback_ctrl(PlaybackAction::Pause).await;
            }
        }
    }

    /// Marks the current media as explicitly paused by the user (never auto-resumed).
    pub fn user_pause(&self, device_id: &str) {
        let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dev) = map.get_mut(device_id) {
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

    /// Marks a user-paused media session as playing again and re-arms the EOF watchdog if applicable.
    pub fn user_resume(self: &Arc<Self>, device_id: &str) {
        let arm_info = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.get_mut(device_id) else {
                return;
            };
            if dev.media_state != MediaState::PausedByUser {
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

    /// Enters a foreground dialog (factory or local skill).
    /// Suspends currently playing background media and cancels any pending grace-window resume.
    pub async fn begin_foreground_dialog(
        &self,
        device_id: &str,
        dialog_id: String,
        is_factory: bool,
        driver: Option<Arc<dyn SpeakerDriver>>,
    ) {
        let should_pause_driver = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map
                .entry(device_id.to_string())
                .or_insert_with(DevicePlaybackState::new);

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

            dev.foreground = ForegroundState::Dialog {
                dialog_id: dialog_id.clone(),
                is_factory,
                in_grace: false,
                factory_media_started: false,
            };
            pause_drv
        };

        debug!(%device_id, %dialog_id, is_factory, should_pause_driver, "foreground dialog started");

        if should_pause_driver {
            if let Some(drv) = driver {
                if let Err(err) = drv.playback_ctrl(PlaybackAction::Pause).await {
                    debug!(%device_id, error = %err, "pause before local dialog failed");
                }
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
        driver: Option<Arc<dyn SpeakerDriver>>,
    ) {
        self.end_foreground_dialog_with_delay(device_id, dialog_id, driver, None);
    }

    /// Signals that a foreground dialog has finished, optionally waiting an additional
    /// `extra_tts_wait` (e.g. estimated native `SpeakStream` audio duration after `Dialog.Finish`)
    /// plus `continuous_grace` before requesting background media resume.
    pub fn end_foreground_dialog_with_delay(
        self: &Arc<Self>,
        device_id: &str,
        dialog_id: &str,
        driver: Option<Arc<dyn SpeakerDriver>>,
        extra_tts_wait: Option<Duration>,
    ) {
        let schedule_grace_gen = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.get_mut(device_id) else {
                return;
            };

            let (factory_media_started, matches_id, already_in_grace) = match &dev.foreground {
                ForegroundState::Dialog {
                    dialog_id: cur_id,
                    in_grace,
                    factory_media_started,
                    ..
                } => (
                    *factory_media_started,
                    dialog_id.is_empty() || cur_id == dialog_id,
                    *in_grace,
                ),
                _ => return,
            };

            if !matches_id || already_in_grace {
                return;
            }

            if factory_media_started {
                dev.foreground = ForegroundState::None;
                dev.dialog_idle_notify.notify_waiters();
                return;
            }

            if dev.pending_announcements > 0 {
                // Hand off foreground immediately to queued announcement without resuming media in between.
                dev.foreground = ForegroundState::None;
                dev.dialog_idle_notify.notify_waiters();
                return;
            }

            if matches!(dev.media_state, MediaState::Suspended(_)) {
                if let ForegroundState::Dialog { in_grace, .. } = &mut dev.foreground {
                    *in_grace = true;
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
            let wait = extra_tts_wait
                .unwrap_or(Duration::ZERO)
                .saturating_add(self.continuous_grace);
            let handle = tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                coord.on_grace_expired(&dev_id, gen, driver).await;
            });

            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(dev) = map.get_mut(device_id) {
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

    async fn on_grace_expired(
        &self,
        device_id: &str,
        expected_gen: u64,
        driver: Option<Arc<dyn SpeakerDriver>>,
    ) {
        let should_resume = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.get_mut(device_id) else {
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
            self.dispatch_resume(device_id, driver).await;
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
        driver: Arc<dyn SpeakerDriver>,
        window: Duration,
    ) {
        self.begin_foreground_dialog(device_id, dialog_id.clone(), true, None)
            .await;

        let gen = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.get_mut(device_id) else {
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
                let map = coord.devices.lock().unwrap_or_else(|e| e.into_inner());
                let Some(dev) = map.get(&dev_id) else {
                    return;
                };
                if dev.timer_gen != gen {
                    return;
                }
            }
            let _ = driver.playback_ctrl(PlaybackAction::GetStatus).await;
            if driver.playback_status() == PlaybackStatus::Playing {
                coord.on_factory_media_started(&dev_id, &dialog_id).await;
            } else {
                coord.end_foreground_dialog(&dev_id, &dialog_id, Some(driver));
            }
        });

        let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dev) = map.get_mut(device_id) {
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
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map
                .entry(device_id.to_string())
                .or_insert_with(DevicePlaybackState::new);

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

            dev.owner = MediaOwner::Factory;
            dev.media_state = MediaState::Playing;
            dev.foreground = ForegroundState::None;
            dev.dialog_idle_notify.notify_waiters();
            revoked
        };

        if let Some((old_skill, ev)) = revoked {
            info!(
                %device_id,
                %dialog_id,
                old_skill = %old_skill,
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
        driver: Arc<dyn SpeakerDriver>,
        wait_for_eof: bool,
    ) -> u64 {
        loop {
            let wait_notify = {
                let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
                let dev = map
                    .entry(device_id.to_string())
                    .or_insert_with(DevicePlaybackState::new);

                if matches!(
                    dev.foreground,
                    ForegroundState::Dialog {
                        in_grace: false,
                        ..
                    }
                ) {
                    dev.pending_announcements += 1;
                    Some(dev.dialog_idle_notify.clone())
                } else {
                    None
                }
            };

            let Some(notify) = wait_notify else {
                break;
            };
            notify.notified().await;
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(dev) = map.get_mut(device_id) {
                dev.pending_announcements = dev.pending_announcements.saturating_sub(1);
            }
        }

        let seq = self.next_announcement_seq.fetch_add(1, Ordering::Relaxed);
        let should_pause_driver = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map
                .entry(device_id.to_string())
                .or_insert_with(DevicePlaybackState::new);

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

        if should_pause_driver {
            if let Err(err) = driver.playback_ctrl(PlaybackAction::Pause).await {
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
        driver: Option<Arc<dyn SpeakerDriver>>,
        delayed_resume: Option<Duration>,
    ) {
        let (should_resume, gen) = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.get_mut(device_id) else {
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
                    let map = coord.devices.lock().unwrap_or_else(|e| e.into_inner());
                    map.get(&dev_id)
                        .map(|d| {
                            d.timer_gen == gen
                                && d.foreground == ForegroundState::None
                                && matches!(d.media_state, MediaState::Suspended(_))
                        })
                        .unwrap_or(false)
                };
                if still_valid {
                    coord.dispatch_resume(&dev_id, driver).await;
                }
            });

            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(dev) = map.get_mut(device_id) {
                if dev.timer_gen == gen {
                    dev.cloud_resume_task = Some(handle);
                } else {
                    handle.abort();
                }
            } else {
                handle.abort();
            }
        } else {
            self.dispatch_resume(device_id, driver).await;
        }
    }

    /// Enters a foreground PCM stream (suspends background media without revoking focus).
    pub async fn begin_pcm_stream(
        &self,
        device_id: &str,
        stream_id: u32,
        driver: Option<Arc<dyn SpeakerDriver>>,
    ) {
        let should_pause = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map
                .entry(device_id.to_string())
                .or_insert_with(DevicePlaybackState::new);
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
            if let Some(drv) = driver {
                let _ = drv.playback_ctrl(PlaybackAction::Pause).await;
            }
        }
    }

    /// Ends a foreground PCM stream and resumes suspended background media if any.
    pub async fn end_pcm_stream(
        &self,
        device_id: &str,
        stream_id: u32,
        driver: Option<Arc<dyn SpeakerDriver>>,
    ) {
        let should_resume = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.get_mut(device_id) else {
                return;
            };
            if dev.foreground != (ForegroundState::PcmStream { stream_id }) {
                return;
            }
            dev.foreground = ForegroundState::None;
            matches!(dev.media_state, MediaState::Suspended(_))
        };

        if should_resume {
            self.dispatch_resume(device_id, driver).await;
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
        driver: Option<Arc<dyn SpeakerDriver>>,
    ) {
        enum Action {
            None,
            ResumeBackground,
            EmitTrackFinished(String, MediaEventRequest),
            SchedulePrematureFallback(u64),
        }

        let action = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.get_mut(device_id) else {
                return;
            };

            if event == PlaybackEvent::Finished {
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
                } else if dev.foreground == ForegroundState::None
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
                        let elapsed_since_start = playing_since
                            .map(|t| t.elapsed())
                            .unwrap_or(Duration::ZERO);
                        let total_played_sec = tracked_pos_ms
                            .saturating_add(elapsed_since_start.as_millis() as u64)
                            / 1000;

                        if elapsed_since_start < STARTUP_EOF_GRACE {
                            debug!(
                                %device_id,
                                %skill_id,
                                elapsed_ms = elapsed_since_start.as_millis() as u64,
                                "ignoring startup buffer-transition PlaybackEvent::Finished glitch"
                            );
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
                    && dev.foreground == ForegroundState::None
                {
                    if let (
                        Some(pos),
                        MediaOwner::Skill {
                            position_ms: tracked,
                            playing_since,
                            ..
                        },
                    ) = (position_ms, &mut dev.owner)
                    {
                        *tracked = pos;
                        *playing_since = Some(Instant::now());
                    }
                }
                Action::None
            }
        };

        match action {
            Action::None => {}
            Action::ResumeBackground => {
                self.dispatch_resume(device_id, driver).await;
            }
            Action::EmitTrackFinished(skill_id, req) => {
                info!(%device_id, %skill_id, session_id = %req.session_id, "natural EOF -> track_finished");
                self.sink.send_media_event(&skill_id, req).await;
            }
            Action::SchedulePrematureFallback(gen) => {
                let coord = self.clone();
                let dev_id = device_id.to_string();
                let handle = tokio::spawn(async move {
                    tokio::time::sleep(PREMATURE_EOF_FALLBACK).await;
                    coord.on_grace_expired(&dev_id, gen, driver).await;
                });
                let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(dev) = map.get_mut(device_id) {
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
    pub async fn on_global_stop(
        &self,
        device_id: &str,
        driver: Option<Arc<dyn SpeakerDriver>>,
    ) {
        let revoked = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let dev = map
                .entry(device_id.to_string())
                .or_insert_with(DevicePlaybackState::new);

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

            dev.owner = MediaOwner::None;
            dev.media_state = MediaState::Idle;
            revoked
        };

        if let Some(drv) = driver {
            let _ = drv.interrupt(None, InterruptMode::Soft).await;
            let _ = drv.playback_ctrl(PlaybackAction::Pause).await;
        }

        if let Some((skill_id, ev)) = revoked {
            info!(%device_id, %skill_id, "global stop -> focus_lost(stopped_by_user)");
            self.sink.send_media_event(&skill_id, ev).await;
        }
    }

    /// Device disconnected / went offline: clears timers & focus and notifies current skill.
    pub async fn on_device_offline(&self, device_id: &str) {
        let revoked = {
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.get_mut(device_id) else {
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
                let mut map = coord.devices.lock().unwrap_or_else(|e| e.into_inner());
                let Some(dev) = map.get_mut(&dev_id) else {
                    return;
                };
                if dev.timer_gen != expected_gen {
                    return;
                }
                dev.watchdog_task = None;
                dev.media_state == MediaState::Playing
                    && dev.foreground == ForegroundState::None
                    && matches!(
                        &dev.owner,
                        MediaOwner::Skill {
                            skill_id: cur_sk,
                            session_id: cur_sid,
                            ..
                        } if cur_sk == &sk && cur_sid == &sid
                    )
            };

            if should_emit {
                info!(device_id = %dev_id, skill_id = %sk, session_id = %sid, "EOF watchdog fired -> track_finished");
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

        let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dev) = map.get_mut(device_id) {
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

    async fn dispatch_resume(&self, device_id: &str, driver: Option<Arc<dyn SpeakerDriver>>) {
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
            let mut map = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let Some(dev) = map.get_mut(device_id) else {
                return;
            };
            if !matches!(dev.media_state, MediaState::Suspended(_)) {
                return;
            }
            match &dev.owner {
                MediaOwner::Skill {
                    skill_id,
                    session_id,
                    resumable: true,
                    position_ms,
                    ..
                } => ResumeAction::NotifySkill(
                    skill_id.clone(),
                    MediaEventRequest {
                        device_id: device_id.to_string(),
                        session_id: session_id.clone(),
                        kind: MediaEventKind::ResumeRequested {
                            position_ms: if *position_ms > 0 {
                                Some(*position_ms)
                            } else {
                                None
                            },
                        },
                    },
                ),
                MediaOwner::Skill {
                    resumable: false, ..
                } => {
                    dev.owner = MediaOwner::None;
                    dev.media_state = MediaState::Idle;
                    ResumeAction::None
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
                    %device_id,
                    %skill_id,
                    session_id = %req.session_id,
                    event = ?req.kind,
                    "dispatching resume_requested to media owner"
                );
                self.sink.send_media_event(&skill_id, req).await;
            }
            ResumeAction::PlayFactory => {
                if let Some(drv) = driver {
                    let _ = drv.playback_ctrl(PlaybackAction::Play).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xa_driver::{DriverResult, PcmStreamHandle, PcmStreamParams, SpeakCmd};
    use xa_protocol::DeviceInfo;
    use xa_protocol::skill::DriverMode;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum DriverCall {
        PlayUrl { url: String, seek_ms: Option<u64> },
        Speak(String),
        Pause,
        Play,
        Interrupt,
    }

    struct MockDriver {
        device_id: String,
        mode: DriverMode,
        status: Mutex<PlaybackStatus>,
        calls: Mutex<Vec<DriverCall>>,
    }

    impl MockDriver {
        fn new(device_id: &str, mode: DriverMode) -> Arc<Self> {
            Arc::new(Self {
                device_id: device_id.to_string(),
                mode,
                status: Mutex::new(PlaybackStatus::Idle),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> Vec<DriverCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SpeakerDriver for MockDriver {
        fn device_id(&self) -> &str {
            &self.device_id
        }
        fn mode(&self) -> DriverMode {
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
        async fn speak(&self, cmd: SpeakCmd) -> DriverResult<()> {
            self.calls.lock().unwrap().push(DriverCall::Speak(cmd.text));
            Ok(())
        }
        async fn play_url(&self, cmd: PlayUrlCmd) -> DriverResult<()> {
            *self.status.lock().unwrap() = PlaybackStatus::Playing;
            self.calls.lock().unwrap().push(DriverCall::PlayUrl {
                url: cmd.url,
                seek_ms: cmd.seek_ms,
            });
            Ok(())
        }
        async fn interrupt(
            &self,
            _dialog_id: Option<String>,
            _mode: InterruptMode,
        ) -> DriverResult<()> {
            *self.status.lock().unwrap() = PlaybackStatus::Idle;
            self.calls.lock().unwrap().push(DriverCall::Interrupt);
            Ok(())
        }
        async fn playback_ctrl(&self, action: PlaybackAction) -> DriverResult<()> {
            match action {
                PlaybackAction::Pause => {
                    *self.status.lock().unwrap() = PlaybackStatus::Paused;
                    self.calls.lock().unwrap().push(DriverCall::Pause);
                }
                PlaybackAction::Play => {
                    *self.status.lock().unwrap() = PlaybackStatus::Playing;
                    self.calls.lock().unwrap().push(DriverCall::Play);
                }
                PlaybackAction::GetStatus | PlaybackAction::SetVolume { .. } => {}
            }
            Ok(())
        }
        async fn send_wol(&self, _mac: &str, _broadcast: &str, _port: u16) -> DriverResult<()> {
            Ok(())
        }
        async fn open_pcm_stream(&self, _params: PcmStreamParams) -> DriverResult<PcmStreamHandle> {
            Err(xa_driver::DriverError::Unsupported("mock".into()))
        }
        fn shutdown(&self) {}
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
        device_id: &str,
        url: &str,
        duration_sec: Option<u64>,
        session_id: Option<&str>,
    ) -> CoreMediaPlayRequest {
        CoreMediaPlayRequest {
            device_id: device_id.to_string(),
            session_id: session_id.map(String::from),
            url: url.to_string(),
            title: "Track".to_string(),
            duration_sec,
            seek_ms: None,
            resumable: true,
            force: false,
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

    // 1. Natural EOF (Enhanced) + duration_sec+2s watchdog EOF (Cloud)
    #[tokio::test(start_paused = true)]
    async fn test_continuous_playlist_natural_and_watchdog_eof() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv_enh = MockDriver::new("dev-enh", DriverMode::EnhancedLan);
        let drv_cloud = MockDriver::new("dev-cloud", DriverMode::Cloud);

        // Enhanced: natural PlaybackEvent::Finished arrives at 55s of a 60s track before 62s watchdog
        let out_enh = coord
            .play_media("music", drv_enh.clone(), media_req("dev-enh", "http://a/1.mp3", Some(60), None))
            .await
            .unwrap();
        assert!(out_enh.accepted);
        advance_and_settle(Duration::from_secs(55)).await;
        coord
            .on_playback_state("dev-enh", PlaybackStatus::Idle, PlaybackEvent::Finished, None, None, Some(drv_enh.clone()))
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
            .play_media("music", drv_cloud.clone(), media_req("dev-cloud", "http://a/2.mp3", Some(10), None))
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
        let drv = MockDriver::new("dev-1", DriverMode::EnhancedLan);

        let out = coord
            .play_media("music", drv.clone(), media_req("dev-1", "http://a/1.mp3", Some(200), None))
            .await
            .unwrap();

        // Telemetry reports 42s played
        coord
            .on_playback_state("dev-1", PlaybackStatus::Playing, PlaybackEvent::StateChanged, Some(42_000), Some(200_000), None)
            .await;

        // Turn 1 starts -> suspends music
        coord.begin_foreground_dialog("dev-1", "d1".into(), true, None).await;
        // Turn 1 finishes -> enters 2.5s grace window
        coord.end_foreground_dialog("dev-1", "d1", Some(drv.clone()));
        advance_and_settle(Duration::from_millis(1_500)).await;
        assert!(sink.events().is_empty(), "must not resume inside 2.5s grace window");

        // Turn 2 starts inside grace window -> cancels grace timer!
        coord.begin_foreground_dialog("dev-1", "d2".into(), true, None).await;
        advance_and_settle(Duration::from_secs(5)).await;
        assert!(sink.events().is_empty(), "must stay suspended throughout turn 2");

        // Turn 2 finishes -> wait full 2.5s grace window
        coord.end_foreground_dialog("dev-1", "d2", Some(drv.clone()));
        advance_and_settle(Duration::from_millis(2_600)).await;

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "music");
        assert_eq!(Some(evs[0].1.session_id.clone()), out.session_id);
        assert_eq!(
            evs[0].1.kind,
            MediaEventKind::ResumeRequested { position_ms: Some(42_000) }
        );
    }

    // 3. Multi-turn LLM thinking (5s) + long reply (20s) + follow-up never interrupted
    #[tokio::test(start_paused = true)]
    async fn test_multi_turn_llm_thinking_and_long_reply_never_interrupted() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockDriver::new("dev-1", DriverMode::EnhancedLan);

        let out = coord
            .play_media("music", drv.clone(), media_req("dev-1", "http://a/1.mp3", Some(180), None))
            .await
            .unwrap();

        // LLM turn 1 starts -> pauses speaker & suspends music
        coord.begin_foreground_dialog("dev-1", "llm-1".into(), false, Some(drv.clone())).await;
        assert!(drv.calls().contains(&DriverCall::Pause));

        // 5s thinking + 20s long TTS reply -> 0 resume events
        advance_and_settle(Duration::from_secs(25)).await;
        assert!(sink.events().is_empty());

        // Turn 1 ends, user follows up 1s later
        coord.end_foreground_dialog("dev-1", "llm-1", Some(drv.clone()));
        advance_and_settle(Duration::from_secs(1)).await;
        coord.begin_foreground_dialog("dev-1", "llm-2".into(), false, Some(drv.clone())).await;
        advance_and_settle(Duration::from_secs(10)).await;
        assert!(sink.events().is_empty());

        // Turn 2 ends -> after 2.5s grace, music receives single ResumeRequested
        coord.end_foreground_dialog("dev-1", "llm-2", Some(drv.clone()));
        advance_and_settle(Duration::from_millis(2_600)).await;

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "music");
        assert_eq!(Some(evs[0].1.session_id.clone()), out.session_id);
        assert!(matches!(evs[0].1.kind, MediaEventKind::ResumeRequested { .. }));
    }

    // 4. Skill switch (music -> radio) immediately revokes music focus; subsequent Q&A only resumes radio
    #[tokio::test(start_paused = true)]
    async fn test_skill_switch_music_to_radio_revokes_music_focus() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockDriver::new("dev-1", DriverMode::EnhancedLan);

        let music_out = coord
            .play_media("music", drv.clone(), media_req("dev-1", "http://a/1.mp3", Some(180), None))
            .await
            .unwrap();

        let radio_out = coord
            .play_media("radio", drv.clone(), media_req("dev-1", "http://radio/live.m3u8", None, None))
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
        coord.begin_foreground_dialog("dev-1", "weather-1".into(), true, None).await;
        coord.end_foreground_dialog("dev-1", "weather-1", Some(drv.clone()));
        advance_and_settle(Duration::from_millis(2_600)).await;

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "radio");
        assert_eq!(Some(evs[0].1.session_id.clone()), radio_out.session_id);
        assert!(matches!(evs[0].1.kind, MediaEventKind::ResumeRequested { .. }));
    }

    // 5. Factory AudioPlayer.Play takeover revokes music focus; dialog finish never revives music
    #[tokio::test(start_paused = true)]
    async fn test_factory_audio_player_takeover_revokes_music_focus() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockDriver::new("dev-1", DriverMode::EnhancedLan);

        let music_out = coord
            .play_media("music", drv.clone(), media_req("dev-1", "http://a/1.mp3", Some(180), None))
            .await
            .unwrap();

        coord.begin_foreground_dialog("dev-1", "d-jay".into(), true, None).await;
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
        let drv = MockDriver::new("dev-1", DriverMode::EnhancedLan);

        coord
            .play_media("music", drv.clone(), media_req("dev-1", "http://a/1.mp3", Some(180), None))
            .await
            .unwrap();

        // Dialog starts
        coord.begin_foreground_dialog("dev-1", "d1".into(), true, None).await;

        // Spawn schedule announcement while dialog is active
        let coord_ann = coord.clone();
        let drv_ann = drv.clone();
        let ann_started = Arc::new(AtomicBool::new(false));
        let ann_started_clone = ann_started.clone();
        let ann_task = tokio::spawn(async move {
            let seq = coord_ann.begin_announcement("dev-1", drv_ann.clone(), false).await;
            ann_started_clone.store(true, Ordering::Release);
            tokio::time::sleep(Duration::from_secs(3)).await;
            coord_ann.end_announcement("dev-1", seq, Some(drv_ann), None).await;
        });

        tokio::task::yield_now().await;
        assert!(!ann_started.load(Ordering::Acquire), "announcement must wait for active dialog");

        // Dialog finishes -> announcement acquires foreground immediately without resuming music in between
        coord.end_foreground_dialog("dev-1", "d1", Some(drv.clone()));
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(ann_started.load(Ordering::Acquire));
        assert!(sink.events().is_empty(), "music must not flash before announcement finishes");

        // Advance 3s for announcement to complete
        tokio::time::advance(Duration::from_secs(3)).await;
        ann_task.await.unwrap();

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1, "music must receive exactly one ResumeRequested");
        assert_eq!(evs[0].0, "music");
        assert!(matches!(evs[0].1.kind, MediaEventKind::ResumeRequested { .. }));
    }

    // 7. Foreground transient play_url (e.g. Webhook short audio) suspends & resumes background media
    #[tokio::test(start_paused = true)]
    async fn test_webhook_transient_play_url_resumes_background_media() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockDriver::new("dev-1", DriverMode::EnhancedLan);

        let music_out = coord
            .play_media("music", drv.clone(), media_req("dev-1", "http://a/1.mp3", Some(180), None))
            .await
            .unwrap();

        // Webhook plays a transient 8s audio clip
        let _seq = coord.begin_announcement("dev-1", drv.clone(), true).await;
        assert!(sink.events().is_empty(), "transient audio must not revoke music focus");

        // 8s later, speaker reports PlaybackEvent::Finished for the transient clip
        tokio::time::advance(Duration::from_secs(8)).await;
        coord
            .on_playback_state("dev-1", PlaybackStatus::Idle, PlaybackEvent::Finished, None, None, Some(drv.clone()))
            .await;

        let evs = sink.take_events();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].0, "music");
        assert_eq!(Some(evs[0].1.session_id.clone()), music_out.session_id);
        assert!(matches!(evs[0].1.kind, MediaEventKind::ResumeRequested { .. }));
    }

    // 8. User-paused media never auto-resumes after proactive announcement
    #[tokio::test(start_paused = true)]
    async fn test_user_paused_media_never_auto_resumes_after_announcement() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockDriver::new("dev-1", DriverMode::EnhancedLan);

        coord
            .play_media("music", drv.clone(), media_req("dev-1", "http://a/1.mp3", Some(180), None))
            .await
            .unwrap();

        // User explicitly pauses
        coord.user_pause("dev-1");

        // Schedule announcement runs and finishes
        let seq = coord.begin_announcement("dev-1", drv.clone(), false).await;
        coord.end_announcement("dev-1", seq, Some(drv.clone()), None).await;

        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert!(sink.events().is_empty(), "PausedByUser must never auto-resume");
    }

    // 9. Stale session_id rejected on track-advance race
    #[tokio::test(start_paused = true)]
    async fn test_stale_session_id_rejected_on_track_advance_race() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockDriver::new("dev-1", DriverMode::EnhancedLan);

        let music_out = coord
            .play_media("music", drv.clone(), media_req("dev-1", "http://a/1.mp3", Some(180), None))
            .await
            .unwrap();

        // Radio takes over focus
        let radio_out = coord
            .play_media("radio", drv.clone(), media_req("dev-1", "http://radio/1.m3u8", None, None))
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

    // 10. Global stop cancels all timers and focus
    #[tokio::test(start_paused = true)]
    async fn test_global_stop_cancels_all_timers_and_focus() {
        let sink = Arc::new(MockMediaSink::default());
        let coord = PlaybackCoordinator::new(sink.clone());
        let drv = MockDriver::new("dev-1", DriverMode::EnhancedLan);

        let music_out = coord
            .play_media("music", drv.clone(), media_req("dev-1", "http://a/1.mp3", Some(20), None))
            .await
            .unwrap();

        // Start a dialog and enter grace window, then user says "安静"
        coord.begin_foreground_dialog("dev-1", "d1".into(), true, None).await;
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
        let drv = MockDriver::new("dev-1", DriverMode::EnhancedLan);

        let out = coord
            .play_media("music", drv.clone(), media_req("dev-1", "http://a/1.mp3", Some(120), None))
            .await
            .unwrap();

        // 600ms startup buffer glitch -> completely ignored
        advance_and_settle(Duration::from_millis(600)).await;
        coord
            .on_playback_state("dev-1", PlaybackStatus::Idle, PlaybackEvent::Finished, None, None, Some(drv.clone()))
            .await;
        assert!(sink.events().is_empty());

        // 50s later, wake word stops mediaplayer -> premature Finished suspends media (does NOT emit TrackFinished)
        advance_and_settle(Duration::from_secs(50)).await;
        coord
            .on_playback_state("dev-1", PlaybackStatus::Idle, PlaybackEvent::Finished, None, None, Some(drv.clone()))
            .await;
        assert!(sink.events().is_empty(), "premature wake-up EOF must not skip track");

        // 3s later, factory dialog starts and finishes -> resumes same track with ~50s position_ms
        advance_and_settle(Duration::from_secs(3)).await;
        coord.begin_foreground_dialog("dev-1", "d-wake".into(), true, None).await;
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
}
