mod loaders;
mod output_side_effects;
mod persistence;
mod scope_coordinator;
mod session_executor;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use tt_contracts::prompt_template::{
    PromptTemplatePreviewRequestDto, PromptTemplatePreviewResponseDto, TemplateEvalMode,
};
use tt_domain::macro_engine::{MacroCompileInputs, MacroEngine};
use tt_domain::models::chat_state::extract_message_vars;
use tt_domain::models::tavern_helper::extract_character_tavern_variables;
use tt_domain::models::world_info::WorldEntry;
use tt_ports::prompt_template::PromptTemplateEvaluator;
use tt_ports::repositories::character_repository::CharacterRepository;
use tt_ports::repositories::chat_repository::ChatRepository;
use tt_ports::repositories::group_chat_repository::GroupChatRepository;
use tt_ports::repositories::preset_repository::PresetRepository;
use tt_ports::repositories::settings_repository::SettingsRepository;
use tt_ports::repositories::world_info_repository::WorldInfoRepository;

use crate::errors::ApplicationError;
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use crate::services::chat_payload_loader::require_message_at_index;
use crate::services::chat_state_service::ChatStateService;

use loaders::load_world_book_entries;
use session_executor::{
    TemplateTransactionState, TransactionOverlay, build_optional_chat_ref,
    extract_initial_variables,
};

pub use output_side_effects::compute_output_idempotency_key;
pub use scope_coordinator::{
    HostVariableScopeCoordinator, character_scope_lock_key, chat_locator_lock_key,
    chat_scope_lock_key, extension_scope_lock_key, global_scope_lock_key, preset_scope_lock_key,
    resolve_authoritative_chat_scope_key, resolve_canonical_openai_preset_name,
    resolve_registered_character_stem, script_scope_lock_key,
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
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tt_domain::macro_engine::MAX_EXPANDED_TEXT_BYTES;
    use tt_domain::models::character::Character;

    use super::*;
    use crate::services::tavern_helper_service::NoopDeps;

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
}
