//! One mailbox per speaker. Polling the turn and audio effect separately keeps
//! Stop and backend completions responsive even during a slow skill callback.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use futures_util::future::BoxFuture;
use tokio::sync::{mpsc, oneshot, watch};

use xa_backend::ConnectionId;

use crate::audio_bus::AudioBus;
use crate::audio_session::{
    spawn_realtime_session, AudioSessionRouter, RealtimeExit, RealtimeSessionControl,
    RealtimeSessionRequest, RealtimeSessionStart,
};

type Effect = BoxFuture<'static, ()>;
pub(super) struct Work {
    pub source: TriggerSource,
    pub priority: i32,
    pub run: Effect,
}
enum Message {
    Request(Work),
    Turn { effect: Effect, stop: bool },
    Reset(oneshot::Sender<RealtimeExit>),
    Event(Effect),
    RealtimeStart {
        request: RealtimeSessionRequest,
        reply: oneshot::Sender<Result<()>>,
    },
    RealtimeStop {
        reply: Option<oneshot::Sender<RealtimeExit>>,
    },
    RealtimeStopForSkill {
        skill_id: String,
        reply: oneshot::Sender<bool>,
    },
    RealtimeReady {
        generation: u64,
        result: Result<()>,
    },
    RealtimeDone {
        generation: u64,
        exit: RealtimeExit,
    },
    BeginModeSwitch {
        reply: oneshot::Sender<RealtimeExit>,
    },
    EndModeSwitch {
        reply: oneshot::Sender<()>,
    },
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ConnectionSnapshot {
    pub connection: Option<ConnectionId>,
    pub revision: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RealtimePhase {
    Starting,
    Running,
    Stopping,
}

struct ActiveRealtime {
    generation: u64,
    connection_generation: ConnectionId,
    control: RealtimeSessionControl,
    phase: RealtimePhase,
    start_reply: Option<oneshot::Sender<Result<()>>>,
    stop_waiters: Vec<oneshot::Sender<RealtimeExit>>,
}

#[derive(Clone, Default)]
pub struct SpeakerSnapshot {
    pub active: bool,
    pub pending: usize,
    pub processing: bool,
    pub turn_id: u64,
    pub realtime_active: bool,
}
pub(crate) struct SpeakerHandle {
    pub(crate) id: String,
    pub focus: Option<Arc<PlaybackCoordinator>>,
    pub conversation: Arc<conversation::Conversation>,
    tx: mpsc::Sender<Message>,
    connection_tx: watch::Sender<ConnectionSnapshot>,
    pub snapshot: watch::Receiver<SpeakerSnapshot>,
    shutting_down: Arc<AtomicBool>,
}
impl SpeakerHandle {
    #[cfg(test)]
    pub fn start(
        id: String,
        focus: Option<Arc<PlaybackCoordinator>>,
        audio_bus: Option<Arc<AudioBus>>,
        audio_sessions: Option<Arc<AudioSessionRouter>>,
    ) -> Arc<Self> {
        Self::start_with_shutdown(
            id,
            focus,
            audio_bus,
            audio_sessions,
            Arc::new(AtomicBool::new(false)),
            ConnectionId::NONE,
        )
    }

    pub(crate) fn start_with_shutdown(
        id: String,
        focus: Option<Arc<PlaybackCoordinator>>,
        audio_bus: Option<Arc<AudioBus>>,
        audio_sessions: Option<Arc<AudioSessionRouter>>,
        shutting_down: Arc<AtomicBool>,
        initial_connection: ConnectionId,
    ) -> Arc<Self> {
        let (tx, inbox) = mpsc::channel(64);
        let (status, snapshot) = watch::channel(SpeakerSnapshot::default());
        let initial_connection = initial_connection.is_some().then_some(initial_connection);
        let (connection_tx, connection_rx) = watch::channel(ConnectionSnapshot {
            connection: initial_connection,
            revision: 0,
        });
        let conversation = Arc::new(conversation::Conversation::new());
        tokio::spawn(
            SpeakerActor {
                id: id.clone(),
                focus: focus.clone(),
                conversation: conversation.clone(),
                status,
                inbox,
                tx: tx.downgrade(),
                audio_bus,
                audio_sessions,
                shutting_down: shutting_down.clone(),
                realtime: RealtimeController::default(),
                connection_generation: initial_connection.unwrap_or(ConnectionId::NONE),
                last_connection_revision: 0,
                connection_rx,
                connection_watch_open: true,
                switching: false,
            }
            .run(),
        );
        Arc::new(Self {
            id,
            tx,
            connection_tx,
            snapshot,
            focus,
            conversation,
            shutting_down,
        })
    }
    pub(super) async fn request(&self, mut work: Work) -> Result<()> {
        work.run = Box::pin(xa_log::inherit(work.run));
        self.tx
            .try_send(Message::Request(work))
            .map_err(|_| anyhow::anyhow!("speaker queue unavailable"))
    }
    pub async fn turn(&self, stop: bool, effect: Effect) {
        let _ = self.tx.send(Message::Turn { stop, effect }).await;
    }
    pub async fn event(&self, effect: Effect) {
        let _ = self.tx.send(Message::Event(effect)).await;
    }
    pub async fn reset(&self) -> RealtimeExit {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Message::Reset(tx)).await.is_ok() {
            rx.await.unwrap_or(RealtimeExit::CleanupFailed)
        } else {
            RealtimeExit::CleanupFailed
        }
    }

    #[cfg(test)]
    pub fn realtime_active(&self) -> bool {
        self.snapshot.borrow().realtime_active
    }

    pub async fn realtime_start(&self, request: RealtimeSessionRequest) -> Result<()> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(anyhow!("服务正在关闭，无法启动实时音频会话"));
        }
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Message::RealtimeStart { request, reply })
            .await
            .map_err(|_| anyhow!("speaker queue unavailable"))?;
        rx.await
            .map_err(|_| anyhow!("实时音频会话启动请求已取消"))?
    }

    /// Publishes the authoritative connection binding through a watch
    /// snapshot. Coalescing to the latest revision makes event delivery
    /// non-blocking and immune to mailbox backpressure ordering.
    pub async fn connection_established(&self, generation: ConnectionId) {
        if !generation.is_some() {
            return;
        }
        self.connection_tx.send_modify(|snapshot| {
            if snapshot
                .connection
                .is_some_and(|current| generation <= current)
            {
                return;
            }
            snapshot.connection = Some(generation);
            snapshot.revision = snapshot.revision.wrapping_add(1);
        });
    }

    pub async fn connection_lost(&self, generation: ConnectionId) {
        self.connection_tx.send_modify(|snapshot| {
            if generation.is_some() && snapshot.connection != Some(generation) {
                return;
            }
            snapshot.connection = None;
            snapshot.revision = snapshot.revision.wrapping_add(1);
        });
    }

    pub async fn begin_mode_switch(&self) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Message::BeginModeSwitch { reply })
            .await
            .map_err(|_| anyhow!("speaker queue unavailable"))?;
        match rx.await.unwrap_or(RealtimeExit::CleanupFailed) {
            RealtimeExit::Clean => Ok(()),
            RealtimeExit::CleanupFailed => {
                Err(anyhow!("上一实时音频会话资源未完全释放，无法切换接入方式"))
            }
        }
    }

    pub async fn end_mode_switch(&self) {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(Message::EndModeSwitch { reply }).await.is_ok() {
            let _ = rx.await;
        }
    }

    pub(crate) async fn realtime_stop_receiver(
        &self,
    ) -> Result<oneshot::Receiver<RealtimeExit>> {
        let (reply, rx) = oneshot::channel::<RealtimeExit>();
        self.tx
            .send(Message::RealtimeStop {
                reply: Some(reply),
            })
            .await
            .map_err(|_| anyhow!("speaker queue unavailable"))?;
        Ok(rx)
    }

    #[cfg(test)]
    pub async fn realtime_stop_and_wait(&self) {
        let rx = match self.realtime_stop_receiver().await {
            Ok(rx) => rx,
            Err(err) => {
                tracing::warn!(speaker = %self.id, error = %err, "failed to request realtime stop");
                return;
            }
        };
        match tokio::time::timeout(Duration::from_secs(12), rx).await {
            Ok(Ok(RealtimeExit::Clean)) => {}
            Ok(Ok(RealtimeExit::CleanupFailed)) => {
                tracing::warn!(speaker = %self.id, "realtime audio session cleanup failed");
            }
            Ok(Err(_)) => {
                tracing::warn!(speaker = %self.id, "realtime audio session stop waiter closed");
            }
            Err(_) => {
                tracing::warn!(speaker = %self.id, "waiting for realtime audio session cleanup timed out");
            }
        }
    }

    pub async fn realtime_stop_for_skill(&self, skill_id: &str) -> bool {
        let (reply, rx) = oneshot::channel();
        if self
            .tx
            .send(Message::RealtimeStopForSkill {
                skill_id: skill_id.to_string(),
                reply,
            })
            .await
            .is_ok()
        {
            rx.await.unwrap_or(false)
        } else {
            false
        }
    }
}
struct SpeakerActor {
    id: String,
    focus: Option<Arc<PlaybackCoordinator>>,
    conversation: Arc<conversation::Conversation>,
    status: watch::Sender<SpeakerSnapshot>,
    inbox: mpsc::Receiver<Message>,
    tx: mpsc::WeakSender<Message>,
    audio_bus: Option<Arc<AudioBus>>,
    audio_sessions: Option<Arc<AudioSessionRouter>>,
    shutting_down: Arc<AtomicBool>,
    realtime: RealtimeController,
    connection_generation: ConnectionId,
    last_connection_revision: u64,
    connection_rx: watch::Receiver<ConnectionSnapshot>,
    connection_watch_open: bool,
    switching: bool,
}

struct RecoveryRequired {
    session_id: String,
    connection_generation: ConnectionId,
}

#[derive(Default)]
struct RealtimeController {
    active: Option<ActiveRealtime>,
    pending_start: Option<(RealtimeSessionRequest, oneshot::Sender<Result<()>>)>,
    pending_turn: Option<Effect>,
    next_generation: u64,
    recovery_required: Option<RecoveryRequired>,
}

type PendingStart = (RealtimeSessionRequest, oneshot::Sender<Result<()>>);

impl RealtimeController {
    fn next_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        self.next_generation
    }

    fn has_active(&self) -> bool {
        self.active.is_some()
    }

    fn set_pending_turn(&mut self, effect: Option<Effect>) {
        self.pending_turn = effect;
    }

    fn stop_active(&mut self) {
        if let Some(active) = self.active.as_ref() {
            active.control.stop();
        }
    }

    fn cancel_pending_start(&mut self, reason: &str) {
        if let Some((_, reply)) = self.pending_start.take() {
            let _ = reply.send(Err(anyhow!(reason.to_string())));
        }
    }

    fn recovery_error(&self, connection: ConnectionId) -> Option<&RecoveryRequired> {
        self.recovery_required.as_ref().filter(|recovery| {
            // An actor that has not observed a connection event yet treats the
            // stored recovery as belonging to the current device state.
            !connection.is_some() || recovery.connection_generation == connection
        })
    }

    fn begin_session(
        &mut self,
        control: RealtimeSessionControl,
        reply: oneshot::Sender<Result<()>>,
    ) -> u64 {
        let generation = self.next_generation();
        let connection_generation = control.connection_generation;
        self.active = Some(ActiveRealtime {
            generation,
            connection_generation,
            control,
            phase: RealtimePhase::Starting,
            start_reply: Some(reply),
            stop_waiters: Vec::new(),
        });
        generation
    }

    /// Accepts a start request or defers it behind an active stopping session.
    /// Returns `Some` when the actor should spawn the session immediately.
    fn accept_start(&mut self, request: RealtimeSessionRequest, reply: oneshot::Sender<Result<()>>) -> Option<PendingStart> {
        if let Some(active) = self.active.as_ref() {
            if active.phase == RealtimePhase::Stopping && self.pending_start.is_none() {
                // A previous session is still releasing hardware resources. Defer
                // the start until its unified cleanup path has completed.
                self.pending_start = Some((request, reply));
            } else {
                let _ = reply.send(Err(anyhow!("该音箱已有正在进行的双向音频会话")));
            }
            return None;
        }
        Some((request, reply))
    }

    fn request_stop(
        &mut self,
        reply: Option<oneshot::Sender<RealtimeExit>>,
        cancel_pending: bool,
        connection: ConnectionId,
    ) {
        if cancel_pending {
            self.cancel_pending_start("实时音频会话启动已取消");
        }
        match self.active.as_mut() {
            Some(active) => {
                active.phase = RealtimePhase::Stopping;
                active.control.stop();
                if let Some(reply) = reply {
                    active.stop_waiters.push(reply);
                }
            }
            None => {
                if let Some(reply) = reply {
                    let exit = if self.recovery_error(connection).is_some() {
                        RealtimeExit::CleanupFailed
                    } else {
                        RealtimeExit::Clean
                    };
                    let _ = reply.send(exit);
                }
            }
        }
    }

    fn handle_ready(&mut self, generation: u64, result: Result<()>) {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|active| active.generation == generation)
        else {
            return;
        };
        let cancelled = active.phase == RealtimePhase::Stopping;
        if active.phase == RealtimePhase::Starting {
            active.phase = if result.is_ok() {
                RealtimePhase::Running
            } else {
                RealtimePhase::Stopping
            };
        }
        if let Some(reply) = active.start_reply.take() {
            if reply.is_closed() {
                if result.is_ok() {
                    active.phase = RealtimePhase::Stopping;
                    active.control.stop();
                }
                return;
            }
            let reply_result = if cancelled && result.is_ok() {
                Err(anyhow!("实时音频会话启动已取消"))
            } else {
                result
            };
            let _ = reply.send(reply_result);
        }
    }

    fn handle_done(
        &mut self,
        generation: u64,
        exit: RealtimeExit,
        connection: ConnectionId,
    ) -> Option<(Option<Effect>, Option<PendingStart>)> {
        if !self
            .active
            .as_ref()
            .is_some_and(|active| active.generation == generation)
        {
            return None;
        }
        let active = self.active.take().expect("generation checked");
        let failed_for_connection = exit != RealtimeExit::Clean
            && (active.connection_generation == connection || !connection.is_some());
        if failed_for_connection {
            self.recovery_required = Some(RecoveryRequired {
                session_id: active.control.session_id.clone(),
                connection_generation: active.connection_generation,
            });
        }
        if let Some(reply) = active.start_reply {
            let _ = reply.send(Err(anyhow!("实时音频会话在启动完成前结束")));
        }
        for waiter in active.stop_waiters {
            let _ = waiter.send(exit);
        }
        let pending_turn = self.pending_turn.take();
        let next_turn = if failed_for_connection {
            // Hardware recovery is unresolved; never start a queued turn over
            // resources that may still belong to the failed session.
            None
        } else {
            pending_turn
        };
        let mut next_start = None;
        if let Some((request, reply)) = self.pending_start.take() {
            if reply.is_closed() {
                // The originating turn was cancelled; never start late.
            } else if failed_for_connection {
                let _ = reply.send(Err(anyhow!(
                    "上一实时音频会话资源未完全释放，无法启动新会话"
                )));
            } else {
                next_start = Some((request, reply));
            }
        }
        Some((next_turn, next_start))
    }

    fn handle_stop_for_skill(
        &mut self,
        skill_id: &str,
        reply: oneshot::Sender<bool>,
        connection: ConnectionId,
    ) {
        let mut stopped = false;
        if self
            .pending_start
            .as_ref()
            .is_some_and(|(request, _)| request.skill.id == skill_id)
        {
            self.cancel_pending_start("实时音频会话启动已取消");
            stopped = true;
        }
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.control.skill_id == skill_id)
        {
            self.request_stop(None, false, connection);
            stopped = true;
        }
        let _ = reply.send(stopped);
    }

    fn on_connection_established(&mut self, generation: ConnectionId, current: ConnectionId) {
        self.pending_turn = None;
        self.cancel_pending_start("音箱连接已重新建立");
        // Recovery belongs to a specific connection; old cleanup completion
        // can no longer recreate it after the actor adopts a new generation.
        if self
            .recovery_required
            .as_ref()
            .is_some_and(|recovery| recovery.connection_generation != generation)
        {
            self.recovery_required = None;
        }
        if self.active.is_some() {
            self.request_stop(None, true, current);
        }
    }

    fn on_connection_lost(&mut self, generation: ConnectionId, current: ConnectionId) {
        self.pending_turn = None;
        self.cancel_pending_start("音箱连接已断开");
        if self
            .recovery_required
            .as_ref()
            .is_some_and(|recovery| recovery.connection_generation == generation)
        {
            self.recovery_required = None;
        }
        if self.active.is_some() {
            self.request_stop(None, true, current);
        }
    }
}
async fn poll_effect(effect: &mut Option<Effect>) {
    match effect {
        Some(f) => f.await,
        None => std::future::pending().await,
    }
}
impl SpeakerActor {
    fn begin_realtime_start(
        &mut self,
        mut request: RealtimeSessionRequest,
        reply: oneshot::Sender<Result<()>>,
    ) {
        if reply.is_closed() {
            return;
        }
        if self.switching {
            let _ = reply.send(Err(anyhow!("设备正在切换接入方式，请稍后重试")));
            return;
        }
        if self.shutting_down.load(Ordering::Acquire) {
            let _ = reply.send(Err(anyhow!("服务正在关闭，无法启动实时音频会话")));
            return;
        }
        if let Some(recovery) = self.realtime.recovery_error(self.connection_generation) {
            let _ = reply.send(Err(anyhow!(
                "设备实时音频资源尚未恢复（会话 {}），请重连音箱或重置设备后再试",
                recovery.session_id
            )));
            return;
        }
        let Some(focus) = self.focus.clone() else {
            let _ = reply.send(Err(anyhow!("播放协调器不可用")));
            return;
        };
        let (Some(audio_bus), Some(audio_sessions)) =
            (self.audio_bus.clone(), self.audio_sessions.clone())
        else {
            let _ = reply.send(Err(anyhow!("实时音频会话服务未启用")));
            return;
        };
        let monitor_tx = self.tx.clone();
        request.device_id = self.id.clone();
        match spawn_realtime_session(
            request,
            focus,
            audio_sessions,
            audio_bus,
            self.connection_generation,
        ) {
            Err(err) => {
                let _ = reply.send(Err(err));
            }
            Ok(RealtimeSessionStart {
                control,
                ready_rx,
                done_rx,
            }) => {
                let generation = self.realtime.begin_session(control, reply);
                self.status
                    .send_modify(|snapshot| snapshot.realtime_active = true);
                // A single monitor preserves ordering between start result and
                // completion. It only holds a WeakSender after delivering the
                // start result, so dropping every external handle can still
                // close the actor mailbox and cancel an orphaned session.
                tokio::spawn(async move {
                    let result = match ready_rx.await {
                        Ok(result) => result,
                        Err(_) => Err(anyhow!("实时音频会话启动任务已退出")),
                    };
                    {
                        let Some(tx) = monitor_tx.upgrade() else {
                            return;
                        };
                        if tx
                            .send(Message::RealtimeReady { generation, result })
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    let mut done_rx = done_rx;
                    let exit = loop {
                        if let Some(exit) = *done_rx.borrow_and_update() {
                            break exit;
                        }
                        if done_rx.changed().await.is_err() {
                            break RealtimeExit::CleanupFailed;
                        }
                    };
                    if let Some(tx) = monitor_tx.upgrade() {
                        let _ = tx
                            .send(Message::RealtimeDone { generation, exit })
                            .await;
                    }
                });
            }
        }
    }

    fn handle_realtime_start(
        &mut self,
        request: RealtimeSessionRequest,
        reply: oneshot::Sender<Result<()>>,
    ) {
        if reply.is_closed() {
            return;
        }
        if self.switching {
            let _ = reply.send(Err(anyhow!("设备正在切换接入方式，请稍后重试")));
            return;
        }
        if let Some((request, reply)) = self.realtime.accept_start(request, reply) {
            self.begin_realtime_start(request, reply);
        }
    }

    fn request_realtime_stop(
        &mut self,
        reply: Option<oneshot::Sender<RealtimeExit>>,
        cancel_pending: bool,
    ) {
        self.realtime
            .request_stop(reply, cancel_pending, self.connection_generation);
    }

    fn handle_realtime_ready(&mut self, generation: u64, result: Result<()>) {
        self.realtime.handle_ready(generation, result);
    }

    fn handle_realtime_done(&mut self, generation: u64, exit: RealtimeExit) -> Option<Effect> {
        let (pending_turn, next_start) =
            self.realtime
                .handle_done(generation, exit, self.connection_generation)?;
        self.status
            .send_modify(|snapshot| snapshot.realtime_active = false);
        if let Some((request, reply)) = next_start {
            self.begin_realtime_start(request, reply);
        }
        pending_turn
    }

    fn handle_realtime_stop_for_skill(&mut self, skill_id: &str, reply: oneshot::Sender<bool>) {
        self.realtime
            .handle_stop_for_skill(skill_id, reply, self.connection_generation);
    }

    async fn run(mut self) {
        let mut turn = None;
        let mut active = None;
        let mut queue: Vec<Work> = Vec::new();
        let mut events = std::collections::VecDeque::new();
        let mut event = None;
        let mut turn_id = 0;
        loop {
            if event.is_none() {
                event = events.pop_front();
            }
            if active.is_none() && !self.switching {
                let busy = turn.is_some()
                    || self.realtime.pending_turn.is_some()
                    || self.realtime.has_active()
                    || self.conversation.active_skill(&self.id).is_some()
                    || self.focus.as_ref().is_some_and(|c| c.busy(&self.id));
                let ready = queue
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| !busy || w.source == TriggerSource::Voice)
                    .max_by_key(|(index, w)| {
                        (
                            w.source == TriggerSource::Voice,
                            w.priority,
                            std::cmp::Reverse(*index),
                        )
                    })
                    .map(|(i, _)| i);
                if let Some(index) = ready {
                    active = Some(queue.remove(index).run);
                }
            }
            self.status.send_replace(SpeakerSnapshot {
                active: active.is_some(),
                pending: queue.len(),
                processing: turn.is_some(),
                turn_id,
                realtime_active: self.realtime.has_active(),
            });
            tokio::select! {
                biased;
                changed=self.connection_rx.changed(), if self.connection_watch_open=>{
                    if changed.is_err() {
                        self.connection_watch_open = false;
                        continue;
                    }
                    let snapshot = *self.connection_rx.borrow();
                    if snapshot.revision <= self.last_connection_revision {
                        continue;
                    }
                    self.last_connection_revision = snapshot.revision;
                    match snapshot.connection {
                        Some(generation)
                            if generation.is_some()
                                && (!self.connection_generation.is_some()
                                    || generation > self.connection_generation) =>
                        {
                            self.connection_generation = generation;
                            turn_id += 1;
                            turn = None;
                            active = None;
                            event = None;
                            events.clear();
                            queue.clear();
                            self.realtime
                                .on_connection_established(generation, generation);
                            self.conversation.end(&self.id, None, "reconnect").await;
                            if let Some(p) = &self.focus {
                                p.on_device_offline(&self.id).await;
                            }
                        }
                        None => {
                            let lost = self.connection_generation;
                            if lost.is_some() || self.realtime.recovery_required.is_some() {
                                self.connection_generation = ConnectionId::NONE;
                                turn_id += 1;
                                turn = None;
                                active = None;
                                event = None;
                                events.clear();
                                queue.clear();
                                self.realtime
                                    .on_connection_lost(lost, ConnectionId::NONE);
                                self.conversation.end(&self.id, None, "offline").await;
                                if let Some(p) = &self.focus {
                                    p.on_device_offline(&self.id).await;
                                }
                            }
                        }
                        Some(_) => {}
                    }
                },
                msg=self.inbox.recv()=>match msg{
                    None=>{
                        self.realtime.stop_active();
                        break;
                    }
                    Some(Message::Request(work))=>{
                        if queue.len()>=MAX_QUEUE_DEPTH && work.source==TriggerSource::Voice {
                            if let Some(i)=queue.iter().rposition(|w|w.source==TriggerSource::Proactive){queue.remove(i);}
                        }
                        if queue.len()<MAX_QUEUE_DEPTH {queue.push(work)}else{tracing::warn!(speaker=%self.id,"speaker queue full");}
                    }
                    Some(Message::Turn{effect,stop})=>{
                        if self.switching {
                            continue;
                        }
                        turn_id+=1;
                        self.realtime
                            .cancel_pending_start("实时音频会话启动已取消");
                        active=None;
                        turn=None;
                        queue.retain(|w|!stop && w.source==TriggerSource::Proactive);
                        if stop{events.clear();event=None;}
                        if self.realtime.has_active(){
                            // Drop the previous turn immediately, stop old realtime
                            // resources, and release the new turn only after cleanup.
                            self.request_realtime_stop(None, false);
                            self.realtime.set_pending_turn(Some(effect));
                        }else{
                            turn=Some(effect);
                        }
                    }
                    Some(Message::Reset(done))=>{
                        turn_id+=1;
                        turn=None;active=None;event=None;
                        self.realtime.set_pending_turn(None);
                        events.clear();queue.clear();
                        self.request_realtime_stop(Some(done), true);
                    }
                    Some(Message::Event(f))=>{
                        if !self.switching {
                            events.push_back(f);
                        }
                    }
                    Some(Message::RealtimeStart{request,reply})=>{
                        self.handle_realtime_start(request, reply);
                    }
                    Some(Message::RealtimeStop{reply})=>{
                        self.request_realtime_stop(reply, true);
                    }
                    Some(Message::RealtimeStopForSkill{skill_id,reply})=>{
                        self.handle_realtime_stop_for_skill(&skill_id, reply);
                    }
                    Some(Message::RealtimeReady{generation,result})=>{
                        self.handle_realtime_ready(generation, result);
                    }
                    Some(Message::RealtimeDone{generation,exit})=>{
                        if let Some(effect)=self.handle_realtime_done(generation, exit){
                            turn=Some(effect);
                        }
                    }
                    Some(Message::BeginModeSwitch{reply})=>{
                        self.switching=true;
                        turn_id+=1;
                        turn=None;active=None;event=None;
                        self.realtime.set_pending_turn(None);
                        events.clear();queue.clear();
                        self.realtime
                            .cancel_pending_start("设备正在切换接入方式");
                        self.request_realtime_stop(Some(reply), true);
                    }
                    Some(Message::EndModeSwitch{reply})=>{
                        self.switching=false;
                        let _=reply.send(());
                    }
                },
                _=poll_effect(&mut event)=>event=None,
                _=poll_effect(&mut turn)=>turn=None,
                _=poll_effect(&mut active)=>active=None,
                // Foreground grace and device watchdogs can expire independently.
                _=tokio::time::sleep(Duration::from_millis(100)),if active.is_none()&&!queue.is_empty()=>{}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn reply_bypasses_waiting_announcement_and_stop_cancels_turn() {
        let h = SpeakerHandle::start("speaker".into(), None, None, None);
        let (late, rx) = oneshot::channel::<()>();
        h.turn(
            false,
            Box::pin(async move {
                let _keep = late;
                std::future::pending::<()>().await
            }),
        )
        .await;
        let (tx, mut log) = mpsc::channel(4);
        for source in [TriggerSource::Proactive, TriggerSource::Voice] {
            let tx = tx.clone();
            h.request(Work {
                source,
                priority: 1,
                run: Box::pin(async move { tx.send(source).await.unwrap() }),
            })
            .await
            .unwrap();
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), log.recv())
                .await
                .unwrap(),
            Some(TriggerSource::Voice)
        );
        h.turn(true, Box::pin(async {})).await;
        assert!(rx.await.is_err());
        h.reset().await;
        assert!(log.try_recv().is_err());
    }

    #[tokio::test]
    async fn stale_connection_updates_cannot_downgrade_or_clear_newer_connection() {
        let h = SpeakerHandle::start("speaker".into(), None, None, None);
        h.connection_established(ConnectionId(2)).await;
        // A delayed Disconnected for the previous connection must be ignored.
        h.connection_lost(ConnectionId(1)).await;
        assert_eq!(
            h.connection_tx.borrow().connection,
            Some(ConnectionId(2))
        );
        // A delayed Connected for the previous connection must also be ignored.
        h.connection_established(ConnectionId(1)).await;
        assert_eq!(
            h.connection_tx.borrow().connection,
            Some(ConnectionId(2))
        );
        h.connection_lost(ConnectionId(2)).await;
        assert_eq!(h.connection_tx.borrow().connection, None);
        h.reset().await;
    }

    #[tokio::test]
    async fn actor_exits_when_all_handles_are_dropped() {
        let h = SpeakerHandle::start("speaker".into(), None, None, None);
        let mut snapshot = h.snapshot.clone();
        drop(h);
        let exited = tokio::time::timeout(Duration::from_secs(1), async {
            // The actor's status watch sender is dropped when the actor exits.
            while snapshot.changed().await.is_ok() {}
        })
        .await;
        assert!(exited.is_ok(), "speaker actor did not exit after handle drop");
    }
}
