mod ics;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Datelike, Local, NaiveDate, NaiveTime, Timelike};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use xa_protocol::skill::{
    CoreSpeakRequest, CronInvokeRequest, VoiceInvokeRequest, VoiceInvokeResponse, priority,
};
use xa_skill_sdk::{SkillContext, SkillHandler, SkillRuntime};

use crate::ics::{IcsEvent, ScheduleOccurrence, occurrences_for_date, parse_ics};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IcsSubscription {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct DailySummarySlot {
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_summary_time")]
    time: String,
}

impl Default for DailySummarySlot {
    fn default() -> Self {
        Self {
            enabled: true,
            time: default_summary_time(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScheduleConfig {
    #[serde(default)]
    default_device_id: Option<String>,
    #[serde(default = "default_true")]
    daily_summary_enabled: bool,
    /// Legacy single time used as fallback when migrating older configs without per-day slots.
    #[serde(default = "default_summary_time")]
    daily_summary_time: String,
    /// Per-weekday (1 = Mon .. 7 = Sun) morning summary enable flag & HH:MM time.
    #[serde(default)]
    daily_summary_schedule: BTreeMap<u8, DailySummarySlot>,
    #[serde(default = "default_true")]
    remind_enabled: bool,
    #[serde(default = "default_remind_before")]
    remind_before_minutes: u32,
    #[serde(default)]
    ics_subscriptions: Vec<IcsSubscription>,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            default_device_id: None,
            daily_summary_enabled: true,
            daily_summary_time: default_summary_time(),
            daily_summary_schedule: default_summary_schedule(&default_summary_time()),
            remind_enabled: true,
            remind_before_minutes: default_remind_before(),
            ics_subscriptions: Vec::new(),
        }
    }
}

fn default_summary_schedule(fallback_time: &str) -> BTreeMap<u8, DailySummarySlot> {
    let time = if NaiveTime::parse_from_str(fallback_time.trim(), "%H:%M").is_ok() {
        fallback_time.trim().to_string()
    } else {
        default_summary_time()
    };
    (1u8..=7)
        .map(|d| {
            (
                d,
                DailySummarySlot {
                    enabled: true,
                    time: time.clone(),
                },
            )
        })
        .collect()
}

fn normalize_schedule_config(cfg: &mut ScheduleConfig) {
    let fallback = if NaiveTime::parse_from_str(cfg.daily_summary_time.trim(), "%H:%M").is_ok() {
        cfg.daily_summary_time.trim().to_string()
    } else {
        default_summary_time()
    };
    cfg.daily_summary_time = fallback.clone();
    cfg.daily_summary_schedule.retain(|d, _| (1..=7).contains(d));
    for d in 1u8..=7 {
        cfg.daily_summary_schedule
            .entry(d)
            .or_insert_with(|| DailySummarySlot {
                enabled: true,
                time: fallback.clone(),
            });
    }
}

fn default_true() -> bool {
    true
}

fn default_summary_time() -> String {
    "07:30".to_string()
}

fn default_remind_before() -> u32 {
    30
}

struct ScheduleShared {
    config: RwLock<ScheduleConfig>,
    /// Cached parsed ICS events keyed by subscription id -> (name, events)
    ics_cache: RwLock<HashMap<String, (String, Vec<IcsEvent>)>>,
    /// Fired reminder keys `(YYYY-MM-DD:event_id)` to avoid duplicate broadcasts
    fired: RwLock<HashSet<String>>,
    scheduler_started: std::sync::atomic::AtomicBool,
    http: reqwest::Client,
}

impl ScheduleShared {
    fn new() -> Result<Arc<Self>> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Arc::new(Self {
            config: RwLock::new(ScheduleConfig::default()),
            ics_cache: RwLock::new(HashMap::new()),
            fired: RwLock::new(HashSet::new()),
            scheduler_started: std::sync::atomic::AtomicBool::new(false),
            http,
        }))
    }

    async fn refresh_ics_all(&self) -> usize {
        let subs: Vec<IcsSubscription> = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            cfg.ics_subscriptions
                .iter()
                .filter(|s| s.enabled)
                .cloned()
                .collect()
        };

        let mut total_events = 0;
        let mut new_cache = HashMap::new();
        for sub in subs {
            let fetch_url = normalize_ics_url(&sub.url);
            match self.http.get(&fetch_url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(text) = resp.text().await {
                        let parsed = parse_ics(&text);
                        total_events += parsed.len();
                        new_cache.insert(sub.id.clone(), (sub.name.clone(), parsed));
                    }
                }
                Ok(resp) => {
                    warn!(sub_id = %sub.id, status = %resp.status(), "ICS fetch returned error status");
                }
                Err(err) => {
                    warn!(sub_id = %sub.id, error = %err.without_url(), "ICS fetch failed");
                }
            }
        }
        {
            let mut guard = self.ics_cache.write().unwrap_or_else(|e| e.into_inner());
            *guard = new_cache;
        }
        info!(events = total_events, "refreshed ICS subscriptions");
        total_events
    }

    fn events_for_date(&self, date: NaiveDate) -> Vec<ScheduleOccurrence> {
        let mut list = Vec::new();

        {
            let cache = self.ics_cache.read().unwrap_or_else(|e| e.into_inner());
            for (name, events) in cache.values() {
                list.extend(occurrences_for_date(events, date, name));
            }
        }

        list.sort_by(|a, b| a.start_time.cmp(&b.start_time).then_with(|| a.title.cmp(&b.title)));
        list
    }

    fn format_day_summary(&self, label: &str, date: NaiveDate) -> String {
        let items = self.events_for_date(date);
        if items.is_empty() {
            return format!("{label}没有安排任何日程。");
        }
        let mut parts = Vec::with_capacity(items.len());
        for it in &items {
            let loc = if it.location.trim().is_empty() {
                String::new()
            } else {
                format!("，地点{}", it.location)
            };
            if it.all_day {
                parts.push(format!("全天{}{}", it.title, loc));
            } else {
                parts.push(format!("{}{}{}", format_spoken_time(&it.start_time), it.title, loc));
            }
        }
        format!("{label}共有{}项安排：{}。", items.len(), parts.join("；"))
    }

    fn ensure_scheduler_running(self: &Arc<Self>, ctx: SkillContext) {
        if self
            .scheduler_started
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let shared = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(30));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                shared.check_and_fire_reminders(&ctx).await;
            }
        });
    }

    async fn check_and_fire_reminders(&self, ctx: &SkillContext) {
        let now = Local::now();
        let today = now.date_naive();
        let today_iso = now.weekday().number_from_monday() as u8;
        let today_str = today.format("%Y-%m-%d").to_string();
        let now_hm = now.time().format("%H:%M").to_string();

        let (summary_enabled, today_slot, remind_enabled, lead_min, target_device) = {
            let cfg = self.config.read().unwrap_or_else(|e| e.into_inner());
            let slot = cfg
                .daily_summary_schedule
                .get(&today_iso)
                .cloned()
                .unwrap_or_else(|| DailySummarySlot {
                    enabled: true,
                    time: cfg.daily_summary_time.clone(),
                });
            (
                cfg.daily_summary_enabled,
                slot,
                cfg.remind_enabled,
                cfg.remind_before_minutes,
                cfg.default_device_id
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "default".to_string()),
            )
        };

        // Prune stale fired keys from previous days
        {
            let mut fired = self.fired.write().unwrap_or_else(|e| e.into_inner());
            fired.retain(|k| k.starts_with(&today_str));
        }

        // 1. Daily morning summary (per-weekday enabled + HH:MM)
        if summary_enabled && today_slot.enabled && now_hm == today_slot.time.trim() {
            let key = format!("{today_str}:daily_summary");
            let should_fire = {
                let mut fired = self.fired.write().unwrap_or_else(|e| e.into_inner());
                fired.insert(key)
            };
            if should_fire {
                let text = self.format_day_summary("早上好，今天", today);
                if let Err(err) = ctx
                    .core
                    .speak(
                        &target_device,
                        &CoreSpeakRequest {
                            text,
                            priority: Some(priority::REMINDER),
                            force: false,
                            dialog_id: None,
                            interrupt_first: Some(false),
                        },
                    )
                    .await
                {
                    warn!(error = %err, "daily schedule summary broadcast failed");
                }
            }
        }

        // 2. Pre-event reminders (`lead_min` minutes before start_time, all days)
        if !remind_enabled || lead_min == 0 {
            return;
        }
        let items = self.events_for_date(today);
        let now_min = (now.time().hour() * 60 + now.time().minute()) as i32;
        for item in items {
            if item.all_day {
                continue;
            }
            let Ok(start_t) = NaiveTime::parse_from_str(&item.start_time, "%H:%M") else {
                continue;
            };
            let start_min = (start_t.hour() * 60 + start_t.minute()) as i32;
            let diff = start_min - now_min;
            if diff >= 0 && diff <= lead_min as i32 && diff >= (lead_min as i32 - 1).max(0) {
                let key = format!("{today_str}:remind:{}", item.id);
                let should_fire = {
                    let mut fired = self.fired.write().unwrap_or_else(|e| e.into_inner());
                    fired.insert(key)
                };
                if should_fire {
                    let loc = if item.location.trim().is_empty() {
                        String::new()
                    } else {
                        format!("，地点在{}", item.location)
                    };
                    let text = format!(
                        "日程提醒：{}分钟后，{}将开始{}{}",
                        lead_min,
                        format_spoken_time(&item.start_time),
                        item.title,
                        loc
                    );
                    if let Err(err) = ctx
                        .core
                        .speak(
                            &target_device,
                            &CoreSpeakRequest {
                                text,
                                priority: Some(priority::REMINDER),
                                force: false,
                                dialog_id: None,
                                interrupt_first: Some(false),
                            },
                        )
                        .await
                    {
                        warn!(event = %item.title, error = %err, "pre-event reminder broadcast failed");
                    }
                }
            }
        }
    }
}

struct ScheduleSkill {
    shared: Arc<ScheduleShared>,
}

impl ScheduleSkill {
    fn new() -> Result<Self> {
        Ok(Self {
            shared: ScheduleShared::new()?,
        })
    }
}

#[async_trait]
impl SkillHandler for ScheduleSkill {
    async fn on_config_reload(&self, ctx: &SkillContext) -> Result<()> {
        let mut loaded: ScheduleConfig = ctx.load_config()?;
        normalize_schedule_config(&mut loaded);
        let subs = loaded.ics_subscriptions.len();
        {
            let mut guard = self.shared.config.write().unwrap_or_else(|e| e.into_inner());
            *guard = loaded;
        }
        info!(subs, "schedule skill config loaded");
        self.shared.ensure_scheduler_running(ctx.clone());

        let shared = self.shared.clone();
        tokio::spawn(async move {
            shared.refresh_ics_all().await;
        });
        Ok(())
    }

    async fn on_cron(&self, _ctx: &SkillContext, req: CronInvokeRequest) -> Result<()> {
        if req.cron_id == "refresh_ics" {
            self.shared.refresh_ics_all().await;
        }
        Ok(())
    }

    async fn on_voice(
        &self,
        _ctx: &SkillContext,
        req: VoiceInvokeRequest,
    ) -> Result<VoiceInvokeResponse> {
        let text = req.text.trim();
        let today = Local::now().date_naive();

        if text.contains("明天") || text.contains("明日") {
            let tomorrow = today + chrono::Duration::days(1);
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: Some(self.shared.format_day_summary("明天", tomorrow)),
                ..Default::default()
            });
        }

        if text.contains("下一个") || text.contains("下一项") {
            let now_hm = Local::now().time().format("%H:%M").to_string();
            let items = self.shared.events_for_date(today);
            let next = items
                .into_iter()
                .find(|it| !it.all_day && it.start_time > now_hm);
            let reply = match next {
                Some(it) => {
                    let loc = if it.location.trim().is_empty() {
                        String::new()
                    } else {
                        format!("，地点{}", it.location)
                    };
                    format!("下一项日程是{}的{}{}", it.start_time, it.title, loc)
                }
                None => "今天剩余时间没有更多日程了。".to_string(),
            };
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: Some(reply),
                ..Default::default()
            });
        }

        if text.contains("今天") || text.contains("今日") || text.contains("日程") || text.contains("安排") {
            return Ok(VoiceInvokeResponse {
                handled: true,
                reply: Some(self.shared.format_day_summary("今天", today)),
                ..Default::default()
            });
        }

        Ok(VoiceInvokeResponse {
            handled: false,
            reply: None,
            ..Default::default()
        })
    }

    fn api_router(&self, ctx: SkillContext) -> Option<Router> {
        let state = ApiState {
            shared: self.shared.clone(),
            ctx,
        };
        Some(
            Router::new()
                .route("/today", get(api_today))
                .route("/config", get(api_get_config).put(api_put_config))
                .route("/ics/refresh", post(api_refresh_ics))
                .route("/test-summary", post(api_test_summary))
                .with_state(state),
        )
    }
}

#[derive(Clone)]
struct ApiState {
    shared: Arc<ScheduleShared>,
    ctx: SkillContext,
}

async fn api_today(State(st): State<ApiState>) -> impl IntoResponse {
    let today = Local::now().date_naive();
    let tomorrow = today + chrono::Duration::days(1);
    Json(serde_json::json!({
        "today": today.format("%Y-%m-%d").to_string(),
        "today_events": st.shared.events_for_date(today),
        "tomorrow": tomorrow.format("%Y-%m-%d").to_string(),
        "tomorrow_events": st.shared.events_for_date(tomorrow),
    }))
}

async fn api_get_config(State(st): State<ApiState>) -> impl IntoResponse {
    let cfg = st.shared.config.read().unwrap_or_else(|e| e.into_inner()).clone();
    Json(cfg)
}

async fn api_put_config(
    State(st): State<ApiState>,
    Json(mut cfg): Json<ScheduleConfig>,
) -> impl IntoResponse {
    normalize_schedule_config(&mut cfg);
    for (day, slot) in &cfg.daily_summary_schedule {
        if NaiveTime::parse_from_str(slot.time.trim(), "%H:%M").is_err() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("day {day} summary time `{}` must be HH:MM", slot.time)
                })),
            )
                .into_response();
        }
    }
    if let Err(err) = st.ctx.save_config(&cfg) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response();
    }
    {
        let mut guard = st.shared.config.write().unwrap_or_else(|e| e.into_inner());
        *guard = cfg.clone();
    }
    let shared = st.shared.clone();
    tokio::spawn(async move {
        shared.refresh_ics_all().await;
    });
    Json(cfg).into_response()
}

async fn api_refresh_ics(State(st): State<ApiState>) -> impl IntoResponse {
    let count = st.shared.refresh_ics_all().await;
    Json(serde_json::json!({ "ok": true, "events": count }))
}

#[derive(Debug, Deserialize, Default)]
struct TestSummaryReq {
    #[serde(default)]
    device_id: Option<String>,
    #[serde(default)]
    force: bool,
}

async fn api_test_summary(
    State(st): State<ApiState>,
    body: Option<Json<TestSummaryReq>>,
) -> impl IntoResponse {
    let req = body.map(|b| b.0).unwrap_or_default();
    let target = req
        .device_id
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            st.shared
                .config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .default_device_id
                .clone()
        })
        .unwrap_or_else(|| "default".to_string());
    let today = Local::now().date_naive();
    let text = st.shared.format_day_summary("今天", today);

    match st
        .ctx
        .core
        .speak(
            &target,
            &CoreSpeakRequest {
                text: text.clone(),
                priority: Some(priority::REMINDER),
                force: req.force,
                dialog_id: None,
                interrupt_first: Some(false),
            },
        )
        .await
    {
        Ok(outcome) => Json(serde_json::json!({
            "ok": true,
            "text": text,
            "accepted": outcome.accepted,
            "skipped_reason": outcome.skipped_reason,
        }))
        .into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({ "error": err.to_string() })),
        )
            .into_response(),
    }
}

fn format_spoken_time(hhmm: &str) -> String {
    if let Some((h_str, m_str)) = hhmm.trim().split_once(':') {
        if let (Ok(h), Ok(m)) = (h_str.parse::<u32>(), m_str.parse::<u32>()) {
            return if m == 0 {
                format!("{h}点整")
            } else {
                format!("{h}点{m}分")
            };
        }
    }
    hhmm.to_string()
}

fn normalize_ics_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("webcal://") {
        format!("https://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("WEBCAL://") {
        format!("https://{rest}")
    } else {
        trimmed.to_string()
    }
}

pub async fn run() -> Result<()> {
    SkillRuntime::run(ScheduleSkill::new()?).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_spoken_time_accurately() {
        assert_eq!(format_spoken_time("17:00"), "17点整");
        assert_eq!(format_spoken_time("08:30"), "8点30分");
        assert_eq!(format_spoken_time("00:05"), "0点5分");
    }
}
