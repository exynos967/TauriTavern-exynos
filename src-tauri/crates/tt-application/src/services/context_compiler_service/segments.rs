use std::collections::HashSet;

use serde_json::{Value, json};

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::TemplateSession;
use crate::services::world_info_engine_service::WorldInfoActivationResult;
use tt_contracts::observability::{
    ProvenancePieceDto, ProvenanceSegmentKind, ProvenanceSourceKind,
};
use tt_domain::models::agent::{AgentModelContentPart, AgentModelMessage, AgentModelRole};
use tt_domain::models::character::Character;
use tt_domain::models::chat_state::ChatStateVersion;
use tt_domain::models::preset::{PresetDocument, PresetPromptEntry};
use tt_domain::models::regex_script::RegexScript;

use super::ContextCompilerService;
use super::types::{CompileChatContextRequest, ContextLimits, PromptAssemblyState};

impl ContextCompilerService {
    /// === SEGMENT 1: Frozen StaticPrefix ===
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn assemble_static_prefix(
        &self,
        request: &CompileChatContextRequest,
        preset_static_prompts: &[&PresetPromptEntry],
        character: Option<&Character>,
        world_info: &WorldInfoActivationResult,
        effective_state: &ChatStateVersion,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
    ) -> Result<HashSet<String>, ApplicationError> {
        let mut static_sections = Vec::<String>::new();

        for p in preset_static_prompts {
            let rendered = template_session
                .evaluate_segment(&p.content, &format!("preset:{}", p.identifier), None)
                .await?;
            if rendered.trim().is_empty() {
                continue;
            }
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &rendered)
                .await;
            assembly.static_prefix_tokens += tok;
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::Preset,
                identifier: p.identifier.clone(),
                label: if p.name.is_empty() {
                    p.identifier.clone()
                } else {
                    p.name.clone()
                },
                tokens: tok,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(rendered);
        }

        if let Some(ch) = character {
            for (id, label, raw) in [
                (
                    "char_system_prompt",
                    "Character System Prompt",
                    ch.data.system_prompt.as_str(),
                ),
                (
                    "char_description",
                    "Character Description",
                    ch.description.as_str(),
                ),
                (
                    "char_personality",
                    "Character Personality",
                    ch.personality.as_str(),
                ),
                ("char_scenario", "Scenario", ch.scenario.as_str()),
                (
                    "char_mes_example",
                    "Example Dialogue",
                    ch.mes_example.as_str(),
                ),
            ] {
                if raw.trim().is_empty() {
                    continue;
                }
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
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::StaticPrefix,
                    source_kind: ProvenanceSourceKind::Character,
                    identifier: id.to_string(),
                    label: label.to_string(),
                    tokens: tok,
                    cache_pinned: true,
                    message_index: Some(0),
                });
                static_sections.push(rendered);
            }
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
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::Persona,
                identifier: "persona_description".to_string(),
                label: "Persona".to_string(),
                tokens: tok,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(rendered);
        }

        self.append_static_world_info_sections(
            world_info,
            template_session,
            regex_scripts,
            context_limits,
            assembly,
            &mut static_sections,
        )
        .await?;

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
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: inject.id.clone(),
                label: format!("Static Inject: {}", inject.id),
                tokens: tok,
                cache_pinned: true,
                message_index: Some(0),
            });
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
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: inject.id.clone(),
                label: format!("Static Inject: {}", inject.id),
                tokens: tok,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(inject.content);
        }

        // Consolidate all StaticPrefix sections (Preset + Character + Persona + L0 + Constant WI +
        // Agent system prompt) into a single System message so KV Cache prefixes and provider
        // system-block layouts stay strictly aligned at `messages[0]`.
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
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::StaticPrefix,
                source_kind: ProvenanceSourceKind::AgentSystem,
                identifier: "agentSystemPrompt".to_string(),
                label: "Agent System Prompt".to_string(),
                tokens: tok,
                cache_pinned: true,
                message_index: Some(0),
            });
            static_sections.push(agent_sys.to_owned());
        }

        if !static_sections.is_empty() {
            assembly.messages.push(AgentModelMessage {
                role: AgentModelRole::System,
                parts: vec![AgentModelContentPart::Text {
                    text: static_sections.join("\n\n"),
                }],
                provider_metadata: if has_agent_system_prompt {
                    json!({ "promptComponent": "agentSystemPrompt" })
                } else {
                    Value::Null
                },
            });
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
        world_info: &WorldInfoActivationResult,
        effective_state: &ChatStateVersion,
        emitted_static_inject_ids: &HashSet<String>,
        template_session: &TemplateSession,
        regex_scripts: &[RegexScript],
        context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
    ) -> Result<(), ApplicationError> {
        let mut tail_sections = Vec::<String>::new();

        self.append_ephemeral_world_info_section(
            world_info,
            template_session,
            regex_scripts,
            context_limits,
            assembly,
            &mut tail_sections,
        )
        .await?;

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
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: inject.id.clone(),
                label: format!("Dynamic Inject: {}", inject.id),
                tokens: tok,
                cache_pinned: false,
                message_index: Some(assembly.history_end_index),
            });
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
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::SceneState,
                identifier: "scene_anchors".to_string(),
                label: "Scene Anchors".to_string(),
                tokens: tok,
                cache_pinned: false,
                message_index: Some(assembly.history_end_index),
            });
            tail_sections.push(anchor_text);
        }

        for p in preset_tail_prompts {
            let rendered = template_session
                .evaluate_segment(&p.content, &format!("preset:{}", p.identifier), None)
                .await?;
            if rendered.trim().is_empty() {
                continue;
            }
            let tok = self
                .count_tokens(&context_limits.tokenizer_model, &rendered)
                .await;
            assembly.ephemeral_tail_tokens += tok;
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::Preset,
                identifier: p.identifier.clone(),
                label: if p.name.is_empty() {
                    p.identifier.clone()
                } else {
                    p.name.clone()
                },
                tokens: tok,
                cache_pinned: false,
                message_index: Some(assembly.history_end_index),
            });
            tail_sections.push(rendered);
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
                assembly.pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind: ProvenanceSourceKind::Character,
                    identifier: "post_history_instructions".to_string(),
                    label: "Post-History Instructions".to_string(),
                    tokens: tok,
                    cache_pinned: false,
                    message_index: Some(assembly.history_end_index),
                });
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
            assembly.pieces.push(ProvenancePieceDto {
                segment: ProvenanceSegmentKind::EphemeralTail,
                source_kind: ProvenanceSourceKind::TemplateInject,
                identifier: inject.id.clone(),
                label: format!("Template @INJECT: {}", inject.id),
                tokens: tok,
                cache_pinned: false,
                message_index: Some(assembly.history_end_index),
            });
            tail_sections.push(inject.content);
        }

        if !tail_sections.is_empty() {
            assembly.messages.push(AgentModelMessage {
                role: AgentModelRole::System,
                parts: vec![AgentModelContentPart::Text {
                    text: tail_sections.join("\n\n"),
                }],
                provider_metadata: Value::Null,
            });
        }
        Ok(())
    }

    pub(super) async fn append_generation_mode_prompts(
        &self,
        request: &CompileChatContextRequest,
        preset_doc: &PresetDocument,
        template_session: &TemplateSession,
        context_limits: &ContextLimits,
        assembly: &mut PromptAssemblyState,
    ) -> Result<(), ApplicationError> {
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

        if (request.continue_mode || request.generation_type == "continue")
            && let Some(nudge) = preset_doc
                .continue_nudge_prompt
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            && preset_doc
                .extra
                .get("continue_prefill")
                .and_then(Value::as_bool)
                != Some(true)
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
