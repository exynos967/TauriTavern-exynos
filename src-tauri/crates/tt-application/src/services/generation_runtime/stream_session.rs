use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, Notify, RwLock, watch};
use tt_domain::models::upstream_failure::UpstreamFailure;

use crate::dto::generation_stream_dto::{
    GenerationStreamEventDto, GenerationStreamReadResultDto, GenerationStreamStatusDto,
};
use crate::errors::ApplicationError;

const READ_BATCH_SIZE: usize = 64;
const MAX_REPLAY_BYTES: usize = 16 * 1024 * 1024;
const PROVIDER_DONE_SENTINEL: &str = "[DONE]";
const FINISHED_STREAM_RETENTION: Duration = Duration::from_secs(5 * 60);
const MAX_RETAINED_STREAMS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamAppendOutcome {
    Appended,
    ProviderDone,
    SessionClosed,
}

pub(super) struct StreamSessionRegistry {
    active: RwLock<HashMap<String, Arc<StreamSession>>>,
    finished_retention: Duration,
    max_retained_streams: usize,
}

impl Default for StreamSessionRegistry {
    fn default() -> Self {
        Self::with_limits(FINISHED_STREAM_RETENTION, MAX_RETAINED_STREAMS)
    }
}

impl StreamSessionRegistry {
    pub(super) fn with_limits(finished_retention: Duration, max_retained_streams: usize) -> Self {
        Self {
            active: RwLock::new(HashMap::new()),
            finished_retention,
            max_retained_streams,
        }
    }

    pub(super) async fn register(
        &self,
        stream_id: &str,
    ) -> Result<watch::Receiver<bool>, ApplicationError> {
        let mut active = self.active.write().await;
        self.reap_reapable_streams_locked(&mut active).await;
        if active.contains_key(stream_id) {
            return Err(ApplicationError::Conflict(format!(
                "Generation stream already exists: {stream_id}"
            )));
        }
        if active.len() >= self.max_retained_streams {
            return Err(ApplicationError::Conflict(format!(
                "Generation stream capacity exceeded ({}); acknowledge or close existing streams first",
                self.max_retained_streams
            )));
        }

        let (session, cancel) = StreamSession::new();
        active.insert(stream_id.to_string(), Arc::new(session));
        Ok(cancel)
    }

    async fn reap_reapable_streams_locked(&self, active: &mut HashMap<String, Arc<StreamSession>>) {
        if active.is_empty() {
            return;
        }
        let mut acknowledged_finished = Vec::new();
        let mut expired_ids = Vec::new();
        for (id, session) in active.iter() {
            let state = session.state.lock().await;
            if !state.is_reapable() {
                continue;
            }
            if let Some(ended_at) = state.ended_at {
                if ended_at.elapsed() >= self.finished_retention {
                    expired_ids.push(id.clone());
                } else {
                    acknowledged_finished.push((id.clone(), ended_at));
                }
            }
        }
        for id in expired_ids {
            active.remove(&id);
        }
        if active.len() >= self.max_retained_streams && !acknowledged_finished.is_empty() {
            acknowledged_finished.sort_by_key(|(_, ended_at)| *ended_at);
            let excess = active
                .len()
                .saturating_sub(self.max_retained_streams.saturating_sub(1));
            for (id, _) in acknowledged_finished.into_iter().take(excess) {
                active.remove(&id);
            }
        }
    }

    pub(super) async fn read(
        &self,
        stream_id: &str,
        after_seq: u64,
    ) -> Result<GenerationStreamReadResultDto, ApplicationError> {
        let session = self
            .active
            .read()
            .await
            .get(stream_id)
            .cloned()
            .ok_or_else(|| {
                ApplicationError::NotFound(format!("Generation stream not found: {stream_id}"))
            })?;

        session.read(after_seq).await
    }

    pub(super) async fn append(
        &self,
        stream_id: &str,
        data: String,
    ) -> Result<StreamAppendOutcome, ApplicationError> {
        let Some(session) = self.active.read().await.get(stream_id).cloned() else {
            return Ok(StreamAppendOutcome::SessionClosed);
        };

        session.append(data).await
    }

    pub(super) async fn finish(&self, stream_id: &str) {
        if let Some(session) = self.active.read().await.get(stream_id).cloned() {
            session.finish().await;
        }
    }

    pub(super) async fn fail(&self, stream_id: &str, error: ApplicationError) {
        let Some(session) = self.active.read().await.get(stream_id).cloned() else {
            return;
        };
        let details = match &error {
            ApplicationError::UpstreamFailure(failure) => Some(failure.clone()),
            _ => None,
        };
        session.fail(error.to_string(), details).await;
    }

    pub(super) async fn close(&self, stream_id: &str) -> bool {
        let session = self.active.write().await.remove(stream_id);
        let Some(session) = session else {
            return false;
        };

        session.close().await;
        true
    }
}

struct StreamSession {
    state: Mutex<StreamSessionState>,
    changed: Notify,
    cancel: watch::Sender<bool>,
}

impl StreamSession {
    fn new() -> (Self, watch::Receiver<bool>) {
        let (cancel, receiver) = watch::channel(false);
        (
            Self {
                state: Mutex::new(StreamSessionState::default()),
                changed: Notify::new(),
                cancel,
            },
            receiver,
        )
    }

    fn wake_reader(&self) {
        // A stream has one cursor reader; notify_one retains a permit across the check/wait race.
        self.changed.notify_one();
    }

    async fn append(&self, data: String) -> Result<StreamAppendOutcome, ApplicationError> {
        let mut state = self.state.lock().await;
        if state.status != GenerationStreamStatusDto::Running {
            return Ok(StreamAppendOutcome::SessionClosed);
        }
        if state.buffered_bytes.saturating_add(data.len()) > MAX_REPLAY_BYTES {
            return Err(ApplicationError::InternalError(format!(
                "Generation stream replay buffer exceeded {} MiB",
                MAX_REPLAY_BYTES / 1024 / 1024
            )));
        }

        let provider_done = data == PROVIDER_DONE_SENTINEL;
        let seq = state.next_seq;
        state.next_seq += 1;
        state.buffered_bytes += data.len();
        state
            .events
            .push_back(GenerationStreamEventDto::Chunk { seq, data });

        if provider_done {
            let seq = state.next_seq;
            state.next_seq += 1;
            state
                .events
                .push_back(GenerationStreamEventDto::Done { seq });
            state.status = GenerationStreamStatusDto::Done;
            state.ended_at = Some(Instant::now());
        }

        drop(state);
        self.wake_reader();
        Ok(if provider_done {
            StreamAppendOutcome::ProviderDone
        } else {
            StreamAppendOutcome::Appended
        })
    }

    async fn finish(&self) {
        let mut state = self.state.lock().await;
        if state.status != GenerationStreamStatusDto::Running {
            return;
        }

        let seq = state.next_seq;
        state.next_seq += 1;
        state
            .events
            .push_back(GenerationStreamEventDto::Done { seq });
        state.status = GenerationStreamStatusDto::Done;
        state.ended_at = Some(Instant::now());
        drop(state);
        self.wake_reader();
    }

    async fn fail(&self, message: String, details: Option<UpstreamFailure>) {
        let mut state = self.state.lock().await;
        if state.status != GenerationStreamStatusDto::Running {
            return;
        }

        let seq = state.next_seq;
        state.next_seq += 1;
        state.events.push_back(GenerationStreamEventDto::Error {
            seq,
            message,
            details,
        });
        state.status = GenerationStreamStatusDto::Error;
        state.ended_at = Some(Instant::now());
        drop(state);
        self.wake_reader();
    }

    async fn close(&self) {
        let mut state = self.state.lock().await;
        let was_running = state.status == GenerationStreamStatusDto::Running;
        if was_running {
            state.status = GenerationStreamStatusDto::Cancelled;
            state.ended_at = Some(Instant::now());
        }
        drop(state);

        if was_running {
            let _ = self.cancel.send(true);
            self.wake_reader();
        }
    }

    async fn read(
        &self,
        after_seq: u64,
    ) -> Result<GenerationStreamReadResultDto, ApplicationError> {
        loop {
            let notified = self.changed.notified();
            let mut state = self.state.lock().await;

            if after_seq < state.acknowledged_seq {
                return Err(ApplicationError::Conflict(format!(
                    "Generation stream cursor {after_seq} is behind acknowledged sequence {}",
                    state.acknowledged_seq
                )));
            }
            if after_seq > state.delivered_seq {
                return Err(ApplicationError::ValidationError(format!(
                    "Generation stream cursor {after_seq} exceeds delivered sequence {}",
                    state.delivered_seq
                )));
            }

            while state
                .events
                .front()
                .is_some_and(|event| event.seq() <= after_seq)
            {
                if let Some(event) = state.events.pop_front() {
                    state.buffered_bytes =
                        state.buffered_bytes.saturating_sub(event.buffered_bytes());
                }
            }
            state.acknowledged_seq = after_seq;

            let events = state
                .events
                .iter()
                .take(READ_BATCH_SIZE)
                .cloned()
                .collect::<Vec<_>>();
            if let Some(event) = events.last() {
                state.delivered_seq = state.delivered_seq.max(event.seq());
            }

            if !events.is_empty() || state.status != GenerationStreamStatusDto::Running {
                return Ok(GenerationStreamReadResultDto {
                    events,
                    status: state.status,
                });
            }

            drop(state);
            notified.await;
        }
    }
}

struct StreamSessionState {
    events: VecDeque<GenerationStreamEventDto>,
    status: GenerationStreamStatusDto,
    next_seq: u64,
    delivered_seq: u64,
    acknowledged_seq: u64,
    buffered_bytes: usize,
    ended_at: Option<Instant>,
}

impl StreamSessionState {
    /// Only terminal sessions whose buffered chunks and terminal event have all been acknowledged
    /// by the consumer may be reaped automatically.
    fn is_reapable(&self) -> bool {
        self.status != GenerationStreamStatusDto::Running
            && self.events.is_empty()
            && self.acknowledged_seq >= self.next_seq.saturating_sub(1)
    }
}

impl Default for StreamSessionState {
    fn default() -> Self {
        Self {
            events: VecDeque::new(),
            status: GenerationStreamStatusDto::Running,
            next_seq: 1,
            delivered_seq: 0,
            acknowledged_seq: 0,
            buffered_bytes: 0,
            ended_at: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn unacknowledged_stream_events_are_replayed_in_sequence() {
        let session = Arc::new(StreamSession::new().0);
        let waiting = tokio::spawn({
            let session = session.clone();
            async move { session.read(0).await }
        });
        tokio::task::yield_now().await;
        session.append("one".to_string()).await.unwrap();

        let first = timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let replay = session.read(0).await.unwrap();
        assert_eq!(replay, first);

        session.append("two".to_string()).await.unwrap();
        let second = session.read(1).await.unwrap();
        assert_eq!(second.events[0].seq(), 2);

        session.finish().await;
        let terminal = session.read(2).await.unwrap();
        assert!(matches!(
            terminal.events.as_slice(),
            [GenerationStreamEventDto::Done { seq: 3 }]
        ));

        let acknowledged = session.read(3).await.unwrap();
        assert!(acknowledged.events.is_empty());
        assert_eq!(acknowledged.status, GenerationStreamStatusDto::Done);
    }

    #[tokio::test]
    async fn provider_done_is_terminal_before_the_session_can_close() {
        let (session, cancel) = StreamSession::new();

        assert_eq!(
            session
                .append(PROVIDER_DONE_SENTINEL.to_string())
                .await
                .unwrap(),
            StreamAppendOutcome::ProviderDone
        );
        session.close().await;

        assert!(!*cancel.borrow());
        let terminal = session.read(0).await.unwrap();
        assert!(matches!(
            terminal.events.as_slice(),
            [
                GenerationStreamEventDto::Chunk { seq: 1, data },
                GenerationStreamEventDto::Done { seq: 2 },
            ] if data == PROVIDER_DONE_SENTINEL
        ));
        assert_eq!(terminal.status, GenerationStreamStatusDto::Done);
    }

    #[tokio::test]
    async fn closing_a_running_session_signals_cancellation() {
        let (session, cancel) = StreamSession::new();

        session.close().await;

        assert!(*cancel.borrow());
    }

    #[tokio::test]
    async fn registry_preserves_unacknowledged_terminal_stream_across_retention_and_new_registrations()
     {
        let registry = StreamSessionRegistry::with_limits(Duration::ZERO, 64);
        let _cancel_a = registry.register("stream-a").await.unwrap();
        registry
            .append("stream-a", "hello".to_string())
            .await
            .unwrap();
        assert_eq!(
            registry
                .append("stream-a", PROVIDER_DONE_SENTINEL.to_string())
                .await
                .unwrap(),
            StreamAppendOutcome::ProviderDone
        );

        // Registering another stream after retention elapsed must not evict stream-a while events remain unacknowledged.
        let _cancel_b = registry.register("stream-b").await.unwrap();

        let first = registry.read("stream-a", 0).await.unwrap();
        assert!(matches!(
            first.events.as_slice(),
            [
                GenerationStreamEventDto::Chunk { seq: 1, data: c1 },
                GenerationStreamEventDto::Chunk { seq: 2, data: c2 },
                GenerationStreamEventDto::Done { seq: 3 },
            ] if c1 == "hello" && c2 == PROVIDER_DONE_SENTINEL
        ));
        assert_eq!(first.status, GenerationStreamStatusDto::Done);

        // Delivering without acknowledging still protects replay across further registrations.
        let _cancel_c = registry.register("stream-c").await.unwrap();
        let replay = registry.read("stream-a", 0).await.unwrap();
        assert_eq!(replay, first);

        // Once the consumer acknowledges through the terminal sequence, subsequent registration may reap stream-a.
        let acked = registry.read("stream-a", 3).await.unwrap();
        assert!(acked.events.is_empty());
        assert_eq!(acked.status, GenerationStreamStatusDto::Done);

        let _cancel_d = registry.register("stream-d").await.unwrap();
        assert!(matches!(
            registry.read("stream-a", 3).await,
            Err(ApplicationError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn registry_enforces_capacity_at_admission_without_evicting_unacknowledged_streams() {
        let registry = StreamSessionRegistry::with_limits(Duration::from_secs(300), 2);
        let _cancel_a = registry.register("stream-a").await.unwrap();
        let _cancel_b = registry.register("stream-b").await.unwrap();

        registry
            .append("stream-a", "chunk-a".to_string())
            .await
            .unwrap();
        registry.finish("stream-a").await;
        registry
            .append("stream-b", "chunk-b".to_string())
            .await
            .unwrap();
        registry.finish("stream-b").await;

        // Both streams finished but remain unacknowledged: admitting stream-c must fail instead of evicting A or B.
        assert!(matches!(
            registry.register("stream-c").await,
            Err(ApplicationError::Conflict(_))
        ));

        // Both unacknowledged streams still replay all chunks and terminal events intact.
        let read_a = registry.read("stream-a", 0).await.unwrap();
        assert_eq!(read_a.events.len(), 2);
        assert_eq!(read_a.status, GenerationStreamStatusDto::Done);
        let read_b = registry.read("stream-b", 0).await.unwrap();
        assert_eq!(read_b.events.len(), 2);
        assert_eq!(read_b.status, GenerationStreamStatusDto::Done);

        // Acknowledging stream-a frees a slot for stream-c while preserving unacknowledged stream-b.
        let ack_a = registry.read("stream-a", 2).await.unwrap();
        assert!(ack_a.events.is_empty());
        let _cancel_c = registry.register("stream-c").await.unwrap();
        assert!(matches!(
            registry.read("stream-a", 2).await,
            Err(ApplicationError::NotFound(_))
        ));
        let replay_b = registry.read("stream-b", 0).await.unwrap();
        assert_eq!(replay_b, read_b);
    }
}
