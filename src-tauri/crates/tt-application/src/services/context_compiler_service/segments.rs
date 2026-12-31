use std::collections::HashSet;

use serde_json::{Value, json};

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::TemplateSession;
use crate::services::world_info_engine_service::WorldInfoActivationSession;
use tt_contracts::observability::{
    ProvenancePieceDto, ProvenanceSegmentKind, ProvenanceSourceKind,
};
use tt_domain::models::agent::{AgentModelContentPart, AgentModelMessage, AgentModelRole};
use tt_domain::models::character::Character;
use tt_domain::models::chat_state::ChatStateVersion;
use tt_domain::models::preset::{PresetDocument, PresetPromptEntry};
use tt_domain::models::regex_script::RegexScript;

use super::ContextCompilerService;
use super::history_budget::recompute_segment_token_totals;
use super::messages::{
    build_preset_entry_message, message_token_text, prepare_preset_entry_fields,
};
use super::replace_case_insensitive_literal;
use super::types::{
    CompileChatContextInput, ContextLimits, PromptAssemblyState, ResolvedCardFields,
};

fn flush_merged_system_sections(
    sections: &mut Vec<String>,
    pending_piece_indices: &mut Vec<usize>,
    provider_metadata: Value,
    assembly: &mut PromptAssemblyState,
) {
    if sections.is_empty() {
        pending_piece_indices.clear();
        return;
    }
    let msg_idx = assembly.messages.len();
    for piece_idx in pending_piece_indices.drain(..) {
        if let Some(piece) = assembly.pieces.get_mut(piece_idx) {
            piece.message_index = Some(msg_idx);
        }
    }
    assembly.messages.push(AgentModelMessage {
        role: AgentModelRole::System,
        parts: vec![AgentModelContentPart::Text {
            text: sections.join("\n\n"),
        }],
        provider_metadata,
    });
    sections.clear();
}

impl ContextCompilerService {
    /// === SEGMENT 1: Frozen StaticPrefix ===
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn assemble_static_prefix(
        &self,
        request: &CompileChatContextInput,
        preset_doc: &PresetDocument,
        is_group: bool,
        preset_static_prompts: &[&PresetPromptEntry],
        resolved_cards: &ResolvedCardFields,
        world_info_session: &mut WorldInfoActivationSession,
        effective_state: &ChatStateVersion,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
    ) -> Result<HashSet<String>, ApplicationError> {
        let mut static_sections = Vec::<String>::new();
        let mut pending_piece_indices = Vec::<usize>::new();
        let mut char_system_prompt_handled = false;

        for p in preset_static_prompts {
            let macro_snap = template_session.macro_engine_snapshot();
            let fields = prepare_preset_entry_fields(p, &macro_snap)?;
            let mut rendered = template_session
                .evaluate_segment(&p.content, &format!("preset:{}", p.identifier), None)
                .await?;

            if p.identifier == "main" {
                if p.forbid_overrides {
                    char_system_prompt_handled = true;
                } else if let Some(override_raw) = resolved_cards
                    .system_prompt
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    let evaluated_override = template_session
                        .evaluate_segment(override_raw, "character:char_system_prompt", None)
                        .await?;
                    rendered = replace_case_insensitive_literal(
                        &evaluated_override,
                        "{{original}}",
                        &rendered,
                    );
                    char_system_prompt_handled = true;
                }
            }

            if fields.is_none() && rendered.trim().is_empty() {
                continue;
            }

            let label = if p.name.is_empty() {
                p.identifier.clone()
            } else {
                p.name.clone()
            };

            if fields.is_some() || !p.role.eq_ignore_ascii_case("system") {
                flush_merged_system_sections(
                    &mut static_sections,
                    &mut pending_piece_indices,
                    Value::Null,
                    assembly,
                );
                let message = build_preset_entry_message(p, rendered, fields, None)?;
                let tok = self
                    .count_tokens(
                        &context_limits.tokenizer_model,
                        &message_token_text(&message),
                    )
                    .await;
                let msg_idx = assembly.messages.len();
                assembly.static_prefix_tokens += tok;
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::StaticPrefix,
                    source_kind: ProvenanceSourceKind::Preset,
                    identifier: p.identifier.clone(),
                    label,
                    tokens: tok,
                    cache_pinned: true,
                    message_index: Some(msg_idx),
                });
                assembly.messages.push(message);
            } else {
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                assembly.static_prefix_tokens += tok;
                let piece_idx = assembly.pieces.len();
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::StaticPrefix,
                    source_kind: ProvenanceSourceKind::Preset,
                    identifier: p.identifier.clone(),
                    label,
                    tokens: tok,
                    cache_pinned: true,
                    message_index: None,
                });
                pending_piece_indices.push(piece_idx);
                static_sections.push(rendered);
            }
        }

        for (id, label, raw_opt) in [
            (
                "char_system_prompt",
                "Character System Prompt",
                if char_system_prompt_handled {
                    None
                } else {
                    resolved_cards.system_prompt.as_deref()
                },
            ),
            (
                "char_description",
                "Character Description",
                resolved_cards.description.as_deref(),
            ),
            (
                "char_personality",
                "Character Personality",
                resolved_cards.personality.as_deref(),
            ),
            (
                "char_scenario",
                "Scenario",
                resolved_cards.scenario.as_deref(),
            ),
            (
                "char_mes_example",
                "Example Dialogue",
                resolved_cards.mes_example.as_deref(),
            ),
        ] {
            let Some(raw) = raw_opt.filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            let rendered = template_session
                .evaluate_segment(raw, &format!("character:{id}"), None)
                .await?;
            if rendered.trim().is_empty() {
                continue;
            }
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &rendered)
                .await;
            assembly.static_prefix_tokens += tok;
            let piece_idx = assembly.pieces.len();
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::Character,
                identifier: id.to_string(),
                label: label.to_string(),
                tokens: tok,
                cache_pinned: true,
                message_index: None,
            });
            pending_piece_indices.push(piece_idx);
            static_sections.push(rendered);
        }

        if let Some(persona) = request
            .persona_description
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let rendered = template_session
                .evaluate_segment(persona, "persona:description", None)
                .await?;
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &rendered)
                .await;
            assembly.static_prefix_tokens += tok;
            let piece_idx = assembly.pieces.len();
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::Persona,
                identifier: "persona_description".to_string(),
                label: "Persona".to_string(),
                tokens: tok,
                cache_pinned: true,
                message_index: None,
            });
            pending_piece_indices.push(piece_idx);
            static_sections.push(rendered);
        }

        let wi_pieces_before = assembly.pieces.len();
        self.append_static_world_info_sections(
            world_info_session,
            template_session,
            regex_scripts,
            context_limits,
            assembly,
            &mut static_sections,
        )
        .await?;
        pending_piece_indices.extend(wi_pieces_before..assembly.pieces.len());

        // Static persistent `@INJECT` blocks explicitly pinned to StaticPrefix.
        for inject in &effective_state.scene_working_set.persistent_injects {
            if !inject.static_prefix || inject.content.trim().is_empty() {
                continue;
            }
            let rendered = template_session
                .evaluate_segment(&inject.content, &format!("inject:{}", inject.id), None)
                .await?;
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &rendered)
                .await;
            assembly.static_prefix_tokens += tok;
            let piece_idx = assembly.pieces.len();
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: inject.id.clone(),
                label: format!("Static Inject: {}", inject.id),
                tokens: tok,
                cache_pinned: true,
                message_index: None,
            });
            pending_piece_indices.push(piece_idx);
            static_sections.push(rendered);
        }

        // Static `@INJECT` directives emitted dynamically during Segment 1 template evaluation.
        let mut emitted_static_inject_ids = HashSet::<String>::new();
        for inject in template_session
            .take_injects()
            .into_iter()
            .filter(|i| i.static_prefix && !i.content.trim().is_empty())
        {
            emitted_static_inject_ids.insert(inject.id.clone());
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &inject.content)
                .await;
            assembly.static_prefix_tokens += tok;
            let piece_idx = assembly.pieces.len();
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: inject.id.clone(),
                label: format!("Static Inject: {}", inject.id),
                tokens: tok,
                cache_pinned: true,
                message_index: None,
            });
            pending_piece_indices.push(piece_idx);
            static_sections.push(inject.content);
        }

        // Consolidate plain StaticPrefix sections (Preset + Character + Persona + L0 + Constant WI +
        // Agent system prompt) into a System message so KV Cache prefixes and provider
        // system-block layouts stay strictly aligned.
        let mut has_agent_system_prompt = false;
        if let Some(agent_sys) = request
            .agent_system_prompt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            has_agent_system_prompt = true;
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, agent_sys)
                .await;
            assembly.static_prefix_tokens += tok;
            let piece_idx = assembly.pieces.len();
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::AgentSystem,
                identifier: "agentSystemPrompt".to_string(),
                label: "Agent System Prompt".to_string(),
                tokens: tok,
                cache_pinned: true,
                message_index: None,
            });
            pending_piece_indices.push(piece_idx);
            static_sections.push(agent_sys.to_owned());
        }

        flush_merged_system_sections(
            &mut static_sections,
            &mut pending_piece_indices,
            if has_agent_system_prompt {
                json!({ "promptComponent": "agentSystemPrompt" })
            } else {
                Value::Null
            },
            assembly,
        );

        let chat_header_raw = if is_group {
            preset_doc.new_group_chat_prompt.as_deref()
        } else {
            preset_doc.new_chat_prompt.as_deref()
        };
        if let Some(raw_header) = chat_header_raw.filter(|s| !s.trim().is_empty()) {
            let source_label = if is_group {
                "preset:new_group_chat_prompt"
            } else {
                "preset:new_chat_prompt"
            };
            let rendered = template_session
                .evaluate_segment(raw_header, source_label, None)
                .await?;
            if !rendered.trim().is_empty() {
                let msg_idx = assembly.messages.len();
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                assembly.static_prefix_tokens += tok;
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::StaticPrefix,
                    source_kind: ProvenanceSourceKind::Preset,
                    identifier: if is_group {
                        "newGroupChatPrompt"
                    } else {
                        "newChatPrompt"
                    }
                    .to_string(),
                    label: if is_group {
                        "New Group Chat Prompt"
                    } else {
                        "New Chat Prompt"
                    }
                    .to_string(),
                    tokens: tok,
                    cache_pinned: true,
                    message_index: Some(msg_idx),
                });
                assembly.messages.push(AgentModelMessage {
                    role: AgentModelRole::System,
                    parts: vec![AgentModelContentPart::Text { text: rendered }],
                    provider_metadata: Value::Null,
                });
            }
        }

        assembly.static_prefix_end_index = assembly.messages.len();
        Ok(emitted_static_inject_ids)
    }

    /// === SEGMENT 3: Ephemeral Tail (Dynamic Reference Zone, never persisted to history) ===
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn assemble_ephemeral_tail(
        &self,
        preset_tail_prompts: &[&PresetPromptEntry],
        character: Option<&Character>,
        world_info_session: &mut WorldInfoActivationSession,
        effective_state: &ChatStateVersion,
        emitted_static_inject_ids: &HashSet<String>,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
        include_world_info: bool,
    ) -> Result<(), ApplicationError> {
        let mut tail_sections = Vec::<String>::new();
        let mut pending_piece_indices = Vec::<usize>::new();

        if include_world_info {
            let wi_pieces_before = assembly.pieces.len();
            self.append_ephemeral_world_info_section(
                world_info_session,
                template_session,
                regex_scripts,
                context_limits,
                assembly,
                &mut tail_sections,
            )
            .await?;
            pending_piece_indices.extend(wi_pieces_before..assembly.pieces.len());
        }

        // Dynamic persisted `@INJECT` entries from branch state.
        let mut dynamic_injects: Vec<_> = effective_state
            .scene_working_set
            .persistent_injects
            .iter()
            .filter(|i| !i.static_prefix && !i.content.trim().is_empty())
            .collect();
        dynamic_injects.sort_by_key(|i| i.priority);
        for inject in dynamic_injects {
            let rendered = template_session
                .evaluate_segment(&inject.content, &format!("inject:{}", inject.id), None)
                .await?;
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &rendered)
                .await;
            assembly.ephemeral_tail_tokens += tok;
            let piece_idx = assembly.pieces.len();
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: inject.id.clone(),
                label: format!("Dynamic Inject: {}", inject.id),
                tokens: tok,
                cache_pinned: false,
                message_index: None,
            });
            pending_piece_indices.push(piece_idx);
            tail_sections.push(rendered);
        }

        if !effective_state.scene_working_set.active_anchors.is_empty() {
            let anchor_text = format!(
                "<scene_anchors>\n{}\n</scene_anchors>",
                effective_state.scene_working_set.active_anchors.join("\n")
            );
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &anchor_text)
                .await;
            assembly.ephemeral_tail_tokens += tok;
            let piece_idx = assembly.pieces.len();
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::SceneState,
                identifier: "scene_anchors".to_string(),
                label: "Scene Anchors".to_string(),
                tokens: tok,
                cache_pinned: false,
                message_index: None,
            });
            pending_piece_indices.push(piece_idx);
            tail_sections.push(anchor_text);
        }

        for p in preset_tail_prompts {
            let macro_snap = template_session.macro_engine_snapshot();
            let fields = prepare_preset_entry_fields(p, &macro_snap)?;
            let rendered = template_session
                .evaluate_segment(&p.content, &format!("preset:{}", p.identifier), None)
                .await?;
            if fields.is_none() && rendered.trim().is_empty() {
                continue;
            }
            let label = if p.name.is_empty() {
                p.identifier.clone()
            } else {
                p.name.clone()
            };
            if fields.is_some() || !p.role.eq_ignore_ascii_case("system") {
                flush_merged_system_sections(
                    &mut tail_sections,
                    &mut pending_piece_indices,
                    Value::Null,
                    assembly,
                );
                let message = build_preset_entry_message(p, rendered, fields, None)?;
                let tok = self
                    .count_tokens(
                        &context_limits.tokenizer_model,
                        &message_token_text(&message),
                    )
                    .await;
                let msg_idx = assembly.messages.len();
                assembly.ephemeral_tail_tokens += tok;
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind: ProvenanceSourceKind::Preset,
                    identifier: p.identifier.clone(),
                    label,
                    tokens: tok,
                    cache_pinned: false,
                    message_index: Some(msg_idx),
                });
                assembly.messages.push(message);
            } else {
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                assembly.ephemeral_tail_tokens += tok;
                let piece_idx = assembly.pieces.len();
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind: ProvenanceSourceKind::Preset,
                    identifier: p.identifier.clone(),
                    label,
                    tokens: tok,
                    cache_pinned: false,
                    message_index: None,
                });
                pending_piece_indices.push(piece_idx);
                tail_sections.push(rendered);
            }
        }

        if let Some(post_instr) = character
            .map(|c| c.data.post_history_instructions.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            let rendered = template_session
                .evaluate_segment(post_instr, "character:post_history_instructions", None)
                .await?;
            if !rendered.trim().is_empty() {
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                assembly.ephemeral_tail_tokens += tok;
                let piece_idx = assembly.pieces.len();
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind: ProvenanceSourceKind::Character,
                    identifier: "post_history_instructions".to_string(),
                    label: "Post-History Instructions".to_string(),
                    tokens: tok,
                    cache_pinned: false,
                    message_index: None,
                });
                pending_piece_indices.push(piece_idx);
                tail_sections.push(rendered);
            }
        }

        // Dynamic `@INJECT` directives emitted during template evaluation across any segment.
        let mut emitted_dynamic_injects: Vec<_> = template_session
            .take_injects()
            .into_iter()
            .filter(|i| !emitted_static_inject_ids.contains(&i.id) && !i.content.trim().is_empty())
            .collect();
        emitted_dynamic_injects.sort_by_key(|i| i.priority);
        for inject in emitted_dynamic_injects {
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &inject.content)
                .await;
            assembly.ephemeral_tail_tokens += tok;
            let piece_idx = assembly.pieces.len();
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: inject.id.clone(),
                label: format!("Template @INJECT: {}", inject.id),
                tokens: tok,
                cache_pinned: false,
                message_index: None,
            });
            pending_piece_indices.push(piece_idx);
            tail_sections.push(inject.content);
        }

        flush_merged_system_sections(
            &mut tail_sections,
            &mut pending_piece_indices,
            Value::Null,
            assembly,
        );
        Ok(())
    }

    pub(super) async fn append_generation_mode_prompts(
        &self,
        request: &CompileChatContextInput,
        preset_doc: &PresetDocument,
        is_group: bool,
        template_session: &TemplateSession,
        context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
    ) -> Result<(), ApplicationError> {
        // Group nudge prompt for normal/swipe/regenerate turns when non-empty.
        if is_group
            && matches!(
                request.generation_type.as_str(),
                "normal" | "swipe" | "regenerate" | ""
            )
            && let Some(raw_nudge) = request
                .group_nudge_prompt
                .as_deref()
                .or(preset_doc.group_nudge_prompt.as_deref())
                .filter(|s| !s.trim().is_empty())
        {
            let rendered = template_session
                .evaluate_segment(raw_nudge, "generation:group_nudge", None)
                .await?;
            if !rendered.trim().is_empty() {
                let msg_idx = assembly.messages.len();
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                assembly.ephemeral_tail_tokens += tok;
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind: ProvenanceSourceKind::TemplateInject,
                    identifier: "groupNudge".to_string(),
                    label: "Group Nudge".to_string(),
                    tokens: tok,
                    cache_pinned: false,
                    message_index: Some(msg_idx),
                });
                assembly.messages.push(AgentModelMessage {
                    role: AgentModelRole::System,
                    parts: vec![AgentModelContentPart::Text { text: rendered }],
                    provider_metadata: Value::Null,
                });
            }
        }

        if request.generation_type == "quiet" {
            let quiet_prompt_text = request
                .quiet_prompt
                .as_deref()
                .filter(|s| !s.trim().is_empty());
            let quiet_image = request
                .quiet_image
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let rendered = match quiet_prompt_text {
                Some(raw) => {
                    template_session
                        .evaluate_segment(raw, "generation:quiet_prompt", None)
                        .await?
                }
                None => String::new(),
            };
            if !rendered.trim().is_empty() || quiet_image.is_some() {
                let msg_idx = assembly.messages.len();
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                assembly.ephemeral_tail_tokens += tok;
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind: ProvenanceSourceKind::TemplateInject,
                    identifier: "quietPrompt".to_string(),
                    label: "Quiet Prompt".to_string(),
                    tokens: tok,
                    cache_pinned: false,
                    message_index: Some(msg_idx),
                });
                let mut parts = Vec::new();
                if !rendered.trim().is_empty() {
                    parts.push(AgentModelContentPart::Text { text: rendered });
                }
                if let Some(img) = quiet_image {
                    parts.push(AgentModelContentPart::Media {
                        mime_type: infer_data_url_mime(img).to_string(),
                        value: json!({
                            "type": "image_url",
                            "image_url": { "url": img }
                        }),
                    });
                }
                let role = if quiet_image.is_some() {
                    AgentModelRole::User
                } else {
                    AgentModelRole::System
                };
                assembly.messages.push(AgentModelMessage {
                    role,
                    parts,
                    provider_metadata: Value::Null,
                });
            }
        }

        let is_continue = request.continue_mode || request.generation_type == "continue";
        let effective_continue_prefill = request.continue_prefill
            || preset_doc
                .extra
                .get("continue_prefill")
                .and_then(Value::as_bool)
                == Some(true);
        if is_continue {
            if effective_continue_prefill {
                // Keep the last assistant message as continuation prefill at the very end
                // (moving it past any EphemeralTail system blocks) without injecting `continue_nudge_prompt`,
                // and mark it `continuePrefill` so Moonshot preserves its literal `<think>` text.
                if assembly.history_end_index > assembly.static_prefix_end_index {
                    let last_hist_idx = assembly.history_end_index - 1;
                    let is_plain_assistant =
                        assembly.messages.get(last_hist_idx).is_some_and(|msg| {
                            msg.role == AgentModelRole::Assistant
                                && !msg
                                    .parts
                                    .iter()
                                    .any(|p| matches!(p, AgentModelContentPart::ToolCall { .. }))
                        });
                    if is_plain_assistant {
                        if let Some(msg) = assembly.messages.get_mut(last_hist_idx) {
                            if !msg.provider_metadata.is_object() {
                                msg.provider_metadata = json!({});
                            }
                            if let Some(map) = msg.provider_metadata.as_object_mut() {
                                map.insert(
                                    "promptComponent".to_string(),
                                    Value::String("continuePrefill".to_string()),
                                );
                            }
                        }
                        if assembly.messages.len() > assembly.history_end_index {
                            let prefill_msg = assembly.messages.remove(last_hist_idx);
                            let new_tail_idx = assembly.messages.len();
                            assembly.messages.push(prefill_msg);
                            assembly.history_end_index -= 1;
                            for piece in &mut assembly.pieces {
                                if let Some(idx) = piece.message_index {
                                    if idx == last_hist_idx {
                                        piece.segment = ProvenanceSegmentKind::EphemeralTail;
                                        piece.message_index = Some(new_tail_idx);
                                        piece.cache_pinned = false;
                                    } else if idx > last_hist_idx {
                                        piece.message_index = Some(idx - 1);
                                    }
                                }
                            }
                            recompute_segment_token_totals(assembly);
                        }
                    }
                }
            } else if let Some(nudge) = preset_doc
                .continue_nudge_prompt
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                let rendered = template_session
                    .evaluate_segment(nudge, "generation:continue_nudge", None)
                    .await?;
                if !rendered.trim().is_empty() {
                    let msg_idx = assembly.messages.len();
                    let tok = self
                        .count_tokens(&context_limits.tokenizer_model, &rendered)
                        .await;
                    assembly.ephemeral_tail_tokens += tok;
                    assembly.pieces.push(ProvenancePieceDto {
                        segment: ProvenanceSegmentKind::EphemeralTail,
                        source_kind: ProvenanceSourceKind::TemplateInject,
                        identifier: "continueNudge".to_string(),
                        label: "Continue Nudge".to_string(),
                        tokens: tok,
                        cache_pinned: false,
                        message_index: Some(msg_idx),
                    });
                    assembly.messages.push(AgentModelMessage {
                        role: AgentModelRole::System,
                        parts: vec![AgentModelContentPart::Text { text: rendered }],
                        provider_metadata: Value::Null,
                    });
                }
            }
        }

        if request.generation_type == "impersonate"
            && let Some(impersonate_prompt) = request
                .impersonate_prompt
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        {
            let rendered = template_session
                .evaluate_segment(impersonate_prompt, "generation:impersonate_prompt", None)
                .await?;
            if !rendered.trim().is_empty() {
                let msg_idx = assembly.messages.len();
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                assembly.ephemeral_tail_tokens += tok;
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind: ProvenanceSourceKind::TemplateInject,
                    identifier: "impersonatePrompt".to_string(),
                    label: "Impersonate Prompt".to_string(),
                    tokens: tok,
                    cache_pinned: false,
                    message_index: Some(msg_idx),
                });
                assembly.messages.push(AgentModelMessage {
                    role: AgentModelRole::System,
                    parts: vec![AgentModelContentPart::Text { text: rendered }],
                    provider_metadata: Value::Null,
                });
            }
        }

        if let Some(raw_bias) = request
            .prompt_bias
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let rendered = template_session
                .evaluate_segment(raw_bias, "generation:prompt_bias", None)
                .await?;
            if !rendered.trim().is_empty() {
                let msg_idx = assembly.messages.len();
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                assembly.ephemeral_tail_tokens += tok;
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind: ProvenanceSourceKind::TemplateInject,
                    identifier: "promptBias".to_string(),
                    label: "Prompt Bias".to_string(),
                    tokens: tok,
                    cache_pinned: false,
                    message_index: Some(msg_idx),
                });
                let role = if request.prompt_bias_is_user {
                    AgentModelRole::User
                } else {
                    AgentModelRole::Assistant
                };
                assembly.messages.push(AgentModelMessage {
                    role,
                    parts: vec![AgentModelContentPart::Text { text: rendered }],
                    provider_metadata: json!({ "promptComponent": "promptBias" }),
                });
            }
        }

        if let Some(task_prompt) = request
            .agent_task_prompt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let msg_idx = assembly.messages.len();
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, task_prompt)
                .await;
            assembly.ephemeral_tail_tokens += tok;
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::AgentTask,
                identifier: "agentTask".to_string(),
                label: "Agent Task".to_string(),
                tokens: tok,
                cache_pinned: false,
                message_index: Some(msg_idx),
            });
            assembly.messages.push(AgentModelMessage {
                role: AgentModelRole::User,
                parts: vec![AgentModelContentPart::Text {
                    text: task_prompt.to_owned(),
                }],
                provider_metadata: json!({ "promptComponent": "agentTask" }),
            });
        }

        // Literal tail prompt (`quietToolRequest` / output revision): appended verbatim at the
        // very end of EphemeralTail with ZERO macro, EJS, or regex mutation.
        if let Some(literal) = request
            .literal_tail_prompt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let msg_idx = assembly.messages.len();
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, literal)
                .await;
            assembly.ephemeral_tail_tokens += tok;
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: "literalTailPrompt".to_string(),
                label: "Literal Tail Prompt".to_string(),
                tokens: tok,
                cache_pinned: false,
                message_index: Some(msg_idx),
            });
            assembly.messages.push(AgentModelMessage {
                role: AgentModelRole::User,
                parts: vec![AgentModelContentPart::Text {
                    text: literal.to_owned(),
                }],
                provider_metadata: Value::Null,
            });
        }
        Ok(())
    }
}

fn infer_data_url_mime(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix("data:")
        && let Some((mime, _)) = rest.split_once(';')
        && !mime.trim().is_empty()
    {
        return mime.trim();
    }
    "image/png"
}
