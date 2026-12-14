use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use regex::Regex;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::executor::SpeakerExecutor;

/// Edge-side voice trigger matcher synced from `xa-server` so `xa-agent` can
/// identify skill commands in <1ms without waiting for a network round-trip.
#[derive(Clone, Default)]
pub struct LocalTriggerMatcher {
    inner: Arc<RwLock<CompiledTriggers>>,
}

#[derive(Default)]
struct CompiledTriggers {
    keywords: Vec<String>,
    regexes: Vec<Regex>,
}

impl LocalTriggerMatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&self, keywords: Vec<String>, regex_patterns: Vec<String>) {
        let clean_keywords: Vec<String> = keywords
            .into_iter()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();

        let mut compiled = Vec::new();
        for pat in regex_patterns {
            let p = pat.trim();
            if p.is_empty() || is_catchall_regex(p) {
                continue;
            }
            match Regex::new(p) {
                Ok(re) => compiled.push(re),
                Err(err) => warn!(pattern = %p, error = %err, "ignoring invalid synced preempt regex"),
            }
        }

        let kw_len = clean_keywords.len();
        let re_len = compiled.len();
        {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            guard.keywords = clean_keywords;
            guard.regexes = compiled;
        }
        info!(keywords = kw_len, regexes = re_len, "updated local preempt voice triggers");
    }

    pub fn matches(&self, text: &str) -> bool {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return false;
        }
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        for kw in &guard.keywords {
            if trimmed.contains(kw) {
                return true;
            }
        }
        for re in &guard.regexes {
            if re.is_match(trimmed) {
                return true;
            }
        }
        false
    }
}

fn is_catchall_regex(pat: &str) -> bool {
    matches!(pat, ".+" | ".*" | "^.+$" | "^.*$")
}

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait SuppressBackend: Send + Sync {
    fn stop_factory_playback(&self) -> BoxFut<'_, ()>;
    fn get_volume(&self) -> BoxFut<'_, Option<u8>>;
    fn set_volume(&self, volume: u8) -> BoxFut<'_, ()>;
}

struct ExecutorSuppressBackend {
    executor: SpeakerExecutor,
}

impl SuppressBackend for ExecutorSuppressBackend {
    fn stop_factory_playback(&self) -> BoxFut<'_, ()> {
        Box::pin(async move {
            self.executor.stop_media_soft().await;
        })
    }

    fn get_volume(&self) -> BoxFut<'_, Option<u8>> {
        Box::pin(async move { self.executor.get_volume().await })
    }

    fn set_volume(&self, volume: u8) -> BoxFut<'_, ()> {
        Box::pin(async move {
            self.executor.set_volume(volume).await;
        })
    }
}

#[derive(Default)]
struct SuppressState {
    active: HashMap<String, Instant>,
    last_stop_at: HashMap<String, Instant>,
    saved_volume: Option<u8>,
}

/// Dialog-scoped active suppressor that prevents factory XiaoAi TTS leakage
/// while `xa-server` and skills are processing a matched voice command.
#[derive(Clone)]
pub struct DialogSuppressor {
    mute_volume: bool,
    ttl: Duration,
    backend: Arc<dyn SuppressBackend>,
    state: Arc<Mutex<SuppressState>>,
}

impl DialogSuppressor {
    pub fn new(executor: SpeakerExecutor, mute_volume: bool, ttl: Duration) -> Self {
        Self::with_backend(
            Arc::new(ExecutorSuppressBackend { executor }),
            mute_volume,
            ttl,
        )
    }

    pub fn with_backend(
        backend: Arc<dyn SuppressBackend>,
        mute_volume: bool,
        ttl: Duration,
    ) -> Self {
        Self {
            mute_volume,
            ttl: ttl.max(Duration::from_millis(500)),
            backend,
            state: Arc::new(Mutex::new(SuppressState::default())),
        }
    }

    /// Starts (or refreshes) suppression for `dialog_id`.
    /// Immediately applies temporary volume mute (if enabled) and spawns a safety
    /// TTL timer so volume is always restored even if the server never responds.
    pub async fn begin(&self, dialog_id: &str) {
        let now = Instant::now();
        let expiry = now + self.ttl;
        let need_mute = {
            let mut st = self.state.lock().await;
            st.active.retain(|_, exp| *exp > now);
            let already_present = st.active.contains_key(dialog_id);
            st.active.insert(dialog_id.to_string(), expiry);
            if !already_present {
                debug!(%dialog_id, ttl_ms = self.ttl.as_millis() as u64, "entering dialog suppression guard");
            }
            self.mute_volume && st.saved_volume.is_none()
        };

        if need_mute {
            if let Some(vol) = self.backend.get_volume().await {
                if vol > 0 {
                    let mut st = self.state.lock().await;
                    if !st.active.is_empty() && st.saved_volume.is_none() {
                        st.saved_volume = Some(vol);
                        drop(st);
                        self.backend.set_volume(0).await;
                        debug!(%dialog_id, saved_volume = vol, "muted speaker volume during dialog suppression");
                    }
                }
            }
        }

        // Schedule safety auto-release after TTL
        let me = self.clone();
        let dlg = dialog_id.to_string();
        let ttl = self.ttl;
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            me.release_if_expired(&dlg, expiry).await;
        });
    }

    pub async fn is_suppressed(&self, dialog_id: &str) -> bool {
        let now = Instant::now();
        let st = self.state.lock().await;
        st.active
            .get(dialog_id)
            .map(|exp| *exp > now)
            .unwrap_or(false)
    }

    /// Called immediately when `instruction.log` emits `SpeechSynthesizer.Speak`,
    /// `SpeechSynthesizer.SpeakStream`, or `AudioPlayer.Play` for a dialog.
    /// Debounces rapid stream chunks while stopping factory playback immediately.
    pub async fn on_factory_output(&self, dialog_id: &str, namespace: &str, name: &str) {
        let should_stop = {
            let now = Instant::now();
            let mut st = self.state.lock().await;
            let active = st
                .active
                .get(dialog_id)
                .map(|exp| *exp > now)
                .unwrap_or(false);
            if !active {
                false
            } else {
                let recently_stopped = st
                    .last_stop_at
                    .get(dialog_id)
                    .map(|t| now.duration_since(*t) < Duration::from_millis(200))
                    .unwrap_or(false);
                if recently_stopped {
                    false
                } else {
                    st.last_stop_at.insert(dialog_id.to_string(), now);
                    true
                }
            }
        };
        if !should_stop {
            return;
        }
        info!(
            %dialog_id,
            %namespace,
            %name,
            "intercepted factory output during dialog suppression; stopping immediately"
        );
        self.backend.stop_factory_playback().await;

        let me = self.clone();
        let dlg = dialog_id.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            if me.is_suppressed(&dlg).await {
                me.backend.stop_factory_playback().await;
            }
        });
    }

    /// Called right before `xa-server` plays its own `Speak` / `PlayUrl` / `StreamStart`.
    /// Stops any lingering factory audio, exits suppression, and restores volume.
    pub async fn release_for_playback(&self, dialog_id: Option<&str>) {
        let (was_active, restore_vol) = {
            let mut st = self.state.lock().await;
            let had_any = !st.active.is_empty();
            if let Some(dlg) = dialog_id {
                st.active.remove(dlg);
                st.last_stop_at.remove(dlg);
            } else {
                st.active.clear();
                st.last_stop_at.clear();
            }
            let now = Instant::now();
            st.active.retain(|_, exp| *exp > now);
            let vol = if st.active.is_empty() {
                st.saved_volume.take()
            } else {
                None
            };
            (had_any, vol)
        };

        if was_active {
            self.backend.stop_factory_playback().await;
        }
        if let Some(vol) = restore_vol {
            self.backend.set_volume(vol).await;
            debug!(volume = vol, "restored speaker volume before server playback");
        }
    }

    /// Explicitly releases suppression for a single dialog (e.g. server reported unhandled).
    pub async fn release(&self, dialog_id: &str) {
        let restore_vol = {
            let mut st = self.state.lock().await;
            st.active.remove(dialog_id);
            let now = Instant::now();
            st.active.retain(|_, exp| *exp > now);
            if st.active.is_empty() {
                st.saved_volume.take()
            } else {
                None
            }
        };
        if let Some(vol) = restore_vol {
            self.backend.set_volume(vol).await;
            debug!(%dialog_id, volume = vol, "restored speaker volume on suppression release");
        }
    }

    /// Force-releases all suppression guards and restores volume on agent shutdown.
    pub async fn release_all(&self) {
        let restore_vol = {
            let mut st = self.state.lock().await;
            st.active.clear();
            st.saved_volume.take()
        };
        if let Some(vol) = restore_vol {
            self.backend.set_volume(vol).await;
            info!(volume = vol, "restored speaker volume on shutdown");
        }
    }

    async fn release_if_expired(&self, dialog_id: &str, expected_expiry: Instant) {
        let restore_vol = {
            let mut st = self.state.lock().await;
            if st.active.get(dialog_id).copied() == Some(expected_expiry) {
                st.active.remove(dialog_id);
                debug!(%dialog_id, "dialog suppression TTL expired, auto-releasing");
            }
            let now = Instant::now();
            st.active.retain(|_, exp| *exp > now);
            if st.active.is_empty() {
                st.saved_volume.take()
            } else {
                None
            }
        };
        if let Some(vol) = restore_vol {
            self.backend.set_volume(vol).await;
            info!(%dialog_id, volume = vol, "restored speaker volume after suppression TTL");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct MockBackend {
        volume: Mutex<u8>,
        stops: AtomicUsize,
        set_history: Mutex<Vec<u8>>,
    }

    impl MockBackend {
        fn new(initial_vol: u8) -> Arc<Self> {
            Arc::new(Self {
                volume: Mutex::new(initial_vol),
                stops: AtomicUsize::new(0),
                set_history: Mutex::new(Vec::new()),
            })
        }
    }

    impl SuppressBackend for MockBackend {
        fn stop_factory_playback(&self) -> BoxFut<'_, ()> {
            Box::pin(async move {
                self.stops.fetch_add(1, Ordering::SeqCst);
            })
        }

        fn get_volume(&self) -> BoxFut<'_, Option<u8>> {
            Box::pin(async move { Some(*self.volume.lock().await) })
        }

        fn set_volume(&self, volume: u8) -> BoxFut<'_, ()> {
            Box::pin(async move {
                *self.volume.lock().await = volume;
                self.set_history.lock().await.push(volume);
            })
        }
    }

    #[test]
    fn local_trigger_matcher_ignores_catchall_and_matches_specific() {
        let m = LocalTriggerMatcher::new();
        m.update(
            vec!["问一下".into(), "播放晴天".into()],
            vec![".+".into(), ".*".into(), "^显示器切到(.+)$".into()],
        );
        assert!(m.matches("问一下今天天气"));
        assert!(m.matches("显示器切到苹果"));
        assert!(!m.matches("今天北京天气怎么样"));
    }

    #[tokio::test]
    async fn suppressor_mutes_intercepts_and_restores_volume() {
        let backend = MockBackend::new(42);
        let sup = DialogSuppressor::with_backend(backend.clone(), true, Duration::from_secs(5));

        sup.begin("dlg-1").await;
        assert!(sup.is_suppressed("dlg-1").await);
        assert_eq!(*backend.volume.lock().await, 0);

        sup.on_factory_output("dlg-1", "SpeechSynthesizer", "Speak")
            .await;
        assert!(backend.stops.load(Ordering::SeqCst) >= 1);

        sup.release_for_playback(Some("dlg-1")).await;
        assert!(!sup.is_suppressed("dlg-1").await);
        assert_eq!(*backend.volume.lock().await, 42);
        assert_eq!(*backend.set_history.lock().await, vec![0, 42]);
    }

    #[tokio::test]
    async fn suppressor_auto_restores_after_ttl() {
        let backend = MockBackend::new(55);
        let sup = DialogSuppressor::with_backend(backend.clone(), true, Duration::from_millis(500));

        sup.begin("dlg-ttl").await;
        assert_eq!(*backend.volume.lock().await, 0);

        tokio::time::sleep(Duration::from_millis(620)).await;
        assert!(!sup.is_suppressed("dlg-ttl").await);
        assert_eq!(*backend.volume.lock().await, 55);
    }
}
