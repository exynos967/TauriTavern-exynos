use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::TemplateSession;
use crate::services::world_info_engine_service::{
    WorldInfoActivationRequest, WorldInfoActivationResult, WorldInfoActivationSession,
    WorldInfoRenderContext,
};
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::observability::{
    ProvenancePieceDto, ProvenanceSegmentKind, ProvenanceSourceKind,
};
use tt_domain::models::agent::{AgentModelContentPart, AgentModelMessage, AgentModelRole};
use tt_domain::models::character::Character;
use tt_domain::models::chat_state::ChatStateVersion;
use tt_domain::models::regex_script::{RegexExecutionOptions, RegexPlacement, RegexScript};
use tt_domain::models::world_info::inject::{
    InjectTargetMessage, WorldInfoInjectRole, WorldInfoInjectSpec, collect_world_info_injects,
    resolve_world_info_inject_index,
};
use tt_domain::models::world_info::matcher::{GreenLightConfig, GreenLightScanContext};
use tt_domain::models::world_info::{WorldBookScope, WorldEntry, WorldInfoInsertionStrategy};
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;

use super::ContextCompilerService;
use super::messages::message_plain_text;
use super::types::{
    CompileChatContextInput, ContextLimits, DEFAULT_WI_BUDGET_PCT, DEFAULT_WI_HARD_TOKEN_CAP,
    PromptAssemblyState, ResolvedCardFields,
};
use tt_domain::json_document::JsonDocument;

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
        mut scoped_books: Vec<(WorldBookScope, String)>,
        raw_messages: &[Value],
        character: Option<&Character>,
        resolved_cards: &ResolvedCardFields,
        effective_state: &ChatStateVersion,
        context_limits: &ContextLimits,
        deterministic_seed: u64,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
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
            let wi_settings = self
                .settings_repository
                .load_shared_user_settings()
                .await
                .ok()
                .map(|stored| load_world_info_settings_from_doc(&stored.settings))
                .unwrap_or_default();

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
                forced_refs,
                request.generation_type.clone(),
                deterministic_seed,
            );

            // Standard single-turn chat uses strict deterministic activation (no unsolicited
            // FTS5/Vector/Graph Tier C padding); Agent mode keeps 4-path hybrid recall.
            let enable_hybrid_recall = request.compilation_mode == CompilationMode::Agent;
            let wi_req = WorldInfoActivationRequest {
                scoped_books,
                scan,
                green_light_config,
                compilation_mode: request.compilation_mode,
                context_limit: context_limits.context,
                budget_pct: wi_settings.effective_budget_pct(request.world_info_budget_pct),
                hard_token_cap: wi_settings
                    .effective_hard_token_cap(request.world_info_hard_token_cap),
                tokenizer_model: context_limits.tokenizer_model.clone(),
                enable_fts: enable_hybrid_recall,
                enable_vector: enable_hybrid_recall,
                enable_graph: enable_hybrid_recall,
                local_embedding_model: LocalEmbeddingModel::default(),
                ..Default::default()
            };
            let wi_macros = template_session.macro_engine_snapshot();
            let mut session = self
                .world_info_engine
                .begin_activation(&wi_req, &wi_macros)
                .await?;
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
        let wi_macros = template_session.macro_engine_snapshot();
        let render_ctx = WorldInfoRenderContext {
            template_session,
            regex_scripts,
            js_regex_fallback: self.regex_service.js_regex_fallback(),
        };
        self.world_info_engine
            .admit_static_stage(world_info_session, &wi_macros, Some(&render_ctx))
            .await?;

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
        _context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
        tail_sections: &mut Vec<String>,
    ) -> Result<(), ApplicationError> {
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
        if !include_world_info || active_world_books.is_empty() {
            return Ok(());
        }

        let already_activated_refs: HashSet<String> = world_info
            .static_constant_entries
            .iter()
            .chain(world_info.ephemeral_dynamic_entries.iter())
            .map(|item| item.entry.canonical_ref())
            .collect();
        let snapshot = template_session.active_world_entries_snapshot();
        let refs_view: Vec<(&str, &[WorldEntry])> = snapshot
            .iter()
            .map(|(book, entries)| (book.as_str(), entries.as_slice()))
            .collect();
        let inject_specs =
            collect_world_info_injects(&refs_view, deterministic_seed, &already_activated_refs);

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
            if rendered.trim().is_empty() {
                continue;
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
            let base_segment = if insert_idx <= assembly.static_prefix_end_index {
                assembly.static_prefix_end_index += batch_len;
                assembly.history_end_index += batch_len;
                ProvenanceSegmentKind::StaticPrefix
            } else if insert_idx <= assembly.history_end_index {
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
        Ok(())
    }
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
    }
}
