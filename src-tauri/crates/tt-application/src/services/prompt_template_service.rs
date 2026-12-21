use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tt_contracts::observability::{TemplateExecutionTraceDto, VariableMutationPreviewDto};
use tt_contracts::prompt_template::{
    CommittedScopeUpdateDto, OutputSideEffectRequestDto, OutputSideEffectResultDto,
    PromptTemplatePreviewRequestDto, PromptTemplatePreviewResponseDto, TemplateEvalMode,
    TemplateInjectDirectiveDto,
};

const MAX_TRACKED_HOST_SCOPE_REVISIONS: usize = 4_096;

struct HostRevisionTable {
    global_clock: u64,
    evicted_floor: u64,
    scopes: HashMap<String, u64>,
}

static HOST_REVISION_TABLE: OnceLock<Mutex<HostRevisionTable>> = OnceLock::new();
static HOST_SCOPE_LOCKS: OnceLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

fn host_revision_table() -> &'static Mutex<HostRevisionTable> {
    HOST_REVISION_TABLE.get_or_init(|| {
        Mutex::new(HostRevisionTable {
            global_clock: 1,
            evicted_floor: 1,
            scopes: HashMap::new(),
        })
    })
}

fn host_scope_locks() -> &'static Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>> {
    HOST_SCOPE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Canonical lock keys ordered strictly `0_chat < 1_global < 2_character < 3_preset < 4_script < 5_extension`
/// so multi-scope acquisitions across `TavernHelperService`, `PromptTemplateService`, and
/// `ContextCompilerService` are globally deadlock-free (P1-R4-06).
pub fn chat_scope_lock_key(chat_key: &str) -> String {
    format!("0_chat:{}", chat_key.trim())
}
pub fn global_scope_lock_key() -> String {
    "1_global".to_string()
}
pub fn character_scope_lock_key(stem: &str) -> String {
    format!("2_character:{}", stem.trim())
}
pub fn preset_scope_lock_key(preset: &str) -> String {
    format!("3_preset:{}", preset.trim())
}
pub fn script_scope_lock_key(instance_key: &str) -> String {
    format!("4_script:{}", instance_key.trim())
}
pub fn extension_scope_lock_key(extension_id: &str) -> String {
    format!("5_extension:{}", extension_id.trim())
}

/// Resolves the single authoritative chat identity used across all services for scope locks
/// (`0_chat:{key}`) and host revision keys (`chat:{key}`, `message:{key}:...`), ensuring
/// callers that omit `stable_chat_id` resolve to the EXACT same identity as `prepare_generate`
/// and `compile_chat_context` (`chat_metadata.integrity` for character chats, raw `chat_id`
/// for group chats) (P1-R5-05, P1-R7-04).
///
/// Propagates transient storage errors fail-fast and refuses to fabricate fallback workspace
/// keys when a character chat lacks `chat_metadata.integrity`.
pub async fn resolve_authoritative_chat_scope_key(
    chat_ref: &AgentChatRef,
    explicit_stable_chat_id: Option<&str>,
    chat_repository: &dyn ChatRepository,
    group_chat_repository: &dyn GroupChatRepository,
) -> Result<String, ApplicationError> {
    if let Some(stable) = explicit_stable_chat_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(stable.to_string());
    }
    match chat_ref {
        AgentChatRef::Group { chat_id } => {
            let trimmed = chat_id.trim();
            if trimmed.is_empty() {
                return Err(ApplicationError::ValidationError(
                    "Group chatRef.chatId is required".to_string(),
                ));
            }
            Ok(trimmed.to_string())
        }
        AgentChatRef::Character {
            character_id,
            file_name,
        } => {
            let (header, _) =
                load_chat_header_and_messages(chat_ref, chat_repository, group_chat_repository)
                    .await?;
            header
                .as_ref()
                .and_then(|h| h.pointer("/chat_metadata/integrity"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .ok_or_else(|| {
                    ApplicationError::ValidationError(format!(
                        "Character chat `{character_id}/{file_name}` is missing chat_metadata.integrity; pass stableChatId or initialize chat header integrity"
                    ))
                })
        }
    }
}

/// Resolves the canonical OpenAI preset name using the EXACT same precedence and fail-fast error
/// semantics as `ContextCompilerService::load_preset_document`:
/// 1. `inline_preset.name` (when inline preset is supplied)
/// 2. explicit `preset_name`
/// 3. user settings `oai_settings.preset_settings_openai` (propagates storage & schema type errors!)
/// 4. `"Default"` ONLY when genuinely unset or `NotFound` and `fallback_default` is true (P1-R5-05, P1-R7-06).
pub async fn resolve_canonical_openai_preset_name(
    settings_repository: Option<&dyn SettingsRepository>,
    explicit_preset_name: Option<&str>,
    inline_preset: Option<&Value>,
    fallback_default: bool,
) -> Result<Option<String>, ApplicationError> {
    if let Some(inline) = inline_preset {
        if let Some(name) = inline
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(Some(name.to_string()));
        }
        return Ok(explicit_preset_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| Some("Default".to_string())));
    }
    if let Some(explicit) = explicit_preset_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(Some(explicit.to_string()));
    }
    if let Some(repo) = settings_repository {
        let stored = match repo.load_user_settings().await {
            Ok(stored) => stored,
            Err(DomainError::NotFound(_)) => {
                return Ok(fallback_default.then(|| "Default".to_string()));
            }
            Err(err) => {
                return Err(ApplicationError::InternalError(format!(
                    "context_compiler.settings_load_failed: failed to load user settings for active OpenAI preset: {err}"
                )));
            }
        };
        let active = stored
            .settings
            .get::<String>(&["oai_settings", "preset_settings_openai"])
            .map_err(|err| {
                ApplicationError::ValidationError(format!(
                    "context_compiler.invalid_active_preset_setting: invalid `oai_settings.preset_settings_openai`: {err}"
                ))
            })?;
        if let Some(trimmed) = active.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(Some(trimmed.to_string()));
        }
    }
    Ok(fallback_default.then(|| "Default".to_string()))
}

/// Acquires the process-wide reclaimable per-scope async mutex for a single variable scope key,
/// serializing cross-service read-modify-write commits across `TavernHelperService`,
/// `PromptTemplateService`, and `ContextCompilerService` (P1-R3-04, P1-R4-06).
pub async fn lock_host_variable_scope(scope_key: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let mutex = {
        let mut map = host_scope_locks()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map.len() > 64 {
            map.retain(|_, weak| weak.strong_count() > 0);
        }
        if let Some(existing) = map.get(scope_key).and_then(Weak::upgrade) {
            existing
        } else {
            let created = Arc::new(tokio::sync::Mutex::new(()));
            map.insert(scope_key.to_string(), Arc::downgrade(&created));
            created
        }
    };
    mutex.lock_owned().await
}

/// Acquires process-wide per-scope async mutexes in deterministic sorted order (deadlock-free)
/// for multi-scope commits (P1-R3-04).
pub async fn lock_host_variable_scopes(keys: &[String]) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
    let mut unique: Vec<String> = keys
        .iter()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect();
    unique.sort();
    unique.dedup();
    let mut guards = Vec::with_capacity(unique.len());
    for key in unique {
        guards.push(lock_host_variable_scope(&key).await);
    }
    guards
}

/// Advances and returns the process-wide monotonic variable revision counter without recording a
/// specific scope key (e.g. structural chat mutation advancing snapshot revisions).
pub fn next_host_variable_revision() -> u64 {
    let mut table = host_revision_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    table.global_clock = table.global_clock.saturating_add(1);
    table.global_clock
}

/// Reads the current monotonic host variable revision counter without advancing it.
pub fn current_host_variable_revision() -> u64 {
    let table = host_revision_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    table.global_clock
}

/// Reads the last committed monotonic revision for a specific variable scope key.
pub fn current_host_scope_revision(scope_key: &str) -> u64 {
    let table = host_revision_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    table
        .scopes
        .get(scope_key)
        .copied()
        .unwrap_or(table.evicted_floor)
}

/// Atomically increments the global monotonic revision clock AND records it for `scope_key`
/// under a single mutex, bounding map growth with a monotonic `evicted_floor` watermark
/// (P1-R3-04, P2-R3-03).
pub fn advance_host_scope_revision(scope_key: &str) -> u64 {
    let mut table = host_revision_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    table.global_clock = table.global_clock.saturating_add(1);
    let next = table.global_clock;
    table.scopes.insert(scope_key.to_string(), next);
    if table.scopes.len() > MAX_TRACKED_HOST_SCOPE_REVISIONS {
        let mut entries: Vec<(String, u64)> =
            table.scopes.iter().map(|(k, v)| (k.clone(), *v)).collect();
        entries.sort_by_key(|(_, rev)| *rev);
        let evict_count = entries.len() / 2;
        let mut max_evicted = table.evicted_floor;
        for (evicted_key, evicted_rev) in entries.into_iter().take(evict_count) {
            table.scopes.remove(&evicted_key);
            max_evicted = max_evicted.max(evicted_rev);
        }
        table.evicted_floor = max_evicted;
    }
    next
}

/// Serializable outbox payload persisted inside `chat_output_side_effects.pending_aux_json`
/// so retries recover partial auxiliary character/preset persistence (via incremental ops so
/// concurrent writes to disjoint keys are never clobbered, P1-R6-08) AND the committed global
/// `SettingsRevisionTransition` without re-evaluating EJS (P1-R3-10, P1-R4-08, P1-R6-07).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingOutputAuxVariables {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    character: Option<(String, Map<String, Value>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    character_ops: Option<(String, Vec<GlobalVariableOp>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preset: Option<(String, Map<String, Value>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preset_ops: Option<(String, Vec<GlobalVariableOp>)>,
    /// Auxiliary scopes already persisted in a prior partial attempt whose `CommittedScopeUpdateDto`
    /// has not yet been delivered to the caller (P1-R7-07).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    completed_scopes: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settings_revision_transition:
        Option<tt_domain::models::settings::revision::SettingsRevisionTransition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    global_variables: Option<Map<String, Value>>,
}

impl PendingOutputAuxVariables {
    fn has_character(&self) -> bool {
        self.character_ops.is_some() || self.character.is_some()
    }

    fn has_preset(&self) -> bool {
        self.preset_ops.is_some() || self.preset.is_some()
    }

    fn has_global_recovery(&self) -> bool {
        self.global_variables.is_some() || self.settings_revision_transition.is_some()
    }

    fn character_stem(&self) -> Option<&str> {
        self.character_ops
            .as_ref()
            .map(|(s, _)| s.as_str())
            .or_else(|| self.character.as_ref().map(|(s, _)| s.as_str()))
    }

    fn preset_name(&self) -> Option<&str> {
        self.preset_ops
            .as_ref()
            .map(|(s, _)| s.as_str())
            .or_else(|| self.preset.as_ref().map(|(s, _)| s.as_str()))
    }
}

struct DrainedOutputAux {
    committed_scopes: Vec<CommittedScopeUpdateDto>,
    settings_revision_transition:
        Option<tt_domain::models::settings::revision::SettingsRevisionTransition>,
    global_variables: Option<Map<String, Value>>,
}

/// Shared authoritative reader for global worldbooks from `UserSettings`.
/// Reads the real nested frontend path `world_info_settings.world_info.globalSelect` first,
/// falling back to the legacy flat `world_info.globalSelect` only when the nested path is absent.
pub(crate) fn read_global_worldbooks_from_settings(doc: &JsonDocument) -> Vec<String> {
    if let Ok(Some(nested)) =
        doc.get::<Vec<String>>(&["world_info_settings", "world_info", "globalSelect"])
    {
        return nested;
    }
    doc.get::<Vec<String>>(&["world_info", "globalSelect"])
        .ok()
        .flatten()
        .unwrap_or_default()
}
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroCompileInputs, MacroEngine};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::character::Character;
use tt_domain::models::chat_state::{
    PersistentInject, extract_message_vars, extract_swipe_message_vars,
};
use tt_domain::models::preset::PresetType;
use tt_domain::models::settings::revision::{
    GlobalVariableOp, GlobalVariablesUpdate, try_set_dot_path_value, validate_variable_payload_size,
};
pub use tt_domain::models::settings::revision::{
    delete_dot_path_value as delete_path_value, get_dot_path_value as get_path_value,
    set_dot_path_value as set_path_value,
};
use tt_domain::models::tavern_helper::{
    extract_character_tavern_variables, extract_preset_tavern_variables, tavern_helper_value_to_map,
};
use tt_domain::models::world_info::WorldEntry;
use tt_domain::models::world_info::inject::match_world_entry_by_query;
use tt_ports::prompt_template::{
    PromptTemplateEvalRequest, PromptTemplateEvaluator, PromptTemplateHost, WorldInfoLookupResult,
};
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::chat_state_repository::AtomicOutputSideEffectOutcome;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;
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
    preset_repository: Option<Arc<dyn PresetRepository>>,
    settings_repository: Option<Arc<dyn SettingsRepository>>,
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
            output_commit_lock: tokio::sync::Mutex::new(()),
            segment_timeout_ms: AtomicU64::new(DEFAULT_SEGMENT_TIMEOUT.as_millis() as u64),
            compile_timeout_budget_ms: AtomicU64::new(
                DEFAULT_COMPILE_TIMEOUT_BUDGET.as_millis() as u64
            ),
        }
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

    async fn load_shared_preset_and_qr(
        &self,
        preset_name: Option<&str>,
    ) -> Result<(Option<String>, Value, Map<String, Value>, Value), ApplicationError> {
        let resolved_preset_name = resolve_canonical_openai_preset_name(
            self.settings_repository.as_deref(),
            preset_name,
            None,
            false,
        )
        .await?;

        let (preset_json, preset_variables) = match (&self.preset_repository, &resolved_preset_name)
        {
            (Some(repo), Some(name)) => load_preset_json_and_variables(repo.as_ref(), name).await?,
            _ => (Value::Null, Map::new()),
        };

        let quick_replies_json = match &self.settings_repository {
            Some(repo) => load_quick_replies_index(repo.as_ref()).await,
            None => Value::Null,
        };

        Ok((
            resolved_preset_name,
            preset_json,
            preset_variables,
            quick_replies_json,
        ))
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
                macro_engine: params.macro_engine,
            }),
            character_json,
            preset_json: params.preset_json,
            quick_replies_json: params.quick_replies_json,
            chat_messages: params.chat_messages,
            active_world_books: params.active_world_books,
            world_entries_by_book: Mutex::new(world_entries_by_book),
            world_info_repository: Arc::clone(&self.world_info_repository),
            tokio_handle: tokio::runtime::Handle::current(),
        });

        let segment_timeout = self.segment_timeout();
        let compile_timeout_budget = self.compile_timeout_budget();
        Ok(TemplateSession {
            evaluate_ejs: params.evaluate_ejs,
            evaluator: Arc::clone(&self.evaluator),
            state: shared,
            compile_deadline: Instant::now() + compile_timeout_budget,
            segment_timeout,
            compile_timeout_budget,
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
        // Resolve authoritative trimmed chat identity ONCE BEFORE computing workspace, idempotency
        // key, scope locks, or revision keys so all four are strictly unified (P1-R6-04).
        let _commit_guard = self.output_commit_lock.lock().await;
        let chat_key = resolve_authoritative_chat_scope_key(
            &chat_ref,
            Some(&request.stable_chat_id),
            self.chat_repository.as_ref(),
            self.group_chat_repository.as_ref(),
        )
        .await?
        .trim()
        .to_string();
        if chat_key.is_empty() {
            return Err(ApplicationError::ValidationError(
                "Unable to resolve authoritative stableChatId for output side-effects".to_string(),
            ));
        }
        let idempotency_key = compute_output_idempotency_key(
            &chat_ref,
            &chat_key,
            request.message_index,
            request.swipe_id,
            &request.content,
        );
        let workspace_key = workspace_id_for_stable_chat_id(&chat_ref, &chat_key)?;

        // Serialize in-process output side-effect evaluation + commit under canonical cross-service
        // scope locks BEFORE reading chat history or any variable scope (P1-R4-06, P1-R5-05).
        // Lock acquisition strictly obeys `0_chat < 1_global < 2_character < 3_preset`.
        let _chat_lock_guard =
            Some(lock_host_variable_scope(&chat_scope_lock_key(&chat_key)).await);

        let (header_meta, raw_messages) = self.load_chat_history(&chat_ref).await?;
        let target_message =
            require_message_at_index(&raw_messages, request.message_index, &chat_ref)?;
        let message_variables = request
            .base_message_vars
            .unwrap_or_else(|| extract_swipe_message_vars(target_message, Some(request.swipe_id)));

        // Fast-path idempotency lookup against the single authoritative SQLite guard table.
        // If a previous attempt committed SQLite but failed mid-auxiliary persistence, drain ONLY
        // the pending auxiliary outbox here (recovering any committed settings transition too)
        // without re-evaluating EJS (P1-R3-10, P1-R4-08).
        if let Some(existing_record) = self
            .chat_state_service
            .get_output_side_effect_record(&workspace_key, &idempotency_key)
            .await?
        {
            let drained = if let Some(pending_raw) = existing_record.pending_aux_json {
                self.drain_pending_output_aux(&workspace_key, &idempotency_key, &pending_raw)
                    .await?
            } else {
                DrainedOutputAux {
                    committed_scopes: Vec::new(),
                    settings_revision_transition: None,
                    global_variables: None,
                }
            };
            let existing_state = existing_record.state;
            return Ok(OutputSideEffectResultDto {
                applied: !drained.committed_scopes.is_empty(),
                idempotency_key,
                rendered_text: request.content,
                state_id: existing_state
                    .as_ref()
                    .filter(|s| !s.state_id.is_empty())
                    .map(|s| s.state_id.clone()),
                duration_ms: 0,
                mutations: Vec::new(),
                injects: Vec::new(),
                next_variables: existing_state.map(|s| s.variables).unwrap_or_default(),
                next_message_vars: message_variables,
                committed_scopes: drained.committed_scopes,
                next_global_variables: drained.global_variables,
                settings_revision_transition: drained.settings_revision_transition,
            });
        }

        // Resolve speaker stem & preset name BEFORE acquiring remaining variable locks in
        // canonical ascending order (`1_global < 2_character < 3_preset`) so NO variable is ever
        // read outside the shared read-modify-write lock (P1-R4-06).
        let speaker_lookup: Option<String> = match &chat_ref {
            AgentChatRef::Character { character_id, .. } => Some(
                request
                    .active_character_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(character_id.as_str())
                    .to_string(),
            ),
            AgentChatRef::Group { .. } => request
                .active_character_id
                .as_deref()
                .or(request.active_character_name.as_deref())
                .or_else(|| {
                    target_message
                        .get("original_avatar")
                        .and_then(Value::as_str)
                })
                .or_else(|| {
                    (!target_message
                        .get("is_user")
                        .and_then(Value::as_bool)
                        .unwrap_or(false))
                    .then(|| target_message.get("name").and_then(Value::as_str))
                    .flatten()
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
        };
        let mut pre_character_stem: Option<String> = match speaker_lookup.as_deref() {
            Some(lookup) => {
                // Propagate registry lookup errors fail-fast instead of swallowing them with
                // `.ok().flatten()` and locking the wrong character owner (P1-R8-05).
                resolve_registered_character_stem(self.character_repository.as_ref(), lookup)
                    .await?
                    .or_else(|| {
                        let s = lookup
                            .strip_suffix(".png")
                            .or_else(|| lookup.strip_suffix(".PNG"))
                            .unwrap_or(lookup);
                        (!s.is_empty()).then(|| s.to_string())
                    })
            }
            None => None,
        };
        let pre_preset_name = resolve_canonical_openai_preset_name(
            self.settings_repository.as_deref(),
            request.preset_name.as_deref(),
            None,
            false,
        )
        .await?;
        let mut aux_lock_keys = vec![global_scope_lock_key()];
        if let Some(ref stem) = pre_character_stem {
            aux_lock_keys.push(character_scope_lock_key(stem));
        }
        if let Some(ref preset) = pre_preset_name {
            aux_lock_keys.push(preset_scope_lock_key(preset));
        }
        let _aux_scope_guards = lock_host_variable_scopes(&aux_lock_keys).await;

        let base_state = match request.parent_state_id.as_deref() {
            Some(raw) if raw.trim().is_empty() => {
                // Explicit empty parent state means the turn compiled from a clean root state.
                tt_domain::models::chat_state::ChatStateVersion::empty_root(
                    &workspace_key,
                    chrono::Utc::now().timestamp_millis(),
                )
            }
            Some(raw) => {
                let parent_id = raw.trim();
                self.chat_state_service
                    .get_state(&workspace_key, parent_id)
                    .await?
                    .ok_or_else(|| {
                        ApplicationError::NotFound(format!(
                            "Parent branch state `{parent_id}` not found in workspace `{workspace_key}` for message index {}",
                            request.message_index
                        ))
                    })?
            }
            None => {
                // Strictly resolve parent state from messages preceding `message_index` so a
                // swipe/regenerate on `message_index` never inherits its own sibling's state.
                if let Some(prev_idx) = request.message_index.checked_sub(1) {
                    self.chat_state_service
                        .resolve_effective_state(
                            &workspace_key,
                            &raw_messages,
                            Some(prev_idx),
                            header_meta.as_ref(),
                        )
                        .await?
                } else {
                    self.chat_state_service
                        .resolve_effective_state(&workspace_key, &[], None, header_meta.as_ref())
                        .await?
                }
            }
        };

        // Load the character strictly using the already-locked `pre_character_stem` when available,
        // and verify the resolved character's storage stem matches the locked stem so writes NEVER
        // escape the held `2_character:{stem}` canonical mutex (P1-R8-05).
        let character = match pre_character_stem.as_deref() {
            Some(locked_stem) => {
                let loaded =
                    load_optional_character(self.character_repository.as_ref(), locked_stem)
                        .await?;
                if let Some(ref ch) = loaded {
                    let loaded_stem = ch
                        .avatar
                        .strip_suffix(".png")
                        .or_else(|| ch.avatar.strip_suffix(".PNG"))
                        .unwrap_or(&ch.avatar);
                    if !loaded_stem.is_empty() && loaded_stem != locked_stem {
                        return Err(ApplicationError::Conflict(format!(
                            "Locked character stem `{locked_stem}` diverged from loaded character `{loaded_stem}` during output side-effect commit"
                        )));
                    }
                }
                loaded
            }
            None => None,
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

        let character_variables = character
            .as_deref()
            .map(|c| extract_character_tavern_variables(c.data.extensions.as_map()))
            .unwrap_or_default();
        // Freeze the already-locked preset identity when loading preset variables so pre-lock
        // and load can NEVER resolve different presets (P1-R5-05).
        let (resolved_preset_name, preset_json, preset_variables, quick_replies_json) =
            match (&self.preset_repository, &pre_preset_name) {
                (Some(repo), Some(name)) => {
                    let (preset_json, preset_variables) =
                        load_preset_json_and_variables(repo.as_ref(), name).await?;
                    let qr = match &self.settings_repository {
                        Some(srepo) => load_quick_replies_index(srepo.as_ref()).await,
                        None => Value::Null,
                    };
                    (Some(name.clone()), preset_json, preset_variables, qr)
                }
                _ => {
                    let qr = match &self.settings_repository {
                        Some(srepo) => load_quick_replies_index(srepo.as_ref()).await,
                        None => Value::Null,
                    };
                    (pre_preset_name.clone(), Value::Null, Map::new(), qr)
                }
            };
        let character_stem = character
            .as_ref()
            .and_then(|c| c.avatar.strip_suffix(".png").map(ToOwned::to_owned))
            .or_else(|| pre_character_stem.take())
            .or_else(|| match &chat_ref {
                AgentChatRef::Character { character_id, .. } => Some(character_id.clone()),
                AgentChatRef::Group { .. } => None,
            });

        let macro_engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name,
            char_name,
            description: character.as_ref().map(|c| c.description.clone()),
            personality: character.as_ref().map(|c| c.personality.clone()),
            scenario: character.as_ref().map(|c| c.scenario.clone()),
            local_variables: base_state.variables.clone(),
            global_variables: global_variables.clone(),
            preset_variables: preset_variables.clone(),
            character_variables: character_variables.clone(),
            message_variables: message_variables.clone(),
            ..Default::default()
        });

        let session = self
            .begin_session(TemplateSessionInit {
                mode: TemplateEvalMode::Commit,
                character,
                chat_messages: raw_messages.clone(),
                active_world_books: active_books,
                global_variables,
                preset_variables,
                character_variables,
                local_variables: base_state.variables.clone(),
                message_variables: message_variables.clone(),
                evaluate_ejs: true,
                materialize_initial_into_local: is_empty_root,
                macro_engine,
                preset_json,
                quick_replies_json,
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
        let global_ops = finalized.global_variable_ops();
        let global_update =
            (!global_ops.is_empty()).then_some(GlobalVariablesUpdate::Patch(global_ops));

        let chat_key = chat_key.as_str();
        let msg_active_swipe = target_message
            .get("swipe_id")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        // Strictly match SQLite projection semantics (`state_projection.rs:153-158`): ONLY the
        // tail message's CURRENT active swipe is live `chat:<id>`. Newly appended swipes not yet
        // switched to active belong to `chat:<id>:floor:<idx>:<swipe>` (P1-R4-07).
        let is_live_tail_active_swipe =
            request.message_index + 1 == raw_messages.len() && request.swipe_id == msg_active_swipe;
        let chat_scope_key = if chat_key.is_empty() {
            String::new()
        } else if is_live_tail_active_swipe {
            format!("chat:{chat_key}")
        } else {
            format!(
                "chat:{chat_key}:floor:{}:{}",
                request.message_index, request.swipe_id
            )
        };
        let msg_scope_key = if chat_key.is_empty() {
            String::new()
        } else {
            format!(
                "message:{chat_key}:{}:{}",
                request.message_index, request.swipe_id
            )
        };

        let mut pending_aux = PendingOutputAuxVariables::default();
        if finalized.character_dirty
            && let Some(stem) = character_stem.as_deref()
        {
            let ops = finalized.scope_variable_ops("character");
            if !ops.is_empty() {
                pending_aux.character_ops = Some((stem.to_string(), ops));
            } else {
                pending_aux.character =
                    Some((stem.to_string(), finalized.character_variables.clone()));
            }
        }
        if finalized.preset_dirty
            && self.preset_repository.is_some()
            && let Some(preset_name) = resolved_preset_name.as_deref()
        {
            let ops = finalized.scope_variable_ops("preset");
            if !ops.is_empty() {
                pending_aux.preset_ops = Some((preset_name.to_string(), ops));
            } else {
                pending_aux.preset =
                    Some((preset_name.to_string(), finalized.preset_variables.clone()));
            }
        }
        let pending_aux_json = if pending_aux.has_character() || pending_aux.has_preset() {
            Some(serde_json::to_string(&pending_aux).map_err(|e| {
                ApplicationError::InternalError(format!(
                    "Failed to serialize pending auxiliary output variables: {e}"
                ))
            })?)
        } else {
            None
        };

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
                global_update,
                tt_ports::repositories::chat_state_repository::ChatStateBinding {
                    chat_ref,
                    message_index: request.message_index,
                    swipe_id: request.swipe_id,
                    message_variables: finalized
                        .message_dirty
                        .then_some(finalized.message_variables.clone()),
                    allow_append_next_swipe: true,
                    bind_chat_state_pointer: true,
                },
                pending_aux_json.clone(),
            )
            .await?
        {
            AtomicOutputSideEffectOutcome::Applied {
                state: committed,
                settings_revision_transition,
                global_variables,
                pending_aux_json: stored_pending_aux,
            } => {
                let mut committed_scopes = Vec::new();
                if !chat_scope_key.is_empty() {
                    let chat_rev = advance_host_scope_revision(&chat_scope_key);
                    committed_scopes.push(CommittedScopeUpdateDto {
                        scope: "chat".to_string(),
                        scope_key: chat_scope_key,
                        revision: chat_rev,
                        variables: committed.variables.clone(),
                        resolved_message_id: Some(request.message_index),
                        resolved_swipe_id: Some(request.swipe_id),
                    });
                    if finalized.message_dirty && !msg_scope_key.is_empty() {
                        let msg_rev = advance_host_scope_revision(&msg_scope_key);
                        committed_scopes.push(CommittedScopeUpdateDto {
                            scope: "message".to_string(),
                            scope_key: msg_scope_key,
                            revision: msg_rev,
                            variables: finalized.message_variables.clone(),
                            resolved_message_id: Some(request.message_index),
                            resolved_swipe_id: Some(request.swipe_id),
                        });
                    }
                }
                if let Some(ref globals) = global_variables {
                    let global_rev = advance_host_scope_revision("global");
                    committed_scopes.push(CommittedScopeUpdateDto {
                        scope: "global".to_string(),
                        scope_key: "global".to_string(),
                        revision: global_rev,
                        variables: globals.clone(),
                        resolved_message_id: None,
                        resolved_swipe_id: None,
                    });
                }

                // Drain auxiliary character/preset outbox using the SQLite-persisted enriched JSON
                // (preserving embedded `settingsRevisionTransition` + `globalVariables` even when
                // character succeeds and preset fails mid-drain, P1-R3-10, P1-R5-06).
                if let Some(pending_raw) = stored_pending_aux.as_deref() {
                    let drained = self
                        .drain_pending_output_aux_locked(
                            &workspace_key,
                            &idempotency_key,
                            pending_raw,
                            false,
                        )
                        .await?;
                    committed_scopes.extend(drained.committed_scopes);
                }

                Ok(OutputSideEffectResultDto {
                    applied: true,
                    idempotency_key,
                    rendered_text,
                    state_id: Some(committed.state_id),
                    duration_ms: finalized.duration_ms,
                    mutations: finalized.mutations,
                    injects: finalized.injects,
                    next_variables: committed.variables,
                    next_message_vars: finalized.message_variables,
                    committed_scopes,
                    next_global_variables: global_variables,
                    settings_revision_transition,
                })
            }
            AtomicOutputSideEffectOutcome::AlreadyApplied {
                existing_state,
                pending_aux_json,
            } => {
                let drained = if let Some(pending_raw) = pending_aux_json.as_deref() {
                    self.drain_pending_output_aux_locked(
                        &workspace_key,
                        &idempotency_key,
                        pending_raw,
                        true,
                    )
                    .await?
                } else {
                    DrainedOutputAux {
                        committed_scopes: Vec::new(),
                        settings_revision_transition: None,
                        global_variables: None,
                    }
                };
                let (state_id, next_variables) = match existing_state {
                    Some(st) => (
                        (!st.state_id.is_empty()).then_some(st.state_id),
                        st.variables,
                    ),
                    None => (None, Map::new()),
                };
                Ok(OutputSideEffectResultDto {
                    applied: !drained.committed_scopes.is_empty(),
                    idempotency_key,
                    rendered_text: request.content,
                    state_id,
                    duration_ms: 0,
                    mutations: Vec::new(),
                    injects: Vec::new(),
                    next_variables,
                    next_message_vars: message_variables,
                    committed_scopes: drained.committed_scopes,
                    next_global_variables: drained.global_variables,
                    settings_revision_transition: drained.settings_revision_transition,
                })
            }
        }
    }

    async fn drain_pending_output_aux(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
        pending_raw: &str,
    ) -> Result<DrainedOutputAux, ApplicationError> {
        let pending: PendingOutputAuxVariables =
            serde_json::from_str(pending_raw).map_err(|e| {
                ApplicationError::InternalError(format!("Corrupt pending_aux_json outbox: {e}"))
            })?;
        let mut lock_keys = Vec::new();
        if pending.has_global_recovery() {
            lock_keys.push(global_scope_lock_key());
        }
        if let Some(stem) = pending.character_stem() {
            lock_keys.push(character_scope_lock_key(stem));
        }
        if let Some(preset_name) = pending.preset_name() {
            lock_keys.push(preset_scope_lock_key(preset_name));
        }
        for (scope, target) in &pending.completed_scopes {
            match scope.as_str() {
                "character" => lock_keys.push(character_scope_lock_key(target)),
                "preset" => lock_keys.push(preset_scope_lock_key(target)),
                _ => {}
            }
        }
        let _guards = lock_host_variable_scopes(&lock_keys).await;
        self.drain_pending_output_aux_locked(workspace_key, idempotency_key, pending_raw, true)
            .await
    }

    async fn drain_pending_output_aux_locked(
        &self,
        workspace_key: &str,
        idempotency_key: &str,
        pending_raw: &str,
        include_stored_global: bool,
    ) -> Result<DrainedOutputAux, ApplicationError> {
        let mut pending: PendingOutputAuxVariables =
            serde_json::from_str(pending_raw).map_err(|e| {
                ApplicationError::InternalError(format!("Corrupt pending_aux_json outbox: {e}"))
            })?;
        let recovered_transition = pending.settings_revision_transition.clone();
        let need_global_recovery = include_stored_global && pending.has_global_recovery();
        let mut committed = Vec::new();
        let mut mutated_pending = false;

        // Load active pending outbox keys from SQLite so per-asset FIFO pruning NEVER evicts an
        // idempotency key that still has an unfinished outbox awaiting retry (P1-R8-06).
        let protected_pending_keys =
            if pending.character_ops.is_some() || pending.preset_ops.is_some() {
                self.chat_state_service
                    .list_pending_output_side_effect_keys()
                    .await?
            } else {
                std::collections::BTreeSet::new()
            };

        // 1. Drain Character scope with strict fallible ops replay + per-asset idempotency key
        // persisted in the same card write (prevents duplicate array deletion on retry AND aborts
        // on bounds violation, P1-R6-08, P1-R7-08, P1-R7-09, P1-R8-06).
        if pending.has_character() {
            let (stem, next_vars, applied_now) =
                if let Some((stem, ops)) = pending.character_ops.clone() {
                    let (vars, applied) = apply_character_tavern_variable_ops_idempotent(
                        self.character_repository.as_ref(),
                        &stem,
                        &ops,
                        idempotency_key,
                        &protected_pending_keys,
                    )
                    .await?;
                    (stem, vars, applied)
                } else {
                    let (stem, vars) = pending
                        .character
                        .clone()
                        .expect("character snapshot present");
                    persist_character_tavern_variables(
                        self.character_repository.as_ref(),
                        &stem,
                        &vars,
                    )
                    .await?;
                    (stem, vars, true)
                };
            let scope_key = format!("character:{stem}");
            let rev = if applied_now {
                advance_host_scope_revision(&scope_key)
            } else {
                current_host_scope_revision(&scope_key)
            };
            committed.push(CommittedScopeUpdateDto {
                scope: "character".to_string(),
                scope_key,
                revision: rev,
                variables: next_vars,
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
            if !pending
                .completed_scopes
                .iter()
                .any(|(s, t)| s == "character" && t == &stem)
            {
                pending
                    .completed_scopes
                    .push(("character".to_string(), stem));
            }
            pending.character_ops = None;
            pending.character = None;
            mutated_pending = true;
            if pending.has_preset() || need_global_recovery {
                let remaining = serde_json::to_string(&pending)
                    .map_err(|e| ApplicationError::InternalError(e.to_string()))?;
                self.chat_state_service
                    .update_output_side_effect_pending_aux(
                        workspace_key,
                        idempotency_key,
                        Some(remaining),
                    )
                    .await?;
            }
        }

        // 2. Drain Preset scope with strict fallible ops replay + per-asset idempotency key
        // persisted in the same preset write (P1-R6-08, P1-R7-08, P1-R7-09).
        if pending.has_preset() {
            let (preset_name, next_vars, applied_now) = if let Some((preset_name, ops)) =
                pending.preset_ops.clone()
            {
                if let Some(repo) = &self.preset_repository {
                    let (vars, applied) = apply_preset_tavern_variable_ops_idempotent(
                        repo.as_ref(),
                        &preset_name,
                        &ops,
                        idempotency_key,
                        &protected_pending_keys,
                    )
                    .await?;
                    (preset_name, vars, applied)
                } else {
                    (preset_name, Map::new(), false)
                }
            } else {
                let (preset_name, vars) = pending.preset.clone().expect("preset snapshot present");
                if let Some(repo) = &self.preset_repository {
                    persist_preset_tavern_variables(repo.as_ref(), &preset_name, &vars).await?;
                }
                (preset_name, vars, true)
            };
            let scope_key = format!("preset:{preset_name}");
            let rev = if applied_now {
                advance_host_scope_revision(&scope_key)
            } else {
                current_host_scope_revision(&scope_key)
            };
            committed.push(CommittedScopeUpdateDto {
                scope: "preset".to_string(),
                scope_key,
                revision: rev,
                variables: next_vars,
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
            if !pending
                .completed_scopes
                .iter()
                .any(|(s, t)| s == "preset" && t == &preset_name)
            {
                pending
                    .completed_scopes
                    .push(("preset".to_string(), preset_name));
            }
            pending.preset_ops = None;
            pending.preset = None;
            mutated_pending = true;
            if need_global_recovery {
                let remaining = serde_json::to_string(&pending)
                    .map_err(|e| ApplicationError::InternalError(e.to_string()))?;
                self.chat_state_service
                    .update_output_side_effect_pending_aux(
                        workspace_key,
                        idempotency_key,
                        Some(remaining),
                    )
                    .await?;
            }
        }

        // 3. Re-hydrate any scopes completed during an earlier partial attempt that failed before
        // returning to the caller (WITHOUT re-saving, P1-R7-07) so final `committedScopes` is complete.
        for (scope, target) in &pending.completed_scopes {
            let scope_key = format!("{scope}:{target}");
            if committed.iter().any(|c| c.scope_key == scope_key) {
                continue;
            }
            let vars = match scope.as_str() {
                "character" => load_optional_character(self.character_repository.as_ref(), target)
                    .await?
                    .map(|c| extract_character_tavern_variables(c.data.extensions.as_map()))
                    .unwrap_or_default(),
                "preset" => match &self.preset_repository {
                    Some(repo) => {
                        load_preset_json_and_variables(repo.as_ref(), target)
                            .await?
                            .1
                    }
                    None => Map::new(),
                },
                _ => continue,
            };
            committed.push(CommittedScopeUpdateDto {
                scope: scope.clone(),
                scope_key: scope_key.clone(),
                revision: current_host_scope_revision(&scope_key),
                variables: vars,
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
        }

        // 4. Recover authoritative globals + settings revision from ONE single `StoredUserSettings`
        // read (fail-fast, never `.ok()`) BEFORE clearing the outbox row (P1-R6-07).
        let mut effective_transition = None;
        let mut effective_globals = None;
        if need_global_recovery {
            let (authoritative_globals, latest_revision) = self
                .chat_state_service
                .get_global_variables_and_revision()
                .await?;
            let rev = current_host_scope_revision("global");
            committed.push(CommittedScopeUpdateDto {
                scope: "global".to_string(),
                scope_key: "global".to_string(),
                revision: rev,
                variables: authoritative_globals.clone(),
                resolved_message_id: None,
                resolved_swipe_id: None,
            });
            effective_globals = Some(authoritative_globals);
            effective_transition = recovered_transition.map(|tr| {
                tt_domain::models::settings::revision::SettingsRevisionTransition {
                    previous: tr.previous,
                    current: latest_revision,
                }
            });
        }

        // 5. Clear `pending_aux_json` ONLY AFTER all auxiliary writes, prior-scope re-hydration,
        // AND authoritative global recovery succeeded (P1-R6-07, P1-R7-07).
        if mutated_pending
            || need_global_recovery
            || !pending.completed_scopes.is_empty()
            || (!pending.has_character() && !pending.has_preset())
        {
            self.chat_state_service
                .update_output_side_effect_pending_aux(workspace_key, idempotency_key, None)
                .await?;
        }
        Ok(DrainedOutputAux {
            committed_scopes: committed,
            settings_revision_transition: effective_transition,
            global_variables: effective_globals,
        })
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

#[derive(Default)]
pub struct TemplateSessionInit {
    pub evaluate_ejs: bool,
    pub mode: TemplateEvalMode,
    pub character: Option<Arc<Character>>,
    pub chat_messages: Vec<Value>,
    pub active_world_books: Vec<String>,
    pub global_variables: Map<String, Value>,
    pub preset_variables: Map<String, Value>,
    pub character_variables: Map<String, Value>,
    pub local_variables: Map<String, Value>,
    pub message_variables: Map<String, Value>,
    pub materialize_initial_into_local: bool,
    pub macro_engine: MacroEngine,
    pub preset_json: Value,
    pub quick_replies_json: Value,
}

pub struct FinalizedTemplateSession {
    pub mode: TemplateEvalMode,
    pub global_variables: Map<String, Value>,
    pub preset_variables: Map<String, Value>,
    pub character_variables: Map<String, Value>,
    pub local_variables: Map<String, Value>,
    pub message_variables: Map<String, Value>,
    pub global_dirty: bool,
    pub preset_dirty: bool,
    pub character_dirty: bool,
    pub local_dirty: bool,
    pub message_dirty: bool,
    pub mutations: Vec<VariableMutationPreviewDto>,
    pub injects: Vec<TemplateInjectDirectiveDto>,
    pub errors: Vec<String>,
    pub duration_ms: u64,
    pub macro_engine: MacroEngine,
}

impl FinalizedTemplateSession {
    /// Extracts ordered patch operations for `scope` captured during this session so outbox
    /// retries replay only incremental mutations onto live authoritative state (P1-R6-08).
    pub fn scope_variable_ops(&self, scope: &str) -> Vec<GlobalVariableOp> {
        self.mutations
            .iter()
            .filter(|m| m.scope == scope)
            .map(|m| match &m.next_value {
                Some(value) => GlobalVariableOp::Set {
                    key: m.key.clone(),
                    value: value.clone(),
                },
                None => GlobalVariableOp::Delete { key: m.key.clone() },
            })
            .collect()
    }

    /// Extracts ordered global-variable patch operations captured during this session so
    /// SQLite can replay them transactionally against the latest persisted global map.
    pub fn global_variable_ops(&self) -> Vec<GlobalVariableOp> {
        self.scope_variable_ops("global")
    }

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
    segment_timeout: Duration,
    compile_timeout_budget: Duration,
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
    /// sharing the single variable overlay across all segments in this compilation.
    pub async fn evaluate_segment(
        &self,
        text: &str,
        source_label: &str,
        cancel: Option<watch::Receiver<bool>>,
    ) -> Result<String, ApplicationError> {
        self.evaluate_segment_in_book(text, source_label, None, cancel)
            .await
    }

    /// Evaluates one text segment while optionally binding `current_world_book` so single-argument
    /// `getwi('entry')` inside a WorldInfo entry inherits its owning book context first.
    pub async fn evaluate_segment_in_book(
        &self,
        text: &str,
        source_label: &str,
        current_world_book: Option<&str>,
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
                    self.compile_timeout_budget.as_millis()
                );
                self.record_error(err_msg.clone());
                return Err(ApplicationError::ValidationError(err_msg));
            }
            let timeout = remaining.min(self.segment_timeout);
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
                        current_world_book: current_world_book.map(ToOwned::to_owned),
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

    /// Returns a cloned snapshot of all preloaded WorldInfo entries (including disabled entries)
    /// ordered by `active_world_books` for 3-mode `@INJECT` and `[GENERATE:BEFORE/AFTER]` scanning.
    pub fn active_world_entries_snapshot(&self) -> Vec<(String, Vec<WorldEntry>)> {
        let guard = self
            .state
            .world_entries_by_book
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.state
            .active_world_books
            .iter()
            .filter_map(|book| {
                guard
                    .get(book)
                    .map(|entries| (book.clone(), entries.clone()))
            })
            .collect()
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
            preset_variables: std::mem::take(&mut guard.preset),
            character_variables: std::mem::take(&mut guard.character),
            local_variables: std::mem::take(&mut guard.local),
            message_variables: std::mem::take(&mut guard.message),
            global_dirty: guard.global_dirty,
            preset_dirty: guard.preset_dirty,
            character_dirty: guard.character_dirty,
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
    preset: Map<String, Value>,
    character: Map<String, Value>,
    local: Map<String, Value>,
    message: Map<String, Value>,
    cache: Map<String, Value>,
    initial: Map<String, Value>,
    global_dirty: bool,
    preset_dirty: bool,
    character_dirty: bool,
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
    preset_json: Value,
    quick_replies_json: Value,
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
            Some("preset") => "preset",
            Some("character") => "character",
            Some("message") => "message",
            Some("cache") => "cache",
            Some("initial") => "initial",
            _ => "local",
        }
    }

    fn sync_macro_vars_from_overlay(overlay: &mut TransactionOverlay) {
        let local = overlay.local.clone();
        let global = overlay.global.clone();
        let preset = overlay.preset.clone();
        let character = overlay.character.clone();
        let message = overlay.message.clone();
        overlay.macro_engine.replace_scope_variables("local", local);
        overlay
            .macro_engine
            .replace_scope_variables("global", global);
        overlay
            .macro_engine
            .replace_scope_variables("preset", preset);
        overlay
            .macro_engine
            .replace_scope_variables("character", character);
        overlay
            .macro_engine
            .replace_scope_variables("message", message);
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
            "preset" => &guard.preset,
            "character" => &guard.character,
            "message" => &guard.message,
            "cache" => &guard.cache,
            "initial" => &guard.initial,
            _ => &guard.local,
        };
        Ok(get_path_value(target, key).cloned())
    }

    fn get_all_vars(&self, scope: Option<&str>) -> Result<Map<String, Value>, DomainError> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let target = match Self::normalize_scope(scope) {
            "global" => &guard.global,
            "preset" => &guard.preset,
            "character" => &guard.character,
            "message" => &guard.message,
            "cache" => &guard.cache,
            "initial" => &guard.initial,
            _ => &guard.local,
        };
        Ok(target.clone())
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
            "preset" => "preset",
            "character" => "character",
            "message" => "message",
            "cache" => "cache",
            "initial" | "local" => "local",
            _ => "local",
        };
        let previous = match effective_scope {
            "global" => get_path_value(&guard.global, key).cloned(),
            "preset" => get_path_value(&guard.preset, key).cloned(),
            "character" => get_path_value(&guard.character, key).cloned(),
            "message" => get_path_value(&guard.message, key).cloned(),
            "cache" => get_path_value(&guard.cache, key).cloned(),
            _ => get_path_value(&guard.local, key).cloned(),
        };
        match effective_scope {
            "global" => {
                try_set_dot_path_value(&mut guard.global, key, value.clone())?;
                validate_variable_payload_size(&guard.global)?;
                guard.global_dirty = true;
            }
            "preset" => {
                try_set_dot_path_value(&mut guard.preset, key, value.clone())?;
                validate_variable_payload_size(&guard.preset)?;
                guard.preset_dirty = true;
            }
            "character" => {
                try_set_dot_path_value(&mut guard.character, key, value.clone())?;
                validate_variable_payload_size(&guard.character)?;
                guard.character_dirty = true;
            }
            "message" => {
                try_set_dot_path_value(&mut guard.message, key, value.clone())?;
                validate_variable_payload_size(&guard.message)?;
                guard.message_dirty = true;
            }
            "cache" => {
                try_set_dot_path_value(&mut guard.cache, key, value.clone())?;
                validate_variable_payload_size(&guard.cache)?;
            }
            _ => {
                try_set_dot_path_value(&mut guard.local, key, value.clone())?;
                validate_variable_payload_size(&guard.local)?;
                guard.local_dirty = true;
            }
        }
        if effective_scope != "cache" {
            Self::sync_macro_vars_from_overlay(&mut guard);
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
            "preset" => "preset",
            "character" => "character",
            "message" => "message",
            "cache" => "cache",
            _ => "local",
        };
        let removed = match effective_scope {
            "global" => {
                let prev = delete_path_value(&mut guard.global, key);
                if prev.is_some() {
                    guard.global_dirty = true;
                }
                prev
            }
            "preset" => {
                let prev = delete_path_value(&mut guard.preset, key);
                if prev.is_some() {
                    guard.preset_dirty = true;
                }
                prev
            }
            "character" => {
                let prev = delete_path_value(&mut guard.character, key);
                if prev.is_some() {
                    guard.character_dirty = true;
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
                }
                prev
            }
        };
        if let Some(prev) = removed {
            if effective_scope != "cache" {
                Self::sync_macro_vars_from_overlay(&mut guard);
            }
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
        Ok(self
            .get_wi_resolved(book_name, key_or_comment, false, "")?
            .map(|hit| Value::String(hit.content)))
    }

    fn get_wi_resolved(
        &self,
        book_name: Option<&str>,
        key_or_comment: &str,
        is_regex: bool,
        regex_flags: &str,
    ) -> Result<Option<WorldInfoLookupResult>, DomainError> {
        let needle = key_or_comment.trim();
        if needle.is_empty() {
            return Ok(None);
        }
        let target_books: Vec<String> = match book_name.filter(|s| !s.trim().is_empty()) {
            Some(book) => vec![book.to_string()],
            None => self.active_world_books.clone(),
        };

        for book in target_books {
            let entries = self.load_book_entries(&book)?;
            if let Some(found) = entries
                .iter()
                .find(|entry| match_world_entry_by_query(entry, needle, is_regex, regex_flags))
            {
                return Ok(Some(WorldInfoLookupResult {
                    book_name: found.book_name.clone(),
                    content: found.content.clone(),
                }));
            }
        }
        Ok(None)
    }

    fn get_preset(&self, field: Option<&str>) -> Result<Value, DomainError> {
        let Some(field) = field.filter(|s| !s.trim().is_empty()) else {
            return Ok(self.preset_json.clone());
        };
        if let Some(obj) = self.preset_json.as_object()
            && let Some(found) = get_path_value(obj, field)
        {
            return Ok(found.clone());
        }
        Ok(Value::Null)
    }

    fn get_qr(&self, set_name: Option<&str>, label: Option<&str>) -> Result<Value, DomainError> {
        let Some(root) = self.quick_replies_json.as_object() else {
            return Ok(Value::Null);
        };
        let Some(set_name) = set_name.filter(|s| !s.trim().is_empty()) else {
            return Ok(self.quick_replies_json.clone());
        };
        let Some(set_val) = root.get(set_name) else {
            return Ok(Value::Null);
        };
        let Some(label) = label.filter(|s| !s.trim().is_empty()) else {
            return Ok(set_val.clone());
        };
        if let Some(arr) = set_val.get("qrList").and_then(Value::as_array)
            && let Some(hit) = arr
                .iter()
                .find(|item| item.get("label").and_then(Value::as_str) == Some(label))
        {
            return Ok(hit.clone());
        }
        if let Some(arr) = set_val.as_array()
            && let Some(hit) = arr
                .iter()
                .find(|item| item.get("label").and_then(Value::as_str) == Some(label))
        {
            return Ok(hit.clone());
        }
        Ok(Value::Null)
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

/// Computes the deterministic output idempotency key for a message/swipe commit,
/// scoped by the concrete chat target so characters sharing the same `integrity`
/// never collide on `(workspace_key, idempotency_key)`.
pub fn compute_output_idempotency_key(
    chat_ref: &AgentChatRef,
    stable_chat_id: &str,
    message_index: usize,
    swipe_id: usize,
    content: &str,
) -> String {
    let target_tag = match chat_ref {
        AgentChatRef::Character {
            character_id,
            file_name,
        } => sha256_hex(&serde_json::json!(["character", character_id, file_name]).to_string()),
        AgentChatRef::Group { chat_id } => {
            sha256_hex(&serde_json::json!(["group", chat_id]).to_string())
        }
    };
    format!(
        "{}:{stable_chat_id}:{message_index}:{swipe_id}:{}",
        &target_tag[..16],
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

/// Validates and resolves an untrusted character identifier (storage stem, `<stem>.png`, or
/// unique registered display name) strictly against the registered characters repository.
/// Rejects path separators, `..`, and control characters to prevent directory traversal.
pub(crate) async fn resolve_registered_character_stem(
    character_repository: &dyn CharacterRepository,
    raw: &str,
) -> Result<Option<String>, ApplicationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.chars().any(char::is_control)
    {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid character identifier: `{trimmed}`"
        )));
    }
    let candidate_stem = trimmed
        .strip_suffix(".png")
        .or_else(|| trimmed.strip_suffix(".PNG"))
        .unwrap_or(trimmed);
    if candidate_stem.is_empty()
        || candidate_stem == "."
        || candidate_stem == ".."
        || !tt_contracts::client_asset_paths::validate_path_segment(candidate_stem)
    {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid character storage segment: `{trimmed}`"
        )));
    }

    let avatars = character_repository.list_avatar_filenames().await?;
    let expected_png = format!("{candidate_stem}.png");
    if let Some(exact) = avatars
        .iter()
        .find(|avatar| avatar.as_str() == expected_png.as_str())
    {
        return Ok(Some(
            exact
                .strip_suffix(".png")
                .or_else(|| exact.strip_suffix(".PNG"))
                .unwrap_or(exact)
                .to_string(),
        ));
    }

    // Fallback: match by unique registered display name so callers passing `name2` still resolve
    // cleanly without risking cross-character miswrites on duplicate display names.
    let all = character_repository.find_all(true).await?;
    let mut matches: Vec<String> = all
        .into_iter()
        .filter(|ch| ch.name == trimmed)
        .filter_map(|ch| {
            let stem = ch
                .avatar
                .strip_suffix(".png")
                .or_else(|| ch.avatar.strip_suffix(".PNG"))
                .unwrap_or(&ch.avatar);
            (!stem.is_empty()).then(|| stem.to_string())
        })
        .collect();
    if matches.len() == 1 {
        return Ok(matches.pop());
    }
    if matches.len() > 1 {
        return Err(ApplicationError::ValidationError(format!(
            "Character display name `{trimmed}` is ambiguous across {} characters; pass stable avatar/characterId instead",
            matches.len()
        )));
    }
    Ok(None)
}

pub(crate) async fn load_optional_character(
    character_repository: &dyn CharacterRepository,
    name: &str,
) -> Result<Option<Arc<Character>>, ApplicationError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.chars().any(char::is_control)
    {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid character identifier: `{trimmed}`"
        )));
    }
    let candidate_stem = trimmed
        .strip_suffix(".png")
        .or_else(|| trimmed.strip_suffix(".PNG"))
        .unwrap_or(trimmed);
    if candidate_stem.is_empty()
        || candidate_stem == "."
        || candidate_stem == ".."
        || !tt_contracts::client_asset_paths::validate_path_segment(candidate_stem)
    {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid character storage segment: `{trimmed}`"
        )));
    }
    match character_repository
        .find_shared_by_name(candidate_stem)
        .await
    {
        Ok(ch) => return Ok(Some(ch)),
        Err(DomainError::NotFound(_)) => {}
        Err(err) => {
            return Err(ApplicationError::from(map_domain_error_with_locator(
                "character",
                candidate_stem,
                err,
            )));
        }
    }
    let Some(stem) = resolve_registered_character_stem(character_repository, trimmed).await? else {
        return Ok(None);
    };
    match character_repository.find_shared_by_name(&stem).await {
        Ok(ch) => Ok(Some(ch)),
        Err(DomainError::NotFound(_)) => Ok(None),
        Err(err) => Err(ApplicationError::from(map_domain_error_with_locator(
            "character",
            &stem,
            err,
        ))),
    }
}

/// Loads authoritative QuickReply sets from SQLite (`quick_replies` table) indexed by set name
/// so `getqr(setName, label)` resolves real `qrList` entries rather than `quickReplyV2` settings.
pub(crate) async fn load_quick_replies_index(
    settings_repository: &dyn SettingsRepository,
) -> Value {
    let Ok(raw_sets) = settings_repository.get_quick_reply_presets().await else {
        return Value::Null;
    };
    let mut map = Map::new();
    for raw in raw_sets {
        let Ok(val) = serde_json::from_str::<Value>(raw.get()) else {
            continue;
        };
        if let Some(name) = val
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            map.insert(name.to_string(), val);
        }
    }
    Value::Object(map)
}

pub(crate) async fn load_preset_json_and_variables(
    preset_repository: &dyn PresetRepository,
    preset_name: &str,
) -> Result<(Value, Map<String, Value>), ApplicationError> {
    let doc = match preset_repository
        .get_preset(preset_name, &PresetType::OpenAI)
        .await?
    {
        Some(doc) => Some(doc),
        None => {
            preset_repository
                .get_default_preset(preset_name, &PresetType::OpenAI)
                .await?
        }
    };
    let Some(doc) = doc else {
        return Ok((Value::Null, Map::new()));
    };
    let raw: Value = serde_json::from_slice(&doc.to_vec()).map_err(|err| {
        ApplicationError::InternalError(format!("Invalid preset `{preset_name}` JSON: {err}"))
    })?;
    let vars = raw
        .as_object()
        .map(extract_preset_tavern_variables)
        .unwrap_or_default();
    Ok((raw, vars))
}

const MAX_APPLIED_OUTPUT_KEYS_PER_ASSET: usize = 64;

fn record_applied_output_key(
    keys: &mut Vec<String>,
    idempotency_key: &str,
    protected_pending_keys: &std::collections::BTreeSet<String>,
) {
    if !keys.iter().any(|k| k == idempotency_key) {
        keys.push(idempotency_key.to_string());
    }
    // Prune oldest completed keys down to `MAX_APPLIED_OUTPUT_KEYS_PER_ASSET`, but NEVER evict
    // an idempotency key that still has an unfinished outbox (`pending_aux_json IS NOT NULL`) in
    // SQLite (or the currently executing key), preventing duplicate non-idempotent replay after
    // 64+ intervening operations on the same character or preset (P1-R8-06).
    let mut excess = keys.len().saturating_sub(MAX_APPLIED_OUTPUT_KEYS_PER_ASSET);
    if excess > 0 {
        keys.retain(|k| {
            if excess == 0 || k == idempotency_key || protected_pending_keys.contains(k) {
                true
            } else {
                excess -= 1;
                false
            }
        });
    }
}

/// Atomically applies incremental character variable ops with strict fallible bounds checking AND
/// per-asset idempotency key deduplication stored inside `data.extensions.tauritavern.appliedOutputKeys`
/// in the exact same card write (prevents duplicate array deletion on retry after outbox update
/// failure, P1-R7-08, P1-R7-09, P1-R8-06).
async fn apply_character_tavern_variable_ops_idempotent(
    character_repository: &dyn CharacterRepository,
    character_stem: &str,
    ops: &[GlobalVariableOp],
    idempotency_key: &str,
    protected_pending_keys: &std::collections::BTreeSet<String>,
) -> Result<(Map<String, Value>, bool), ApplicationError> {
    let raw_card = character_repository
        .read_character_card_json(character_stem)
        .await?;
    let mut doc = JsonDocument::parse(raw_card.as_bytes()).map_err(|err| {
        ApplicationError::InternalError(format!(
            "Failed to parse character card `{character_stem}`: {err}"
        ))
    })?;
    let mut applied_keys: Vec<String> = doc
        .get::<Vec<String>>(&["data", "extensions", "tauritavern", "appliedOutputKeys"])
        .ok()
        .flatten()
        .unwrap_or_default();
    let existing_th = doc
        .get::<Value>(&["data", "extensions", "tavern_helper"])
        .ok()
        .flatten();
    let mut section = existing_th
        .as_ref()
        .and_then(tavern_helper_value_to_map)
        .unwrap_or_default();
    let mut variables: Map<String, Value> = section
        .get("variables")
        .or_else(|| section.get("variales"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if applied_keys.iter().any(|k| k == idempotency_key) {
        return Ok((variables, false));
    }
    tt_domain::models::settings::revision::try_apply_global_variable_ops(&mut variables, ops)?;
    validate_variable_payload_size(&variables)?;
    record_applied_output_key(&mut applied_keys, idempotency_key, protected_pending_keys);
    section.remove("variales");
    section.insert("variables".to_string(), Value::Object(variables.clone()));
    doc.object_entry(&["data", "extensions"])
        .map_err(|err| {
            ApplicationError::InternalError(format!(
                "Failed to update character extensions object: {err}"
            ))
        })?
        .set("tavern_helper", &Value::Object(section));
    doc.object_entry(&["data", "extensions", "tauritavern"])
        .map_err(|err| {
            ApplicationError::InternalError(format!(
                "Failed to update character tauritavern extensions object: {err}"
            ))
        })?
        .set(
            "appliedOutputKeys",
            &Value::Array(applied_keys.into_iter().map(Value::String).collect()),
        );
    character_repository
        .write_character_card_json(character_stem, &doc.to_string(), None, None)
        .await?;
    Ok((variables, true))
}

/// Atomically applies incremental preset variable ops with strict fallible bounds checking AND
/// per-asset idempotency key deduplication stored inside `extensions.tauritavern.appliedOutputKeys`
/// in the exact same preset write (P1-R7-08, P1-R7-09, P1-R8-06).
async fn apply_preset_tavern_variable_ops_idempotent(
    preset_repository: &dyn PresetRepository,
    preset_name: &str,
    ops: &[GlobalVariableOp],
    idempotency_key: &str,
    protected_pending_keys: &std::collections::BTreeSet<String>,
) -> Result<(Map<String, Value>, bool), ApplicationError> {
    let mut doc = match preset_repository
        .get_preset(preset_name, &PresetType::OpenAI)
        .await?
    {
        Some(doc) => doc,
        None => preset_repository
            .get_default_preset(preset_name, &PresetType::OpenAI)
            .await?
            .ok_or_else(|| {
                ApplicationError::NotFound(format!("Preset `{preset_name}` not found"))
            })?,
    };
    let mut applied_keys: Vec<String> = doc
        .get::<Vec<String>>(&["extensions", "tauritavern", "appliedOutputKeys"])
        .ok()
        .flatten()
        .unwrap_or_default();
    let existing_th = doc
        .get::<Value>(&["extensions", "tavern_helper"])
        .ok()
        .flatten();
    let mut section = existing_th
        .as_ref()
        .and_then(tavern_helper_value_to_map)
        .unwrap_or_default();
    let mut variables: Map<String, Value> = section
        .get("variables")
        .or_else(|| section.get("variales"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if applied_keys.iter().any(|k| k == idempotency_key) {
        return Ok((variables, false));
    }
    tt_domain::models::settings::revision::try_apply_global_variable_ops(&mut variables, ops)?;
    validate_variable_payload_size(&variables)?;
    record_applied_output_key(&mut applied_keys, idempotency_key, protected_pending_keys);
    section.remove("variales");
    section.insert("variables".to_string(), Value::Object(variables.clone()));
    doc.object_entry(&["extensions"])
        .map_err(|err| {
            ApplicationError::InternalError(format!("Invalid preset extensions object: {err}"))
        })?
        .set("tavern_helper", &Value::Object(section));
    doc.object_entry(&["extensions", "tauritavern"])
        .map_err(|err| {
            ApplicationError::InternalError(format!(
                "Invalid preset tauritavern extensions object: {err}"
            ))
        })?
        .set(
            "appliedOutputKeys",
            &Value::Array(applied_keys.into_iter().map(Value::String).collect()),
        );
    preset_repository
        .save_preset(preset_name, &PresetType::OpenAI, doc)
        .await?;
    Ok((variables, true))
}

pub(crate) async fn persist_character_tavern_variables(
    character_repository: &dyn CharacterRepository,
    character_stem: &str,
    variables: &Map<String, Value>,
) -> Result<(), ApplicationError> {
    validate_variable_payload_size(variables)?;
    let raw_card = character_repository
        .read_character_card_json(character_stem)
        .await?;
    let mut doc = JsonDocument::parse(raw_card.as_bytes()).map_err(|err| {
        ApplicationError::InternalError(format!(
            "Failed to parse character card `{character_stem}`: {err}"
        ))
    })?;
    let existing_th = doc
        .get::<Value>(&["data", "extensions", "tavern_helper"])
        .ok()
        .flatten();
    let mut section = existing_th
        .as_ref()
        .and_then(tavern_helper_value_to_map)
        .unwrap_or_default();
    section.remove("variales");
    section.insert("variables".to_string(), Value::Object(variables.clone()));
    doc.object_entry(&["data", "extensions"])
        .map_err(|err| {
            ApplicationError::InternalError(format!(
                "Failed to update character extensions object: {err}"
            ))
        })?
        .set("tavern_helper", &Value::Object(section));
    character_repository
        .write_character_card_json(character_stem, &doc.to_string(), None, None)
        .await?;
    Ok(())
}

pub(crate) async fn persist_preset_tavern_variables(
    preset_repository: &dyn PresetRepository,
    preset_name: &str,
    variables: &Map<String, Value>,
) -> Result<(), ApplicationError> {
    validate_variable_payload_size(variables)?;
    let mut doc = match preset_repository
        .get_preset(preset_name, &PresetType::OpenAI)
        .await?
    {
        Some(doc) => doc,
        None => preset_repository
            .get_default_preset(preset_name, &PresetType::OpenAI)
            .await?
            .ok_or_else(|| {
                ApplicationError::NotFound(format!("Preset `{preset_name}` not found"))
            })?,
    };
    let existing_th = doc
        .get::<Value>(&["extensions", "tavern_helper"])
        .ok()
        .flatten();
    let mut section = existing_th
        .as_ref()
        .and_then(tavern_helper_value_to_map)
        .unwrap_or_default();
    section.remove("variales");
    section.insert("variables".to_string(), Value::Object(variables.clone()));
    doc.object_entry(&["extensions"])
        .map_err(|err| {
            ApplicationError::InternalError(format!("Invalid preset extensions object: {err}"))
        })?
        .set("tavern_helper", &Value::Object(section));
    preset_repository
        .save_preset(preset_name, &PresetType::OpenAI, doc)
        .await?;
    Ok(())
}
