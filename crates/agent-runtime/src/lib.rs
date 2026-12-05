use serde_json::Value;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
type PendingApprovals = HashMap<String, (String, oneshot::Sender<bool>)>;
pub struct Job {
    pub cancel: CancellationToken,
    pub approval_mode: watch::Sender<agent_protocol::ApprovalMode>,
}
/// Streamed reply text kept per session while a run is active, bounded so a
/// reopened window can show what was already streamed.
const LIVE_TEXT_LIMIT: usize = 2 * 1024 * 1024;
#[derive(Default)]
struct EventLog {
    /// Sequence number of the last event emitted.
    seq: u64,
    /// Session id to the reply being streamed: message id and text so far.
    live: HashMap<String, (String, String)>,
}
/// What a reopened window needs to pick up a running session without gaps.
pub struct LiveState {
    /// Events with a higher `seq` happened after this state was read.
    pub seq: u64,
    /// The reply streamed so far in the current turn, if any.
    pub message: Option<(String, String)>,
}
#[derive(Clone)]
pub struct Runtime {
    pub events: mpsc::Sender<Value>,
    pub jobs: Arc<Mutex<HashMap<String, Job>>>,
    approvals: Arc<Mutex<PendingApprovals>>,
    log: Arc<Mutex<EventLog>>,
}
impl Runtime {
    pub fn new(events: mpsc::Sender<Value>) -> Self {
        Self {
            events,
            jobs: Default::default(),
            approvals: Default::default(),
            log: Default::default(),
        }
    }
    /// Publish an event. Each carries a `seq` so a client restoring a session
    /// can tell which events its snapshot already reflects.
    pub async fn emit(&self, method: &str, mut params: Value) {
        let notification = {
            let mut log = self.log.lock().await;
            log.seq += 1;
            if let Some(object) = params.as_object_mut() {
                object.insert("seq".into(), log.seq.into());
            }
            if let Some(session) = params["session_id"].as_str() {
                match method {
                    "agent.message.delta" => {
                        let id = params["message_id"].as_str().unwrap_or_default();
                        let delta = params["delta"].as_str().unwrap_or_default();
                        let entry = log
                            .live
                            .entry(session.to_owned())
                            .or_insert_with(|| (id.to_owned(), String::new()));
                        if entry.0 != id {
                            *entry = (id.to_owned(), String::new());
                        }
                        if entry.1.len() + delta.len() <= LIVE_TEXT_LIMIT {
                            entry.1.push_str(delta);
                        }
                    }
                    "agent.completed" | "agent.failed" | "agent.interrupted" => {
                        log.live.remove(session);
                    }
                    _ => {}
                }
            }
            agent_protocol::notification(method, params)
        };
        let _ = self.events.send(notification).await;
    }
    /// The event sequence and streamed reply for a session, read together.
    pub async fn live_state(&self, session: &str) -> LiveState {
        let log = self.log.lock().await;
        LiveState {
            seq: log.seq,
            message: log.live.get(session).cloned(),
        }
    }
    pub async fn register_approval(&self, session: &str, id: &str) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        self.approvals
            .lock()
            .await
            .insert(id.to_owned(), (session.to_owned(), tx));
        rx
    }
    pub async fn resolve(&self, session: &str, id: &str, approve: bool) -> anyhow::Result<()> {
        let mut pending = self.approvals.lock().await;
        anyhow::ensure!(
            pending.get(id).is_some_and(|(s, _)| s == session),
            "Approval not found in this session"
        );
        let (_, tx) = pending.remove(id).unwrap();
        let _ = tx.send(approve);
        Ok(())
    }
    pub async fn clear_approval(&self, id: &str) {
        self.approvals.lock().await.remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn events_carry_a_sequence_and_streamed_text_is_kept_until_the_run_ends() {
        let (tx, mut rx) = mpsc::channel(16);
        let runtime = Runtime::new(tx);
        runtime
            .emit(
                "agent.message.delta",
                json!({"session_id":"s","message_id":"m1","delta":"Hel"}),
            )
            .await;
        runtime
            .emit(
                "agent.message.delta",
                json!({"session_id":"s","message_id":"m1","delta":"lo"}),
            )
            .await;
        let state = runtime.live_state("s").await;
        assert_eq!(state.seq, 2);
        assert_eq!(state.message, Some(("m1".into(), "Hello".into())));
        assert_eq!(rx.recv().await.unwrap()["params"]["seq"], 1);
        // A new turn's reply replaces the previous one.
        runtime
            .emit(
                "agent.message.delta",
                json!({"session_id":"s","message_id":"m2","delta":"Next"}),
            )
            .await;
        assert_eq!(
            runtime.live_state("s").await.message,
            Some(("m2".into(), "Next".into()))
        );
        runtime
            .emit("agent.completed", json!({"session_id":"s"}))
            .await;
        let state = runtime.live_state("s").await;
        assert_eq!((state.seq, state.message), (4, None));
    }
}
