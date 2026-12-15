use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, RwLock};

use std::time::Duration;

use anyhow::{Result, bail};
use chrono::{Datelike, Local, NaiveTime, Weekday};
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedMutexGuard, oneshot};
use tracing::{debug, info, warn};
use xa_driver::{PlayUrlCmd, SpeakCmd, SpeakerDriver};
use xa_protocol::skill::{ArbiterOutcome, DriverMode, priority};
use xa_protocol::{PlaybackAction, PlaybackStatus, RoutingMeta};

use crate::store::{DndDaySlot, DndPolicy, PersistentStore};

const MAX_QUEUE_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerSource {
    Voice,
    Proactive,
}

#[derive(Debug, Clone)]
pub enum AudioAction {
    Speak {
        text: String,
        dialog_id: Option<String>,
        interrupt_first: bool,
    },
    PlayUrl {
        url: String,
        dialog_id: Option<String>,
        interrupt_first: bool,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct QueueDeviceSnapshot {
    pub device_id: String,
    pub active: bool,
    pub pending_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueueSnapshot {
    pub dnd: DndPolicy,
    pub dnd_active_now: bool,
    pub devices: Vec<QueueDeviceSnapshot>,
}

/// Exclusive lease held for the lifetime of an arbitrated real-time PCM stream.
pub struct StreamLease {
    _guard: OwnedMutexGuard<()>,
}

struct QueuedItem {
    priority: i32,
    seq: u64,
    source: TriggerSource,
    force: bool,
    action: AudioAction,
    driver: Arc<dyn SpeakerDriver>,
    done_tx: oneshot::Sender<Result<ArbiterOutcome>>,
    eval_time_override: Option<NaiveTime>,
}

impl PartialEq for QueuedItem {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority && self.seq == other.seq
    }
}

impl Eq for QueuedItem {}

impl PartialOrd for QueuedItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueuedItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // Higher priority first; for ties, lower seq (earlier submission) first.
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

struct DeviceQueue {
    heap: Mutex<BinaryHeap<QueuedItem>>,
    active: Mutex<bool>,
    notify: Notify,
    exec_lock: Arc<AsyncMutex<()>>,
    last_seq: Arc<AtomicU64>,
}

impl DeviceQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            heap: Mutex::new(BinaryHeap::new()),
            active: Mutex::new(false),
            notify: Notify::new(),
            exec_lock: Arc::new(AsyncMutex::new(())),
            last_seq: Arc::new(AtomicU64::new(0)),
        })
    }

    fn spawn_worker(self: &Arc<Self>, device_id: String, dnd: Arc<RwLock<DndPolicy>>) {
        let queue = self.clone();
        tokio::spawn(async move {
            loop {
                let next_item = {
                    let mut heap = queue.heap.lock().unwrap_or_else(|e| e.into_inner());
                    heap.pop()
                };

                let Some(item) = next_item else {
                    queue.notify.notified().await;
                    continue;
                };

                // Discard requests whose caller already timed out or disconnected.
                if item.done_tx.is_closed() {
                    debug!(%device_id, seq = item.seq, "discarding canceled queued audio request");
                    continue;
                }

                // Serialize with any active PCM stream lease on this device.
                let _exec_guard = queue.exec_lock.lock().await;

                // Re-check cancellation and DND immediately before execution.
                if item.done_tx.is_closed() {
                    continue;
                }
                let policy = dnd.read().unwrap_or_else(|e| e.into_inner()).clone();
                let eval_time = item.eval_time_override.unwrap_or_else(|| Local::now().time());
                if policy.enabled
                    && is_in_dnd_window(&policy, eval_time)
                    && !item.force
                    && item.source != TriggerSource::Voice
                {
                    info!(%device_id, "skipped queued proactive playback after DND became active");
                    let _ = item.done_tx.send(Ok(ArbiterOutcome {
                        accepted: false,
                        skipped_reason: Some("dnd_active".to_string()),
                    }));
                    continue;
                }

                {
                    let mut act = queue.active.lock().unwrap_or_else(|e| e.into_inner());
                    *act = true;
                }
                queue.last_seq.store(item.seq, AtomicOrdering::Release);

                let res = execute_audio_item(
                    &device_id,
                    &item,
                    policy.resume_music_after_interrupt,
                    queue.last_seq.clone(),
                )
                .await
                .map(|()| ArbiterOutcome {
                    accepted: true,
                    skipped_reason: None,
                });
                let _ = item.done_tx.send(res);

                {
                    let mut act = queue.active.lock().unwrap_or_else(|e| e.into_inner());
                    *act = false;
                }
            }
        });
    }
}

fn estimate_tts_duration(text: &str) -> Duration {
    let chars = text.chars().filter(|c| !c.is_whitespace()).count() as u64;
    let ms = (chars.saturating_mul(260) + 2_500).clamp(3_000, 30_000);
    Duration::from_millis(ms)
}

async fn execute_audio_item(
    device_id: &str,
    item: &QueuedItem,
    resume_music: bool,
    last_seq: Arc<AtomicU64>,
) -> Result<()> {
    let is_cloud = item.driver.mode() == DriverMode::Cloud;
    let is_high_prio_speak =
        matches!(item.action, AudioAction::Speak { .. }) && item.priority > priority::MUSIC;

    // For Cloud proactive speaks (e.g. schedule reminders), query live playback status first
    // so we don't rely on stale cached status, pause before TTS, and resume asynchronously
    // after the estimated TTS duration so TTS is never cut off.
    let should_cloud_delayed_resume = if is_cloud
        && is_high_prio_speak
        && resume_music
        && item.source == TriggerSource::Proactive
    {
        if let Err(err) = item.driver.playback_ctrl(PlaybackAction::GetStatus).await {
            debug!(%device_id, error = %err, "failed to refresh cloud playback status before proactive speak");
        }
        item.driver.playback_status() == PlaybackStatus::Playing
    } else {
        false
    };

    let should_sync_pause_resume = !is_cloud
        && is_high_prio_speak
        && resume_music
        && item.driver.playback_status() == PlaybackStatus::Playing;

    if should_sync_pause_resume || should_cloud_delayed_resume {
        debug!(%device_id, cloud = is_cloud, "pausing playing music before high-priority speak");
        if let Err(err) = item.driver.playback_ctrl(PlaybackAction::Pause).await {
            warn!(%device_id, error = %err, "failed to pause music before speak");
        }
    }

    let exec_res = match &item.action {
        AudioAction::Speak {
            text,
            dialog_id,
            interrupt_first,
        } => {
            item.driver
                .speak(SpeakCmd {
                    text: text.clone(),
                    meta: RoutingMeta {
                        dialog_id: dialog_id.clone(),
                        server_id: None,
                        priority: item.priority,
                    },
                    interrupt_first: *interrupt_first,
                })
                .await
        }
        AudioAction::PlayUrl {
            url,
            dialog_id,
            interrupt_first,
        } => {
            let res = item
                .driver
                .play_url(PlayUrlCmd {
                    url: url.clone(),
                    meta: RoutingMeta {
                        dialog_id: dialog_id.clone(),
                        server_id: None,
                        priority: item.priority,
                    },
                    interrupt_first: *interrupt_first,
                })
                .await;
            if let Err(ref err) = res {
                warn!(%device_id, mode = ?item.driver.mode(), error = %err, "driver play_url execution failed");
            }
            res
        }
    };

    if should_sync_pause_resume {
        debug!(%device_id, "resuming music after high-priority speak");
        if let Err(err) = item.driver.playback_ctrl(PlaybackAction::Play).await {
            warn!(%device_id, error = %err, "failed to resume music after speak");
        }
    } else if should_cloud_delayed_resume && exec_res.is_ok() {
        if let AudioAction::Speak { text, .. } = &item.action {
            let delay = estimate_tts_duration(text);
            let driver = item.driver.clone();
            let dev_id = device_id.to_string();
            let expected_seq = item.seq;
            info!(
                device_id = %dev_id,
                delay_ms = delay.as_millis() as u64,
                "scheduling delayed cloud music/radio resume after proactive TTS"
            );
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                if last_seq.load(AtomicOrdering::Acquire) != expected_seq {
                    debug!(
                        device_id = %dev_id,
                        "skipping delayed cloud resume because a newer audio item ran"
                    );
                    return;
                }
                if let Err(err) = driver.playback_ctrl(PlaybackAction::Play).await {
                    warn!(device_id = %dev_id, error = %err, "failed to resume cloud playback after proactive TTS");
                } else {
                    info!(device_id = %dev_id, "resumed cloud playback after proactive TTS");
                }
            });
        }
    }

    exec_res.map_err(|e| anyhow::anyhow!("{e}"))
}

pub struct AudioArbiter {
    store: PersistentStore,
    dnd: Arc<RwLock<DndPolicy>>,
    dnd_write_lock: Mutex<()>,
    queues: Mutex<HashMap<String, Arc<DeviceQueue>>>,
    seq: AtomicU64,
}

impl AudioArbiter {
    pub fn new(store: PersistentStore) -> Result<Self> {
        let mut dnd = store.load_dnd()?;
        normalize_dnd_policy(&mut dnd);
        Ok(Self {
            store,
            dnd: Arc::new(RwLock::new(dnd)),
            dnd_write_lock: Mutex::new(()),
            queues: Mutex::new(HashMap::new()),
            seq: AtomicU64::new(1),
        })
    }

    pub fn get_dnd(&self) -> DndPolicy {
        self.dnd.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_dnd(&self, mut policy: DndPolicy) -> Result<DndPolicy> {
        normalize_dnd_policy(&mut policy);
        validate_hhmm(&policy.start_time)?;
        validate_hhmm(&policy.end_time)?;
        for (day, slot) in &policy.schedule {
            validate_hhmm(&slot.start_time)
                .map_err(|e| anyhow::anyhow!("day {day} start_time invalid: {e}"))?;
            validate_hhmm(&slot.end_time)
                .map_err(|e| anyhow::anyhow!("day {day} end_time invalid: {e}"))?;
        }
        let _write_guard = self.dnd_write_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.store.save_dnd(&policy)?;
        {
            let mut guard = self.dnd.write().unwrap_or_else(|e| e.into_inner());
            *guard = policy.clone();
        }
        info!(
            enabled = policy.enabled,
            days_enabled = policy.schedule.values().filter(|s| s.enabled).count(),
            "updated global DND policy"
        );
        Ok(policy)
    }

    pub fn queue_snapshot(&self) -> QueueSnapshot {
        let dnd = self.get_dnd();
        let dnd_active_now = is_in_dnd_window(&dnd, Local::now().time());
        let queues = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        let mut devices: Vec<QueueDeviceSnapshot> = queues
            .iter()
            .map(|(device_id, q)| {
                let pending_count = q.heap.lock().unwrap_or_else(|e| e.into_inner()).len();
                let active = *q.active.lock().unwrap_or_else(|e| e.into_inner());
                QueueDeviceSnapshot {
                    device_id: device_id.clone(),
                    active,
                    pending_count,
                }
            })
            .collect();
        devices.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        QueueSnapshot {
            dnd,
            dnd_active_now,
            devices,
        }
    }

    fn get_or_create_queue(&self, device_id: &str) -> Arc<DeviceQueue> {
        let mut map = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(device_id.to_string())
            .or_insert_with(|| {
                let q = DeviceQueue::new();
                q.spawn_worker(device_id.to_string(), self.dnd.clone());
                q
            })
            .clone()
    }

    /// Evaluates DND and acquires an exclusive device lease for a real-time PCM stream.
    /// Returns `Ok(None)` if skipped due to DND.
    pub async fn acquire_stream_lease(
        &self,
        device_id: &str,
        source: TriggerSource,
        force: bool,
    ) -> Result<Option<StreamLease>> {
        let policy = self.get_dnd();
        if policy.enabled
            && is_in_dnd_window(&policy, Local::now().time())
            && !force
            && source != TriggerSource::Voice
        {
            info!(%device_id, "skipped proactive PCM stream because global DND is active");
            return Ok(None);
        }

        let queue = self.get_or_create_queue(device_id);
        let guard = queue.exec_lock.clone().lock_owned().await;

        // Re-check DND after acquiring lease
        let policy_after = self.get_dnd();
        if policy_after.enabled
            && is_in_dnd_window(&policy_after, Local::now().time())
            && !force
            && source != TriggerSource::Voice
        {
            return Ok(None);
        }

        Ok(Some(StreamLease { _guard: guard }))
    }

    pub async fn submit(
        &self,
        driver: Arc<dyn SpeakerDriver>,
        action: AudioAction,
        priority_val: i32,
        source: TriggerSource,
        force: bool,
    ) -> Result<ArbiterOutcome> {
        self.submit_inner(driver, action, priority_val, source, force, None)
            .await
    }

    #[cfg(test)]
    pub async fn submit_at(
        &self,
        driver: Arc<dyn SpeakerDriver>,
        action: AudioAction,
        priority_val: i32,
        source: TriggerSource,
        force: bool,
        now_time: NaiveTime,
    ) -> Result<ArbiterOutcome> {
        self.submit_inner(driver, action, priority_val, source, force, Some(now_time))
            .await
    }

    async fn submit_inner(
        &self,
        driver: Arc<dyn SpeakerDriver>,
        action: AudioAction,
        priority_val: i32,
        source: TriggerSource,
        force: bool,
        eval_time_override: Option<NaiveTime>,
    ) -> Result<ArbiterOutcome> {
        let now_time = eval_time_override.unwrap_or_else(|| Local::now().time());
        let policy = self.get_dnd();
        if policy.enabled
            && is_in_dnd_window(&policy, now_time)
            && !force
            && source != TriggerSource::Voice
        {
            info!(
                device_id = %driver.device_id(),
                "skipped proactive playback because global DND is active"
            );
            return Ok(ArbiterOutcome {
                accepted: false,
                skipped_reason: Some("dnd_active".to_string()),
            });
        }

        let device_id = driver.device_id().to_string();
        let queue = self.get_or_create_queue(&device_id);

        let (done_tx, done_rx) = oneshot::channel();
        let seq = self.seq.fetch_add(1, AtomicOrdering::Relaxed);
        {
            let mut heap = queue.heap.lock().unwrap_or_else(|e| e.into_inner());
            if heap.len() >= MAX_QUEUE_DEPTH {
                bail!("audio queue for device `{device_id}` is full (max {MAX_QUEUE_DEPTH})");
            }
            heap.push(QueuedItem {
                priority: priority_val,
                seq,
                source,
                force,
                action,
                driver,
                done_tx,
                eval_time_override,
            });
        }
        queue.notify.notify_one();

        match done_rx.await {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(err)) => Err(err),
            Err(_) => bail!("audio arbiter worker dropped request"),
        }
    }
}

pub fn validate_hhmm(s: &str) -> Result<NaiveTime> {
    NaiveTime::parse_from_str(s.trim(), "%H:%M")
        .map_err(|_| anyhow::anyhow!("invalid time `{s}`: expected HH:MM (24-hour)"))
}

pub fn normalize_dnd_policy(policy: &mut DndPolicy) {
    let fallback_start = if validate_hhmm(&policy.start_time).is_ok() {
        policy.start_time.trim().to_string()
    } else {
        "23:00".to_string()
    };
    let fallback_end = if validate_hhmm(&policy.end_time).is_ok() {
        policy.end_time.trim().to_string()
    } else {
        "07:30".to_string()
    };
    policy.start_time = fallback_start.clone();
    policy.end_time = fallback_end.clone();
    policy.schedule.retain(|d, _| (1..=7).contains(d));
    for d in 1u8..=7 {
        policy.schedule.entry(d).or_insert_with(|| DndDaySlot {
            enabled: true,
            start_time: fallback_start.clone(),
            end_time: fallback_end.clone(),
        });
    }
}

/// Evaluates whether `(weekday, now)` falls within today's configured quiet window
/// or yesterday's overnight quiet window when `policy.enabled` is true.
pub fn is_in_dnd_window_at(policy: &DndPolicy, weekday: Weekday, now: NaiveTime) -> bool {
    if !policy.enabled {
        return false;
    }

    let today_num = weekday.number_from_monday() as u8;
    let prev_num = weekday.pred().number_from_monday() as u8;

    let slot_for = |day: u8| -> DndDaySlot {
        policy.schedule.get(&day).cloned().unwrap_or_else(|| DndDaySlot {
            enabled: true,
            start_time: policy.start_time.clone(),
            end_time: policy.end_time.clone(),
        })
    };

    // 1. Check today's window
    let today_slot = slot_for(today_num);
    if today_slot.enabled {
        if let (Ok(start), Ok(end)) = (
            validate_hhmm(&today_slot.start_time),
            validate_hhmm(&today_slot.end_time),
        ) {
            if start == end || (start < end && now >= start && now < end) || (start > end && now >= start) {
                return true;
            }
        }
    }

    // 2. Check overnight spillover from yesterday's window
    let prev_slot = slot_for(prev_num);
    if prev_slot.enabled {
        if let (Ok(start), Ok(end)) = (
            validate_hhmm(&prev_slot.start_time),
            validate_hhmm(&prev_slot.end_time),
        ) {
            if start > end && now < end {
                return true;
            }
        }
    }

    false
}

pub fn is_in_dnd_window(policy: &DndPolicy, now: NaiveTime) -> bool {
    is_in_dnd_window_at(policy, Local::now().weekday(), now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::default_dnd_schedule;
    use async_trait::async_trait;
    use std::sync::atomic::AtomicBool;
    use xa_driver::{DriverResult, PcmStreamHandle, PcmStreamParams};
    use xa_protocol::skill::DriverMode;
    use xa_protocol::{DeviceInfo, InterruptMode};

    struct MockDriver {
        id: String,
        mode: DriverMode,
        status: RwLock<PlaybackStatus>,
        log: Mutex<Vec<String>>,
        online: AtomicBool,
    }

    impl MockDriver {
        fn new(id: &str, status: PlaybackStatus) -> Arc<Self> {
            Self::with_mode(id, DriverMode::EnhancedLan, status)
        }

        fn with_mode(id: &str, mode: DriverMode, status: PlaybackStatus) -> Arc<Self> {
            Arc::new(Self {
                id: id.into(),
                mode,
                status: RwLock::new(status),
                log: Mutex::new(Vec::new()),
                online: AtomicBool::new(true),
            })
        }

        fn events(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl SpeakerDriver for MockDriver {
        fn device_id(&self) -> &str {
            &self.id
        }
        fn mode(&self) -> DriverMode {
            self.mode.clone()
        }
        fn is_online(&self) -> bool {
            self.online.load(AtomicOrdering::Relaxed)
        }
        fn device_info(&self) -> Option<DeviceInfo> {
            None
        }
        fn playback_status(&self) -> PlaybackStatus {
            *self.status.read().unwrap()
        }
        async fn speak(&self, cmd: SpeakCmd) -> DriverResult<()> {
            self.log.lock().unwrap().push(format!("speak:{}", cmd.text));
            Ok(())
        }
        async fn play_url(&self, cmd: PlayUrlCmd) -> DriverResult<()> {
            self.log.lock().unwrap().push(format!("play_url:{}", cmd.url));
            Ok(())
        }
        async fn interrupt(&self, _: Option<String>, _: InterruptMode) -> DriverResult<()> {
            Ok(())
        }
        async fn playback_ctrl(&self, action: PlaybackAction) -> DriverResult<()> {
            self.log.lock().unwrap().push(format!("ctrl:{action:?}"));
            Ok(())
        }
        async fn send_wol(&self, _: &str, _: &str, _: u16) -> DriverResult<()> {
            Ok(())
        }
        async fn open_pcm_stream(&self, _: PcmStreamParams) -> DriverResult<PcmStreamHandle> {
            Err(xa_driver::DriverError::Unsupported("mock".into()))
        }
        fn shutdown(&self) {}
    }

    #[test]
    fn dnd_window_handles_overnight_and_daytime() {
        let overnight = DndPolicy {
            enabled: true,
            start_time: "23:00".into(),
            end_time: "07:30".into(),
            schedule: default_dnd_schedule("23:00", "07:30"),
            resume_music_after_interrupt: true,
        };
        assert!(is_in_dnd_window(
            &overnight,
            NaiveTime::from_hms_opt(23, 30, 0).unwrap()
        ));
        assert!(is_in_dnd_window(
            &overnight,
            NaiveTime::from_hms_opt(2, 0, 0).unwrap()
        ));
        assert!(!is_in_dnd_window(
            &overnight,
            NaiveTime::from_hms_opt(7, 30, 0).unwrap()
        ));
        assert!(!is_in_dnd_window(
            &overnight,
            NaiveTime::from_hms_opt(12, 0, 0).unwrap()
        ));

        let daytime = DndPolicy {
            enabled: true,
            start_time: "13:00".into(),
            end_time: "14:30".into(),
            schedule: default_dnd_schedule("13:00", "14:30"),
            resume_music_after_interrupt: true,
        };
        assert!(is_in_dnd_window(
            &daytime,
            NaiveTime::from_hms_opt(13, 15, 0).unwrap()
        ));
        assert!(!is_in_dnd_window(
            &daytime,
            NaiveTime::from_hms_opt(15, 0, 0).unwrap()
        ));

        let all_day = DndPolicy {
            enabled: true,
            start_time: "00:00".into(),
            end_time: "00:00".into(),
            schedule: default_dnd_schedule("00:00", "00:00"),
            resume_music_after_interrupt: true,
        };
        assert!(is_in_dnd_window(
            &all_day,
            NaiveTime::from_hms_opt(15, 0, 0).unwrap()
        ));

        // Per-weekday different windows: Mon-Thu 23:00..07:30, Fri 23:30..09:00, Sat/Sun disabled
        let mut sched = default_dnd_schedule("23:00", "07:30");
        sched.insert(
            5,
            DndDaySlot {
                enabled: true,
                start_time: "23:30".into(),
                end_time: "09:00".into(),
            },
        );
        sched.get_mut(&6).unwrap().enabled = false;
        sched.get_mut(&7).unwrap().enabled = false;

        let custom = DndPolicy {
            enabled: true,
            start_time: "23:00".into(),
            end_time: "07:30".into(),
            schedule: sched,
            resume_music_after_interrupt: true,
        };
        // Friday 23:15 -> before Friday's 23:30 start -> NOT active
        assert!(!is_in_dnd_window_at(
            &custom,
            Weekday::Fri,
            NaiveTime::from_hms_opt(23, 15, 0).unwrap()
        ));
        // Friday 23:45 -> active
        assert!(is_in_dnd_window_at(
            &custom,
            Weekday::Fri,
            NaiveTime::from_hms_opt(23, 45, 0).unwrap()
        ));
        // Saturday 08:30 -> still inside Friday's 23:30..09:00 overnight spillover -> active
        assert!(is_in_dnd_window_at(
            &custom,
            Weekday::Sat,
            NaiveTime::from_hms_opt(8, 30, 0).unwrap()
        ));
        // Saturday 09:00 -> ended -> NOT active
        assert!(!is_in_dnd_window_at(
            &custom,
            Weekday::Sat,
            NaiveTime::from_hms_opt(9, 0, 0).unwrap()
        ));
        // Saturday 23:30 -> Sat disabled -> NOT active
        assert!(!is_in_dnd_window_at(
            &custom,
            Weekday::Sat,
            NaiveTime::from_hms_opt(23, 30, 0).unwrap()
        ));
        // Monday 02:00 -> Sun disabled -> NOT active
        assert!(!is_in_dnd_window_at(
            &custom,
            Weekday::Mon,
            NaiveTime::from_hms_opt(2, 0, 0).unwrap()
        ));
    }

    #[tokio::test]
    async fn arbiter_respects_dnd_force_voice_and_music_resume() {
        let tmp = std::env::temp_dir().join(format!("xa-arbiter-test-{}", uuid::Uuid::new_v4()));
        let store = PersistentStore::new(tmp.clone()).unwrap();
        let arbiter = AudioArbiter::new(store).unwrap();
        arbiter
            .set_dnd(DndPolicy {
                enabled: true,
                start_time: "23:00".into(),
                end_time: "07:30".into(),
                schedule: default_dnd_schedule("23:00", "07:30"),
                resume_music_after_interrupt: true,
            })
            .unwrap();

        let driver = MockDriver::new("spk-1", PlaybackStatus::Playing);
        let night = NaiveTime::from_hms_opt(23, 30, 0).unwrap();

        // 1. Proactive during DND without force -> skipped
        let out = arbiter
            .submit_at(
                driver.clone(),
                AudioAction::Speak {
                    text: "skipped".into(),
                    dialog_id: None,
                    interrupt_first: false,
                },
                priority::REMINDER,
                TriggerSource::Proactive,
                false,
                night,
            )
            .await
            .unwrap();
        assert!(!out.accepted);
        assert_eq!(out.skipped_reason.as_deref(), Some("dnd_active"));

        // 2. Proactive during DND WITH force -> accepted + pauses & resumes music
        let out = arbiter
            .submit_at(
                driver.clone(),
                AudioAction::Speak {
                    text: "urgent".into(),
                    dialog_id: None,
                    interrupt_first: false,
                },
                priority::EMERGENCY,
                TriggerSource::Proactive,
                true,
                night,
            )
            .await
            .unwrap();
        assert!(out.accepted);

        // 3. Voice during DND without force -> accepted
        let out = arbiter
            .submit_at(
                driver.clone(),
                AudioAction::Speak {
                    text: "voice-reply".into(),
                    dialog_id: Some("dlg-1".into()),
                    interrupt_first: true,
                },
                priority::VOICE,
                TriggerSource::Voice,
                false,
                night,
            )
            .await
            .unwrap();
        assert!(out.accepted);

        assert_eq!(
            driver.events(),
            vec![
                "ctrl:Pause",
                "speak:urgent",
                "ctrl:Play",
                "ctrl:Pause",
                "speak:voice-reply",
                "ctrl:Play",
            ]
        );

        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn cloud_driver_skips_pause_resume_around_speak() {
        let tmp = std::env::temp_dir().join(format!("xa-arbiter-cloud-{}", uuid::Uuid::new_v4()));
        let store = PersistentStore::new(tmp.clone()).unwrap();
        let arbiter = AudioArbiter::new(store).unwrap();
        arbiter
            .set_dnd(DndPolicy {
                enabled: false,
                start_time: "23:00".into(),
                end_time: "07:30".into(),
                schedule: default_dnd_schedule("23:00", "07:30"),
                resume_music_after_interrupt: true,
            })
            .unwrap();

        let driver = MockDriver::with_mode("spk-cloud", DriverMode::Cloud, PlaybackStatus::Playing);
        let out = arbiter
            .submit(
                driver.clone(),
                AudioAction::Speak {
                    text: "今天共有1项安排".into(),
                    dialog_id: Some("cloud-1".into()),
                    interrupt_first: true,
                },
                priority::VOICE,
                TriggerSource::Voice,
                false,
            )
            .await
            .unwrap();
        assert!(out.accepted);
        assert_eq!(driver.events(), vec!["speak:今天共有1项安排"]);

        // Proactive reminder on Cloud refreshes GetStatus, pauses, speaks, and does NOT immediately Play
        let out2 = arbiter
            .submit(
                driver.clone(),
                AudioAction::Speak {
                    text: "日程提醒：马上开会".into(),
                    dialog_id: None,
                    interrupt_first: false,
                },
                priority::REMINDER,
                TriggerSource::Proactive,
                false,
            )
            .await
            .unwrap();
        assert!(out2.accepted);
        assert_eq!(
            driver.events(),
            vec![
                "speak:今天共有1项安排",
                "ctrl:GetStatus",
                "ctrl:Pause",
                "speak:日程提醒：马上开会",
            ]
        );
        assert!(estimate_tts_duration("日程提醒：30分钟后，8点30分将开始少年宫作文课").as_secs() >= 8);

        let _ = std::fs::remove_dir_all(tmp);
    }
}
