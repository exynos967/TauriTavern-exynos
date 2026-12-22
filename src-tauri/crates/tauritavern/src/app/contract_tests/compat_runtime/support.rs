use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Notify, OwnedMutexGuard};

use super::super::*;
use tt_adapter_llm_http::ProviderWirePayloadBuilder;
use tt_adapter_storage_core::{SqlitePromptCacheRepository, SqliteScriptRepository};
use tt_application::services::chat_commit_service::ChatCommitService;
use tt_application::services::chat_completion_service::ChatCompletionService;
use tt_application::services::context_compiler_service::CompileChatContextRequest;
use tt_application::services::generation_runtime::GenerationRuntime;
use tt_application::services::prompt_template_service::{
    HostVariableScopeCoordinator, PromptTemplateService,
};
use tt_application::services::script_service::ScriptService;
use tt_application::services::tavern_helper_service::TavernHelperService;
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::observability::{RequestDescriptionDto, RequestHeaderDto, RequestTransportDto};
use tt_contracts::prompt_template::OutputSideEffectRequestDto;
use tt_contracts::world_info::WorldInfoListItem;
use tt_domain::models::character::Character;
use tt_domain::models::chat::{Chat, ChatMessage};
use tt_domain::models::preset::PresetType;
use tt_domain::models::script::{ScriptRecord, ScriptScopeKind};
use tt_domain::models::secret::Secrets;
use tt_domain::models::world_info::{WorldBookMeta, WorldEntry, WorldEntryL1Source};
use tt_ports::avatar_images::ImageCrop;
use tt_ports::generation_stream::{GenerationCancelReceiver, GenerationStreamSender};
use tt_ports::repositories::character_repository::{
    CharacterChat, CharacterCreateResult, CharacterRepository,
};
use tt_ports::repositories::chat_commit_repository::{
    ChatCommitOperation, ChatCommitRepository, ChatCommitTarget,
};
use tt_ports::repositories::chat_completion_repository::{
    ChatCompletionApiConfig, ChatCompletionRepository, ChatCompletionRepositoryGenerateResponse,
    ChatCompletionSource, ChatCompletionStreamDelta, GenerationCall, WireRequest,
};
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::script_repository::ScriptRepository;
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::vector_repository::{
    VectorMatch, VectorRecord, VectorRepository, VectorScope,
};
use tt_ports::repositories::world_info_repository::{
    WorldBookReplaceMode, WorldEdge, WorldEntryFtsHit, WorldInfoRepository,
};

// =============================================================================
// Recording Chat Completion Repository & Deterministic Stream Control
// =============================================================================

async fn wait_atomic_flag(flag: &AtomicBool, notify: &Notify) {
    while !flag.load(Ordering::SeqCst) {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if flag.load(Ordering::SeqCst) {
            break;
        }
        notified.await;
    }
}

pub(super) struct StreamControl {
    pub(super) started: Arc<AtomicBool>,
    pub(super) started_notify: Arc<Notify>,
    pub(super) release_first: Arc<Notify>,
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) cancelled_notify: Arc<Notify>,
}

impl StreamControl {
    pub(super) fn new() -> Self {
        Self {
            started: Arc::new(AtomicBool::new(false)),
            started_notify: Arc::new(Notify::new()),
            release_first: Arc::new(Notify::new()),
            cancelled: Arc::new(AtomicBool::new(false)),
            cancelled_notify: Arc::new(Notify::new()),
        }
    }

    pub(super) async fn wait_started(&self) {
        wait_atomic_flag(&self.started, &self.started_notify).await;
    }

    pub(super) async fn wait_cancelled(&self) {
        wait_atomic_flag(&self.cancelled, &self.cancelled_notify).await;
    }
}

pub(super) struct RecordingChatCompletionRepo {
    pub(super) recorded_payloads: StdMutex<Vec<Value>>,
    stream_controls: StdMutex<HashMap<String, Arc<StreamControl>>>,
}

impl RecordingChatCompletionRepo {
    pub(super) fn new() -> Self {
        Self {
            recorded_payloads: StdMutex::new(Vec::new()),
            stream_controls: StdMutex::new(HashMap::new()),
        }
    }

    pub(super) fn register_stream_control(&self, marker: &str) -> Arc<StreamControl> {
        let ctrl = Arc::new(StreamControl::new());
        self.stream_controls
            .lock()
            .unwrap()
            .insert(marker.to_string(), Arc::clone(&ctrl));
        ctrl
    }
}

#[async_trait]
impl ChatCompletionRepository for RecordingChatCompletionRepo {
    async fn list_models(
        &self,
        _source: ChatCompletionSource,
        _config: &ChatCompletionApiConfig,
    ) -> Result<Value, DomainError> {
        Ok(json!({ "data": [] }))
    }

    async fn generate(
        &self,
        _source: ChatCompletionSource,
        _config: &ChatCompletionApiConfig,
        _endpoint_path: &str,
        payload: &Value,
    ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
        self.recorded_payloads.lock().unwrap().push(payload.clone());
        Ok(ChatCompletionRepositoryGenerateResponse::from_body(json!({
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "Mock reply" },
                "finish_reason": "stop"
            }]
        })))
    }

    async fn generate_stream(
        &self,
        _source: ChatCompletionSource,
        _config: &ChatCompletionApiConfig,
        _endpoint_path: &str,
        payload: &Value,
        sender: GenerationStreamSender,
        mut cancel: GenerationCancelReceiver,
    ) -> Result<(), DomainError> {
        self.recorded_payloads.lock().unwrap().push(payload.clone());
        let serialized = payload.to_string();
        let control = {
            let guard = self.stream_controls.lock().unwrap();
            guard
                .iter()
                .find(|(marker, _)| serialized.contains(marker.as_str()))
                .map(|(_, ctrl)| Arc::clone(ctrl))
        };

        if let Some(ctrl) = control {
            struct DropCancelGuard(Arc<StreamControl>);
            impl Drop for DropCancelGuard {
                fn drop(&mut self) {
                    self.0.cancelled.store(true, Ordering::SeqCst);
                    self.0.cancelled_notify.notify_waiters();
                }
            }
            let _drop_guard = DropCancelGuard(Arc::clone(&ctrl));
            ctrl.started.store(true, Ordering::SeqCst);
            ctrl.started_notify.notify_waiters();
            tokio::select! {
                _ = ctrl.release_first.notified() => {
                    let _ = sender.send(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"chunk-1\"}}]}\n\n".to_string()
                    );
                }
                _ = cancel.changed() => {
                    return Err(DomainError::generation_cancelled_by_user());
                }
            }
            if *cancel.borrow() {
                return Err(DomainError::generation_cancelled_by_user());
            }
            let _ = cancel.changed().await;
            return Err(DomainError::generation_cancelled_by_user());
        }

        let _ = sender
            .send("data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n".to_string());
        let _ = sender.send("data: [DONE]\n\n".to_string());
        Ok(())
    }

    async fn generate_with_deltas(
        &self,
        source: ChatCompletionSource,
        config: &ChatCompletionApiConfig,
        endpoint_path: &str,
        payload: &Value,
        _on_delta: &mut (dyn FnMut(ChatCompletionStreamDelta) + Send),
    ) -> Result<ChatCompletionRepositoryGenerateResponse, DomainError> {
        self.generate(source, config, endpoint_path, payload).await
    }

    async fn close_provider_session(&self, _session_id: &str) {}

    fn describe_request<'a>(
        &self,
        _source: ChatCompletionSource,
        config: &ChatCompletionApiConfig,
        endpoint_path: &str,
        payload: &'a Value,
        _call: GenerationCall,
    ) -> Result<WireRequest<'a>, DomainError> {
        Ok(WireRequest {
            http: RequestDescriptionDto {
                transport: RequestTransportDto::Http,
                method: "POST".to_string(),
                url: format!("{}{}", config.base_url.trim_end_matches('/'), endpoint_path),
                headers: vec![RequestHeaderDto {
                    name: "content-type".to_string(),
                    value: "application/json".to_string(),
                }],
            },
            body: Cow::Borrowed(payload),
        })
    }
}

// =============================================================================
// Unified Configurable Fault-Injecting Repositories
// =============================================================================

#[derive(Clone)]
pub(super) enum FaultOutcome {
    OkEmpty,
    NotFound(String),
    InternalError(String),
}

impl FaultOutcome {
    fn to_error(&self) -> Option<DomainError> {
        match self {
            Self::OkEmpty => None,
            Self::NotFound(msg) => Some(DomainError::NotFound(msg.clone())),
            Self::InternalError(msg) => Some(DomainError::InternalError(msg.clone())),
        }
    }
}

pub(super) struct FaultInjectingWorldInfoRepo {
    inner: Arc<dyn WorldInfoRepository>,
    list_entries_overrides: HashMap<String, FaultOutcome>,
    fail_replace_edges: Arc<AtomicBool>,
    fail_list_edges: Arc<AtomicBool>,
}

impl FaultInjectingWorldInfoRepo {
    pub(super) fn new(inner: Arc<dyn WorldInfoRepository>) -> Self {
        Self {
            inner,
            list_entries_overrides: HashMap::new(),
            fail_replace_edges: Arc::new(AtomicBool::new(false)),
            fail_list_edges: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn with_list_entries_override(
        mut self,
        book_name: impl Into<String>,
        outcome: FaultOutcome,
    ) -> Self {
        self.list_entries_overrides
            .insert(book_name.into(), outcome);
        self
    }

    pub(super) fn with_fail_replace_edges(mut self, flag: Arc<AtomicBool>) -> Self {
        self.fail_replace_edges = flag;
        self
    }

    pub(super) fn with_fail_list_edges(mut self, flag: Arc<AtomicBool>) -> Self {
        self.fail_list_edges = flag;
        self
    }
}

#[async_trait]
impl WorldInfoRepository for FaultInjectingWorldInfoRepo {
    async fn read_world_info_json(&self, name: &str) -> Result<Option<Vec<u8>>, DomainError> {
        self.inner.read_world_info_json(name).await
    }

    async fn read_world_info_json_with_revision(
        &self,
        name: &str,
    ) -> Result<Option<(Vec<u8>, i64)>, DomainError> {
        self.inner.read_world_info_json_with_revision(name).await
    }

    async fn write_world_info_json(&self, name: &str, json: Vec<u8>) -> Result<(), DomainError> {
        self.inner.write_world_info_json(name, json).await
    }

    async fn write_world_info_json_with_revision(
        &self,
        name: &str,
        json: Vec<u8>,
        expected_revision: Option<i64>,
    ) -> Result<i64, DomainError> {
        self.inner
            .write_world_info_json_with_revision(name, json, expected_revision)
            .await
    }

    async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
        self.inner.begin_commit().await
    }

    async fn begin_commit_with_expected_revision(
        &self,
        expected_revision: Option<i64>,
    ) -> Result<CommitBegin, DomainError> {
        self.inner
            .begin_commit_with_expected_revision(expected_revision)
            .await
    }

    async fn append_commit(
        &self,
        session_id: &str,
        offset: u64,
        bytes: &[u8],
    ) -> Result<u64, DomainError> {
        self.inner.append_commit(session_id, offset, bytes).await
    }

    async fn finish_commit(&self, session_id: &str, expected_size: u64) -> Result<(), DomainError> {
        self.inner.finish_commit(session_id, expected_size).await
    }

    async fn finish_commit_with_revision(
        &self,
        session_id: &str,
        expected_size: u64,
    ) -> Result<i64, DomainError> {
        self.inner
            .finish_commit_with_revision(session_id, expected_size)
            .await
    }

    async fn abort_commit(&self, session_id: &str) -> Result<(), DomainError> {
        self.inner.abort_commit(session_id).await
    }

    async fn delete_world_info(&self, name: &str) -> Result<(), DomainError> {
        self.inner.delete_world_info(name).await
    }

    async fn delete_world_info_with_revision(
        &self,
        name: &str,
        expected_revision: Option<i64>,
    ) -> Result<(), DomainError> {
        self.inner
            .delete_world_info_with_revision(name, expected_revision)
            .await
    }

    async fn import_world_info(
        &self,
        file_path: &Path,
        original_filename: &str,
        converted_data: Option<&str>,
    ) -> Result<String, DomainError> {
        self.inner
            .import_world_info(file_path, original_filename, converted_data)
            .await
    }

    async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
        self.inner.list_world_names().await
    }

    async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
        self.inner.list_world_info().await
    }

    async fn get_world_book_meta(&self, name: &str) -> Result<Option<WorldBookMeta>, DomainError> {
        self.inner.get_world_book_meta(name).await
    }

    async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
        self.inner.list_world_books_meta().await
    }

    async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
        if let Some(outcome) = self.list_entries_overrides.get(book_name) {
            return match outcome.to_error() {
                Some(err) => Err(err),
                None => Ok(Vec::new()),
            };
        }
        self.inner.list_entries(book_name).await
    }

    async fn list_entries_for_books(
        &self,
        book_names: &[String],
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.inner.list_entries_for_books(book_names).await
    }

    async fn get_entry(
        &self,
        book_name: &str,
        uid: i64,
    ) -> Result<Option<WorldEntry>, DomainError> {
        self.inner.get_entry(book_name, uid).await
    }

    async fn upsert_entry(
        &self,
        book_name: &str,
        entry: WorldEntry,
    ) -> Result<WorldEntry, DomainError> {
        self.inner.upsert_entry(book_name, entry).await
    }

    async fn upsert_entry_with_revision(
        &self,
        book_name: &str,
        entry: WorldEntry,
        expected_revision: Option<i64>,
    ) -> Result<(WorldEntry, i64), DomainError> {
        self.inner
            .upsert_entry_with_revision(book_name, entry, expected_revision)
            .await
    }

    async fn upsert_entries_batch(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.inner.upsert_entries_batch(book_name, entries).await
    }

    async fn upsert_entries_batch_with_revision(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        expected_revision: Option<i64>,
    ) -> Result<(Vec<WorldEntry>, i64), DomainError> {
        self.inner
            .upsert_entries_batch_with_revision(book_name, entries, expected_revision)
            .await
    }

    async fn replace_book_entries(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        mode: WorldBookReplaceMode,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        self.inner
            .replace_book_entries(book_name, entries, mode)
            .await
    }

    async fn replace_book_entries_with_revision(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        mode: WorldBookReplaceMode,
        expected_revision: Option<i64>,
    ) -> Result<(Vec<WorldEntry>, i64), DomainError> {
        self.inner
            .replace_book_entries_with_revision(book_name, entries, mode, expected_revision)
            .await
    }

    async fn delete_entries(&self, book_name: &str, uids: &[i64]) -> Result<usize, DomainError> {
        self.inner.delete_entries(book_name, uids).await
    }

    async fn delete_entries_with_revision(
        &self,
        book_name: &str,
        uids: &[i64],
        expected_revision: Option<i64>,
    ) -> Result<(usize, i64), DomainError> {
        self.inner
            .delete_entries_with_revision(book_name, uids, expected_revision)
            .await
    }

    async fn update_entry_l1(
        &self,
        book_name: &str,
        uid: i64,
        l1_card: String,
        l1_source: WorldEntryL1Source,
        l1_content_sha256: String,
    ) -> Result<WorldEntry, DomainError> {
        self.inner
            .update_entry_l1(book_name, uid, l1_card, l1_source, l1_content_sha256)
            .await
    }

    async fn search_entries_fts(
        &self,
        query: &str,
        book_names: Option<&[String]>,
        include_disabled: bool,
        limit: usize,
    ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
        self.inner
            .search_entries_fts(query, book_names, include_disabled, limit)
            .await
    }

    async fn export_world_info_png(
        &self,
        name: &str,
        base_png: Option<&[u8]>,
    ) -> Result<Vec<u8>, DomainError> {
        self.inner.export_world_info_png(name, base_png).await
    }

    async fn replace_book_edges(
        &self,
        book_name: &str,
        edges: Vec<WorldEdge>,
    ) -> Result<usize, DomainError> {
        if self.fail_replace_edges.load(Ordering::SeqCst) {
            return Err(DomainError::InternalError(
                "sqlite world_edges write unavailable".to_string(),
            ));
        }
        self.inner.replace_book_edges(book_name, edges).await
    }

    async fn list_book_edges(&self, book_name: &str) -> Result<Vec<WorldEdge>, DomainError> {
        self.inner.list_book_edges(book_name).await
    }

    async fn list_edges_for_entries(
        &self,
        anchors: &[(String, i64)],
        allowed_books: &[String],
        max_hops: usize,
    ) -> Result<Vec<WorldEdge>, DomainError> {
        if self.fail_list_edges.load(Ordering::SeqCst) {
            return Err(DomainError::InternalError(
                "sqlite world_edges io fault".to_string(),
            ));
        }
        self.inner
            .list_edges_for_entries(anchors, allowed_books, max_hops)
            .await
    }

    async fn delete_book_edges(&self, book_name: &str) -> Result<usize, DomainError> {
        self.inner.delete_book_edges(book_name).await
    }

    async fn rebuild_book_edges(&self, book_name: &str) -> Result<usize, DomainError> {
        if self.fail_replace_edges.load(Ordering::SeqCst) {
            return Err(DomainError::InternalError(
                "sqlite world_edges write unavailable".to_string(),
            ));
        }
        self.inner.rebuild_book_edges(book_name).await
    }
}

pub(super) struct RenameBarrier {
    pub(super) entered: Arc<AtomicBool>,
    pub(super) entered_notify: Arc<Notify>,
    pub(super) release: Arc<AtomicBool>,
    pub(super) release_notify: Arc<Notify>,
    pub(super) observed_exact_stem: Arc<StdMutex<Option<String>>>,
}

impl RenameBarrier {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: Arc::new(AtomicBool::new(false)),
            entered_notify: Arc::new(Notify::new()),
            release: Arc::new(AtomicBool::new(false)),
            release_notify: Arc::new(Notify::new()),
            observed_exact_stem: Arc::new(StdMutex::new(None)),
        })
    }

    pub(super) async fn wait_entered(&self) {
        wait_atomic_flag(&self.entered, &self.entered_notify).await;
    }

    pub(super) fn release(&self) {
        self.release.store(true, Ordering::SeqCst);
        self.release_notify.notify_waiters();
    }

    async fn pause_at_rename(&self, exact_stem: &str) {
        *self.observed_exact_stem.lock().unwrap() = Some(exact_stem.to_string());
        self.entered.store(true, Ordering::SeqCst);
        self.entered_notify.notify_waiters();
        wait_atomic_flag(&self.release, &self.release_notify).await;
    }
}

pub(super) struct FaultInjectingCharacterRepo {
    inner: Arc<dyn CharacterRepository>,
    find_by_name_faults: HashMap<String, FaultOutcome>,
    fail_write_card_remaining: AtomicUsize,
    write_card_error: String,
    fail_list_avatars_remaining: AtomicUsize,
    list_avatars_error: String,
    rename_barrier: Option<Arc<RenameBarrier>>,
}

impl FaultInjectingCharacterRepo {
    pub(super) fn new(inner: Arc<dyn CharacterRepository>) -> Self {
        Self {
            inner,
            find_by_name_faults: HashMap::new(),
            fail_write_card_remaining: AtomicUsize::new(0),
            write_card_error: "Simulated transient character card I/O failure".to_string(),
            fail_list_avatars_remaining: AtomicUsize::new(0),
            list_avatars_error: "simulated transient registry failure".to_string(),
            rename_barrier: None,
        }
    }

    pub(super) fn with_find_by_name_fault(
        mut self,
        name: impl Into<String>,
        outcome: FaultOutcome,
    ) -> Self {
        self.find_by_name_faults.insert(name.into(), outcome);
        self
    }

    pub(super) fn with_fail_write_card(mut self, count: usize, message: impl Into<String>) -> Self {
        self.fail_write_card_remaining = AtomicUsize::new(count);
        self.write_card_error = message.into();
        self
    }

    pub(super) fn with_fail_list_avatars(
        mut self,
        count: usize,
        message: impl Into<String>,
    ) -> Self {
        self.fail_list_avatars_remaining = AtomicUsize::new(count);
        self.list_avatars_error = message.into();
        self
    }

    pub(super) fn with_rename_barrier(mut self, barrier: Arc<RenameBarrier>) -> Self {
        self.rename_barrier = Some(barrier);
        self
    }

    fn fault_for_name(&self, name: &str) -> Option<DomainError> {
        self.find_by_name_faults
            .get(name)
            .and_then(FaultOutcome::to_error)
    }
}

#[async_trait]
impl CharacterRepository for FaultInjectingCharacterRepo {
    async fn find_by_name(&self, name: &str) -> Result<Character, DomainError> {
        if let Some(err) = self.fault_for_name(name) {
            return Err(err);
        }
        self.inner.find_by_name(name).await
    }

    async fn find_shared_by_name(&self, name: &str) -> Result<Arc<Character>, DomainError> {
        if let Some(err) = self.fault_for_name(name) {
            return Err(err);
        }
        self.inner.find_shared_by_name(name).await
    }

    async fn find_all(&self, shallow: bool) -> Result<Vec<Character>, DomainError> {
        self.inner.find_all(shallow).await
    }

    async fn list_avatar_filenames(&self) -> Result<Vec<String>, DomainError> {
        if self
            .fail_list_avatars_remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(DomainError::InternalError(self.list_avatars_error.clone()));
        }
        self.inner.list_avatar_filenames().await
    }

    async fn delete(&self, name: &str, delete_chats: bool) -> Result<(), DomainError> {
        self.inner.delete(name, delete_chats).await
    }

    async fn write_character_card_json(
        &self,
        name: &str,
        character_card_json: &str,
        avatar_path: Option<&Path>,
        crop: Option<ImageCrop>,
    ) -> Result<Character, DomainError> {
        if self
            .fail_write_card_remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(DomainError::InternalError(self.write_card_error.clone()));
        }
        self.inner
            .write_character_card_json(name, character_card_json, avatar_path, crop)
            .await
    }

    async fn rename(&self, old_name: &str, new_name: &str) -> Result<Character, DomainError> {
        self.inner.rename(old_name, new_name).await
    }

    async fn resolve_rename_target_stem(
        &self,
        requested_name: &str,
    ) -> Result<String, DomainError> {
        self.inner.resolve_rename_target_stem(requested_name).await
    }

    async fn rename_to_exact_stem(
        &self,
        old_name: &str,
        new_display_name: &str,
        exact_target_stem: &str,
    ) -> Result<Character, DomainError> {
        if let Some(barrier) = &self.rename_barrier {
            barrier.pause_at_rename(exact_target_stem).await;
        }
        self.inner
            .rename_to_exact_stem(old_name, new_display_name, exact_target_stem)
            .await
    }

    async fn duplicate(&self, name: &str) -> Result<Character, DomainError> {
        self.inner.duplicate(name).await
    }

    async fn import_character(
        &self,
        file_path: &Path,
        preserve_file_name: Option<String>,
    ) -> Result<Character, DomainError> {
        self.inner
            .import_character(file_path, preserve_file_name)
            .await
    }

    async fn replace_character(
        &self,
        file_path: &Path,
        name: &str,
        primary_lorebook: &str,
    ) -> Result<Character, DomainError> {
        self.inner
            .replace_character(file_path, name, primary_lorebook)
            .await
    }

    async fn read_character_card_json(&self, name: &str) -> Result<String, DomainError> {
        self.inner.read_character_card_json(name).await
    }

    async fn read_character_export_snapshot(
        &self,
        name: &str,
    ) -> Result<tt_ports::repositories::character_repository::CharacterExportSnapshot, DomainError>
    {
        self.inner.read_character_export_snapshot(name).await
    }

    async fn verify_character_export_snapshot_revision(
        &self,
        name: &str,
        snapshot: &tt_ports::repositories::character_repository::CharacterExportSnapshot,
    ) -> Result<(), DomainError> {
        self.inner
            .verify_character_export_snapshot_revision(name, snapshot)
            .await
    }

    async fn export_character_png_bytes_from_snapshot(
        &self,
        name: &str,
        snapshot: &tt_ports::repositories::character_repository::CharacterExportSnapshot,
        character_card_json: &str,
    ) -> Result<Vec<u8>, DomainError> {
        self.inner
            .export_character_png_bytes_from_snapshot(name, snapshot, character_card_json)
            .await
    }

    async fn export_character_png_bytes(
        &self,
        name: &str,
        character_card_json: &str,
    ) -> Result<Vec<u8>, DomainError> {
        self.inner
            .export_character_png_bytes(name, character_card_json)
            .await
    }

    async fn create_with_avatar(
        &self,
        file_name: &str,
        character_card_json: &str,
        avatar_path: Option<&Path>,
        crop: Option<ImageCrop>,
    ) -> Result<CharacterCreateResult, DomainError> {
        self.inner
            .create_with_avatar(file_name, character_card_json, avatar_path, crop)
            .await
    }

    async fn get_character_chats(
        &self,
        name: &str,
        simple: bool,
    ) -> Result<Vec<CharacterChat>, DomainError> {
        self.inner.get_character_chats(name, simple).await
    }

    async fn clear_cache(&self) -> Result<(), DomainError> {
        self.inner.clear_cache().await
    }
}

pub(super) struct FaultInjectingPresetRepo {
    inner: Arc<dyn PresetRepository>,
    fail_save_remaining: AtomicUsize,
    save_error: String,
    pub(super) save_calls: AtomicUsize,
}

impl FaultInjectingPresetRepo {
    pub(super) fn new(
        inner: Arc<dyn PresetRepository>,
        fail_save_count: usize,
        save_error: impl Into<String>,
    ) -> Self {
        Self {
            inner,
            fail_save_remaining: AtomicUsize::new(fail_save_count),
            save_error: save_error.into(),
            save_calls: AtomicUsize::new(0),
        }
    }

    fn consume_save_fault(&self) -> Result<(), DomainError> {
        self.save_calls.fetch_add(1, Ordering::SeqCst);
        if self
            .fail_save_remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(DomainError::InternalError(self.save_error.clone()));
        }
        Ok(())
    }
}

#[async_trait]
impl PresetRepository for FaultInjectingPresetRepo {
    async fn save_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
        preset: JsonDocument,
    ) -> Result<(), DomainError> {
        self.consume_save_fault()?;
        self.inner.save_preset(name, preset_type, preset).await
    }

    async fn save_preset_with_revision(
        &self,
        name: &str,
        preset_type: &PresetType,
        preset: JsonDocument,
        expected_revision: Option<i64>,
    ) -> Result<i64, DomainError> {
        self.consume_save_fault()?;
        self.inner
            .save_preset_with_revision(name, preset_type, preset, expected_revision)
            .await
    }

    async fn delete_preset(&self, name: &str, preset_type: &PresetType) -> Result<(), DomainError> {
        self.inner.delete_preset(name, preset_type).await
    }

    async fn preset_exists(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<bool, DomainError> {
        self.inner.preset_exists(name, preset_type).await
    }

    async fn get_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError> {
        self.inner.get_preset(name, preset_type).await
    }

    async fn get_preset_with_revision(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<(JsonDocument, i64)>, DomainError> {
        self.inner.get_preset_with_revision(name, preset_type).await
    }

    async fn get_preset_revision(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<i64>, DomainError> {
        self.inner.get_preset_revision(name, preset_type).await
    }

    async fn get_default_preset(
        &self,
        name: &str,
        preset_type: &PresetType,
    ) -> Result<Option<JsonDocument>, DomainError> {
        self.inner.get_default_preset(name, preset_type).await
    }
}

pub(super) enum VectorFaultMode {
    FailListHashes,
    FailQuery,
    OkEmpty,
}

pub(super) struct FaultInjectingVectorRepo(pub(super) VectorFaultMode);

#[async_trait]
impl VectorRepository for FaultInjectingVectorRepo {
    async fn list_hashes(&self, _: &VectorScope) -> Result<Vec<i64>, DomainError> {
        match self.0 {
            VectorFaultMode::FailListHashes => {
                Err(DomainError::InternalError("redb table corrupt".to_string()))
            }
            VectorFaultMode::FailQuery => Ok(vec![42]),
            VectorFaultMode::OkEmpty => Ok(Vec::new()),
        }
    }

    async fn upsert(&self, _: &VectorScope, _: Vec<VectorRecord>) -> Result<(), DomainError> {
        unreachable!()
    }

    async fn delete_hashes(&self, _: &VectorScope, _: &[i64]) -> Result<(), DomainError> {
        unreachable!()
    }

    async fn query(
        &self,
        _: &VectorScope,
        _: Vec<f32>,
        _: usize,
    ) -> Result<Vec<VectorMatch>, DomainError> {
        match self.0 {
            VectorFaultMode::FailQuery => {
                Err(DomainError::Conflict("vector dim mismatch".to_string()))
            }
            _ => Ok(Vec::new()),
        }
    }

    async fn purge_collection(&self, _: &str) -> Result<(), DomainError> {
        unreachable!()
    }

    async fn purge_all(&self) -> Result<(), DomainError> {
        unreachable!()
    }
}

// =============================================================================
// Shared Test Fixtures, Builders & Deterministic Concurrency Helpers
// =============================================================================

pub(super) async fn save_test_character(
    repo: &Arc<dyn CharacterRepository>,
    name: &str,
    world: &str,
    initvar: Value,
) {
    let raw = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "name": name,
        "description": "Keeper of the Silver Archive",
        "personality": "Composed",
        "scenario": "Library at dusk",
        "first_mes": "Welcome.",
        "data": {
            "name": name,
            "description": "Keeper of the Silver Archive",
            "personality": "Composed",
            "scenario": "Library at dusk",
            "first_mes": "Welcome.",
            "extensions": {
                "world": world,
                "initvar": initvar,
            }
        }
    });
    repo.create_with_avatar(name, &raw.to_string(), None, None)
        .await
        .expect("create test character");
}

pub(super) async fn save_test_chat(
    repo: &Arc<SqliteChatRepository>,
    character: &str,
    file_name: &str,
    messages: Vec<ChatMessage>,
) {
    let mut chat = Chat::new("User", character);
    chat.file_name = Some(file_name.to_string());
    chat.messages = messages;
    repo.save(&chat).await.expect("save test chat");
}

pub(super) async fn save_test_chat_with_integrity(
    repo: &Arc<SqliteChatRepository>,
    character: &str,
    file_name: &str,
    integrity: &str,
    messages: Vec<ChatMessage>,
) {
    let mut chat = Chat::new("User", character);
    chat.file_name = Some(file_name.to_string());
    chat.chat_metadata.integrity = Some(integrity.to_string());
    chat.messages = messages;
    repo.save(&chat)
        .await
        .expect("save test chat with integrity");
}

pub(super) async fn commit_group_chat_jsonl(
    repo: &Arc<SqliteChatRepository>,
    group_id: &str,
    jsonl: &str,
    force: bool,
) {
    let bytes = jsonl.as_bytes();
    let begin = repo
        .begin(
            ChatCommitTarget::Group {
                chat_id: group_id.to_string(),
            },
            ChatCommitOperation::Payload {
                force,
                cold_source: None,
            },
        )
        .await
        .expect("begin group chat commit");
    repo.append(&begin.session_id, 0, bytes)
        .await
        .expect("append group chat commit");
    repo.finish(&begin.session_id, bytes.len() as u64)
        .await
        .expect("finish group chat commit");
}

pub(super) async fn save_openai_secret(repo: &Arc<SqliteSecretRepository>, key: &str) {
    let mut secrets = Secrets::new();
    secrets.write_secret(
        "api_key_openai".to_string(),
        key.to_string(),
        "test".to_string(),
    );
    repo.save(&secrets).await.expect("save test api key");
}

pub(super) fn build_test_tavern_helper(
    fixture: &AgentRuntimeFixture,
    recording_repo: Arc<RecordingChatCompletionRepo>,
) -> TavernHelperService {
    let secret_repo = Arc::new(SqliteSecretRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let generation_runtime = Arc::new(GenerationRuntime::new(None, false));
    let ios_policy = tt_domain::ios_policy::resolve_ios_policy_activation_report(
        tt_domain::ios_policy::IosPolicyScope::Ignored,
        None,
        None,
    )
    .expect("ios policy");
    let chat_completion_service = Arc::new(ChatCompletionService::new(
        recording_repo,
        Arc::new(ProviderWirePayloadBuilder),
        secret_repo,
        fixture.settings_repository.clone(),
        Arc::new(SqlitePromptCacheRepository::new(Arc::clone(
            &fixture.sqlite_library,
        ))),
        Arc::clone(&generation_runtime),
        ios_policy,
    ));
    let chat_history_coordinator = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let chat_commit_service = Arc::new(
        ChatCommitService::new(fixture.chat_repository.clone(), chat_history_coordinator)
            .with_host_scope_coordinator(fixture.host_scope_coordinator.clone()),
    );
    TavernHelperService::new(
        fixture.chat_state_service.clone(),
        fixture.world_info_engine.clone(),
        fixture.world_info_repository.clone(),
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
        chat_commit_service,
        fixture.character_repository.clone(),
        fixture.preset_repository.clone(),
        Arc::new(SqliteScriptRepository::new(Arc::clone(
            &fixture.sqlite_library,
        ))),
        fixture.settings_repository.clone(),
        fixture.regex_service.clone(),
        fixture.context_compiler.clone(),
        chat_completion_service,
        generation_runtime,
        fixture.llm_connection_service.clone(),
    )
    .with_host_scope_coordinator(fixture.host_scope_coordinator.clone())
    .with_compiled_turn_coordinator(fixture.compiled_turn_coordinator.clone())
}

pub(super) fn build_test_script_service(
    fixture: &AgentRuntimeFixture,
) -> (Arc<dyn ScriptRepository>, Arc<ScriptService>) {
    let script_repo: Arc<dyn ScriptRepository> = Arc::new(SqliteScriptRepository::new(Arc::clone(
        &fixture.sqlite_library,
    )));
    let script_svc = Arc::new(
        ScriptService::new(
            Arc::clone(&script_repo),
            fixture.character_repository.clone(),
            fixture.preset_repository.clone(),
        )
        .with_host_scope_coordinator(fixture.host_scope_coordinator.clone()),
    );
    (script_repo, script_svc)
}

pub(super) fn build_test_character_service_with_repo(
    fixture: &AgentRuntimeFixture,
    temp_root: &Path,
    char_repo: Arc<dyn CharacterRepository>,
    script_service: Option<Arc<ScriptService>>,
) -> CharacterService {
    let chat_coord = Arc::new(ChatHistoryCoordinator::new(
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    ));
    let lifecycle_svc = Arc::new(AgentWorkspaceLifecycleService::new(
        Arc::new(SqliteAgentRepository::new(
            Arc::clone(&fixture.sqlite_library),
            temp_root.to_path_buf(),
        )),
        fixture.service.clone(),
        Arc::new(tokio::sync::Mutex::new(())),
    ));
    let service = CharacterService::new(
        char_repo,
        fixture.chat_repository.clone(),
        fixture.world_info_repository.clone(),
        lifecycle_svc,
        chat_coord,
    )
    .with_host_scope_coordinator(fixture.host_scope_coordinator.clone());
    match script_service {
        Some(svc) => service.with_script_service(svc),
        None => service,
    }
}

pub(super) fn build_test_character_service(
    fixture: &AgentRuntimeFixture,
    temp_root: &Path,
    script_service: Option<Arc<ScriptService>>,
) -> CharacterService {
    build_test_character_service_with_repo(
        fixture,
        temp_root,
        fixture.character_repository.clone(),
        script_service,
    )
}

pub(super) fn build_test_prompt_template_service(
    fixture: &AgentRuntimeFixture,
    world_info_repo: Arc<dyn WorldInfoRepository>,
    char_repo: Arc<dyn CharacterRepository>,
    preset_repo: Arc<dyn PresetRepository>,
) -> PromptTemplateService {
    PromptTemplateService::new(
        Arc::new(tt_adapter_prompt_template::QuickJsPromptTemplateEvaluator::new()),
        fixture.chat_state_service.clone(),
        world_info_repo,
        char_repo,
        fixture.chat_repository.clone(),
        fixture.chat_repository.clone(),
    )
    .with_context_repositories(preset_repo, fixture.settings_repository.clone())
    .with_host_scope_coordinator(fixture.host_scope_coordinator.clone())
}

pub(super) fn build_test_worldinfo_engine(
    fixture: &AgentRuntimeFixture,
    tokenizer_dir: &Path,
    wi_repo: Arc<dyn WorldInfoRepository>,
    vec_mode: VectorFaultMode,
) -> WorldInfoEngineService {
    let embed_repo = Arc::new(DeterministicTestEmbeddingRepository);
    let embed_svc = Arc::new(EmbeddingService::new(
        embed_repo.clone(),
        embed_repo,
        Arc::new(SqliteSecretRepository::new(Arc::clone(
            &fixture.sqlite_library,
        ))),
        tt_domain::ios_policy::resolve_ios_policy_activation_report(
            tt_domain::ios_policy::IosPolicyScope::Ignored,
            None,
            None,
        )
        .expect("ios policy"),
    ));
    let tok_svc = Arc::new(TokenizationService::new(Arc::new(
        MiktikTokenizerRepository::new(
            tokenizer_dir.to_path_buf(),
            Arc::new(HttpClientPool::new("test")),
        ),
    )));
    WorldInfoEngineService::new(
        wi_repo,
        Arc::new(FaultInjectingVectorRepo(vec_mode)),
        embed_svc,
        tok_svc,
    )
}

pub(super) fn default_output_side_effect_request(
    char_name: &str,
    chat_file: &str,
    stable_chat_id: &str,
    message_index: usize,
    content: impl Into<String>,
) -> OutputSideEffectRequestDto {
    OutputSideEffectRequestDto {
        character_name: Some(char_name.to_string()),
        active_character_id: Some(char_name.to_string()),
        active_character_name: Some(char_name.to_string()),
        chat_file: Some(chat_file.to_string()),
        group_id: None,
        stable_chat_id: stable_chat_id.to_string(),
        message_index,
        swipe_id: 0,
        content: content.into(),
        parent_state_id: None,
        run_id: None,
        user_name: Some("User".to_string()),
        preset_name: None,
        active_world_books: Vec::new(),
        base_message_vars: None,
    }
}

pub(super) fn default_compile_request(
    chat_ref: AgentChatRef,
    stable_chat_id: impl Into<String>,
) -> CompileChatContextRequest {
    CompileChatContextRequest {
        chat_ref,
        stable_chat_id: stable_chat_id.into(),
        generation_type: "normal".to_string(),
        preset_name: None,
        inline_preset: None,
        connection_ref: None,
        model_id: None,
        user_name: Some("User".to_string()),
        persona_description: None,
        extra_world_books: Vec::new(),
        compilation_mode: CompilationMode::Standard,
        read_only_preview: true,
        agent_system_prompt: None,
        agent_task_prompt: None,
        cache_scope_suffix: None,
        up_to_message_count: None,
        world_info_budget_pct: None,
        world_info_hard_token_cap: None,
        evaluate_ejs: true,
        extension_prompts: Vec::new(),
        include_world_info: false,
        active_character_name: None,
        group_member_names: Vec::new(),
        quiet_prompt: None,
        quiet_image: None,
        impersonate_prompt: None,
        continue_mode: false,
        character_id: None,
    }
}

pub(super) fn test_tool_call(id: &str, name: &str, arguments: Value) -> Value {
    json!({
        "id": id,
        "type": "function",
        "function": {
            "name": name,
            "arguments": arguments.to_string(),
        }
    })
}

pub(super) fn test_tool_response(calls: Vec<Value>) -> Value {
    json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "",
                "tool_calls": calls,
            }
        }]
    })
}

pub(super) fn make_script_record(
    scope_kind: ScriptScopeKind,
    owner_id: &str,
    id: &str,
    name: &str,
    content: &str,
    data: Value,
) -> ScriptRecord {
    let scope_str = match scope_kind {
        ScriptScopeKind::Global => "global",
        ScriptScopeKind::Preset => "preset",
        ScriptScopeKind::Character => "character",
    };
    serde_json::from_value(json!({
        "id": id,
        "scopeKind": scope_str,
        "ownerId": owner_id,
        "name": name,
        "enabled": true,
        "content": content,
        "data": data,
        "updatedAtMs": 1_000
    }))
    .expect("construct ScriptRecord")
}

pub(super) async fn resolve_chat_commits_until_terminal(
    service: Arc<AgentRuntimeService>,
    agent_repo: Arc<NotifyingAgentRunRepository>,
    run_id: String,
    message_id: &'static str,
) -> Result<(), ApplicationError> {
    let mut resolved = 0usize;
    loop {
        let notified = agent_repo.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let events = read_agent_events(&agent_repo, &run_id).await;
        for event in events
            .iter()
            .filter(|event| event.event_type == "chat_commit_requested")
            .skip(resolved)
        {
            service
                .resolve_chat_commit(AgentResolveChatCommitDto {
                    run_id: run_id.clone(),
                    commit_id: event.payload["commitId"].as_str().unwrap().to_string(),
                    message_id: Some(message_id.to_string()),
                    error: None,
                })
                .await?;
            resolved += 1;
        }
        let current = agent_repo.load_run(&run_id).await.expect("load run");
        if matches!(
            current.status,
            AgentRunStatus::Completed
                | AgentRunStatus::PartialSuccess
                | AgentRunStatus::Cancelled
                | AgentRunStatus::Failed
        ) {
            return Ok(());
        }
        notified.await;
    }
}

/// Performs a single synchronous poll of `HostVariableScopeCoordinator::lock_scope` without
/// yielding or sleeping: returns `Some(guard)` immediately if unlocked, or `None` if another
/// task currently holds the lock.
pub(super) fn try_lock_host_variable_scope_now(
    coordinator: &HostVariableScopeCoordinator,
    scope_key: &str,
) -> Option<OwnedMutexGuard<()>> {
    let fut = tokio::task::unconstrained(coordinator.lock_scope(scope_key));
    tokio::pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    match fut.poll(&mut cx) {
        Poll::Ready(guard) => Some(guard),
        Poll::Pending => None,
    }
}

pub(super) async fn read_decoupled_global_variables(
    library: &Arc<tt_adapter_storage_core::sqlite::SqliteLibrary>,
) -> serde_json::Map<String, Value> {
    library
        .read_async(|conn| {
            let entry =
                tt_adapter_storage_core::SqliteSettingsRepository::read_global_variables_entry_on_conn(
                    conn,
                )?;
            Ok(entry.expect("native_settings['global_variables_v1'] must exist").0)
        })
        .await
        .expect("read decoupled global_variables_v1")
}

pub(super) async fn assert_core_section_excludes_global_variables(
    library: &Arc<tt_adapter_storage_core::sqlite::SqliteLibrary>,
) {
    let raw_core: Option<String> = library
        .read_async(|conn| {
            let mut stmt = conn
                .prepare("SELECT raw_json FROM settings_sections WHERE section = 'core'")
                .map_err(|e| tt_domain::errors::DomainError::InternalError(e.to_string()))?;
            let mut rows = stmt
                .query([])
                .map_err(|e| tt_domain::errors::DomainError::InternalError(e.to_string()))?;
            match rows
                .next()
                .map_err(|e| tt_domain::errors::DomainError::InternalError(e.to_string()))?
            {
                Some(row) => row
                    .get(0)
                    .map(Some)
                    .map_err(|e| tt_domain::errors::DomainError::InternalError(e.to_string())),
                None => Ok(None),
            }
        })
        .await
        .expect("read raw settings_sections.core");
    if let Some(raw_core) = raw_core {
        let parsed: Value = serde_json::from_str(&raw_core).expect("parse raw core JSON");
        assert!(
            parsed
                .pointer("/extension_settings/variables/global")
                .is_none(),
            "settings_sections.core must remain decoupled from variables.global: {raw_core}"
        );
    }
}
