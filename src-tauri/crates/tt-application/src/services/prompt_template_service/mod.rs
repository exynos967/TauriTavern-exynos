mod loaders;
mod output_side_effects;
mod persistence;
mod scope_coordinator;
mod session_executor;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};
use tt_contracts::prompt_template::{
    PromptTemplatePreviewRequestDto, PromptTemplatePreviewResponseDto, TemplateEvalMode,
};
use tt_domain::macro_engine::{MacroCompileInputs, MacroEngine};
use tt_domain::models::chat_state::extract_message_vars;
use tt_domain::models::tavern_helper::extract_character_tavern_variables;
use tt_domain::models::world_info::WorldEntry;
use tt_domain::models::world_info::inject::parse_world_info_inject_spec;
use tt_ports::prompt_template::PromptTemplateEvaluator;
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;
use tt_ports::repositories::world_info_repository::{WorldEntryHeader, WorldInfoRepository};

use crate::errors::ApplicationError;
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use crate::services::chat_payload_loader::require_message_at_index;
use crate::services::chat_state_service::ChatStateService;

use loaders::load_world_book_entries;
use session_executor::{
    TemplateTransactionState, TransactionOverlay, build_optional_chat_ref,
    extract_initial_variables, is_initvar_comment,
};

pub use output_side_effects::compute_output_idempotency_key;
pub use scope_coordinator::{
    HostVariableScopeCoordinator, character_scope_lock_key, chat_locator_lock_key,
    chat_scope_lock_key, global_scope_lock_key, preset_scope_lock_key,
    resolve_authoritative_chat_scope_key, resolve_canonical_openai_preset_name,
    resolve_registered_character_stem,
};
pub use session_executor::{
    FinalizedTemplateSession, TemplateSession, TemplateSessionCheckpoint, TemplateSessionInit,
    TrackedSegmentEval, merge_persistent_injects,
};
pub use tt_domain::models::settings::revision::{
    delete_dot_path_value as delete_path_value, get_dot_path_value as get_path_value,
    set_dot_path_value as set_path_value,
};

pub(crate) use loaders::{
    load_optional_character, load_quick_replies_index, read_global_worldbooks_from_settings,
};
pub(crate) use persistence::{persist_character_tavern_variables, persist_preset_tavern_variables};

/// Default hard timeout for a single EJS template evaluation (spec §4.1.2).
pub const DEFAULT_SEGMENT_TIMEOUT: Duration = Duration::from_millis(500);
/// Default cumulative hard timeout budget across an entire context compilation (spec §4.1.2).
pub const DEFAULT_COMPILE_TIMEOUT_BUDGET: Duration = Duration::from_millis(3_000);

/// Native ST-Prompt-Template (QuickJS EJS) service with 5-level variable scopes,
/// read-only preview transactions, and single-commit output side-effect idempotency.
pub struct PromptTemplateService {
    evaluator: Arc<dyn PromptTemplateEvaluator>,
    chat_state_service: Arc<ChatStateService>,
    world_info_repository: Arc<dyn WorldInfoRepository>,
    character_repository: Arc<dyn CharacterRepository>,
    chat_repository: Arc<dyn ChatRepository>,
    group_chat_repository: Arc<dyn GroupChatRepository>,
    preset_repository: Option<Arc<dyn PresetRepository>>,
    settings_repository: Option<Arc<dyn SettingsRepository>>,
    host_scope_coordinator: Arc<HostVariableScopeCoordinator>,
    output_commit_lock: tokio::sync::Mutex<()>,
    segment_timeout_ms: AtomicU64,
    compile_timeout_budget_ms: AtomicU64,
}

impl PromptTemplateService {
    pub fn new(
        evaluator: Arc<dyn PromptTemplateEvaluator>,
        chat_state_service: Arc<ChatStateService>,
        world_info_repository: Arc<dyn WorldInfoRepository>,
        character_repository: Arc<dyn CharacterRepository>,
        chat_repository: Arc<dyn ChatRepository>,
        group_chat_repository: Arc<dyn GroupChatRepository>,
    ) -> Self {
        Self {
            evaluator,
            chat_state_service,
            world_info_repository,
            character_repository,
            chat_repository,
            group_chat_repository,
            preset_repository: None,
            settings_repository: None,
            host_scope_coordinator: Arc::new(HostVariableScopeCoordinator::new()),
            output_commit_lock: tokio::sync::Mutex::new(()),
            segment_timeout_ms: AtomicU64::new(DEFAULT_SEGMENT_TIMEOUT.as_millis() as u64),
            compile_timeout_budget_ms: AtomicU64::new(
                DEFAULT_COMPILE_TIMEOUT_BUDGET.as_millis() as u64
            ),
        }
    }

    pub fn with_host_scope_coordinator(
        mut self,
        coordinator: Arc<HostVariableScopeCoordinator>,
    ) -> Self {
        self.host_scope_coordinator = coordinator;
        self
    }

    pub fn host_scope_coordinator(&self) -> &Arc<HostVariableScopeCoordinator> {
        &self.host_scope_coordinator
    }

    /// Overrides the per-segment and per-compile wall-clock timeouts (used by instrumented
    /// perf/Valgrind harnesses where CPU emulation slows wall-clock execution by ~30–100×).
    pub fn set_timeouts(&self, segment_timeout: Duration, compile_timeout_budget: Duration) {
        self.segment_timeout_ms.store(
            (segment_timeout.as_millis() as u64).max(1),
            Ordering::Relaxed,
        );
        self.compile_timeout_budget_ms.store(
            (compile_timeout_budget.as_millis() as u64).max(1),
            Ordering::Relaxed,
        );
    }

    fn segment_timeout(&self) -> Duration {
        Duration::from_millis(self.segment_timeout_ms.load(Ordering::Relaxed))
    }

    fn compile_timeout_budget(&self) -> Duration {
        Duration::from_millis(self.compile_timeout_budget_ms.load(Ordering::Relaxed))
    }

    pub fn with_context_repositories(
        mut self,
        preset_repository: Arc<dyn PresetRepository>,
        settings_repository: Arc<dyn SettingsRepository>,
    ) -> Self {
        self.preset_repository = Some(preset_repository);
        self.settings_repository = Some(settings_repository);
        self
    }

    pub fn has_template_syntax(&self, text: &str) -> bool {
        self.evaluator.has_template_syntax(text)
    }

    /// Starts a transaction-scoped EJS + Macro evaluation session for `ContextCompilerService`
    /// or single-message evaluation. In `ReadOnlyPreview` mode, all mutations stay in memory
    /// and are NEVER written to SQLite.
    pub async fn begin_session(
        &self,
        params: TemplateSessionInit,
    ) -> Result<TemplateSession, ApplicationError> {
        let mut world_entries_by_book: HashMap<String, Vec<WorldEntry>> = HashMap::new();
        for book in &params.active_world_books {
            if world_entries_by_book.contains_key(book) {
                continue;
            }
            let entries = load_world_book_entries(self.world_info_repository.as_ref(), book)
                .await
                .map_err(ApplicationError::from)?;
            world_entries_by_book.insert(book.clone(), entries);
        }

        let initial_vars = extract_initial_variables(
            params.character.as_deref(),
            &world_entries_by_book,
            &params.active_world_books,
        );

        Ok(self.build_session(
            params,
            world_entries_by_book,
            false,
            HashMap::new(),
            initial_vars,
        ))
    }

    /// Starts a transaction-scoped EJS + Macro evaluation session without eagerly loading full
    /// bodies for every active worldbook.
    ///
    /// Reuses `preloaded_headers` (or fetches lightweight headers once via
    /// `list_entry_headers_for_books`), batch-hydrates ONLY `[initvar]` / `initvar` and
    /// `@INJECT` / `[GENERATE:BEFORE|AFTER]` entries via `get_entries_by_keys`, and defers
    /// full single-book loading to `load_book_entries` only if runtime EJS calls `getwi(...)`.
    pub async fn begin_session_with_headers(
        &self,
        params: TemplateSessionInit,
        preloaded_headers: Option<Arc<Vec<WorldEntryHeader>>>,
    ) -> Result<TemplateSession, ApplicationError> {
        let owned_headers: Vec<WorldEntryHeader>;
        let headers: &[WorldEntryHeader] = if params.active_world_books.is_empty() {
            &[]
        } else if let Some(ref preloaded) = preloaded_headers {
            preloaded.as_slice()
        } else {
            owned_headers = self
                .world_info_repository
                .list_entry_headers_for_books(&params.active_world_books)
                .await
                .map_err(ApplicationError::from)?;
            owned_headers.as_slice()
        };

        let active_book_set: HashSet<&str> = params
            .active_world_books
            .iter()
            .map(String::as_str)
            .collect();

        let mut seen_headers = HashSet::<(&str, i64)>::new();
        let mut initvar_keys_by_book: HashMap<String, Vec<(String, i64)>> = HashMap::new();
        let mut inject_keys_by_book: HashMap<String, Vec<(String, i64)>> = HashMap::new();
        let mut needed_key_set = HashSet::<(String, i64)>::new();
        let mut needed_keys = Vec::<(String, i64)>::new();

        for header in headers {
            if !active_book_set.contains(header.book_name.as_str()) {
                continue;
            }
            if !seen_headers.insert((header.book_name.as_str(), header.uid)) {
                continue;
            }

            let is_initvar = !header.disabled && is_initvar_comment(&header.comment);
            let is_inject = is_world_info_inject_header(header);
            if !is_initvar && !is_inject {
                continue;
            }

            let key = (header.book_name.clone(), header.uid);
            if is_initvar {
                initvar_keys_by_book
                    .entry(header.book_name.clone())
                    .or_default()
                    .push(key.clone());
            }
            if is_inject {
                inject_keys_by_book
                    .entry(header.book_name.clone())
                    .or_default()
                    .push(key.clone());
            }
            if needed_key_set.insert(key.clone()) {
                needed_keys.push(key);
            }
        }

        let fetched_by_key: HashMap<(String, i64), WorldEntry> = if needed_keys.is_empty() {
            HashMap::new()
        } else {
            self.world_info_repository
                .get_entries_by_keys(&needed_keys)
                .await
                .map_err(ApplicationError::from)?
                .into_iter()
                .map(|entry| ((entry.book_name.clone(), entry.uid), entry))
                .collect()
        };

        let mut initvar_entries_by_book: HashMap<String, Vec<WorldEntry>> =
            HashMap::with_capacity(initvar_keys_by_book.len());
        for (book, keys) in initvar_keys_by_book {
            let entries: Vec<WorldEntry> = keys
                .iter()
                .filter_map(|key| fetched_by_key.get(key).cloned())
                .collect();
            if !entries.is_empty() {
                initvar_entries_by_book.insert(book, entries);
            }
        }

        let mut preloaded_inject_entries_by_book: HashMap<String, Vec<WorldEntry>> =
            HashMap::with_capacity(inject_keys_by_book.len());
        for (book, keys) in inject_keys_by_book {
            let entries: Vec<WorldEntry> = keys
                .iter()
                .filter_map(|key| fetched_by_key.get(key).cloned())
                .collect();
            if !entries.is_empty() {
                preloaded_inject_entries_by_book.insert(book, entries);
            }
        }

        let initial_vars = extract_initial_variables(
            params.character.as_deref(),
            &initvar_entries_by_book,
            &params.active_world_books,
        );

        Ok(self.build_session(
            params,
            HashMap::new(),
            true,
            preloaded_inject_entries_by_book,
            initial_vars,
        ))
    }

    fn build_session(
        &self,
        params: TemplateSessionInit,
        world_entries_by_book: HashMap<String, Vec<WorldEntry>>,
        lazy_world_books: bool,
        preloaded_inject_entries_by_book: HashMap<String, Vec<WorldEntry>>,
        initial_vars: Map<String, Value>,
    ) -> TemplateSession {
        // When starting from an empty root state, materialize `initial` into `local` baseline.
        let mut local_vars = params.local_variables;
        if params.materialize_initial_into_local {
            for (k, v) in &initial_vars {
                local_vars.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }

        let mut overlay = TransactionOverlay {
            global: params.global_variables,
            preset: params.preset_variables,
            character: params.character_variables,
            local: local_vars,
            message: params.message_variables,
            cache: Map::new(),
            initial: initial_vars,
            global_dirty: false,
            preset_dirty: false,
            character_dirty: false,
            local_dirty: false,
            message_dirty: false,
            mutations: Vec::new(),
            injects: Vec::new(),
            errors: Vec::new(),
            total_duration_ms: 0,
            volatile_read_count: 0,
            macro_engine: params.macro_engine,
        };
        TemplateTransactionState::sync_macro_vars_from_overlay(&mut overlay);

        let shared = Arc::new(TemplateTransactionState {
            mode: params.mode,
            inner: Mutex::new(overlay),
            character: params.character,
            character_json: Mutex::new(None),
            preset_json: params.preset_json,
            quick_replies_json: params.quick_replies_json,
            chat_messages: params.chat_messages,
            active_world_books: params.active_world_books,
            lazy_world_books,
            preloaded_inject_entries_by_book,
            world_entries_by_book: Mutex::new(world_entries_by_book),
            world_info_repository: Arc::clone(&self.world_info_repository),
            tokio_handle: tokio::runtime::Handle::current(),
        });

        let segment_timeout = self.segment_timeout();
        let compile_timeout_budget = self.compile_timeout_budget();
        TemplateSession {
            evaluate_ejs: params.evaluate_ejs,
            evaluator: Arc::clone(&self.evaluator),
            state: shared,
            elapsed_eval_us: AtomicU64::new(0),
            segment_timeout,
            compile_timeout_budget,
        }
    }

    /// Strictly read-only dry-run preview (for RequestInspector / template editor).
    /// Guaranteed zero writes to SQLite; returns rendered text, variable diffs, and `@INJECT`s.
    pub async fn preview_template(
        &self,
        request: PromptTemplatePreviewRequestDto,
    ) -> Result<PromptTemplatePreviewResponseDto, ApplicationError> {
        let character = match request
            .character_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            Some(name) => load_optional_character(self.character_repository.as_ref(), name).await?,
            None => None,
        };

        let chat_ref = build_optional_chat_ref(
            request.character_name.as_deref(),
            request.chat_file.as_deref(),
            request.group_id.as_deref(),
        );
        let (header_meta, raw_messages) = match &chat_ref {
            Some(chat_ref) => self.load_chat_history(chat_ref).await?,
            None => (None, Vec::new()),
        };

        let (local_variables, is_empty_root) = match (&chat_ref, request.stable_chat_id.as_deref())
        {
            (Some(chat_ref), Some(stable_id)) if !stable_id.trim().is_empty() => {
                let workspace_key = workspace_id_for_stable_chat_id(chat_ref, stable_id)?;
                let effective = self
                    .chat_state_service
                    .resolve_effective_state(
                        &workspace_key,
                        &raw_messages,
                        request.message_index,
                        header_meta.as_ref(),
                    )
                    .await?;
                let empty_root = effective.state_id.is_empty() && effective.variables.is_empty();
                (effective.variables, empty_root)
            }
            _ => (Map::new(), true),
        };
        let global_variables = self.chat_state_service.get_global_variables().await?;

        let message_variables = match (request.message_index, &chat_ref) {
            (Some(idx), Some(chat_ref)) => {
                let target_message = require_message_at_index(&raw_messages, idx, chat_ref)?;
                extract_message_vars(target_message)
            }
            (Some(idx), None) => {
                return Err(ApplicationError::ValidationError(format!(
                    "Template preview messageIndex {idx} requires characterName+chatFile or groupId"
                )));
            }
            (None, _) => Map::new(),
        };

        let mut active_books = request.active_world_books.clone();
        if let Some(ch) = character.as_deref() {
            let primary = ch.data.extensions.world().trim();
            if !primary.is_empty() && !active_books.iter().any(|b| b == primary) {
                active_books.push(primary.to_string());
            }
        }

        let user_name = request
            .user_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "User".to_string());
        let char_name = character
            .as_ref()
            .map(|c| c.name.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Assistant".to_string());

        let character_variables = character
            .as_deref()
            .map(|c| extract_character_tavern_variables(c.data.extensions.as_map()))
            .unwrap_or_default();
        let (_resolved_preset_name, preset_json, preset_variables, quick_replies_json) = self
            .load_shared_preset_and_qr(request.preset_name.as_deref())
            .await?;

        let macro_engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name,
            char_name,
            description: character.as_ref().map(|c| c.description.clone()),
            personality: character.as_ref().map(|c| c.personality.clone()),
            scenario: character.as_ref().map(|c| c.scenario.clone()),
            local_variables: local_variables.clone(),
            global_variables: global_variables.clone(),
            preset_variables: preset_variables.clone(),
            character_variables: character_variables.clone(),
            message_variables: message_variables.clone(),
            ..Default::default()
        });

        let session = self
            .begin_session(TemplateSessionInit {
                mode: TemplateEvalMode::ReadOnlyPreview,
                character,
                chat_messages: raw_messages,
                active_world_books: active_books,
                global_variables,
                preset_variables,
                character_variables,
                local_variables,
                message_variables,
                evaluate_ejs: true,
                materialize_initial_into_local: is_empty_root,
                macro_engine,
                preset_json,
                quick_replies_json,
            })
            .await?;

        let source_label = request
            .source_label
            .unwrap_or_else(|| "preview:template".to_string());
        let rendered = session
            .evaluate_segment(&request.template, &source_label, None)
            .await?;
        let finalized = session.finalize();

        Ok(PromptTemplatePreviewResponseDto {
            rendered,
            duration_ms: finalized.duration_ms,
            mutations: finalized.mutations,
            injects: finalized.injects,
            errors: finalized.errors,
        })
    }
}

fn is_world_info_inject_header(header: &WorldEntryHeader) -> bool {
    let comment = header.comment.trim();
    if comment.is_empty() {
        return false;
    }
    let upper = comment.to_ascii_uppercase();
    let is_generate_shortcut =
        upper.contains("[GENERATE:BEFORE]") || upper.contains("[GENERATE:AFTER]");
    if !header.disabled && !is_generate_shortcut {
        return false;
    }
    let stub = header.to_matcher_stub();
    parse_world_info_inject_spec(&stub, 0).is_some()
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    use async_trait::async_trait;
    use serde_json::json;
    use tokio::sync::watch;
    use tt_contracts::byte_commit::CommitBegin;
    use tt_contracts::world_info::WorldInfoListItem;
    use tt_domain::errors::DomainError;
    use tt_domain::macro_engine::MAX_EXPANDED_TEXT_BYTES;
    use tt_domain::models::character::Character;
    use tt_domain::models::world_info::inject::collect_world_info_injects;
    use tt_domain::models::world_info::{WorldBookMeta, WorldEntryL1Source};
    use tt_ports::prompt_template::{
        PromptTemplateEvalOutput, PromptTemplateEvalRequest, PromptTemplateHost,
    };
    use tt_ports::repositories::world_info_repository::{WorldBookReplaceMode, WorldEntryFtsHit};

    use super::*;
    use crate::services::noop_deps_test_support::NoopDeps;

    #[derive(Default)]
    struct CountingWorldInfoRepo {
        books: HashMap<String, Vec<WorldEntry>>,
        list_entries_calls: AtomicUsize,
        list_entries_for_books_calls: AtomicUsize,
        list_entry_headers_for_books_calls: AtomicUsize,
        get_entries_by_keys_calls: AtomicUsize,
        last_requested_keys: Mutex<Vec<(String, i64)>>,
    }

    impl CountingWorldInfoRepo {
        fn with_books(books: HashMap<String, Vec<WorldEntry>>) -> Self {
            Self {
                books,
                ..Default::default()
            }
        }
    }

    #[async_trait]
    impl WorldInfoRepository for CountingWorldInfoRepo {
        async fn read_world_info_json(&self, _: &str) -> Result<Option<Vec<u8>>, DomainError> {
            Ok(None)
        }
        async fn write_world_info_json(&self, _: &str, _: Vec<u8>) -> Result<(), DomainError> {
            Ok(())
        }
        async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
            unimplemented!()
        }
        async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
            unimplemented!()
        }
        async fn finish_commit(&self, _: &str, _: u64) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_world_info(&self, _: &str) -> Result<(), DomainError> {
            Ok(())
        }
        async fn import_world_info(
            &self,
            _: &Path,
            _: &str,
            _: Option<&str>,
        ) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
            Ok(self.books.keys().cloned().collect())
        }
        async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_world_book_meta(&self, _: &str) -> Result<Option<WorldBookMeta>, DomainError> {
            Ok(None)
        }
        async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
            self.list_entries_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.books.get(book_name).cloned().unwrap_or_default())
        }
        async fn list_entries_for_books(
            &self,
            book_names: &[String],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            self.list_entries_for_books_calls
                .fetch_add(1, Ordering::SeqCst);
            let mut out = Vec::new();
            for book in book_names {
                if let Some(entries) = self.books.get(book) {
                    out.extend(entries.iter().cloned());
                }
            }
            Ok(out)
        }
        async fn list_entry_headers_for_books(
            &self,
            book_names: &[String],
        ) -> Result<Vec<WorldEntryHeader>, DomainError> {
            self.list_entry_headers_for_books_calls
                .fetch_add(1, Ordering::SeqCst);
            let mut out = Vec::new();
            for book in book_names {
                if let Some(entries) = self.books.get(book) {
                    out.extend(entries.iter().map(WorldEntryHeader::from_entry));
                }
            }
            Ok(out)
        }
        async fn get_entry(
            &self,
            book_name: &str,
            uid: i64,
        ) -> Result<Option<WorldEntry>, DomainError> {
            Ok(self
                .books
                .get(book_name)
                .and_then(|entries| entries.iter().find(|e| e.uid == uid).cloned()))
        }
        async fn get_entries_by_keys(
            &self,
            keys: &[(String, i64)],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            self.get_entries_by_keys_calls
                .fetch_add(1, Ordering::SeqCst);
            *self.last_requested_keys.lock().unwrap() = keys.to_vec();
            let mut out = Vec::new();
            for (book, uid) in keys {
                if let Some(entry) = self
                    .books
                    .get(book)
                    .and_then(|entries| entries.iter().find(|e| e.uid == *uid))
                {
                    out.push(entry.clone());
                }
            }
            Ok(out)
        }
        async fn upsert_entry(&self, _: &str, _: WorldEntry) -> Result<WorldEntry, DomainError> {
            unimplemented!()
        }
        async fn upsert_entries_batch(
            &self,
            _: &str,
            _: Vec<WorldEntry>,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            unimplemented!()
        }
        async fn replace_book_entries(
            &self,
            _: &str,
            _: Vec<WorldEntry>,
            _: WorldBookReplaceMode,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            unimplemented!()
        }
        async fn delete_entries(&self, _: &str, _: &[i64]) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn update_entry_l1(
            &self,
            _: &str,
            _: i64,
            _: String,
            _: WorldEntryL1Source,
            _: String,
        ) -> Result<WorldEntry, DomainError> {
            unimplemented!()
        }
        async fn search_entries_fts(
            &self,
            _: &str,
            _: Option<&[String]>,
            _: bool,
            _: usize,
        ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
            Ok(Vec::new())
        }
        async fn export_world_info_png(
            &self,
            _: &str,
            _: Option<&[u8]>,
        ) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }
    }

    struct GetWiEvaluator;

    #[async_trait]
    impl PromptTemplateEvaluator for GetWiEvaluator {
        fn has_template_syntax(&self, text: &str) -> bool {
            text.contains("<%")
        }

        async fn evaluate(
            &self,
            request: PromptTemplateEvalRequest,
            host: Arc<dyn PromptTemplateHost>,
            _cancel: watch::Receiver<bool>,
        ) -> Result<PromptTemplateEvalOutput, DomainError> {
            let rendered = if request.template == "<%getwi:Lore:Dragon%>" {
                tokio::task::spawn_blocking(move || host.get_wi(Some("Lore"), "Dragon"))
                    .await
                    .map_err(|err| DomainError::InternalError(err.to_string()))??
                    .and_then(|v| v.as_str().map(ToOwned::to_owned))
                    .unwrap_or_default()
            } else {
                request.template
            };
            Ok(PromptTemplateEvalOutput {
                rendered,
                duration_ms: 1,
                injects: Vec::new(),
                accessed_volatile_js: false,
            })
        }
    }

    fn make_world_entry(
        book: &str,
        uid: i64,
        comment: &str,
        content: &str,
        disabled: bool,
    ) -> WorldEntry {
        let mut entry = WorldEntry::new_default(book, uid, uid);
        entry.comment = comment.to_string();
        entry.content = content.to_string();
        entry.disabled = disabled;
        entry
    }

    #[tokio::test]
    async fn begin_session_syncs_materialized_initvar_into_macro_engine_immediately() {
        let noop = Arc::new(NoopDeps);
        let chat_state_service = Arc::new(ChatStateService::new(noop.clone(), noop.clone()));
        let service = PromptTemplateService::new(
            noop.clone(),
            chat_state_service,
            noop.clone(),
            noop.clone(),
            noop.clone(),
            noop,
        );

        let mut character = Character {
            name: "Seraphina".to_string(),
            ..Default::default()
        };
        character.data.extensions.insert(
            "initial_variables",
            json!({ "gold": 500, "rank": "knight" }),
        );

        let session = service
            .begin_session(TemplateSessionInit {
                mode: TemplateEvalMode::ReadOnlyPreview,
                character: Some(Arc::new(character)),
                materialize_initial_into_local: true,
                macro_engine: MacroEngine::from_compile_inputs(MacroCompileInputs {
                    user_name: "Alice".to_string(),
                    char_name: "Seraphina".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .expect("begin_session should succeed");

        let snapshot = session.macro_engine_snapshot();
        let rendered = snapshot
            .render("{{getvar::gold}}|{{getvar::rank}}", MAX_EXPANDED_TEXT_BYTES)
            .expect("macro snapshot render");
        assert_eq!(rendered, "500|knight");
    }

    #[tokio::test]
    async fn begin_session_with_headers_hydrates_only_initvar_and_injects_and_lazily_loads_getwi() {
        let lore_entries = vec![
            make_world_entry("Lore", 1, "Dragon", "Ancient wyrm of the peaks.", false),
            make_world_entry("Lore", 2, "WIP disabled note", "Not an inject.", true),
            make_world_entry(
                "Lore",
                3,
                "[initvar] Hero Stats",
                r#"{"hp": 120, "faction": "Dawn"}"#,
                false,
            ),
            make_world_entry(
                "Lore",
                4,
                "Disabled [initvar] ignored",
                r#"{"hp": 999}"#,
                true,
            ),
            make_world_entry(
                "Lore",
                5,
                "@INJECT pos=0 role=system",
                "Disabled inject banner.",
                true,
            ),
            make_world_entry(
                "Lore",
                6,
                "@INJECT pos=0 role=system",
                "Enabled inject ignored by convention.",
                false,
            ),
            make_world_entry(
                "Lore",
                7,
                "[initvar] [GENERATE:BEFORE]",
                r#"{"bonus": 7}"#,
                false,
            ),
        ];
        let extra_entries = vec![
            make_world_entry("Extra", 10, "initvar", r#"{"hp": 150}"#, false),
            make_world_entry(
                "Extra",
                11,
                "[GENERATE:AFTER] coda",
                "Tail reminder.",
                false,
            ),
            make_world_entry("Extra", 12, "Plain entry", "Never fetched.", false),
        ];

        let mut books = HashMap::new();
        books.insert("Lore".to_string(), lore_entries.clone());
        books.insert("Extra".to_string(), extra_entries.clone());
        let repo = Arc::new(CountingWorldInfoRepo::with_books(books));
        let noop = Arc::new(NoopDeps);
        let chat_state_service = Arc::new(ChatStateService::new(noop.clone(), noop.clone()));
        let service = PromptTemplateService::new(
            Arc::new(GetWiEvaluator),
            chat_state_service,
            repo.clone(),
            noop.clone(),
            noop.clone(),
            noop,
        );

        let preloaded_headers: Vec<WorldEntryHeader> = lore_entries
            .iter()
            .chain(extra_entries.iter())
            .map(WorldEntryHeader::from_entry)
            .collect();

        let active_books = vec!["Lore".to_string(), "Extra".to_string()];
        let session = service
            .begin_session_with_headers(
                TemplateSessionInit {
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    evaluate_ejs: true,
                    active_world_books: active_books.clone(),
                    materialize_initial_into_local: true,
                    macro_engine: MacroEngine::from_compile_inputs(MacroCompileInputs {
                        user_name: "Alice".to_string(),
                        char_name: "Seraphina".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Some(Arc::new(preloaded_headers)),
            )
            .await
            .expect("begin_session_with_headers should succeed");

        assert_eq!(
            repo.list_entries_calls.load(Ordering::SeqCst),
            0,
            "lazy mode must never call list_entries during begin_session_with_headers"
        );
        assert_eq!(repo.list_entries_for_books_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            repo.list_entry_headers_for_books_calls
                .load(Ordering::SeqCst),
            0,
            "preloaded headers must be reused without querying headers again"
        );
        assert_eq!(repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 1);

        let requested = repo.last_requested_keys.lock().unwrap().clone();
        assert_eq!(
            requested,
            vec![
                ("Lore".to_string(), 3),
                ("Lore".to_string(), 5),
                ("Lore".to_string(), 7),
                ("Extra".to_string(), 10),
                ("Extra".to_string(), 11),
            ],
            "only initvar and inject entries may be batch-hydrated"
        );

        let rendered_vars = session
            .macro_engine_snapshot()
            .render(
                "{{getvar::hp}}|{{getvar::faction}}|{{getvar::bonus}}",
                MAX_EXPANDED_TEXT_BYTES,
            )
            .expect("macro render");
        assert_eq!(rendered_vars, "150|Dawn|7");

        // Snapshot matches eager `collect_world_info_injects` output identically.
        let lazy_snapshot = session.active_world_entries_snapshot();
        let lazy_refs: Vec<(&str, &[WorldEntry])> = lazy_snapshot
            .iter()
            .map(|(b, e)| (b.as_str(), e.as_slice()))
            .collect();
        let lazy_specs = collect_world_info_injects(&lazy_refs, 42, &HashSet::new());

        let eager_refs: Vec<(&str, &[WorldEntry])> = vec![
            ("Lore", lore_entries.as_slice()),
            ("Extra", extra_entries.as_slice()),
        ];
        let eager_specs = collect_world_info_injects(&eager_refs, 42, &HashSet::new());
        assert_eq!(lazy_specs, eager_specs);

        // Runtime `getwi` lazily loads ONLY the requested book once and caches it.
        let first = session
            .evaluate_segment("<%getwi:Lore:Dragon%>", "test:getwi:1", None)
            .await
            .expect("first getwi succeeds");
        assert_eq!(first, "Ancient wyrm of the peaks.");
        assert_eq!(repo.list_entries_calls.load(Ordering::SeqCst), 1);

        let second = session
            .evaluate_segment("<%getwi:Lore:Dragon%>", "test:getwi:2", None)
            .await
            .expect("second getwi hits cache");
        assert_eq!(second, "Ancient wyrm of the peaks.");
        assert_eq!(
            repo.list_entries_calls.load(Ordering::SeqCst),
            1,
            "second getwi on same book must hit in-session cache"
        );
    }

    #[tokio::test]
    async fn begin_session_with_headers_fetches_headers_when_none_and_skips_key_fetch_when_empty() {
        let mut books = HashMap::new();
        books.insert(
            "PlainBook".to_string(),
            vec![
                make_world_entry("PlainBook", 1, "Town Square", "Busy market.", false),
                make_world_entry("PlainBook", 2, "Old Draft", "Unused text.", true),
            ],
        );
        let repo = Arc::new(CountingWorldInfoRepo::with_books(books));
        let noop = Arc::new(NoopDeps);
        let chat_state_service = Arc::new(ChatStateService::new(noop.clone(), noop.clone()));
        let service = PromptTemplateService::new(
            noop.clone(),
            chat_state_service,
            repo.clone(),
            noop.clone(),
            noop.clone(),
            noop,
        );

        let session = service
            .begin_session_with_headers(
                TemplateSessionInit {
                    mode: TemplateEvalMode::ReadOnlyPreview,
                    active_world_books: vec!["PlainBook".to_string()],
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("begin_session_with_headers(None) succeeds");

        assert_eq!(repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            repo.list_entry_headers_for_books_calls
                .load(Ordering::SeqCst),
            1
        );
        assert_eq!(
            repo.get_entries_by_keys_calls.load(Ordering::SeqCst),
            0,
            "no initvar or inject headers means zero get_entries_by_keys queries"
        );
        let snapshot = session.active_world_entries_snapshot();
        assert_eq!(snapshot, vec![("PlainBook".to_string(), Vec::new())]);
    }
}
