use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Map, Value};

use crate::errors::ApplicationError;
use crate::services::agent_identity::workspace_id_for_stable_chat_id;
use crate::services::llm_connection_service::extract_connection_routing_fields;
use crate::services::prompt_template_service::{TemplateSession, TemplateSessionCheckpoint};
use crate::services::regex_service::RegexService;
use crate::services::world_compiler_service::{
    BriefTokenCount, ChatCompletionCompilerLlmClient, PendingTurnMemoryCommit,
    PlannedWorldContextRequest, TurnSessionContext, WorldCompilerLlmClient, WorldCompilerService,
    WorldEntryRuntimeEvaluator, parse_world_compiler_local_embedding_model, sanitize_text_for_log,
};
use crate::services::world_info_engine_service::{
    WorldInfoActivationRequest, WorldInfoActivationResult, WorldInfoActivationSession,
    WorldInfoRenderContext,
};
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::observability::{
    ProvenancePieceDto, ProvenanceSegmentKind, ProvenanceSourceKind,
};
use tt_domain::macro_engine::MAX_EXPANDED_TEXT_BYTES;
use tt_domain::models::agent::{
    AgentChatRef, AgentModelContentPart, AgentModelMessage, AgentModelRole,
};
use tt_domain::models::character::Character;
use tt_domain::models::chat_completion_source::ChatCompletionSource;
use tt_domain::models::chat_state::ChatStateVersion;
use tt_domain::models::regex_script::{RegexExecutionOptions, RegexPlacement, RegexScript};
use tt_domain::models::settings::{
    WorldCompilerApi, WorldCompilerEmbeddingSource, WorldCompilerSettings,
};
use tt_domain::models::world_info::inject::{
    InjectTargetMessage, WorldInfoInjectRole, WorldInfoInjectSpec, collect_world_info_injects,
    resolve_world_info_inject_index,
};
use tt_domain::models::world_info::matcher::{GreenLightConfig, GreenLightScanContext};
use tt_domain::models::world_info::{WorldBookScope, WorldEntry, WorldInfoInsertionStrategy};
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;
use tt_ports::repositories::world_info_repository::WorldEntryHeader;

use super::ContextCompilerService;
use super::history_budget::{
    compute_joint_world_info_available_tokens, recompute_segment_token_totals,
};
use super::messages::message_plain_text;
use super::preset::resolve_connection_model_id;
use super::types::{
    CompileChatContextInput, ContextLimits, DEFAULT_WI_BUDGET_PCT, DEFAULT_WI_HARD_TOKEN_CAP,
    PromptAssemblyState, ResolvedCardFields, WorldInfoCompilerMode,
};
use tt_domain::json_document::JsonDocument;

pub(super) struct PendingCompilerPlanCommit {
    pub(super) admitted_entry_keys: Vec<(String, i64)>,
    pub(super) brief_tokens: usize,
    pub(super) effective_wi_budget: usize,
    pub(super) diagnostics: Vec<String>,
    pub(super) pending_turn_memory: Option<(Arc<WorldCompilerService>, PendingTurnMemoryCommit)>,
}

impl PendingCompilerPlanCommit {
    pub(super) fn commit(mut self, world_info_session: &mut WorldInfoActivationSession) {
        if let Some((world_compiler, pending_memory)) = self.pending_turn_memory.take() {
            let committed = world_compiler.commit_turn_memory(pending_memory);
            if !committed {
                self.diagnostics.push(
                    "world_compiler: turn_memory stale_concurrent_commit_rejected".to_string(),
                );
            }
        }
        world_info_session.record_compiler_plan_result(
            &self.admitted_entry_keys,
            self.brief_tokens,
            self.effective_wi_budget,
            self.diagnostics,
        );
    }

    pub(super) fn commit_reclaimed(
        mut self,
        world_info_session: &mut WorldInfoActivationSession,
        reclaimed_tokens: usize,
        rolled_back_ejs: bool,
    ) {
        // Drop deferred cross-turn memory without committing so reclaimed briefs never pollute
        // subsequent turns.
        let skipped_memory = self.pending_turn_memory.take().is_some();
        self.diagnostics.push(format!(
            "world_compiler: reclaimed scene_brief ({reclaimed_tokens} tokens) during budget enforcement to protect latest turn (admitted_entries_dropped={}, ejs_rolled_back={rolled_back_ejs}, turn_memory_reclaimed_skipped={skipped_memory})",
            self.admitted_entry_keys.len()
        ));
        world_info_session.record_compiler_plan_result(
            &[],
            0,
            self.effective_wi_budget,
            self.diagnostics,
        );
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct WorldInfoInjectOutcome {
    pub(super) executed_refs: HashSet<String>,
    pub(super) injected_enabled_generate_entries: Vec<(String, i64)>,
}

pub(crate) struct WorldCompilerRuntimePlan {
    pub(crate) compiler_mode: WorldInfoCompilerMode,
    pub(crate) effective_read_only_preview: bool,
    pub(crate) scoped_books: Vec<(WorldBookScope, String)>,
    pub(crate) chat_history: Vec<(String, String)>,
    pub(crate) user_input: String,
    pub(crate) active_anchors: Vec<String>,
    pub(crate) forced_refs: HashSet<(String, String)>,
    pub(crate) green_light_config: GreenLightConfig,
    pub(crate) scan_context: GreenLightScanContext,
    pub(crate) budget_pct: f64,
    pub(crate) hard_token_cap: usize,
    pub(crate) tool_token_overhead: usize,
    pub(crate) resolved_generation_model: Option<String>,
    pub(crate) explicit_connection_ref: Option<String>,
    pub(crate) connection_routing_override: Option<Map<String, Value>>,
    pub(crate) preloaded_headers: Option<Arc<Vec<WorldEntryHeader>>>,
    pub(crate) local_embedding_model: LocalEmbeddingModel,
    pub(crate) embedding_source: WorldCompilerEmbeddingSource,
    pub(crate) auto_vector_index_enabled: bool,
    pub(crate) vector_top_k: usize,
    pub(crate) vector_min_score: f32,
    pub(crate) adaptive_retrieval_agent_enabled: bool,
    pub(crate) agent_max_steps: usize,
    pub(crate) agent_max_total_tokens: usize,
    pub(crate) agent_timeout_ms: u64,
    pub(crate) agent_model_override: Option<String>,
    pub(crate) api: Option<WorldCompilerApi>,
    pub(crate) offline_llm_compile_enabled: bool,
    pub(crate) session_context: Option<TurnSessionContext>,
    pub(crate) turn_memory_ticket: Option<u64>,
}

struct TemplateSessionRuntimeEvaluator<'a> {
    context_compiler: &'a ContextCompilerService,
    tokenizer_model: String,
    template_session: &'a TemplateSession,
    regex_service: &'a RegexService,
    regex_scripts: &'a [RegexScript],
    checkpoints: Mutex<Vec<TemplateSessionCheckpoint>>,
}

#[async_trait]
impl WorldEntryRuntimeEvaluator for TemplateSessionRuntimeEvaluator<'_> {
    fn supports_dynamic_ejs(&self) -> bool {
        self.template_session.evaluate_ejs_enabled()
    }

    fn begin_transaction(&self) -> usize {
        let mut guard = self
            .checkpoints
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let id = guard.len();
        guard.push(self.template_session.checkpoint());
        id
    }

    fn rollback_transaction(&self, checkpoint_id: usize) {
        let checkpoint = {
            let mut guard = self
                .checkpoints
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(cp) = guard.get(checkpoint_id).cloned() else {
                return;
            };
            // Keep `checkpoint_id` reusable across multiple convergence replay iterations while
            // discarding any deeper nested checkpoints captured after it.
            guard.truncate(checkpoint_id + 1);
            cp
        };
        self.template_session.rollback(checkpoint);
    }

    async fn evaluate_entry(&self, entry: &WorldEntry) -> Result<String, ApplicationError> {
        let checkpoint = self.template_session.checkpoint();
        let evaluated = match self
            .template_session
            .evaluate_segment_in_book(
                &entry.content,
                &format!("world_compiler_ejs:{}", entry.canonical_ref()),
                Some(&entry.book_name),
                None,
            )
            .await
        {
            Ok(text) => text,
            Err(err) => {
                self.template_session.rollback(checkpoint);
                return Err(err);
            }
        };
        if evaluated.trim().is_empty() {
            self.template_session.rollback(checkpoint);
            return Ok(String::new());
        }
        Ok(evaluated)
    }

    async fn finalize_unit_text(
        &self,
        text: &str,
        already_macro_expanded: bool,
    ) -> Result<String, ApplicationError> {
        let wi_macros = self.template_session.macro_engine_snapshot();
        let expanded: std::borrow::Cow<'_, str> = if already_macro_expanded {
            std::borrow::Cow::Borrowed(text)
        } else {
            wi_macros
                .render(text, MAX_EXPANDED_TEXT_BYTES)
                .unwrap_or(std::borrow::Cow::Borrowed(text))
        };
        self.regex_service.apply_scripts(
            self.regex_scripts,
            expanded.as_ref(),
            RegexExecutionOptions {
                placement: Some(RegexPlacement::WorldInfo),
                is_markdown: false,
                is_prompt: true,
                is_edit: false,
                depth: None,
            },
            Some(&wi_macros),
        )
    }

    async fn count_final_brief_tokens(&self, rendered_brief: &str) -> Option<BriefTokenCount> {
        let (tokens, used_fallback) = self
            .context_compiler
            .count_tokens_detailed(&self.tokenizer_model, rendered_brief)
            .await;
        Some(if used_fallback {
            BriefTokenCount::EstimatedFallback(tokens)
        } else {
            BriefTokenCount::Exact(tokens)
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct LoadedWorldInfoSettings {
    pub scan_depth: Option<usize>,
    pub recursive: Option<bool>,
    pub max_recursion_steps: Option<usize>,
    pub min_activations: Option<usize>,
    pub min_activations_depth_max: Option<usize>,
    pub case_sensitive: Option<bool>,
    pub match_whole_words: Option<bool>,
    pub use_group_scoring: Option<bool>,
    pub include_names: Option<bool>,
    pub insertion_strategy: Option<WorldInfoInsertionStrategy>,
    pub budget_pct: Option<f64>,
    pub hard_token_cap: Option<usize>,
    pub compiler_mode: Option<WorldInfoCompilerMode>,
}

impl LoadedWorldInfoSettings {
    pub fn build_green_light_config(
        &self,
        forced_refs: HashSet<(String, String)>,
        generation_type: String,
        deterministic_seed: u64,
    ) -> GreenLightConfig {
        let defaults = GreenLightConfig::default();
        GreenLightConfig {
            scan_depth: self.scan_depth.unwrap_or(defaults.scan_depth),
            case_sensitive: self.case_sensitive.unwrap_or(defaults.case_sensitive),
            match_whole_words: self.match_whole_words.unwrap_or(defaults.match_whole_words),
            recursive: self.recursive.unwrap_or(defaults.recursive),
            max_recursion_steps: self
                .max_recursion_steps
                .unwrap_or(defaults.max_recursion_steps),
            min_activations: self.min_activations.unwrap_or(defaults.min_activations),
            min_activations_depth_max: self
                .min_activations_depth_max
                .unwrap_or(defaults.min_activations_depth_max),
            forced_refs,
            insertion_strategy: self
                .insertion_strategy
                .unwrap_or(defaults.insertion_strategy),
            use_group_scoring: self.use_group_scoring.unwrap_or(defaults.use_group_scoring),
            generation_type,
            deterministic_seed,
        }
    }

    pub fn effective_budget_pct(&self, override_pct: Option<f64>) -> f64 {
        override_pct
            .or(self.budget_pct)
            .unwrap_or(DEFAULT_WI_BUDGET_PCT)
    }

    pub fn effective_hard_token_cap(&self, override_cap: Option<usize>) -> usize {
        override_cap
            .or(self.hard_token_cap)
            .unwrap_or(DEFAULT_WI_HARD_TOKEN_CAP)
    }

    pub fn effective_compiler_mode(
        &self,
        override_mode: Option<WorldInfoCompilerMode>,
    ) -> WorldInfoCompilerMode {
        override_mode.or(self.compiler_mode).unwrap_or_default()
    }
}

fn read_wi_setting_value(doc: &JsonDocument, key: &str) -> Option<Value> {
    doc.get::<Value>(&["world_info_settings", key])
        .ok()
        .flatten()
        .filter(|v| !v.is_null())
        .or_else(|| {
            doc.get::<Value>(&[key])
                .ok()
                .flatten()
                .filter(|v| !v.is_null())
        })
}

fn parse_wi_usize(val: &Value) -> Option<usize> {
    if let Some(n) = val.as_u64() {
        usize::try_from(n).ok()
    } else if let Some(n) = val.as_i64() {
        (n >= 0).then_some(n as usize)
    } else if let Some(n) = val.as_f64() {
        (n.is_finite() && n >= 0.0).then_some(n.floor() as usize)
    } else if let Some(s) = val.as_str() {
        s.trim().parse::<usize>().ok()
    } else {
        None
    }
}

fn parse_wi_f64(val: &Value) -> Option<f64> {
    if let Some(n) = val.as_f64() {
        n.is_finite().then_some(n)
    } else if let Some(s) = val.as_str() {
        s.trim().parse::<f64>().ok().filter(|n| n.is_finite())
    } else {
        None
    }
}

fn parse_wi_bool(val: &Value) -> Option<bool> {
    if let Some(b) = val.as_bool() {
        Some(b)
    } else if let Some(n) = val.as_i64() {
        Some(n != 0)
    } else if let Some(s) = val.as_str() {
        match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        }
    } else {
        None
    }
}

fn parse_wi_strategy(val: &Value) -> Option<WorldInfoInsertionStrategy> {
    if let Some(code) = parse_wi_usize(val) {
        return match code {
            0 => Some(WorldInfoInsertionStrategy::Evenly),
            1 => Some(WorldInfoInsertionStrategy::CharacterFirst),
            2 => Some(WorldInfoInsertionStrategy::GlobalFirst),
            _ => None,
        };
    }
    val.as_str()
        .and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
            "evenly" | "0" => Some(WorldInfoInsertionStrategy::Evenly),
            "character_first" | "characterfirst" | "1" => {
                Some(WorldInfoInsertionStrategy::CharacterFirst)
            }
            "global_first" | "globalfirst" | "2" => Some(WorldInfoInsertionStrategy::GlobalFirst),
            _ => None,
        })
}

fn parse_wi_compiler_mode(val: &Value) -> Option<WorldInfoCompilerMode> {
    val.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(WorldInfoCompilerMode::parse_str)
}

pub fn load_world_info_settings_from_doc(doc: &JsonDocument) -> LoadedWorldInfoSettings {
    let budget_pct = read_wi_setting_value(doc, "world_info_budget")
        .and_then(|v| parse_wi_f64(&v))
        .map(|pct| {
            if !(0.0..=100.0).contains(&pct) {
                DEFAULT_WI_BUDGET_PCT
            } else {
                (pct / 100.0).clamp(0.0, 1.0)
            }
        });
    // Preserve explicit `0` (meaning uncapped / percentage-only in SillyTavern) instead of
    // silently overriding it with `DEFAULT_WI_HARD_TOKEN_CAP`. Absent/null keys stay `None`
    // and fall back to the safe default cap.
    let hard_token_cap =
        read_wi_setting_value(doc, "world_info_budget_cap").and_then(|v| parse_wi_usize(&v));
    LoadedWorldInfoSettings {
        scan_depth: read_wi_setting_value(doc, "world_info_depth").and_then(|v| parse_wi_usize(&v)),
        recursive: read_wi_setting_value(doc, "world_info_recursive")
            .and_then(|v| parse_wi_bool(&v)),
        max_recursion_steps: read_wi_setting_value(doc, "world_info_max_recursion_steps")
            .and_then(|v| parse_wi_usize(&v)),
        min_activations: read_wi_setting_value(doc, "world_info_min_activations")
            .and_then(|v| parse_wi_usize(&v)),
        min_activations_depth_max: read_wi_setting_value(
            doc,
            "world_info_min_activations_depth_max",
        )
        .and_then(|v| parse_wi_usize(&v)),
        case_sensitive: read_wi_setting_value(doc, "world_info_case_sensitive")
            .and_then(|v| parse_wi_bool(&v)),
        match_whole_words: read_wi_setting_value(doc, "world_info_match_whole_words")
            .and_then(|v| parse_wi_bool(&v)),
        use_group_scoring: read_wi_setting_value(doc, "world_info_use_group_scoring")
            .and_then(|v| parse_wi_bool(&v)),
        include_names: read_wi_setting_value(doc, "world_info_include_names")
            .and_then(|v| parse_wi_bool(&v)),
        insertion_strategy: read_wi_setting_value(doc, "world_info_character_strategy")
            .and_then(|v| parse_wi_strategy(&v)),
        budget_pct,
        hard_token_cap,
        compiler_mode: read_wi_setting_value(doc, "world_info_compiler_mode")
            .and_then(|v| parse_wi_compiler_mode(&v)),
    }
}

impl ContextCompilerService {
    pub(super) async fn collect_all_scoped_world_books(
        &self,
        character: Option<&Character>,
        header_meta: Option<&Value>,
        extra_world_books: &[(WorldBookScope, String)],
    ) -> Vec<(WorldBookScope, String)> {
        let stored_global_worldbooks: Vec<String> = self
            .settings_repository
            .load_shared_user_settings()
            .await
            .ok()
            .map(|stored| {
                crate::services::prompt_template_service::read_global_worldbooks_from_settings(
                    &stored.settings,
                )
            })
            .unwrap_or_default();
        let mut extra_with_global = extra_world_books.to_vec();
        for global_book in stored_global_worldbooks {
            let trimmed = global_book.trim();
            if !trimmed.is_empty()
                && !extra_with_global
                    .iter()
                    .any(|(_, existing)| existing == trimmed)
            {
                extra_with_global.push((WorldBookScope::Global, trimmed.to_string()));
            }
        }
        collect_scoped_world_books(character, header_meta, &extra_with_global)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn begin_world_info_for_chat(
        &self,
        request: &CompileChatContextInput,
        effective_read_only_preview: bool,
        generation_parameters: &Map<String, Value>,
        mut scoped_books: Vec<(WorldBookScope, String)>,
        raw_messages: &[Value],
        character: Option<&Character>,
        resolved_cards: &ResolvedCardFields,
        effective_state: &ChatStateVersion,
        context_limits: &ContextLimits,
        deterministic_seed: u64,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        wi_settings: &LoadedWorldInfoSettings,
        wc_settings: &WorldCompilerSettings,
        compiler_mode: WorldInfoCompilerMode,
        use_world_compiler: bool,
        preloaded_headers: Option<Arc<Vec<WorldEntryHeader>>>,
        turn_memory_ticket: Option<u64>,
    ) -> Result<WorldInfoActivationSession, ApplicationError> {
        if !request.include_world_info {
            return Ok(WorldInfoActivationSession::empty(
                effective_state.scene_working_set.timed_world_info.clone(),
            ));
        }

        // Ensure every forced WorldInfo entry's book is included in candidate books.
        let mut forced_refs = HashSet::<(String, String)>::new();
        for forced in &request.forced_world_info_refs {
            let world = forced.world.trim();
            let uid = forced.uid.trim();
            if world.is_empty() || uid.is_empty() {
                continue;
            }
            if !scoped_books.iter().any(|(_, existing)| existing == world) {
                scoped_books.push((WorldBookScope::Global, world.to_string()));
            }
            forced_refs.insert((world.to_string(), uid.to_string()));
        }

        let mut session = if !scoped_books.is_empty() {
            let include_names = wi_settings.include_names.unwrap_or(false);
            let mut scan_messages: Vec<String> = raw_messages
                .iter()
                .filter_map(|m| {
                    let mes = m.get("mes").and_then(Value::as_str)?;
                    if include_names
                        && let Some(name) = m
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    {
                        Some(format!("{name}: {mes}"))
                    } else {
                        Some(mes.to_owned())
                    }
                })
                .collect();
            scan_messages.extend(
                request
                    .extension_prompts
                    .iter()
                    .filter(|p| p.scan)
                    .map(|p| p.value.clone()),
            );

            let scan = GreenLightScanContext {
                messages: scan_messages,
                total_chat_messages: raw_messages.len(),
                character_name: character.map(|c| c.name.clone()),
                character_tags: character.map(|c| c.tags.clone()).unwrap_or_default(),
                persona_description: request.persona_description.clone(),
                character_description: resolved_cards
                    .description
                    .clone()
                    .or_else(|| character.map(|c| c.description.clone())),
                character_personality: resolved_cards
                    .personality
                    .clone()
                    .or_else(|| character.map(|c| c.personality.clone())),
                character_depth_prompt: resolved_cards.depth_prompt_scan_text.clone().or_else(
                    || {
                        character
                            .and_then(|c| c.data.extensions.get("depth_prompt"))
                            .and_then(|v| v.get("prompt"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                    },
                ),
                scenario: resolved_cards
                    .scenario
                    .clone()
                    .or_else(|| character.map(|c| c.scenario.clone())),
                creator_notes: character.map(|c| c.creator_notes.clone()),
                timed_state: effective_state.scene_working_set.timed_world_info.clone(),
            };

            let green_light_config = wi_settings.build_green_light_config(
                forced_refs.clone(),
                request.generation_type.clone(),
                deterministic_seed,
            );

            let budget_pct = wi_settings.effective_budget_pct(request.world_info_budget_pct);
            let hard_token_cap =
                wi_settings.effective_hard_token_cap(request.world_info_hard_token_cap);

            let local_embedding_model =
                parse_world_compiler_local_embedding_model(&wc_settings.local_embedding_model);

            // Standard single-turn chat uses strict deterministic activation (no unsolicited
            // FTS5/Vector/Graph Tier C padding); Agent mode keeps 4-path hybrid recall when
            // Legacy engine manages retrieval (WorldCompiler replaces hybrid recall otherwise).
            let enable_hybrid_recall =
                !use_world_compiler && request.compilation_mode == CompilationMode::Agent;
            let wi_req = WorldInfoActivationRequest {
                scoped_books: scoped_books.clone(),
                scan: scan.clone(),
                green_light_config: green_light_config.clone(),
                compilation_mode: request.compilation_mode,
                context_limit: context_limits.context,
                budget_pct,
                hard_token_cap,
                tokenizer_model: context_limits.tokenizer_model.clone(),
                enable_fts: enable_hybrid_recall,
                enable_vector: enable_hybrid_recall
                    && wc_settings.embedding_source == WorldCompilerEmbeddingSource::Local,
                enable_graph: enable_hybrid_recall,
                local_embedding_model,
                ..Default::default()
            };
            let wi_macros = template_session.macro_engine_snapshot();
            let mut session = if use_world_compiler {
                let headers_slice = preloaded_headers
                    .as_deref()
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                self.world_info_engine
                    .begin_compiler_activation(&wi_req, headers_slice, &wi_macros)
                    .await?
            } else {
                self.world_info_engine
                    .begin_activation(&wi_req, &wi_macros)
                    .await?
            };
            // Resolve only named `position == 7` outlets upfront so Preset static prompts can
            // reference `{{outlet::name}}`. All non-outlet constant/dynamic entries defer to their
            // owning prompt stage (`StaticPrefix` / `EphemeralTail`).
            let render_ctx = WorldInfoRenderContext {
                template_session,
                regex_scripts,
                js_regex_fallback: self.regex_service.js_regex_fallback(),
            };
            self.world_info_engine
                .admit_pre_preset_outlets(&mut session, &wi_macros, Some(&render_ctx))
                .await?;

            if use_world_compiler {
                let (chat_history, user_input) = extract_compiler_chat_turns(raw_messages);
                let resolved_generation_model =
                    resolve_connection_model_id(request.model_id.as_deref(), generation_parameters);
                let explicit_connection_ref = request
                    .connection_ref
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let connection_routing_override = explicit_connection_ref.as_ref().and_then(|_| {
                    let routing = extract_connection_routing_fields(generation_parameters);
                    let has_source = routing
                        .get("chat_completion_source")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .is_some_and(|s| !s.is_empty());
                    has_source.then_some(routing)
                });
                let vector_top_k = usize::from(wc_settings.vector_top_k).clamp(8, 128);
                let vector_min_score = if wc_settings.vector_min_score.is_finite() {
                    wc_settings.vector_min_score.clamp(0.10, 0.90)
                } else {
                    0.35
                };
                let agent_max_steps = usize::from(wc_settings.agent_max_steps).clamp(1, 4);
                let agent_max_total_tokens = wc_settings
                    .agent_max_total_tokens
                    .max(tt_domain::models::settings::MIN_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS)
                    as usize;
                let agent_timeout_ms = u64::from(wc_settings.agent_timeout_ms).clamp(2_000, 60_000);
                let session_context = build_eligible_turn_session_context(
                    request,
                    effective_read_only_preview,
                    compiler_mode,
                    wc_settings.adaptive_retrieval_agent_enabled,
                    agent_max_steps,
                    raw_messages,
                    character,
                )?;
                session.set_compiler_runtime_plan(WorldCompilerRuntimePlan {
                    compiler_mode,
                    effective_read_only_preview,
                    scoped_books,
                    chat_history,
                    user_input,
                    active_anchors: effective_state.scene_working_set.active_anchors.clone(),
                    forced_refs,
                    green_light_config,
                    scan_context: scan,
                    budget_pct,
                    hard_token_cap,
                    tool_token_overhead: request.tool_token_overhead,
                    resolved_generation_model,
                    explicit_connection_ref,
                    connection_routing_override,
                    preloaded_headers,
                    local_embedding_model,
                    embedding_source: wc_settings.embedding_source,
                    auto_vector_index_enabled: wc_settings.auto_vector_index_enabled,
                    vector_top_k,
                    vector_min_score,
                    adaptive_retrieval_agent_enabled: wc_settings.adaptive_retrieval_agent_enabled,
                    agent_max_steps,
                    agent_max_total_tokens,
                    agent_timeout_ms,
                    agent_model_override: wc_settings.agent_model_override.clone(),
                    api: if compiler_mode == WorldInfoCompilerMode::CompilerLlm {
                        wc_settings.api.clone()
                    } else {
                        None
                    },
                    offline_llm_compile_enabled: wc_settings.offline_llm_compile_enabled,
                    session_context,
                    turn_memory_ticket,
                });
            }

            session
        } else {
            WorldInfoActivationSession::empty(
                effective_state.scene_working_set.timed_world_info.clone(),
            )
        };

        // Keep session clean; outlets were registered immediately during `admit_pre_preset_outlets`.
        let _ = &mut session;
        Ok(session)
    }

    pub(super) async fn append_static_world_info_sections(
        &self,
        world_info_session: &mut WorldInfoActivationSession,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        _context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
        static_sections: &mut Vec<String>,
    ) -> Result<(), ApplicationError> {
        let is_compiler_mode = world_info_session.is_compiler_mode();
        if !is_compiler_mode {
            let wi_macros = template_session.macro_engine_snapshot();
            let render_ctx = WorldInfoRenderContext {
                template_session,
                regex_scripts,
                js_regex_fallback: self.regex_service.js_regex_fallback(),
            };
            self.world_info_engine
                .admit_static_stage(world_info_session, &wi_macros, Some(&render_ctx))
                .await?;
        }

        // WorldInfo L0 Catalog (Agent mode only, deterministic, <= 2,000 tokens).
        let (l0_catalog_text, l0_catalog_tokens) = world_info_session.l0_catalog();
        if !l0_catalog_text.is_empty() {
            let block = format!("<worldinfo_catalog>\n{l0_catalog_text}\n</worldinfo_catalog>");
            assembly.static_prefix_tokens += l0_catalog_tokens;
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::WorldinfoL0,
                identifier: "worldinfo_l0_catalog".to_string(),
                label: "WorldInfo L0 Catalog".to_string(),
                tokens: l0_catalog_tokens,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(block);
        }

        // In Compiler mode (`CompilerLocal` / `CompilerLlm`), skip dumping legacy blue-light
        // constant entries into `StaticPrefix` so WorldCompiler manages all non-outlet entries
        // inside the budgeted `EphemeralTail` `<scene_brief>`.
        if is_compiler_mode {
            return Ok(());
        }

        // Pure-static Constant (Blue-Light) WorldInfo entries (already rendered transactionally
        // during `admit_static_stage`; named `position == 7` outlets are consumed via `{{outlet::...}}`
        // and never duplicated into plain prompt text).
        for item in world_info_session.static_constant_entries() {
            if item.entry.position == 7 && !item.entry.outlet_name.trim().is_empty() {
                continue;
            }
            if item.rendered_text.trim().is_empty() {
                continue;
            }
            assembly.static_prefix_tokens += item.tokens;
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::WorldinfoL2,
                identifier: item.entry.canonical_ref(),
                label: if item.entry.comment.is_empty() {
                    item.entry.canonical_ref()
                } else {
                    item.entry.comment.clone()
                },
                tokens: item.tokens,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(item.rendered_text.clone());
        }
        Ok(())
    }

    pub(super) async fn append_ephemeral_world_info_section(
        &self,
        world_info_session: &mut WorldInfoActivationSession,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
        tail_sections: &mut Vec<String>,
    ) -> Result<(), ApplicationError> {
        if let Some(plan_ctx) = world_info_session.take_compiler_runtime_plan() {
            return self
                .append_compiled_ephemeral_world_info_section(
                    plan_ctx,
                    world_info_session,
                    template_session,
                    regex_scripts,
                    context_limits,
                    assembly,
                    tail_sections,
                )
                .await;
        }

        let wi_macros = template_session.macro_engine_snapshot();
        let render_ctx = WorldInfoRenderContext {
            template_session,
            regex_scripts,
            js_regex_fallback: self.regex_service.js_regex_fallback(),
        };
        self.world_info_engine
            .admit_dynamic_stage(world_info_session, &wi_macros, Some(&render_ctx))
            .await?;

        let entries = world_info_session.ephemeral_dynamic_entries();
        if entries.is_empty() {
            return Ok(());
        }
        let mut wi_blocks = Vec::with_capacity(entries.len());
        for item in entries {
            if item.entry.position == 7 && !item.entry.outlet_name.trim().is_empty() {
                continue;
            }
            if item.rendered_text.trim().is_empty() {
                continue;
            }
            assembly.ephemeral_tail_tokens += item.tokens;
            let source_kind = match item.level {
                tt_contracts::observability::WorldInfoInjectedLevel::L1 => {
                    ProvenanceSourceKind::WorldinfoL1
                }
                _ => ProvenanceSourceKind::WorldinfoL2,
            };
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind,
                identifier: item.entry.canonical_ref(),
                label: if item.entry.comment.is_empty() {
                    item.entry.canonical_ref()
                } else {
                    item.entry.comment.clone()
                },
                tokens: item.tokens,
                cache_pinned: false,
                message_index: Some(assembly.history_end_index),
            });
            wi_blocks.push(item.rendered_text.clone());
        }
        if !wi_blocks.is_empty() {
            tail_sections.push(format!(
                "<worldinfo_context>\n{}\n</worldinfo_context>",
                wi_blocks.join("\n\n")
            ));
        }
        Ok(())
    }

    /// Plans compiled WorldInfo after all non-WI `EphemeralTail` fixed overheads (dynamic
    /// `@INJECT`, `<scene_anchors>`, `preset_tail`, `post_history_instructions`, WorldInfo
    /// `@INJECT`, and generation-mode prompts) have been assembled and counted, then inserts
    /// `<scene_brief>` as a standalone `System` message at the start of Segment 3 while
    /// remapping all subsequent provenance `message_index` pointers.
    ///
    /// Returns [`PendingCompilerPlanCommit`] without mutating `world_info_session`'s ledger yet
    /// so callers can defer committing admitted entries & timed state until after
    /// `enforce_history_token_budget` confirms `<scene_brief>` was not reclaimed.
    pub(super) async fn insert_compiled_ephemeral_world_info_message(
        &self,
        world_info_session: &mut WorldInfoActivationSession,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        excluded_entry_refs: HashSet<String>,
        assembly: &mut PromptAssemblyState,
    ) -> Result<Option<PendingCompilerPlanCommit>, ApplicationError> {
        let Some(plan_ctx) = world_info_session.take_compiler_runtime_plan() else {
            return Ok(None);
        };

        let pieces_before = assembly.pieces.len();
        let mut brief_sections = Vec::<String>::new();
        let pending_commit = self
            .plan_compiled_ephemeral_world_info_section(
                plan_ctx,
                world_info_session,
                template_session,
                regex_scripts,
                context_limits,
                excluded_entry_refs,
                assembly,
                &mut brief_sections,
            )
            .await?;

        if brief_sections.is_empty() {
            return Ok(pending_commit);
        }

        // If `append_generation_mode_prompts` marked the final history assistant message as
        // `continuePrefill` while EphemeralTail was still empty, keep it at the very end by
        // placing `<scene_brief>` directly before it and transitioning the prefill message into
        // `EphemeralTail` (matching the original ordering when EphemeralTail is non-empty).
        let defer_continue_prefill = assembly.messages.len() == assembly.history_end_index
            && assembly.history_end_index > assembly.static_prefix_end_index
            && assembly
                .messages
                .get(assembly.history_end_index - 1)
                .is_some_and(|msg| {
                    msg.provider_metadata
                        .get("promptComponent")
                        .and_then(Value::as_str)
                        == Some("continuePrefill")
                });

        let insert_idx = if defer_continue_prefill {
            assembly.history_end_index -= 1;
            assembly.history_end_index
        } else {
            assembly.history_end_index
        };

        for piece in &mut assembly.pieces[..pieces_before] {
            if let Some(idx) = piece.message_index {
                if defer_continue_prefill && idx == insert_idx {
                    piece.segment = ProvenanceSegmentKind::EphemeralTail;
                    piece.cache_pinned = false;
                    piece.message_index = Some(idx + 1);
                } else if idx >= insert_idx {
                    piece.message_index = Some(idx + 1);
                }
            }
        }
        for piece in &mut assembly.pieces[pieces_before..] {
            piece.message_index = Some(insert_idx);
        }

        assembly.messages.insert(
            insert_idx,
            AgentModelMessage {
                role: AgentModelRole::System,
                parts: vec![AgentModelContentPart::Text {
                    text: brief_sections.join("\n\n"),
                }],
                provider_metadata: Value::Null,
            },
        );

        if defer_continue_prefill {
            recompute_segment_token_totals(assembly);
        }
        Ok(pending_commit)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn append_compiled_ephemeral_world_info_section(
        &self,
        plan_ctx: WorldCompilerRuntimePlan,
        world_info_session: &mut WorldInfoActivationSession,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
        tail_sections: &mut Vec<String>,
    ) -> Result<(), ApplicationError> {
        if let Some(commit) = self
            .plan_compiled_ephemeral_world_info_section(
                plan_ctx,
                world_info_session,
                template_session,
                regex_scripts,
                context_limits,
                HashSet::new(),
                assembly,
                tail_sections,
            )
            .await?
        {
            commit.commit(world_info_session);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn plan_compiled_ephemeral_world_info_section(
        &self,
        mut plan_ctx: WorldCompilerRuntimePlan,
        world_info_session: &WorldInfoActivationSession,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        excluded_entry_refs: HashSet<String>,
        assembly: &mut PromptAssemblyState,
        tail_sections: &mut Vec<String>,
    ) -> Result<Option<PendingCompilerPlanCommit>, ApplicationError> {
        let Some(world_compiler) = self.world_compiler.as_ref() else {
            return Ok(None);
        };
        if let Some(api) = &mut plan_ctx.api {
            api.normalize()?;
            if api.secret_id.is_empty() {
                return Err(ApplicationError::ValidationError(
                    "World compiler API key missing".into(),
                ));
            }
        }
        let scoped = Arc::new(world_compiler.for_embedding_source(
            plan_ctx.embedding_source,
            plan_ctx.api.as_ref(),
            plan_ctx.effective_read_only_preview,
        ));
        let world_compiler = &scoped;
        let embedding_model = match plan_ctx.embedding_source {
            WorldCompilerEmbeddingSource::Local => plan_ctx.local_embedding_model.id(),
            WorldCompilerEmbeddingSource::Remote => plan_ctx
                .api
                .as_ref()
                .and_then(|api| api.embedding_model.as_deref())
                .unwrap_or("unconfigured"),
        };
        let auto_vector_index = plan_ctx.auto_vector_index_enabled
            && !plan_ctx.effective_read_only_preview
            && world_compiler.embedding_service().is_some();

        let joint_available_tokens = compute_joint_world_info_available_tokens(
            assembly,
            context_limits,
            plan_ctx.tool_token_overhead,
        );

        let pct_cap = ((context_limits.context as f64) * plan_ctx.budget_pct.clamp(0.0, 1.0))
            .floor() as usize;
        let total_wi_budget = if plan_ctx.hard_token_cap > 0 {
            pct_cap.min(plan_ctx.hard_token_cap)
        } else {
            pct_cap
        };
        let already_consumed_wi_tokens = world_info_session.consumed_budget_tokens();
        let brief_budget = world_info_session
            .remaining_compiler_brief_budget(total_wi_budget, joint_available_tokens);
        let effective_wi_budget =
            total_wi_budget.min(already_consumed_wi_tokens.saturating_add(joint_available_tokens));

        let mut extra_diagnostics = Vec::<String>::new();
        let want_llm = brief_budget > 0
            && plan_ctx.compiler_mode == WorldInfoCompilerMode::CompilerLlm
            && !plan_ctx.effective_read_only_preview;
        if brief_budget > 0
            && plan_ctx.compiler_mode == WorldInfoCompilerMode::CompilerLlm
            && plan_ctx.effective_read_only_preview
        {
            extra_diagnostics.push(
                "world_compiler: compiler_llm disabled in read_only_preview; using local planner"
                    .to_string(),
            );
        }

        let llm_client_holder = if want_llm {
            self.resolve_world_compiler_llm_client(&plan_ctx, &mut extra_diagnostics)
                .await
        } else {
            None
        };
        let use_llm_reconstructor = want_llm && llm_client_holder.is_some();
        let llm_opt = llm_client_holder.as_deref();
        let mounted_book_names: Vec<String> = {
            let mut seen = HashSet::<String>::new();
            let mut names = Vec::new();
            for (_, book) in &plan_ctx.scoped_books {
                let trimmed = book.trim();
                if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                    names.push(trimmed.to_string());
                }
            }
            names
        };

        let plan_req = PlannedWorldContextRequest {
            scoped_books: plan_ctx.scoped_books,
            chat_history: plan_ctx.chat_history,
            user_input: plan_ctx.user_input,
            active_anchors: plan_ctx.active_anchors,
            token_budget: brief_budget,
            explicit_token_budget: Some(brief_budget),
            available_context_tokens: Some(joint_available_tokens),
            use_llm_reconstructor,
            enable_atomic_closure: true,
            forced_refs: plan_ctx.forced_refs,
            excluded_entry_refs,
            green_light_config: Some(plan_ctx.green_light_config),
            scan_context: Some(plan_ctx.scan_context),
            macro_engine: Some(template_session.macro_engine_snapshot()),
            pre_evaluated_entries: HashMap::new(),
            preloaded_headers: plan_ctx.preloaded_headers,
            local_embedding_model: plan_ctx.local_embedding_model,
            auto_vector_index_enabled: auto_vector_index,
            sync_unit_vectors_inline: false,
            vector_top_k: plan_ctx.vector_top_k,
            vector_min_score: plan_ctx.vector_min_score,
            adaptive_retrieval_agent_enabled: plan_ctx.adaptive_retrieval_agent_enabled,
            agent_max_steps: plan_ctx.agent_max_steps,
            agent_max_total_tokens: plan_ctx.agent_max_total_tokens,
            agent_timeout_ms: plan_ctx.agent_timeout_ms,
            offline_llm_compile_enabled: plan_ctx.offline_llm_compile_enabled,
            session_context: plan_ctx.session_context,
            defer_session_memory_commit: true,
            turn_memory_ticket: plan_ctx.turn_memory_ticket,
        };

        let tpl_evaluator = TemplateSessionRuntimeEvaluator {
            context_compiler: self,
            tokenizer_model: context_limits.tokenizer_model.clone(),
            template_session,
            regex_service: self.regex_service.as_ref(),
            regex_scripts,
            checkpoints: Mutex::new(Vec::new()),
        };

        let mut planned = world_compiler
            .plan_world_context_with_evaluator(&plan_req, llm_opt, Some(&tpl_evaluator))
            .await?;

        if plan_ctx.compiler_mode == WorldInfoCompilerMode::CompilerLlm
            && !plan_ctx.effective_read_only_preview
            && plan_ctx.offline_llm_compile_enabled
            && let Some(llm_arc) = llm_client_holder.as_ref()
        {
            let queued = world_compiler
                .maybe_schedule_background_llm_compile(
                    &mounted_book_names,
                    plan_ctx.local_embedding_model,
                    Arc::clone(llm_arc),
                    &mut extra_diagnostics,
                )
                .await;
            planned.trace.background_llm_compile_queued = queued;
        }

        let (brief_tokens, admitted_entry_keys): (usize, Vec<(String, i64)>) =
            if !planned.brief.text.trim().is_empty() {
                let tok = planned.brief.estimated_tokens;
                assembly.ephemeral_tail_tokens += tok;
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind: ProvenanceSourceKind::WorldinfoL2,
                    identifier: "world_compiler:scene_brief".to_string(),
                    label: format!(
                        "World Compiler Scene Brief ({} units)",
                        planned.brief.included_unit_ids.len()
                    ),
                    tokens: tok,
                    cache_pinned: false,
                    message_index: Some(assembly.history_end_index),
                });
                tail_sections.push(planned.brief.text);
                (tok, planned.admitted_entry_keys)
            } else {
                (0, Vec::new())
            };

        let mut diagnostics = extra_diagnostics;
        let bg_vec_sync = planned
            .trace
            .background_vector_sync_queued
            .iter()
            .map(|book| sanitize_text_for_log(book))
            .collect::<Vec<_>>()
            .join(",");
        let bg_llm_compile = planned
            .trace
            .background_llm_compile_queued
            .iter()
            .map(|book| sanitize_text_for_log(book))
            .collect::<Vec<_>>()
            .join(",");
        diagnostics.push(format!(
            "world_compiler: mode={:?} llm={} brief_tokens={} brief_budget={} total_wi_budget={} already_consumed_wi_tokens={} joint_available={} ceiling={} units={} entries={} embedding_model={} auto_vec={} vec_top_k={} vec_min_score={:.2} vec_hits={} adaptive_agent={} agent_max_steps={} agent_max_total_tokens={} agent_timeout_ms={} agent_steps={} agent_tools={} agent_discovered={} agent_skipped_sufficient={} agent_zero_hit_rescue={} agent_budget_capped={} agent_prompt_tok={} agent_completion_tok={} llm_ms={} offline_llm_compile={} cond_eval={} cond_sat={} cond_unsat={} cond_unk={} turn_mem_hit={} turn_mem_reused={} turn_mem_changed={} turn_mem_hint={} turn_mem_prefix_chars={} bg_vec_sync=[{}] bg_llm_compile=[{}]",
            plan_ctx.compiler_mode,
            use_llm_reconstructor,
            brief_tokens,
            brief_budget,
            total_wi_budget,
            already_consumed_wi_tokens,
            joint_available_tokens,
            planned.trace.effective_token_ceiling,
            planned.brief.included_unit_ids.len(),
            admitted_entry_keys.len(),
            embedding_model,
            auto_vector_index,
            plan_ctx.vector_top_k,
            plan_ctx.vector_min_score,
            planned.trace.unit_vector_hits_count,
            plan_ctx.adaptive_retrieval_agent_enabled,
            plan_ctx.agent_max_steps,
            plan_ctx.agent_max_total_tokens,
            plan_ctx.agent_timeout_ms,
            planned.trace.agent_steps_used,
            planned.trace.agent_tool_calls,
            planned.trace.agent_units_discovered,
            planned.trace.agent_skipped_sufficient,
            planned.trace.agent_zero_hit_rescue,
            planned.trace.agent_budget_capped,
            planned.trace.reconstructor_prompt_tokens,
            planned.trace.reconstructor_completion_tokens,
            planned.trace.llm_stage_ms,
            plan_ctx.offline_llm_compile_enabled,
            planned.trace.conditional_edges_evaluated,
            planned.trace.conditional_edges_satisfied,
            planned.trace.conditional_edges_unsatisfied,
            planned.trace.conditional_edges_unknown,
            planned.trace.turn_memory_hit,
            planned.trace.turn_memory_reused_units,
            planned.trace.turn_memory_changed_units,
            planned.trace.turn_memory_scene_hint_units,
            planned.trace.turn_memory_common_prefix_chars,
            bg_vec_sync,
            bg_llm_compile,
        ));
        diagnostics.extend(planned.trace.diagnostics);

        Ok(Some(PendingCompilerPlanCommit {
            admitted_entry_keys,
            brief_tokens,
            effective_wi_budget,
            diagnostics,
            pending_turn_memory: planned
                .pending_turn_memory
                .map(|pending| (Arc::clone(world_compiler), pending)),
        }))
    }

    pub(super) async fn resolve_world_compiler_llm_client(
        &self,
        plan_ctx: &WorldCompilerRuntimePlan,
        diagnostics: &mut Vec<String>,
    ) -> Option<Arc<dyn WorldCompilerLlmClient>> {
        if let Some(injected) = self.world_compiler_llm_client.as_ref() {
            return Some(Arc::clone(injected));
        }

        let Some(chat_completion) = self.world_compiler_chat_completion.as_ref() else {
            diagnostics.push(
                "world_compiler: compiler_llm skipped (chat_completion_service unavailable); fell back to local"
                    .to_string(),
            );
            return None;
        };

        if let Some(api) = &plan_ctx.api {
            return Some(Arc::new(
                ChatCompletionCompilerLlmClient::from_compiler_api(
                    Arc::clone(chat_completion),
                    Arc::clone(&self.settings_repository),
                    api,
                ),
            ));
        }

        let configured_override = plan_ctx
            .agent_model_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if plan_ctx.explicit_connection_ref.is_some() {
            let valid_routing = plan_ctx
                .connection_routing_override
                .as_ref()
                .filter(|routing| {
                    routing
                        .get("chat_completion_source")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .is_some_and(|s| !s.is_empty())
                });
            let Some(routing_override) = valid_routing else {
                diagnostics.push(
                    "world_compiler: explicit connection routing unavailable; fell back to local planner"
                        .to_string(),
                );
                return None;
            };
            let model_id = if let Some(override_model) = configured_override {
                diagnostics.push(format!(
                    "world_compiler: using configured agent_model_override={}",
                    sanitize_text_for_log(override_model)
                ));
                override_model.to_string()
            } else if let Some(model) = plan_ctx
                .resolved_generation_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                model.to_string()
            } else {
                diagnostics.push(
                    "world_compiler: explicit connection routing unavailable; fell back to local planner"
                        .to_string(),
                );
                return None;
            };
            return Some(Arc::new(
                ChatCompletionCompilerLlmClient::new_with_routing_override(
                    Arc::clone(chat_completion),
                    Arc::clone(&self.settings_repository),
                    model_id,
                    routing_override.clone(),
                ),
            ));
        }

        let model_id = if let Some(override_model) = configured_override {
            diagnostics.push(format!(
                "world_compiler: using configured agent_model_override={}",
                sanitize_text_for_log(override_model)
            ));
            Some(override_model.to_string())
        } else if let Some(model) = plan_ctx
            .resolved_generation_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(model.to_string())
        } else {
            self.settings_repository
                .load_shared_user_settings()
                .await
                .ok()
                .and_then(|stored| resolve_oai_settings_model_id(&stored.settings))
        };

        let Some(model_id) = model_id else {
            diagnostics.push(
                "world_compiler: compiler_llm skipped (no model configured); fell back to local"
                    .to_string(),
            );
            return None;
        };

        Some(Arc::new(ChatCompletionCompilerLlmClient::new(
            Arc::clone(chat_completion),
            Arc::clone(&self.settings_repository),
            model_id,
            None,
        )))
    }

    /// Disabled WorldInfo `@INJECT` (3 modes: pos > target > regex, sorted by order + probability)
    /// and `[GENERATE:BEFORE]` / `[GENERATE:AFTER]` shortcut entries.
    ///
    /// Computes all anchor positions against a STABLE snapshot of `messages` FIRST so:
    /// 1. Unmatched anchors NEVER evaluate EJS templates or emit side effects (P1-04).
    /// 2. Same-position entries preserve their exact ascending `order` instead of reversing (P1-03).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn apply_world_info_injects(
        &self,
        include_world_info: bool,
        active_world_books: &[String],
        world_info: &WorldInfoActivationResult,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        deterministic_seed: u64,
        assembly: &mut PromptAssemblyState,
    ) -> Result<(), ApplicationError> {
        let already_activated_refs: HashSet<String> = world_info
            .static_constant_entries
            .iter()
            .chain(world_info.ephemeral_dynamic_entries.iter())
            .map(|item| item.entry.canonical_ref())
            .chain(world_info.activated_refs.iter().cloned())
            .collect();
        let _ = self
            .apply_world_info_injects_with_activated_refs(
                include_world_info,
                active_world_books,
                &already_activated_refs,
                template_session,
                regex_scripts,
                context_limits,
                deterministic_seed,
                assembly,
            )
            .await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn apply_world_info_injects_with_activated_refs(
        &self,
        include_world_info: bool,
        active_world_books: &[String],
        already_activated_refs: &HashSet<String>,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        deterministic_seed: u64,
        assembly: &mut PromptAssemblyState,
    ) -> Result<WorldInfoInjectOutcome, ApplicationError> {
        let mut outcome = WorldInfoInjectOutcome::default();
        if !include_world_info || active_world_books.is_empty() {
            return Ok(outcome);
        }

        let snapshot = template_session.active_world_entries_snapshot();
        let enabled_refs: HashSet<String> = snapshot
            .iter()
            .flat_map(|(_, entries)| entries.iter())
            .filter(|entry| !entry.disabled)
            .map(WorldEntry::canonical_ref)
            .collect();
        let refs_view: Vec<(&str, &[WorldEntry])> = snapshot
            .iter()
            .map(|(book, entries)| (book.as_str(), entries.as_slice()))
            .collect();
        let inject_specs =
            collect_world_info_injects(&refs_view, deterministic_seed, already_activated_refs);

        let plain_texts: Vec<String> = assembly.messages.iter().map(message_plain_text).collect();
        let stable_views: Vec<InjectTargetMessage<'_>> = assembly
            .messages
            .iter()
            .zip(plain_texts.iter())
            .map(|(msg, text)| InjectTargetMessage {
                role: match msg.role {
                    AgentModelRole::User => WorldInfoInjectRole::User,
                    AgentModelRole::Assistant => WorldInfoInjectRole::Assistant,
                    AgentModelRole::System | AgentModelRole::Developer | AgentModelRole::Tool => {
                        WorldInfoInjectRole::System
                    }
                },
                text: text.as_str(),
            })
            .collect();

        // Group matched injects by their anchor index in `stable_views`, preserving sorted order.
        let mut grouped_inserts: BTreeMap<
            usize,
            Vec<(WorldInfoInjectSpec, String, usize, AgentModelRole)>,
        > = BTreeMap::new();

        for spec in inject_specs {
            // Check anchor BEFORE evaluating EJS so unmatched entries produce ZERO side effects.
            let Some(insert_idx) = resolve_world_info_inject_index(&spec.mode, &stable_views)
            else {
                continue;
            };
            let source_label = format!("worldinfo_inject:{}", spec.canonical_ref);
            let evaluated = template_session
                .evaluate_segment_in_book(&spec.content, &source_label, Some(&spec.book_name), None)
                .await?;
            let wi_macros = template_session.macro_engine_snapshot();
            let rendered = self.regex_service.apply_scripts(
                regex_scripts,
                &evaluated,
                RegexExecutionOptions {
                    placement: Some(RegexPlacement::WorldInfo),
                    is_markdown: false,
                    is_prompt: true,
                    is_edit: false,
                    depth: None,
                },
                Some(&wi_macros),
            )?;
            // Record every evaluated ref (even if rendered empty) so WorldCompiler never
            // re-evaluates its dynamic EJS or duplicates it into `<scene_brief>`.
            outcome.executed_refs.insert(spec.canonical_ref.clone());
            if rendered.trim().is_empty() {
                continue;
            }
            if enabled_refs.contains(&spec.canonical_ref) {
                outcome
                    .injected_enabled_generate_entries
                    .push((spec.book_name.clone(), spec.uid));
            }
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &rendered)
                .await;
            let role = match spec.role {
                WorldInfoInjectRole::System => AgentModelRole::System,
                WorldInfoInjectRole::User => AgentModelRole::User,
                WorldInfoInjectRole::Assistant => AgentModelRole::Assistant,
            };
            grouped_inserts
                .entry(insert_idx)
                .or_default()
                .push((spec, rendered, tok, role));
        }

        // Splice from highest anchor index down to lowest; within each anchor group, insert
        // at `insert_idx + offset` so `order 10` strictly precedes `order 20`!
        for (insert_idx, batch) in grouped_inserts.into_iter().rev() {
            let batch_len = batch.len();
            for piece in &mut assembly.pieces {
                if let Some(i) = &mut piece.message_index
                    && *i >= insert_idx
                {
                    *i += batch_len;
                }
            }
            let base_segment = if insert_idx < assembly.static_prefix_end_index
                || (insert_idx == assembly.static_prefix_end_index
                    && assembly.static_prefix_end_index < assembly.history_end_index)
            {
                assembly.static_prefix_end_index += batch_len;
                assembly.history_end_index += batch_len;
                ProvenanceSegmentKind::StaticPrefix
            } else if insert_idx < assembly.history_end_index {
                assembly.history_end_index += batch_len;
                ProvenanceSegmentKind::History
            } else {
                ProvenanceSegmentKind::EphemeralTail
            };
            for (offset, (spec, rendered, tok, role)) in batch.into_iter().enumerate() {
                let final_idx = insert_idx + offset;
                match base_segment {
                    ProvenanceSegmentKind::StaticPrefix => assembly.static_prefix_tokens += tok,
                    ProvenanceSegmentKind::History => assembly.history_tokens += tok,
                    ProvenanceSegmentKind::EphemeralTail => assembly.ephemeral_tail_tokens += tok,
                }
                assembly.pieces.push(ProvenancePieceDto {
                    segment: base_segment,
                    source_kind: ProvenanceSourceKind::TemplateInject,
                    identifier: spec.canonical_ref,
                    label: if spec.comment.is_empty() {
                        format!("WorldInfo @INJECT #{}", spec.uid)
                    } else {
                        spec.comment
                    },
                    tokens: tok,
                    cache_pinned: false,
                    message_index: Some(final_idx),
                });
                assembly.messages.insert(
                    final_idx,
                    AgentModelMessage {
                        role,
                        parts: vec![AgentModelContentPart::Text { text: rendered }],
                        provider_metadata: Value::Null,
                    },
                );
            }
        }
        Ok(outcome)
    }
}

fn build_eligible_turn_session_context(
    request: &CompileChatContextInput,
    effective_read_only_preview: bool,
    compiler_mode: WorldInfoCompilerMode,
    adaptive_retrieval_agent_enabled: bool,
    agent_max_steps: usize,
    raw_messages: &[Value],
    character: Option<&Character>,
) -> Result<Option<TurnSessionContext>, ApplicationError> {
    let gen_type_norm = request.generation_type.trim().to_ascii_lowercase();
    if effective_read_only_preview
        || compiler_mode != WorldInfoCompilerMode::CompilerLlm
        || !adaptive_retrieval_agent_enabled
        || agent_max_steps <= 1
        || request.up_to_message_count.is_some()
        || request.inline_messages.is_some()
        || request.continue_mode
        || !matches!(gen_type_norm.as_str(), "" | "normal" | "group_chat")
    {
        return Ok(None);
    }

    let Some(chat_ref) = request.chat_ref.as_ref() else {
        return Ok(None);
    };
    let stable_chat_id = request.stable_chat_id.trim();
    if stable_chat_id.is_empty() || stable_chat_id.eq_ignore_ascii_case("inline") {
        return Ok(None);
    }

    let has_user_turn = raw_messages.iter().any(|msg| {
        let mes = msg.get("mes").and_then(Value::as_str).unwrap_or("").trim();
        if mes.is_empty() {
            return false;
        }
        let explicit_user = msg
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| r.trim().eq_ignore_ascii_case("user"));
        let is_user = msg.get("is_user").and_then(Value::as_bool).unwrap_or(false);
        explicit_user || is_user
    });
    if !has_user_turn {
        return Ok(None);
    }

    let workspace_id = workspace_id_for_stable_chat_id(chat_ref, stable_chat_id)?;
    let chat_target_id = match chat_ref {
        AgentChatRef::Character {
            character_id,
            file_name,
        } => format!("char:{}:{}", character_id.trim(), file_name.trim()),
        AgentChatRef::Group { chat_id } => format!("group:{}", chat_id.trim()),
    };
    let speaker_id = request
        .character_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            request
                .active_character_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| character.map(|c| c.name.trim()).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_string();

    Ok(Some(TurnSessionContext {
        workspace_id,
        chat_target_id,
        speaker_id,
        cache_scope_suffix: request
            .cache_scope_suffix
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
    }))
}

fn extract_compiler_chat_turns(raw_messages: &[Value]) -> (Vec<(String, String)>, String) {
    let mut turns = Vec::<(String, String)>::new();
    for msg in raw_messages {
        let Some(mes) = msg.get("mes").and_then(Value::as_str) else {
            continue;
        };
        let explicit_role = msg
            .get("role")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let is_user = msg.get("is_user").and_then(Value::as_bool).unwrap_or(false);
        let is_system = msg
            .get("is_system")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let role = match explicit_role.map(|r| r.to_ascii_lowercase()).as_deref() {
            Some("user") => "user",
            Some("assistant") => "assistant",
            Some("system") => "system",
            Some("tool") => continue,
            _ if is_user => "user",
            _ if is_system => "system",
            _ => "assistant",
        };
        if mes.trim().is_empty() {
            continue;
        }
        turns.push((role.to_string(), mes.to_string()));
    }

    if let Some(last_user_idx) = turns.iter().rposition(|(role, _)| role == "user") {
        let user_input = turns[last_user_idx].1.clone();
        let chat_history = turns[..last_user_idx].to_vec();
        (chat_history, user_input)
    } else if let Some((_, last_text)) = turns.last() {
        let user_input = last_text.clone();
        (turns, user_input)
    } else {
        (Vec::new(), String::new())
    }
}

/// Resolves the active chat provider's configured model ID strictly from the domain
/// `ChatCompletionSource::prompt_model_setting_key()` mapping, never borrowing stale model
/// values left over from other providers. Keeps `custom_model_id` as a legacy fallback when
/// `chat_completion_source == "custom"` and `custom_model` is unset.
pub fn resolve_oai_settings_model_id(doc: &JsonDocument) -> Option<String> {
    let read_field = |field: &str| {
        doc.get::<String>(&["oai_settings", field])
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let raw_source = read_field("chat_completion_source").unwrap_or_default();
    let source = ChatCompletionSource::parse(&raw_source)?;
    if let Some(model) = read_field(source.prompt_model_setting_key()) {
        return Some(model);
    }
    if source == ChatCompletionSource::Custom {
        return read_field("custom_model_id");
    }
    None
}

fn collect_scoped_world_books(
    character: Option<&Character>,
    chat_metadata: Option<&Value>,
    extra: &[(WorldBookScope, String)],
) -> Vec<(WorldBookScope, String)> {
    let mut scoped = Vec::new();
    // Chat-bound lorebook (highest scope priority).
    if let Some(chat_world) = chat_metadata
        .and_then(|m| m.get("world_info"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        scoped.push((WorldBookScope::Chat, chat_world.to_owned()));
    }
    // Character primary lorebook (`data.extensions.world`).
    if let Some(ch) = character {
        let world = ch.data.extensions.world().trim();
        if !world.is_empty() {
            scoped.push((WorldBookScope::Character, world.to_owned()));
        }
        if let Some(extra_books) = ch
            .data
            .extensions
            .get("extra_books")
            .and_then(Value::as_array)
        {
            for item in extra_books {
                if let Some(name) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    scoped.push((WorldBookScope::Character, name.to_owned()));
                }
            }
        }
    }
    scoped.extend(extra.iter().cloned());
    scoped
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn loads_nested_and_flat_persisted_world_info_settings() {
        let nested_doc = JsonDocument::from_serialize(&json!({
            "world_info_settings": {
                "world_info_depth": 7,
                "world_info_recursive": false,
                "world_info_max_recursion_steps": 2,
                "world_info_min_activations": 3,
                "world_info_min_activations_depth_max": 10,
                "world_info_case_sensitive": true,
                "world_info_match_whole_words": false,
                "world_info_use_group_scoring": true,
                "world_info_include_names": true,
                "world_info_character_strategy": 1,
                "world_info_budget": 40,
                "world_info_budget_cap": 1500
            }
        }))
        .expect("nested doc");

        let parsed = load_world_info_settings_from_doc(&nested_doc);
        assert_eq!(parsed.scan_depth, Some(7));
        assert_eq!(parsed.recursive, Some(false));
        assert_eq!(parsed.max_recursion_steps, Some(2));
        assert_eq!(parsed.min_activations, Some(3));
        assert_eq!(parsed.min_activations_depth_max, Some(10));
        assert_eq!(parsed.case_sensitive, Some(true));
        assert_eq!(parsed.match_whole_words, Some(false));
        assert_eq!(parsed.use_group_scoring, Some(true));
        assert_eq!(parsed.include_names, Some(true));
        assert_eq!(
            parsed.insertion_strategy,
            Some(WorldInfoInsertionStrategy::CharacterFirst)
        );
        assert_eq!(parsed.budget_pct, Some(0.40));
        assert_eq!(parsed.hard_token_cap, Some(1500));

        // Legacy flat fallback: explicit `0` preserves uncapped SillyTavern semantics (`Some(0)`),
        // while an absent key (`None`) falls back to `DEFAULT_WI_HARD_TOKEN_CAP`.
        let flat_doc = JsonDocument::from_serialize(&json!({
            "world_info_depth": 3,
            "world_info_character_strategy": 2,
            "world_info_budget": 250,
            "world_info_budget_cap": 0
        }))
        .expect("flat doc");
        let parsed_flat = load_world_info_settings_from_doc(&flat_doc);
        assert_eq!(parsed_flat.scan_depth, Some(3));
        assert_eq!(
            parsed_flat.insertion_strategy,
            Some(WorldInfoInsertionStrategy::GlobalFirst)
        );
        assert_eq!(parsed_flat.budget_pct, Some(DEFAULT_WI_BUDGET_PCT));
        assert_eq!(parsed_flat.hard_token_cap, Some(0));
        assert_eq!(parsed_flat.effective_hard_token_cap(None), 0);

        let mut forced = HashSet::new();
        forced.insert(("Lore".to_string(), "7".to_string()));
        let cfg = parsed.build_green_light_config(forced.clone(), "swipe".to_string(), 42);
        assert_eq!(cfg.scan_depth, 7);
        assert!(!cfg.recursive);
        assert_eq!(cfg.max_recursion_steps, 2);
        assert_eq!(cfg.min_activations, 3);
        assert_eq!(cfg.min_activations_depth_max, 10);
        assert!(cfg.case_sensitive);
        assert!(!cfg.match_whole_words);
        assert!(cfg.use_group_scoring);
        assert_eq!(
            cfg.insertion_strategy,
            WorldInfoInsertionStrategy::CharacterFirst
        );
        assert_eq!(cfg.forced_refs, forced);
        assert_eq!(cfg.generation_type, "swipe");
        assert_eq!(cfg.deterministic_seed, 42);

        assert_eq!(parsed.effective_budget_pct(None), 0.40);
        assert_eq!(parsed.effective_budget_pct(Some(0.60)), 0.60);
        assert_eq!(parsed.effective_hard_token_cap(None), 1500);
        assert_eq!(parsed.effective_hard_token_cap(Some(2048)), 2048);
        assert_eq!(
            LoadedWorldInfoSettings::default().effective_budget_pct(None),
            DEFAULT_WI_BUDGET_PCT
        );
        assert_eq!(
            LoadedWorldInfoSettings::default().effective_hard_token_cap(None),
            DEFAULT_WI_HARD_TOKEN_CAP
        );
        assert_eq!(
            LoadedWorldInfoSettings::default().effective_compiler_mode(None),
            WorldInfoCompilerMode::Legacy
        );
    }

    #[test]
    fn parses_world_info_compiler_mode_from_nested_and_flat_settings() {
        assert_eq!(
            WorldInfoCompilerMode::parse_str("compiler_local"),
            WorldInfoCompilerMode::CompilerLocal
        );
        assert_eq!(
            WorldInfoCompilerMode::parse_str("  COMPILER_LLM "),
            WorldInfoCompilerMode::CompilerLlm
        );
        assert_eq!(
            WorldInfoCompilerMode::parse_str("legacy"),
            WorldInfoCompilerMode::Legacy
        );
        assert_eq!(
            WorldInfoCompilerMode::parse_str("unknown"),
            WorldInfoCompilerMode::Legacy
        );

        let nested = JsonDocument::from_serialize(&json!({
            "world_info_settings": {
                "world_info_compiler_mode": "compiler_local"
            },
            "world_info_compiler_mode": "compiler_llm"
        }))
        .expect("nested");
        let parsed_nested = load_world_info_settings_from_doc(&nested);
        assert_eq!(
            parsed_nested.compiler_mode,
            Some(WorldInfoCompilerMode::CompilerLocal)
        );
        assert_eq!(
            parsed_nested.effective_compiler_mode(None),
            WorldInfoCompilerMode::CompilerLocal
        );
        assert_eq!(
            parsed_nested.effective_compiler_mode(Some(WorldInfoCompilerMode::Legacy)),
            WorldInfoCompilerMode::Legacy
        );

        let flat = JsonDocument::from_serialize(&json!({
            "world_info_compiler_mode": "compiler_llm"
        }))
        .expect("flat");
        let parsed_flat = load_world_info_settings_from_doc(&flat);
        assert_eq!(
            parsed_flat.compiler_mode,
            Some(WorldInfoCompilerMode::CompilerLlm)
        );
    }

    #[test]
    fn extracts_compiler_chat_turns_and_handles_assistant_only_fallback() {
        let msgs = vec![
            json!({ "is_system": true, "mes": "   " }),
            json!({ "is_user": false, "mes": "欢迎来到银月酒馆。" }),
            json!({ "is_user": true, "mes": "介绍一下银门。" }),
            json!({ "is_user": false, "mes": "银门位于塔顶。" }),
            json!({ "is_user": true, "mes": "我要打开第二道门。" }),
        ];
        let (history, user_input) = extract_compiler_chat_turns(&msgs);
        assert_eq!(user_input, "我要打开第二道门。");
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].0, "assistant");
        assert_eq!(history[1].0, "user");
        assert_eq!(history[2].0, "assistant");

        let greeting_only = vec![
            json!({ "is_system": true, "mes": "" }),
            json!({ "is_user": false, "mes": "开场白：星辰照亮城墙。" }),
        ];
        let (hist2, input2) = extract_compiler_chat_turns(&greeting_only);
        assert_eq!(input2, "开场白：星辰照亮城墙。");
        assert_eq!(hist2.len(), 1);
        assert_eq!(hist2[0].0, "assistant");
    }

    #[test]
    fn resolves_oai_settings_model_id_via_domain_source_mapping_without_cross_provider_leakage() {
        // 1. Real frontend custom key (`custom_model`) takes precedence over stale sibling provider keys.
        let custom_doc = JsonDocument::from_serialize(&json!({
            "oai_settings": {
                "chat_completion_source": "custom",
                "custom_model": "my-custom-model",
                "deepseek_model": "deepseek-flash"
            }
        }))
        .expect("custom_doc");
        assert_eq!(
            resolve_oai_settings_model_id(&custom_doc).as_deref(),
            Some("my-custom-model")
        );

        // 2. Legacy `custom_model_id` remains supported when `custom_model` is absent.
        let legacy_custom_doc = JsonDocument::from_serialize(&json!({
            "oai_settings": {
                "chat_completion_source": "custom",
                "custom_model_id": "legacy-custom-model",
                "deepseek_model": "deepseek-flash"
            }
        }))
        .expect("legacy_custom_doc");
        assert_eq!(
            resolve_oai_settings_model_id(&legacy_custom_doc).as_deref(),
            Some("legacy-custom-model")
        );

        // 3. Domain-mapped providers such as NanoGPT resolve directly.
        let nanogpt_doc = JsonDocument::from_serialize(&json!({
            "oai_settings": {
                "chat_completion_source": "nanogpt",
                "nanogpt_model": "nano-chat-v2",
                "openai_model": "gpt-4o-stale"
            }
        }))
        .expect("nanogpt_doc");
        assert_eq!(
            resolve_oai_settings_model_id(&nanogpt_doc).as_deref(),
            Some("nano-chat-v2")
        );

        // 4. Active provider with empty model MUST return None rather than borrowing another provider's stale model.
        let stale_sibling_doc = JsonDocument::from_serialize(&json!({
            "oai_settings": {
                "chat_completion_source": "custom",
                "custom_model": "   ",
                "deepseek_model": "deepseek-flash",
                "openai_model": "gpt-4o"
            }
        }))
        .expect("stale_sibling_doc");
        assert_eq!(resolve_oai_settings_model_id(&stale_sibling_doc), None);
    }
}
