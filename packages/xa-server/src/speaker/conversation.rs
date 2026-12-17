use std::{sync::Arc, time::Duration};
use tracing::{info, warn};
#[derive(Debug, Clone)]
struct ActiveVoiceSession {
    context: xa_log::Fields,
    skill_id: String,
    generation: u64,
    expires_at: tokio::time::Instant,
}

/// Manages active per-device multi-turn voice sessions requested by skills via
/// `expect_reply on the final voice action`. Completely business-agnostic.
pub struct Conversation {
    sessions: std::sync::RwLock<Option<ActiveVoiceSession>>,
    next_gen: std::sync::atomic::AtomicU64,
}

impl Default for Conversation {
    fn default() -> Self {
        Self::new()
    }
}

impl Conversation {
    pub fn new() -> Self {
        Self {
            sessions: std::sync::RwLock::new(None),
            next_gen: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// Returns the skill ID owning an unexpired voice session on `device_id`.
    pub fn active_skill(&self, _device_id: &str) -> Option<String> {
        let now = tokio::time::Instant::now();
        let guard = self.sessions.read().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .filter(|s| s.expires_at > now)
            .map(|s| s.skill_id.clone())
    }

    pub fn session_id(&self) -> Option<String> {
        self.sessions
            .read()
            .ok()?
            .as_ref()?
            .context
            .get("session_id")?
            .as_str()
            .map(String::from)
    }

    /// Checks whether `generation` is still the current unexpired session on `device_id`.
    pub fn is_generation_current(&self, _device_id: &str, generation: u64) -> bool {
        let now = tokio::time::Instant::now();
        let guard = self.sessions.read().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|s| s.generation == generation && s.expires_at > now)
            .unwrap_or(false)
    }

    /// Activates or renews a multi-turn voice session for `(device_id, skill_id)` and
    /// enables edge voice capture on `backend`. Returns the session generation token.
    pub async fn activate(
        self: &Arc<Self>,
        device_id: String,
        skill_id: String,
        timeout: Duration,
        backend: Option<Arc<dyn xa_backend::SpeakerBackend>>,
    ) -> u64 {
        let generation = self
            .next_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let expires_at = tokio::time::Instant::now() + timeout;
        {
            let mut guard = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            *guard = Some(ActiveVoiceSession {
                context: xa_log::current(),
                skill_id: skill_id.clone(),
                generation,
                expires_at,
            });
        }
        info!(
            %device_id,
            %skill_id,
            event_name="session.started", "已开启连续对话"
        );
        if let Some(ref drv) = backend {
            if let Err(err) = drv.set_voice_capture(true).await {
                warn!(%device_id, error = %err, "failed to enable speaker voice capture");
            }
        }

        self.schedule_expiry(device_id, generation, expires_at, backend);
        generation
    }

    /// Start the idle window after audio playback, without reviving a superseded session.
    pub fn finish_audio_reply(
        self: &Arc<Self>,
        device_id: &str,
        generation: u64,
        timeout: Duration,
        backend: Arc<dyn xa_backend::SpeakerBackend>,
    ) {
        let deadline = tokio::time::Instant::now() + timeout;
        {
            let mut guard = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            let Some(session) = guard.as_mut() else {
                return;
            };
            if session.generation != generation || session.expires_at <= tokio::time::Instant::now()
            {
                return;
            }
            session.expires_at = deadline;
        }
        info!(
            event_name = "session.waiting",
            timeout_secs = timeout.as_secs(),
            "等待用户回答"
        );
        self.schedule_expiry(device_id.to_owned(), generation, deadline, Some(backend));
    }

    fn schedule_expiry(
        self: &Arc<Self>,
        device_id: String,
        generation: u64,
        deadline: tokio::time::Instant,
        backend: Option<Arc<dyn xa_backend::SpeakerBackend>>,
    ) {
        let me = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            let expired = {
                let mut guard = me.sessions.write().unwrap_or_else(|e| e.into_inner());
                if guard
                    .as_ref()
                    .map(|s| s.generation == generation && s.expires_at == deadline)
                    .unwrap_or(false)
                {
                    guard.take()
                } else {
                    None
                }
            };
            if let Some(prev) = expired {
                xa_log::with_fields(
                    prev.context,
                    || info!(event_name="session.timeout",%device_id,"等待回答超时，会话结束"),
                );
                if let Some(ref drv) = backend {
                    let _ = drv.set_voice_capture(false).await;
                }
            }
        });
    }

    /// Clears any active voice session on `device_id` and disables edge voice capture.
    #[cfg(test)]
    pub async fn clear(
        &self,
        device_id: &str,
        backend: Option<Arc<dyn xa_backend::SpeakerBackend>>,
    ) {
        self.end(device_id, backend, "reset").await
    }
    pub async fn end(
        &self,
        device_id: &str,
        backend: Option<Arc<dyn xa_backend::SpeakerBackend>>,
        reason: &str,
    ) {
        let removed = {
            let mut guard = self.sessions.write().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(prev) = removed {
            let current = xa_log::current();
            let context = if current.get("session_id") == prev.context.get("session_id") {
                current
            } else {
                prev.context
            };
            xa_log::with_fields(
                context,
                || info!(event_name="session.ended",%device_id,skill_id=%prev.skill_id,%reason,"已结束连续对话"),
            );
            if let Some(ref drv) = backend {
                let _ = drv.set_voice_capture(false).await;
            }
        }
    }
}

#[cfg(test)]
mod voice_session_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn session_activates_renews_and_expires() {
        let mgr = Arc::new(Conversation::new());
        let g1 = mgr
            .activate("dev-1".into(), "demo".into(), Duration::from_secs(30), None)
            .await;
        assert_eq!(mgr.active_skill("dev-1").as_deref(), Some("demo"));
        assert!(mgr.is_generation_current("dev-1", g1));

        tokio::time::advance(Duration::from_secs(20)).await;
        let g2 = mgr
            .activate("dev-1".into(), "demo".into(), Duration::from_secs(30), None)
            .await;
        assert!(!mgr.is_generation_current("dev-1", g1));
        assert!(mgr.is_generation_current("dev-1", g2));

        // Original timer fires at t=30s — must NOT clear renewed session g2
        tokio::time::advance(Duration::from_secs(15)).await;
        tokio::task::yield_now().await;
        assert_eq!(mgr.active_skill("dev-1").as_deref(), Some("demo"));

        // Renewed timer fires at t=50s
        tokio::time::advance(Duration::from_secs(20)).await;
        tokio::task::yield_now().await;
        assert_eq!(mgr.active_skill("dev-1"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn session_clear_removes_immediately() {
        let mgr = Arc::new(Conversation::new());
        let g1 = mgr
            .activate("dev-1".into(), "demo".into(), Duration::from_secs(60), None)
            .await;
        mgr.clear("dev-1", None).await;
        assert_eq!(mgr.active_skill("dev-1"), None);
        assert!(!mgr.is_generation_current("dev-1", g1));
    }
}
