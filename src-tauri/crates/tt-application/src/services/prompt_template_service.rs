use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tt_contracts::observability::{TemplateExecutionTraceDto, VariableMutationPreviewDto};
use tt_contracts::prompt_template::{
    OutputSideEffectRequestDto, OutputSideEffectResultDto, PromptTemplatePreviewRequestDto,
    PromptTemplatePreviewResponseDto, TemplateEvalMode, TemplateInjectDirectiveDto,
};
use tt_domain::errors::DomainError;
use tt_domain::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroCompileInputs, MacroEngine};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::character::Character;
use tt_domain::models::chat_state::{
    PersistentInject, extract_message_vars, extract_swipe_message_vars,
};
use tt_domain::models::world_info::WorldEntry;
use tt_ports::prompt_template::{
    PromptTemplateEvalRequest, PromptTemplateEvaluator, PromptTemplateHost,
};
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::chat_state_repository::AtomicOutputSideEffectOutcome;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::world_info_repository::WorldInfoRepository;

use crate::errors::ApplicationError;
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use crate::services::chat_payload_loader::{
    load_chat_header_and_messages, require_message_at_index,
};
use crate::services::chat_state_service::ChatStateService;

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
    output_commit_lock: tokio::sync::Mutex<()>,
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
            output_commit_lock: tokio::sync::Mutex::new(()),
        }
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

        // When starting from an empty root state, materialize `initial` into `local` baseline.
        let mut local_vars = params.local_variables;
        if params.materialize_initial_into_local {
            for (k, v) in &initial_vars {
                local_vars.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }

        let character_json = match params.character.as_deref() {
            Some(c) => serde_json::to_value(c).map_err(|err| {
                ApplicationError::InternalError(format!(
                    "Failed to serialize character `{}` for template context: {err}",
                    c.name
                ))
            })?,
            None => Value::Null,
        };

        let shared = Arc::new(TemplateTransactionState {
            mode: params.mode,
            inner: Mutex::new(TransactionOverlay {
                global: params.global_variables,
                local: local_vars,
                message: params.message_variables,
                cache: Map::new(),
                initial: initial_vars,
                global_dirty: false,
                local_dirty: false,
                message_dirty: false,
                mutations: Vec::new(),
                injects: Vec::new(),
                errors: Vec::new(),
                total_duration_ms: 0,
                macro_engine: params.macro_engine,
            }),
            character_json,
            chat_messages: params.chat_messages,
            active_world_books: params.active_world_books,
            world_entries_by_book: Mutex::new(world_entries_by_book),
            world_info_repository: Arc::clone(&self.world_info_repository),
            tokio_handle: tokio::runtime::Handle::current(),
        });

        Ok(TemplateSession {
            evaluate_ejs: params.evaluate_ejs,
            evaluator: Arc::clone(&self.evaluator),
            state: shared,
            compile_deadline: Instant::now() + DEFAULT_COMPILE_TIMEOUT_BUDGET,
        })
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

        let macro_engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name,
            char_name,
            description: character.as_ref().map(|c| c.description.clone()),
            personality: character.as_ref().map(|c| c.personality.clone()),
            scenario: character.as_ref().map(|c| c.scenario.clone()),
            local_variables: local_variables.clone(),
            global_variables: global_variables.clone(),
            ..Default::default()
        });

        let session = self
            .begin_session(TemplateSessionInit {
                mode: TemplateEvalMode::ReadOnlyPreview,
                character,
                chat_messages: raw_messages,
                active_world_books: active_books,
                global_variables,
                local_variables,
                message_variables,
                evaluate_ejs: true,
                materialize_initial_into_local: is_empty_root,
                macro_engine,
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

    /// Evaluates AI-output side effects (EJS + mutating macros + `@INJECT`) **strictly once**
    /// per `(stable_chat_id, message_index, swipe_id, content_sha256)`.
    ///
    /// Re-invocations (page reload, virtual list remount, re-export) hit the persisted
    /// idempotency key on the active `ChatStateVersion` and return `applied: false` with zero
    /// writes or duplicate variable mutations.
    pub async fn apply_output_side_effects(
        &self,
        request: OutputSideEffectRequestDto,
    ) -> Result<OutputSideEffectResultDto, ApplicationError> {
        let content_sha256 = sha256_hex(&request.content);
        let idempotency_key = format!(
            "{}:{}:{}:{}",
            request.stable_chat_id, request.message_index, request.swipe_id, content_sha256
        );

        let chat_ref = build_optional_chat_ref(
            request.character_name.as_deref(),
            request.chat_file.as_deref(),
            request.group_id.as_deref(),
        )
        .ok_or_else(|| {
            ApplicationError::ValidationError(
                "Output side-effect commit requires characterName+chatFile or groupId".to_string(),
            )
        })?;
        let workspace_key = workspace_id_for_stable_chat_id(&chat_ref, &request.stable_chat_id)?;

        // Serialize in-process output side-effect evaluation + commit so concurrent requests
        // read a consistent global/branch baseline; the SQLite `PRIMARY KEY (workspace_key,
        // idempotency_key)` constraint in `commit_output_side_effect_atomic` remains the
        // authoritative durability guard across connections and restarts.
        let _commit_guard = self.output_commit_lock.lock().await;

        let (header_meta, raw_messages) = self.load_chat_history(&chat_ref).await?;
        let target_message =
            require_message_at_index(&raw_messages, request.message_index, &chat_ref)?;
        let message_variables = request
            .base_message_vars
            .unwrap_or_else(|| extract_swipe_message_vars(target_message, Some(request.swipe_id)));

        // Fast-path idempotency lookup against the single authoritative SQLite guard table.
        if let Some(existing_state) = self
            .chat_state_service
            .get_output_side_effect_state(&workspace_key, &idempotency_key)
            .await?
        {
            return Ok(OutputSideEffectResultDto {
                applied: false,
                idempotency_key,
                rendered_text: request.content,
                state_id: (!existing_state.state_id.is_empty()).then_some(existing_state.state_id),
                duration_ms: 0,
                mutations: Vec::new(),
                injects: Vec::new(),
                next_variables: existing_state.variables,
                next_message_vars: message_variables,
                next_global_variables: None,
            });
        }

        let base_state = if let Some(parent_id) = request
            .parent_state_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.chat_state_service
                .get_state(&workspace_key, parent_id)
                .await?
                .ok_or_else(|| {
                    ApplicationError::NotFound(format!(
                        "Parent branch state `{parent_id}` not found in workspace `{workspace_key}` for message index {}",
                        request.message_index
                    ))
                })?
        } else {
            self.chat_state_service
                .resolve_effective_state(&workspace_key, &raw_messages, None, header_meta.as_ref())
                .await?
        };

        let character = match &chat_ref {
            AgentChatRef::Character { character_id, .. } => {
                load_optional_character(self.character_repository.as_ref(), character_id).await?
            }
            AgentChatRef::Group { .. } => None,
        };
        let mut active_books = request.active_world_books.clone();
        if let Some(ch) = character.as_deref() {
            let primary = ch.data.extensions.world().trim();
            if !primary.is_empty() && !active_books.iter().any(|b| b == primary) {
                active_books.push(primary.to_string());
            }
        }

        let global_variables = self.chat_state_service.get_global_variables().await?;
        let is_empty_root = base_state.state_id.is_empty() && base_state.variables.is_empty();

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

        let macro_engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name,
            char_name,
            description: character.as_ref().map(|c| c.description.clone()),
            personality: character.as_ref().map(|c| c.personality.clone()),
            scenario: character.as_ref().map(|c| c.scenario.clone()),
            local_variables: base_state.variables.clone(),
            global_variables: global_variables.clone(),
            ..Default::default()
        });

        let session = self
            .begin_session(TemplateSessionInit {
                mode: TemplateEvalMode::Commit,
                character,
                chat_messages: raw_messages.clone(),
                active_world_books: active_books,
                global_variables,
                local_variables: base_state.variables.clone(),
                message_variables: message_variables.clone(),
                evaluate_ejs: true,
                materialize_initial_into_local: is_empty_root,
                macro_engine,
            })
            .await?;

        let source_label = format!(
            "output:msg#{}#swipe{}",
            request.message_index, request.swipe_id
        );
        let rendered_text = session
            .evaluate_segment(&request.content, &source_label, None)
            .await?;
        let finalized = session.finalize();

        let mut next_working_set = base_state.scene_working_set.clone();
        merge_persistent_injects(&mut next_working_set.persistent_injects, &finalized.injects);

        let parent_state_id = (!base_state.state_id.is_empty()).then_some(base_state.state_id);
        let global_update = finalized
            .global_dirty
            .then(|| finalized.global_variables.clone());

        match self
            .chat_state_service
            .commit_output_side_effect_atomic(
                &workspace_key,
                &idempotency_key,
                parent_state_id.as_deref(),
                request.run_id.as_deref(),
                finalized.local_variables.clone(),
                next_working_set,
                None,
                global_update.clone(),
                tt_ports::repositories::chat_state_repository::ChatStateBinding {
                    chat_ref,
                    message_index: request.message_index,
                    swipe_id: request.swipe_id,
                    message_variables: Some(finalized.message_variables.clone()),
                },
            )
            .await?
        {
            AtomicOutputSideEffectOutcome::Applied(committed) => Ok(OutputSideEffectResultDto {
                applied: true,
                idempotency_key,
                rendered_text,
                state_id: Some(committed.state_id),
                duration_ms: finalized.duration_ms,
                mutations: finalized.mutations,
                injects: finalized.injects,
                next_variables: committed.variables,
                next_message_vars: finalized.message_variables,
                next_global_variables: global_update,
            }),
            AtomicOutputSideEffectOutcome::AlreadyApplied { existing_state } => {
                let (state_id, next_variables) = match existing_state {
                    Some(st) => (
                        (!st.state_id.is_empty()).then_some(st.state_id),
                        st.variables,
                    ),
                    None => (None, Map::new()),
                };
                Ok(OutputSideEffectResultDto {
                    applied: false,
                    idempotency_key,
                    rendered_text: request.content,
                    state_id,
                    duration_ms: 0,
                    mutations: Vec::new(),
                    injects: Vec::new(),
                    next_variables,
                    next_message_vars: message_variables,
                    next_global_variables: None,
                })
            }
        }
    }

    async fn load_chat_history(
        &self,
        chat_ref: &AgentChatRef,
    ) -> Result<(Option<Value>, Vec<Value>), ApplicationError> {
        let (header, messages) = load_chat_header_and_messages(
            chat_ref,
            self.chat_repository.as_ref(),
            self.group_chat_repository.as_ref(),
        )
        .await?;
        let header_meta = header.and_then(|h| h.get("chat_metadata").cloned());
        Ok((header_meta, messages))
    }
}

pub struct TemplateSessionInit {
    pub evaluate_ejs: bool,
    pub mode: TemplateEvalMode,
    pub character: Option<Arc<Character>>,
    pub chat_messages: Vec<Value>,
    pub active_world_books: Vec<String>,
    pub global_variables: Map<String, Value>,
    pub local_variables: Map<String, Value>,
    pub message_variables: Map<String, Value>,
    pub materialize_initial_into_local: bool,
    pub macro_engine: MacroEngine,
}

pub struct FinalizedTemplateSession {
    pub mode: TemplateEvalMode,
    pub global_variables: Map<String, Value>,
    pub local_variables: Map<String, Value>,
    pub message_variables: Map<String, Value>,
    pub global_dirty: bool,
    pub local_dirty: bool,
    pub message_dirty: bool,
    pub mutations: Vec<VariableMutationPreviewDto>,
    pub injects: Vec<TemplateInjectDirectiveDto>,
    pub errors: Vec<String>,
    pub duration_ms: u64,
    pub macro_engine: MacroEngine,
}

impl FinalizedTemplateSession {
    pub fn into_trace(self) -> (Self, Option<TemplateExecutionTraceDto>) {
        let trace = if self.duration_ms > 0
            || !self.mutations.is_empty()
            || !self.errors.is_empty()
            || !self.injects.is_empty()
        {
            Some(TemplateExecutionTraceDto {
                duration_ms: self.duration_ms,
                mutations: self.mutations.clone(),
                errors: self.errors.clone(),
            })
        } else {
            None
        };
        (self, trace)
    }
}

/// Active transaction-bound EJS + Macro evaluation session shared across all segments of one compile.
pub struct TemplateSession {
    evaluate_ejs: bool,
    evaluator: Arc<dyn PromptTemplateEvaluator>,
    state: Arc<TemplateTransactionState>,
    compile_deadline: Instant,
}

impl TemplateSession {
    pub fn mode(&self) -> TemplateEvalMode {
        self.state.mode
    }

    pub fn set_outlet(&self, name: String, value: String) {
        let mut guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.macro_engine.set_outlet(name, value);
    }

    pub fn macro_engine_snapshot(&self) -> MacroEngine {
        let guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.macro_engine.clone()
    }

    /// Evaluates one text segment: EJS (`<% ... %>` / `@INJECT`) followed by `MacroEngine` expansion,
    /// sharing the single 5-level variable overlay across all segments in this compilation.
    pub async fn evaluate_segment(
        &self,
        text: &str,
        source_label: &str,
        cancel: Option<watch::Receiver<bool>>,
    ) -> Result<String, ApplicationError> {
        if text.is_empty() {
            return Ok(String::new());
        }

        let after_ejs = if self.evaluate_ejs && self.evaluator.has_template_syntax(text) {
            let remaining = self
                .compile_deadline
                .saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let err_msg = format!(
                    "Prompt template `{source_label}` exceeded {} ms total compile budget",
                    DEFAULT_COMPILE_TIMEOUT_BUDGET.as_millis()
                );
                self.record_error(err_msg.clone());
                return Err(ApplicationError::ValidationError(err_msg));
            }
            let timeout = remaining.min(DEFAULT_SEGMENT_TIMEOUT);
            let (_tx, default_rx) = watch::channel(false);
            let cancel_rx = cancel.unwrap_or(default_rx);
            let host: Arc<dyn PromptTemplateHost> = Arc::clone(&self.state) as _;
            let eval_result = self
                .evaluator
                .evaluate(
                    PromptTemplateEvalRequest {
                        template: text.to_string(),
                        source_label: source_label.to_string(),
                        mode: self.state.mode,
                        timeout,
                    },
                    host,
                    cancel_rx,
                )
                .await;
            match eval_result {
                Ok(output) => {
                    let mut guard = self
                        .state
                        .inner
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.total_duration_ms =
                        guard.total_duration_ms.saturating_add(output.duration_ms);
                    output.rendered
                }
                Err(err) => {
                    self.record_error(err.to_string());
                    return Err(ApplicationError::from(err));
                }
            }
        } else {
            text.to_string()
        };

        // Always run MacroEngine over the rendered text so `{{char}}` / `{{getvar::...}}` /
        // `{{setvar::...}}` interoperate seamlessly with EJS overlay variables.
        self.state
            .subst_with_source(&after_ejs, source_label)
            .map_err(ApplicationError::from)
    }

    pub fn evaluate_readonly_macro(&self, text: &str) -> Result<String, ApplicationError> {
        let guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .macro_engine
            .render(text, MAX_EXPANDED_TEXT_BYTES)
            .map(|cow| cow.into_owned())
            .map_err(ApplicationError::from)
    }

    pub fn take_injects(&self) -> Vec<TemplateInjectDirectiveDto> {
        let guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.injects.clone()
    }

    pub fn finalize(self) -> FinalizedTemplateSession {
        let mut guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        FinalizedTemplateSession {
            mode: self.state.mode,
            global_variables: std::mem::take(&mut guard.global),
            local_variables: std::mem::take(&mut guard.local),
            message_variables: std::mem::take(&mut guard.message),
            global_dirty: guard.global_dirty,
            local_dirty: guard.local_dirty,
            message_dirty: guard.message_dirty,
            mutations: std::mem::take(&mut guard.mutations),
            injects: std::mem::take(&mut guard.injects),
            errors: std::mem::take(&mut guard.errors),
            duration_ms: guard.total_duration_ms,
            macro_engine: guard.macro_engine.clone(),
        }
    }

    fn record_error(&self, message: String) {
        let mut guard = self
            .state
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.errors.push(message);
    }
}

struct TransactionOverlay {
    global: Map<String, Value>,
    local: Map<String, Value>,
    message: Map<String, Value>,
    cache: Map<String, Value>,
    initial: Map<String, Value>,
    global_dirty: bool,
    local_dirty: bool,
    message_dirty: bool,
    mutations: Vec<VariableMutationPreviewDto>,
    injects: Vec<TemplateInjectDirectiveDto>,
    errors: Vec<String>,
    total_duration_ms: u64,
    macro_engine: MacroEngine,
}

struct TemplateTransactionState {
    mode: TemplateEvalMode,
    inner: Mutex<TransactionOverlay>,
    character_json: Value,
    chat_messages: Vec<Value>,
    active_world_books: Vec<String>,
    world_entries_by_book: Mutex<HashMap<String, Vec<WorldEntry>>>,
    world_info_repository: Arc<dyn WorldInfoRepository>,
    tokio_handle: tokio::runtime::Handle,
}

impl TemplateTransactionState {
    fn normalize_scope(scope: Option<&str>) -> &'static str {
        match scope.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("global") => "global",
            Some("message") => "message",
            Some("cache") => "cache",
            Some("initial") => "initial",
            _ => "local",
        }
    }

    fn sync_macro_vars_from_overlay(overlay: &mut TransactionOverlay) {
        for (k, v) in &overlay.local {
            overlay
                .macro_engine
                .set_local_variable(k.clone(), v.clone());
        }
        for (k, v) in &overlay.global {
            overlay
                .macro_engine
                .set_global_variable(k.clone(), v.clone());
        }
    }

    fn subst_with_source(&self, text: &str, source_label: &str) -> Result<String, DomainError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::sync_macro_vars_from_overlay(&mut guard);

        let before_mutations = guard.macro_engine.mutations().len();
        let rendered = if text.contains("{{") {
            guard
                .macro_engine
                .render_mut(text, MAX_EXPANDED_TEXT_BYTES)?
        } else {
            text.to_string()
        };

        let new_mutations = guard.macro_engine.mutations()[before_mutations..].to_vec();
        for m in new_mutations {
            let scope = if m.scope == "global" {
                "global"
            } else {
                "local"
            };
            match (&m.next_value, scope) {
                (Some(val), "global") => {
                    set_path_value(&mut guard.global, &m.key, val.clone());
                    guard.global_dirty = true;
                }
                (None, "global") => {
                    delete_path_value(&mut guard.global, &m.key);
                    guard.global_dirty = true;
                }
                (Some(val), _) => {
                    set_path_value(&mut guard.local, &m.key, val.clone());
                    guard.local_dirty = true;
                }
                (None, _) => {
                    delete_path_value(&mut guard.local, &m.key);
                    guard.local_dirty = true;
                }
            }
            guard.mutations.push(VariableMutationPreviewDto {
                scope: scope.to_string(),
                key: m.key,
                previous_value: m.previous_value,
                next_value: m.next_value,
                source: Some(source_label.to_string()),
            });
        }

        Ok(rendered)
    }

    fn load_book_entries(&self, book: &str) -> Result<Vec<WorldEntry>, DomainError> {
        {
            let guard = self
                .world_entries_by_book
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entries) = guard.get(book) {
                return Ok(entries.clone());
            }
        }
        let repo = Arc::clone(&self.world_info_repository);
        let book_owned = book.to_string();
        let loaded = self
            .tokio_handle
            .block_on(async move { load_world_book_entries(repo.as_ref(), &book_owned).await })?;
        let mut guard = self
            .world_entries_by_book
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(book.to_string(), loaded.clone());
        Ok(loaded)
    }
}

impl PromptTemplateHost for TemplateTransactionState {
    fn get_var(&self, scope: Option<&str>, key: &str) -> Result<Option<Value>, DomainError> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let target = match Self::normalize_scope(scope) {
            "global" => &guard.global,
            "message" => &guard.message,
            "cache" => &guard.cache,
            "initial" => &guard.initial,
            _ => &guard.local,
        };
        Ok(get_path_value(target, key).cloned())
    }

    fn set_var(
        &self,
        scope: Option<&str>,
        key: &str,
        value: Value,
        source_label: Option<&str>,
    ) -> Result<(), DomainError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Per spec §4.1.2: `initial` is read-only baseline; runtime writes redirect into `local`
        // without mutating `initial`.
        let effective_scope = match Self::normalize_scope(scope) {
            "global" => "global",
            "message" => "message",
            "cache" => "cache",
            "initial" | "local" => "local",
            _ => "local",
        };
        let previous = match effective_scope {
            "global" => get_path_value(&guard.global, key).cloned(),
            "message" => get_path_value(&guard.message, key).cloned(),
            "cache" => get_path_value(&guard.cache, key).cloned(),
            _ => get_path_value(&guard.local, key).cloned(),
        };
        match effective_scope {
            "global" => {
                set_path_value(&mut guard.global, key, value.clone());
                guard.global_dirty = true;
                if !key.contains('.') {
                    guard
                        .macro_engine
                        .set_global_variable(key.to_string(), value.clone());
                }
            }
            "message" => {
                set_path_value(&mut guard.message, key, value.clone());
                guard.message_dirty = true;
            }
            "cache" => {
                set_path_value(&mut guard.cache, key, value.clone());
            }
            _ => {
                set_path_value(&mut guard.local, key, value.clone());
                guard.local_dirty = true;
                if !key.contains('.') {
                    guard
                        .macro_engine
                        .set_local_variable(key.to_string(), value.clone());
                }
            }
        }
        guard.mutations.push(VariableMutationPreviewDto {
            scope: effective_scope.to_string(),
            key: key.to_string(),
            previous_value: previous,
            next_value: Some(value),
            source: source_label.map(ToOwned::to_owned),
        });
        Ok(())
    }

    fn del_var(
        &self,
        scope: Option<&str>,
        key: &str,
        source_label: Option<&str>,
    ) -> Result<bool, DomainError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let effective_scope = match Self::normalize_scope(scope) {
            "global" => "global",
            "message" => "message",
            "cache" => "cache",
            _ => "local",
        };
        let removed = match effective_scope {
            "global" => {
                let prev = delete_path_value(&mut guard.global, key);
                if prev.is_some() {
                    guard.global_dirty = true;
                    if !key.contains('.') {
                        guard.macro_engine.remove_global_variable(key);
                    }
                }
                prev
            }
            "message" => {
                let prev = delete_path_value(&mut guard.message, key);
                if prev.is_some() {
                    guard.message_dirty = true;
                }
                prev
            }
            "cache" => delete_path_value(&mut guard.cache, key),
            _ => {
                let prev = delete_path_value(&mut guard.local, key);
                if prev.is_some() {
                    guard.local_dirty = true;
                    if !key.contains('.') {
                        guard.macro_engine.remove_local_variable(key);
                    }
                }
                prev
            }
        };
        if let Some(prev) = removed {
            guard.mutations.push(VariableMutationPreviewDto {
                scope: effective_scope.to_string(),
                key: key.to_string(),
                previous_value: Some(prev),
                next_value: None,
                source: source_label.map(ToOwned::to_owned),
            });
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn get_wi(
        &self,
        book_name: Option<&str>,
        key_or_comment: &str,
    ) -> Result<Option<Value>, DomainError> {
        let needle = key_or_comment.trim();
        if needle.is_empty() {
            return Ok(None);
        }
        let target_books: Vec<String> = match book_name.filter(|s| !s.trim().is_empty()) {
            Some(book) => vec![book.to_string()],
            None => self.active_world_books.clone(),
        };

        let needle_lower = needle.to_ascii_lowercase();
        let needle_uid = needle.parse::<i64>().ok();

        for book in target_books {
            let entries = self.load_book_entries(&book)?;
            if let Some(found) = entries.iter().find(|entry| {
                needle_uid.is_some_and(|uid| entry.uid == uid)
                    || entry.entry_key == needle
                    || entry.comment.eq_ignore_ascii_case(needle)
                    || entry
                        .keys
                        .iter()
                        .any(|k| k.to_ascii_lowercase() == needle_lower)
            }) {
                return Ok(Some(Value::String(found.content.clone())));
            }
        }
        Ok(None)
    }

    fn get_char(&self, field: Option<&str>) -> Result<Value, DomainError> {
        let Some(field) = field.filter(|s| !s.trim().is_empty()) else {
            return Ok(self.character_json.clone());
        };
        if let Some(obj) = self.character_json.as_object() {
            if let Some(direct) = get_path_value(obj, field) {
                return Ok(direct.clone());
            }
            if let Some(data_obj) = obj.get("data").and_then(Value::as_object)
                && let Some(nested) = get_path_value(data_obj, field)
            {
                return Ok(nested.clone());
            }
        }
        Ok(Value::Null)
    }

    fn get_chat(&self, index: Option<i64>) -> Result<Value, DomainError> {
        let Some(idx) = index else {
            return Ok(Value::Array(self.chat_messages.clone()));
        };
        let len = self.chat_messages.len() as i64;
        let resolved = if idx < 0 { len + idx } else { idx };
        if resolved < 0 || resolved >= len {
            return Ok(Value::Null);
        }
        Ok(self.chat_messages[resolved as usize].clone())
    }

    fn subst(&self, text: &str) -> Result<String, DomainError> {
        self.subst_with_source(text, "ejs:subst")
    }

    fn register_inject(&self, directive: TemplateInjectDirectiveDto) -> Result<(), DomainError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.injects.push(directive);
        Ok(())
    }
}

/// Nested dot-path reader supporting object keys and numeric array indices (e.g. `hero.stats.hp`).
pub fn get_path_value<'a>(root: &'a Map<String, Value>, path: &str) -> Option<&'a Value> {
    if let Some(exact) = root.get(path) {
        return Some(exact);
    }
    let mut segments = path.split('.');
    let first = segments.next()?;
    let mut current = root.get(first)?;
    for seg in segments {
        match current {
            Value::Object(map) => current = map.get(seg)?,
            Value::Array(arr) => {
                let idx = seg.parse::<usize>().ok()?;
                current = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

/// Nested dot-path writer creating intermediate JSON objects as needed.
pub fn set_path_value(root: &mut Map<String, Value>, path: &str, value: Value) {
    let parts: Vec<&str> = path.split('.').collect();
    if parts.len() <= 1 {
        root.insert(path.to_string(), value);
        return;
    }
    let mut current = root;
    for seg in &parts[..parts.len() - 1] {
        let entry = current
            .entry((*seg).to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        current = entry.as_object_mut().expect("object entry");
    }
    current.insert(parts[parts.len() - 1].to_string(), value);
}

/// Nested dot-path deleter returning the removed value if present.
pub fn delete_path_value(root: &mut Map<String, Value>, path: &str) -> Option<Value> {
    if let Some(removed) = root.remove(path) {
        return Some(removed);
    }
    let parts: Vec<&str> = path.split('.').collect();
    if parts.len() <= 1 {
        return None;
    }
    let mut current = root;
    for seg in &parts[..parts.len() - 1] {
        current = current.get_mut(*seg)?.as_object_mut()?;
    }
    current.remove(parts[parts.len() - 1])
}

/// Merges persistent `@INJECT` directives into `SceneWorkingSet.persistent_injects` by `id`.
pub fn merge_persistent_injects(
    target: &mut Vec<PersistentInject>,
    directives: &[TemplateInjectDirectiveDto],
) {
    for directive in directives.iter().filter(|d| d.persistent) {
        let next = PersistentInject {
            id: directive.id.clone(),
            content: directive.content.clone(),
            priority: directive.priority,
            role: directive.role.clone(),
            static_prefix: directive.static_prefix,
        };
        if let Some(existing) = target.iter_mut().find(|item| item.id == next.id) {
            *existing = next;
        } else {
            target.push(next);
        }
    }
}

/// Extracts `[initvar]` / `extensions.initial_variables` read-only baseline from character & worldbooks.
fn extract_initial_variables(
    character: Option<&Character>,
    world_entries_by_book: &HashMap<String, Vec<WorldEntry>>,
    active_books: &[String],
) -> Map<String, Value> {
    let mut out = Map::new();
    let mut seen_books = HashSet::new();

    for book in active_books {
        if !seen_books.insert(book.as_str()) {
            continue;
        }
        if let Some(entries) = world_entries_by_book.get(book) {
            for entry in entries {
                if entry.disabled {
                    continue;
                }
                let comment_lower = entry.comment.to_ascii_lowercase();
                if (comment_lower.contains("[initvar]") || comment_lower == "initvar")
                    && let Ok(Value::Object(map)) =
                        serde_json::from_str::<Value>(entry.content.trim())
                {
                    for (k, v) in map {
                        out.insert(k, v);
                    }
                }
            }
        }
    }

    if let Some(ch) = character {
        for ext_key in ["initial_variables", "initvar", "init_vars"] {
            if let Some(Value::Object(map)) = ch.data.extensions.get(ext_key) {
                for (k, v) in map {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
    }

    out
}

fn build_optional_chat_ref(
    character_name: Option<&str>,
    chat_file: Option<&str>,
    group_id: Option<&str>,
) -> Option<AgentChatRef> {
    if let Some(group_id) = group_id.filter(|s| !s.trim().is_empty()) {
        let chat_id = chat_file
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(group_id);
        return Some(AgentChatRef::Group {
            chat_id: chat_id.to_string(),
        });
    }
    if let (Some(ch), Some(file)) = (
        character_name.filter(|s| !s.trim().is_empty()),
        chat_file.filter(|s| !s.trim().is_empty()),
    ) {
        return Some(AgentChatRef::Character {
            character_id: ch.to_string(),
            file_name: file.to_string(),
        });
    }
    None
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Computes the deterministic output idempotency key for a message/swipe commit.
pub fn compute_output_idempotency_key(
    stable_chat_id: &str,
    message_index: usize,
    swipe_id: usize,
    content: &str,
) -> String {
    format!(
        "{stable_chat_id}:{message_index}:{swipe_id}:{}",
        sha256_hex(content)
    )
}

async fn load_world_book_entries(
    world_info_repository: &dyn WorldInfoRepository,
    book: &str,
) -> Result<Vec<WorldEntry>, DomainError> {
    world_info_repository
        .list_entries(book)
        .await
        .map_err(|err| map_domain_error_with_locator("world info book", book, err))
}

fn map_domain_error_with_locator(kind: &str, name: &str, err: DomainError) -> DomainError {
    let prefix = format!("Failed to load {kind} `{name}`");
    match err {
        DomainError::NotFound(msg) => DomainError::NotFound(format!("{prefix}: {msg}")),
        DomainError::InvalidData(msg) => DomainError::InvalidData(format!("{prefix}: {msg}")),
        DomainError::Unsupported(msg) => DomainError::Unsupported(format!("{prefix}: {msg}")),
        DomainError::Conflict(msg) => DomainError::Conflict(format!("{prefix}: {msg}")),
        DomainError::AuthenticationError(msg) => {
            DomainError::AuthenticationError(format!("{prefix}: {msg}"))
        }
        DomainError::Cancelled(msg) => DomainError::Cancelled(format!("{prefix}: {msg}")),
        DomainError::InternalError(msg) => DomainError::InternalError(format!("{prefix}: {msg}")),
        DomainError::Transient(msg) => DomainError::Transient(format!("{prefix}: {msg}")),
        DomainError::RateLimited { message } => DomainError::RateLimited {
            message: format!("{prefix}: {message}"),
        },
        other => DomainError::InternalError(format!("{prefix}: {other}")),
    }
}

pub(crate) async fn load_optional_character(
    character_repository: &dyn CharacterRepository,
    name: &str,
) -> Result<Option<Arc<Character>>, ApplicationError> {
    match character_repository.find_shared_by_name(name).await {
        Ok(ch) => Ok(Some(ch)),
        Err(DomainError::NotFound(_)) => Ok(None),
        Err(err) => Err(ApplicationError::from(map_domain_error_with_locator(
            "character",
            name,
            err,
        ))),
    }
}
