//! Scheduled work and playback notifications share the proactive action policy.
use super::{SkillManager, SkillRunStatus};
use crate::speaker::Invocation;
use anyhow::{ensure, Context, Result};
use chrono::{Local, SecondsFormat, Timelike};
use cron::Schedule;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::{sync::watch, task::JoinHandle};
use tracing::{debug, info, warn};
use xa_agent_protocol::PlaybackEvent;
use xa_skill_protocol::{
    CronInvokeRequest, CronInvokeResponse, EventInvokeRequest, EventInvokeResponse, SkillCron,
};

pub(super) struct CronJob {
    id: String,
    schedule: Schedule,
}

pub(super) fn compile_crons(entries: &[SkillCron]) -> Result<Vec<CronJob>> {
    let mut ids = HashSet::new();
    entries
        .iter()
        .map(|entry| {
            let id = entry.id.as_str();
            ensure!(
                !id.trim().is_empty() && id.trim() == id,
                "invalid cron id `{id}`"
            );
            ensure!(ids.insert(id), "duplicate cron id `{id}`");
            ensure!(
                entry.expr.split_whitespace().count() == 6,
                "cron `{id}` requires six fields"
            );
            let schedule = entry
                .expr
                .parse()
                .with_context(|| format!("invalid cron `{id}`: {}", entry.expr))?;
            Ok(CronJob {
                id: id.to_owned(),
                schedule,
            })
        })
        .collect()
}

enum Callback {
    Cron(CronInvokeRequest),
    Event(EventInvokeRequest),
}

impl SkillManager {
    /// Evaluate only the current wall-clock second. Never replay missed ticks.
    pub async fn run_crons(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let mut active: HashMap<(u64, String), JoinHandle<()>> = HashMap::new();
        let mut last_second = Local::now().timestamp();
        loop {
            let wait =
                Duration::from_secs(1) - Duration::from_nanos(Local::now().nanosecond() as u64);
            tokio::select! {
                biased;
                _ = shutdown.changed()=>break,
                _ = tokio::time::sleep(wait)=>{}
            }
            active.retain(|_, task| !task.is_finished());
            let skills = self.skills.read().await;
            let now = Local::now();
            if now.timestamp() == last_second {
                continue;
            }
            last_second = now.timestamp();
            for (id, skill) in skills.iter() {
                let Some(running) = skill.running.as_ref() else {
                    continue;
                };
                if !skill.enabled || skill.status != SkillRunStatus::Running {
                    continue;
                }
                for job in &skill.crons {
                    if !job.schedule.includes(now) {
                        continue;
                    }
                    let key = (running.gen, job.id.clone());
                    if active.contains_key(&key) {
                        debug!(event_name="cron.busy",skill_id=%id,cron_id=%job.id,"上次任务尚未结束，跳过本次触发");
                        continue;
                    }
                    let request = CronInvokeRequest {
                        cron_id: job.id.clone(),
                        triggered_at: now.to_rfc3339_opts(SecondsFormat::Secs, false),
                    };
                    let task = self.spawn_callback(
                        id.clone(),
                        running.gen,
                        running.stop_tx.subscribe(),
                        Callback::Cron(request),
                    );
                    active.insert(key, task);
                }
            }
        }
        for task in active.into_values() {
            task.abort();
        }
    }

    pub async fn dispatch_event(self: &Arc<Self>, req: EventInvokeRequest) {
        let subscription = match req.event {
            PlaybackEvent::Finished => "playback_finished",
            PlaybackEvent::StateChanged => "playback_state_changed",
        };
        let skills = self.skills.read().await;
        for (id, skill) in skills.iter() {
            let Some(running) = skill.running.as_ref() else {
                continue;
            };
            if skill.enabled
                && skill.status == SkillRunStatus::Running
                && skill
                    .effective_triggers
                    .events
                    .iter()
                    .any(|e| e == subscription)
            {
                self.spawn_callback(
                    id.clone(),
                    running.gen,
                    running.stop_tx.subscribe(),
                    Callback::Event(req.clone()),
                );
            }
        }
    }

    fn spawn_callback(
        self: &Arc<Self>,
        id: String,
        generation: u64,
        mut stop: watch::Receiver<bool>,
        callback: Callback,
    ) -> JoinHandle<()> {
        let manager = self.clone();
        tokio::spawn(async move {
            let mut fields = xa_log::Fields::new();
            fields.insert("skill_id".into(), id.clone().into());
            let kind = match &callback {
                Callback::Cron(req) => {
                    fields.insert("cron_id".into(), req.cron_id.clone().into());
                    fields.insert("triggered_at".into(), req.triggered_at.clone().into());
                    "cron"
                }
                Callback::Event(req) => {
                    fields.insert("device_id".into(), req.device_id.clone().into());
                    "event"
                }
            };
            fields.insert("callback".into(), kind.into());
            let work = xa_log::scope(fields, async {
                if let Err(err) = manager.invoke_callback(&id, generation, callback).await {
                    warn!(category="skill",event_name="skill.callback_failed",error=%format!("{err:#}"),"技能回调失败");
                }
            });
            tokio::select! {
                biased;
                _=stop.changed()=>{},
                _=work=>{}
            }
        })
    }

    async fn invoke_callback(&self, id: &str, generation: u64, callback: Callback) -> Result<()> {
        let access = self.access(id).await.context("skill stopped")?;
        ensure!(access.generation == generation, "skill restarted");
        let request = |name: &str| {
            self.local_http
                .post(format!("http://{}/invoke/{name}", access.addr))
                .bearer_auth(&access.secret)
                .header("x-xa-media-session", &access.media_id)
        };
        debug!(
            category = "skill",
            event_name = "skill.callback_started",
            "派发技能回调"
        );
        let (device, actions) = match callback {
            Callback::Cron(req) => {
                let response = request("cron")
                    .json(&req)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<CronInvokeResponse>()
                    .await?;
                (response.device_id, response.actions)
            }
            Callback::Event(req) => {
                let response = request("event")
                    .json(&req)
                    .send()
                    .await?
                    .error_for_status()?
                    .json::<EventInvokeResponse>()
                    .await?;
                (Some(req.device_id), response.actions)
            }
        };
        if actions.is_empty() {
            debug!(
                category = "skill",
                event_name = "skill.callback_finished",
                "技能回调完成，无动作"
            );
            return Ok(());
        }
        let device = device
            .filter(|d| !d.trim().is_empty())
            .context("cron actions require device_id")?;
        xa_log::set("device_id", device.clone());
        let mut fields = xa_log::current();
        fields.insert("actions".into(), serde_json::json!(&actions));
        xa_log::with_fields(fields, || {
            info!(
                category = "skill",
                event_name = "skill.callback_actions",
                "技能回调返回动作"
            )
        });
        let mut current = self
            .access(id)
            .await
            .filter(|a| a.generation == generation)
            .context("skill changed")?;
        current.media_id = access.media_id;
        ensure!(current.allows("proactive"), "missing proactive permission");
        let app = self
            .app
            .get()
            .and_then(|weak| weak.upgrade())
            .context("server stopped")?;
        let target = if device == "default" {
            app.devices
                .first_online_device_id()
                .context("no online speaker")?
        } else {
            device
        };
        let backend = app
            .devices
            .get_backend(&target)
            .filter(|b| b.is_online())
            .context("speaker unavailable")?;
        xa_log::set("device_id", target);
        xa_log::set("backend", backend.mode().as_str());
        app.speaker_runtime
            .deliver_sequence(
                &app.devices,
                backend,
                Invocation::Proactive,
                actions,
                &app.audio_proxy,
                &current,
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn job(expr: &str) -> SkillCron {
        SkillCron {
            id: "refresh".into(),
            expr: expr.into(),
        }
    }
    #[test]
    fn validate_jobs() {
        for invalid in [
            "* * * * *",
            "* * * * * * 2027",
            "*/0 * * * * *",
            "60 * * * * *",
            "0 0 0 * * 8",
        ] {
            assert!(compile_crons(&[job(invalid)]).is_err(), "{invalid}");
        }
        let task = job("* * * * * *");
        assert!(compile_crons(&[task.clone(), task.clone()]).is_err());
        assert!(compile_crons(&[SkillCron {
            id: " ".into(),
            ..task
        }])
        .is_err());
    }
    #[test]
    fn matches_local_wall_time() {
        let jobs = compile_crons(&[job("0 */30 8-10 * * MON-FRI")]).unwrap();
        let matches = |ts| {
            jobs[0]
                .schedule
                .includes(chrono::DateTime::parse_from_rfc3339(ts).unwrap())
        };
        assert!(matches("2026-12-17T08:30:00+08:00"));
        assert!(!matches("2026-12-17T08:30:01+08:00"));
        assert!(!matches("2026-12-19T08:30:00+08:00"));
    }
}
