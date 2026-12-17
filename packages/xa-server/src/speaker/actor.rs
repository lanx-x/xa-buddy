//! One mailbox per speaker. Polling the turn and audio effect separately keeps
//! Stop and backend completions responsive even during a slow skill callback.
use super::*;
use futures_util::future::BoxFuture;
use tokio::sync::{mpsc, watch};

type Effect = BoxFuture<'static, ()>;
pub(super) struct Work {
    pub source: TriggerSource,
    pub priority: i32,
    pub run: Effect,
}
enum Message {
    Request(Work),
    Turn { effect: Effect, stop: bool },
    Reset(oneshot::Sender<()>),
    Event(Effect),
}
#[derive(Clone, Default)]
pub struct SpeakerSnapshot {
    pub active: bool,
    pub pending: usize,
    pub processing: bool,
    pub turn_id: u64,
}
pub(crate) struct SpeakerHandle {
    pub focus: Option<Arc<PlaybackCoordinator>>,
    pub conversation: Arc<conversation::Conversation>,
    tx: mpsc::Sender<Message>,
    pub snapshot: watch::Receiver<SpeakerSnapshot>,
}
impl SpeakerHandle {
    pub fn start(id: String, focus: Option<Arc<PlaybackCoordinator>>) -> Arc<Self> {
        let (tx, inbox) = mpsc::channel(64);
        let (status, snapshot) = watch::channel(SpeakerSnapshot::default());
        let conversation = Arc::new(conversation::Conversation::new());
        tokio::spawn(
            SpeakerActor {
                id,
                focus: focus.clone(),
                conversation: conversation.clone(),
                status,
                inbox,
            }
            .run(),
        );
        Arc::new(Self {
            tx,
            snapshot,
            focus,
            conversation,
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
    pub async fn reset(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Message::Reset(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }
}
struct SpeakerActor {
    id: String,
    focus: Option<Arc<PlaybackCoordinator>>,
    conversation: Arc<conversation::Conversation>,
    status: watch::Sender<SpeakerSnapshot>,
    inbox: mpsc::Receiver<Message>,
}
async fn poll_effect(effect: &mut Option<Effect>) {
    match effect {
        Some(f) => f.await,
        None => std::future::pending().await,
    }
}
impl SpeakerActor {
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
            if active.is_none() {
                let busy = turn.is_some()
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
            });
            tokio::select! {
                msg=self.inbox.recv()=>match msg{
                    None=>break,
                    Some(Message::Request(work))=>{
                        if queue.len()>=MAX_QUEUE_DEPTH && work.source==TriggerSource::Voice {
                            if let Some(i)=queue.iter().rposition(|w|w.source==TriggerSource::Proactive){queue.remove(i);}
                        }
                        if queue.len()<MAX_QUEUE_DEPTH {queue.push(work)}else{tracing::warn!(speaker=%self.id,"speaker queue full");}
                    }
                    Some(Message::Turn{effect,stop})=>{
                        turn_id+=1;
                        // Dropping the previous futures invalidates late HTTP/ACK results and relay leases.
                        turn=Some(effect);
                        active=None;
                        queue.retain(|w|!stop && w.source==TriggerSource::Proactive);
                        if stop{events.clear();event=None;}
                    }
                    Some(Message::Reset(done))=>{
                        turn_id+=1;
                        turn=None;active=None;event=None;
                        events.clear();queue.clear();
                        let _=done.send(());
                    }
                    Some(Message::Event(f))=>events.push_back(f),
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
        let h = SpeakerHandle::start("speaker".into(), None);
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
}
