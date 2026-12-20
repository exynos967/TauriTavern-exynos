use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::TemplateSession;
use crate::services::regex_service::RegexService;
use crate::services::world_info_engine_service::{
    WorldInfoActivationRequest, WorldInfoActivationResult,
};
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
    CompileChatContextRequest, ContextLimits, DEFAULT_WI_BUDGET_PCT, DEFAULT_WI_HARD_TOKEN_CAP,
    PromptAssemblyState,
};

impl ContextCompilerService {
    pub(super) async fn collect_all_scoped_world_books(
        &self,
        character: Option<&Character>,
        header_meta: Option<&Value>,
        extra_world_books: &[(WorldBookScope, String)],
    ) -> Vec<(WorldBookScope, String)> {
        let stored_global_worldbooks: Vec<String> = self
            .settings_repository
            .load_user_settings()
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
    pub(super) async fn activate_world_info_for_chat(
        &self,
        request: &CompileChatContextRequest,
        scoped_books: Vec<(WorldBookScope, String)>,
        raw_messages: &[Value],
        character: Option<&Character>,
        effective_state: &ChatStateVersion,
        context_limits: &ContextLimits,
        deterministic_seed: u64,
        template_session: &TemplateSession,
    ) -> Result<WorldInfoActivationResult, ApplicationError> {
        let world_info = if request.include_world_info && !scoped_books.is_empty() {
            let mut scan_messages: Vec<String> = raw_messages
                .iter()
                .filter_map(|m| m.get("mes").and_then(Value::as_str).map(ToOwned::to_owned))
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
                character_description: character.map(|c| c.description.clone()),
                character_personality: character.map(|c| c.personality.clone()),
                character_depth_prompt: character
                    .and_then(|c| c.data.extensions.get("depth_prompt"))
                    .and_then(|v| v.get("prompt"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                scenario: character.map(|c| c.scenario.clone()),
                creator_notes: character.map(|c| c.creator_notes.clone()),
                timed_state: effective_state.scene_working_set.timed_world_info.clone(),
            };
            let wi_req = WorldInfoActivationRequest {
                scoped_books,
                scan,
                green_light_config: GreenLightConfig {
                    generation_type: request.generation_type.clone(),
                    deterministic_seed,
                    insertion_strategy: WorldInfoInsertionStrategy::Evenly,
                    ..Default::default()
                },
                compilation_mode: request.compilation_mode,
                context_limit: context_limits.context,
                budget_pct: request
                    .world_info_budget_pct
                    .unwrap_or(DEFAULT_WI_BUDGET_PCT),
                hard_token_cap: request
                    .world_info_hard_token_cap
                    .unwrap_or(DEFAULT_WI_HARD_TOKEN_CAP),
                tokenizer_model: context_limits.tokenizer_model.clone(),
                local_embedding_model: LocalEmbeddingModel::default(),
                ..Default::default()
            };
            let wi_macros = template_session.macro_engine_snapshot();
            self.world_info_engine
                .activate_for_context(&wi_req, &wi_macros)
                .await?
        } else {
            WorldInfoActivationResult {
                next_timed_state: effective_state.scene_working_set.timed_world_info.clone(),
                ..Default::default()
            }
        };

        for (outlet_name, outlet_val) in &world_info.outlets {
            template_session.set_outlet(outlet_name.clone(), outlet_val.clone());
        }

        Ok(world_info)
    }

    pub(super) async fn append_static_world_info_sections(
        &self,
        world_info: &WorldInfoActivationResult,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
        static_sections: &mut Vec<String>,
    ) -> Result<(), ApplicationError> {
        // WorldInfo L0 Catalog (deterministic, <= 2,000 tokens).
        if !world_info.l0_catalog_text.is_empty() {
            let block = format!(
                "<worldinfo_catalog>\n{}\n</worldinfo_catalog>",
                world_info.l0_catalog_text
            );
            assembly.static_prefix_tokens += world_info.l0_catalog_tokens;
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::WorldinfoL0,
                identifier: "worldinfo_l0_catalog".to_string(),
                label: "WorldInfo L0 Catalog".to_string(),
                tokens: world_info.l0_catalog_tokens,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(block);
        }

        // Core Constant (Blue-Light) WorldInfo entries (EJS + Macro + WorldInfo prompt regex).
        for item in &world_info.static_constant_entries {
            let source_label = format!("worldinfo:{}", item.entry.canonical_ref());
            let evaluated = template_session
                .evaluate_segment_in_book(
                    &item.rendered_text,
                    &source_label,
                    Some(&item.entry.book_name),
                    None,
                )
                .await?;
            let wi_macros = template_session.macro_engine_snapshot();
            let rendered = RegexService::apply_preloaded_scripts(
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
            let tok = if rendered == item.rendered_text {
                item.tokens
            } else {
                self.count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await
            };
            assembly.static_prefix_tokens += tok;
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::WorldinfoL2,
                identifier: item.entry.canonical_ref(),
                label: if item.entry.comment.is_empty() {
                    item.entry.canonical_ref()
                } else {
                    item.entry.comment.clone()
                },
                tokens: tok,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(rendered);
        }
        Ok(())
    }

    pub(super) async fn append_ephemeral_world_info_section(
        &self,
        world_info: &WorldInfoActivationResult,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
        tail_sections: &mut Vec<String>,
    ) -> Result<(), ApplicationError> {
        if world_info.ephemeral_dynamic_entries.is_empty() {
            return Ok(());
        }
        let mut wi_blocks = Vec::with_capacity(world_info.ephemeral_dynamic_entries.len());
        for item in &world_info.ephemeral_dynamic_entries {
            let source_label = format!("worldinfo:{}", item.entry.canonical_ref());
            let evaluated = template_session
                .evaluate_segment_in_book(
                    &item.rendered_text,
                    &source_label,
                    Some(&item.entry.book_name),
                    None,
                )
                .await?;
            let wi_macros = template_session.macro_engine_snapshot();
            let rendered = RegexService::apply_preloaded_scripts(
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
            let tok = if rendered == item.rendered_text {
                item.tokens
            } else {
                self.count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await
            };
            assembly.ephemeral_tail_tokens += tok;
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
                tokens: tok,
                cache_pinned: false,
                message_index: Some(assembly.history_end_index),
            });
            wi_blocks.push(rendered);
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
            let rendered = RegexService::apply_preloaded_scripts(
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
