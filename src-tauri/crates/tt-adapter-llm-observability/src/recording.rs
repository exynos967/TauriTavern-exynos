use std::borrow::Cow;
use std::future::Future;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tt_contracts::observability::{FetchRewriteTraceDto, LlmApiRawKindDto, PromptProvenanceDto};
use tt_domain::errors::DomainError;
use tt_ports::generation_stream::GenerationStreamSender;

use super::files::{
    append_sse_event, create_sse_file, delete_entry_files, persist_request_raw_file,
    response_raw_sse_path,
};
use super::readable::{pretty_json, wire_log_payload};
use super::request::LoggedRequest;
use super::store::LlmApiLogStore;
use super::types::LlmApiLogMeta;

/// One generation request on its way to the log store, for every API family.
pub(super) struct GenerationLog<'a> {
    store: Arc<LlmApiLogStore>,
    request: LoggedRequest<'a>,
    stream: bool,
    provenance: Option<PromptProvenanceDto>,
    fetch_rewrite: Option<FetchRewriteTraceDto>,
    started: Instant,
    started_at_ms: i64,
}

impl<'a> GenerationLog<'a> {
    pub(super) fn start(
        store: Arc<LlmApiLogStore>,
        request: LoggedRequest<'a>,
        stream: bool,
        provenance: Option<PromptProvenanceDto>,
        fetch_rewrite: Option<FetchRewriteTraceDto>,
    ) -> Self {
        Self {
            store,
            request,
            stream,
            provenance,
            fetch_rewrite,
            started: Instant::now(),
            started_at_ms: now_timestamp_ms(),
        }
    }

    pub(super) fn finish_json(self, result: Result<&Value, &DomainError>) {
        let id = self.store.allocate_id();
        let (response_raw, response_raw_kind) = match result {
            Ok(response) => (
                Some(pretty_json(&wire_log_payload(Cow::Borrowed(response)))),
                Some(LlmApiRawKindDto::Json),
            ),
            Err(_) => (None, None),
        };

        let meta = self.meta(id, result.err(), response_raw_kind);
        let request_raw = self.request.raw();
        let store = self.store;
        let spawn_store = Arc::clone(&store);
        spawn_store.spawn_background(async move {
            store
                .finalize_entry(meta, Some(&request_raw), response_raw.as_deref())
                .await;
        });
    }

    /// Runs `generate` with a sender that passes every event on to `sender` while streaming raw
    /// events to disk.
    pub(super) async fn record_stream<Fut>(
        self,
        sender: GenerationStreamSender,
        generate: impl FnOnce(GenerationStreamSender) -> Fut,
    ) -> Result<(), DomainError>
    where
        Fut: Future<Output = Result<(), DomainError>>,
    {
        let id = self.store.allocate_id();
        let store = Arc::clone(&self.store);
        let request_raw = self.request.raw();
        let started = self.started;
        // A dropped generation never reports; the task below then finishes the entry as cancelled.
        let cancelled = self.meta(
            id,
            Some(&DomainError::generation_cancelled_by_user()),
            Some(LlmApiRawKindDto::Sse),
        );
        let (report, outcome) = tokio::sync::oneshot::channel();
        let (tee, mut events) = tokio::sync::mpsc::unbounded_channel::<String>();
        let spawn_store = Arc::clone(&store);
        spawn_store.spawn_background(async move {
            // Persist the potentially large request payload up front and drop it from RAM
            // rather than pinning it across the entire streaming generation lifetime.
            let request_persisted =
                persist_request_raw_file(store.log_root(), id, &request_raw).await;
            drop(request_raw);

            // Holds the file until its first error; events reach `sender` either way.
            let mut file = match request_persisted {
                Ok(()) => create_sse_file(store.log_root(), id).await,
                Err(error) => Err(error),
            };
            while let Some(event) = events.recv().await {
                if let Ok(writer) = &mut file
                    && let Err(error) = append_sse_event(writer, &event).await
                {
                    file = Err(error);
                }
                let _ = sender.send(event);
            }
            // The stream ends for its consumer before the entry is written.
            drop(sender);

            let recorded = match file {
                Ok(mut writer) => writer.flush().await,
                Err(error) => Err(error),
            };
            let meta = outcome.await.unwrap_or_else(|_| LlmApiLogMeta {
                duration_ms: elapsed_ms(started),
                ..cancelled
            });
            match recorded {
                Ok(()) => store.finalize_entry(meta, None, None).await,
                Err(error) => {
                    tracing::error!(
                        "Failed to write LLM API SSE log file {}: {}",
                        response_raw_sse_path(store.log_root(), id).display(),
                        error
                    );
                    let _ = delete_entry_files(store.log_root(), id).await;
                }
            }
        });

        let result = generate(tee).await;
        let _ = report.send(self.meta(id, result.as_ref().err(), Some(LlmApiRawKindDto::Sse)));
        result
    }

    fn meta(
        &self,
        id: u64,
        error: Option<&DomainError>,
        response_raw_kind: Option<LlmApiRawKindDto>,
    ) -> LlmApiLogMeta {
        let level = match error {
            None => "INFO",
            Some(DomainError::Cancelled(_)) => "WARN",
            Some(_) => "ERROR",
        };

        LlmApiLogMeta {
            id,
            timestamp_ms: self.started_at_ms,
            level: level.to_string(),
            ok: error.is_none(),
            source: self.request.source.clone(),
            model: self.request.model.clone(),
            endpoint: self.request.endpoint.clone(),
            duration_ms: elapsed_ms(self.started),
            stream: self.stream,
            error_message: error.map(ToString::to_string),
            response_raw_kind,
            http: self.request.http.clone(),
            provenance: self.provenance.clone(),
            fetch_rewrite: self.fetch_rewrite.clone(),
        }
    }
}

fn elapsed_ms(started: Instant) -> u32 {
    started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32
}

fn now_timestamp_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}
