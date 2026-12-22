use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::errors::ApplicationError;
use crate::services::agent_profile_service::{
    ensure_profile_model_configured, materialize_agent_system_prompt,
};
use crate::services::prompt_template_service::TemplateSessionInit;
use crate::services::world_info_engine_service::WorldInfoActivationResult;
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::observability::{
    PromptProvenanceDto, ProvenancePieceDto, ProvenanceSegmentKind, ProvenanceSourceKind,
};
use tt_contracts::prompt_template::TemplateEvalMode;
use tt_domain::macro_engine::{MacroCompileInputs, MacroEngine};
use tt_domain::models::agent::profile::AgentModelBindingMode;
use tt_domain::models::agent::{
    AgentChatRef, AgentInvocationExitPolicy, AgentModelContentPart, AgentModelMessage,
    AgentModelRole,
};
use tt_domain::models::chat_state::{ChatStateVersion, SceneWorkingSet};
use tt_domain::models::tavern_helper::extract_preset_tavern_variables;

use super::ContextCompilerService;
use super::macros_and_ejs::derive_seed;
use super::messages::message_plain_text;
use super::preset::resolve_context_limits;
use super::types::{
    CompileAgentInvocationRequest, CompileChatContextRequest, CompileSessionContextRequest,
    CompiledContext,
};

impl ContextCompilerService {
    /// Compiles a Chat Agent invocation (Root, Delegated SubAgent, or Handoff) 100% in-process
    /// in Rust without any cross-WebView `prompt_assembly_requested` roundtrip.
    pub async fn compile_agent_invocation(
        &self,
        request: CompileAgentInvocationRequest,
    ) -> Result<CompiledContext, ApplicationError> {
        ensure_profile_model_configured(&request.profile)?;
        let agent_system_prompt = materialize_agent_system_prompt(
            &request.visible_tools,
            &request.profile,
            request.exit_policy,
        );

        let (preset_name, inline_preset) = self
            .resolve_profile_preset(&request.profile, request.root_prompt_snapshot.as_ref())
            .await?;

        let (connection_ref, model_id, fallback_conn_params) = self
            .resolve_profile_model_params(&request.profile, request.root_prompt_snapshot.as_ref())
            .await?;

        let chat_ref = request.chat_ref.clone().unwrap_or(AgentChatRef::Group {
            chat_id: request.stable_chat_id.clone(),
        });

        let mut compiled = self
            .compile_chat_context(CompileChatContextRequest {
                chat_ref,
                stable_chat_id: request.stable_chat_id.clone(),
                generation_type: request.generation_type,
                preset_name,
                inline_preset,
                connection_ref,
                model_id,
                user_name: None,
                persona_description: None,
                extra_world_books: Vec::new(),
                compilation_mode: CompilationMode::Agent,
                read_only_preview: true,
                agent_system_prompt: Some(agent_system_prompt),
                agent_task_prompt: request.agent_task_prompt,
                cache_scope_suffix: Some(request.invocation_id),
                up_to_message_count: request.up_to_message_count,
                world_info_budget_pct: None,
                world_info_hard_token_cap: None,
                evaluate_ejs: request.evaluate_ejs.unwrap_or(true),
                extension_prompts: Vec::new(),
                include_world_info: request.profile.context.include_activated_world_info,
                active_character_name: None,
                group_member_names: Vec::new(),
                quiet_prompt: None,
                quiet_image: None,
                impersonate_prompt: None,
                continue_mode: false,
                character_id: None,
            })
            .await?;

        for (k, v) in fallback_conn_params {
            compiled.generation_parameters.insert(k, v);
        }

        // Inherit any remaining root generation parameters (e.g. custom endpoints) when profile
        // uses `CurrentPromptSnapshot` model mode, without clobbering captured model bindings.
        if request.profile.model.mode == AgentModelBindingMode::CurrentPromptSnapshot
            && let Some(root_gen) = request.root_prompt_snapshot.as_ref().and_then(|s| {
                s.get("generationParameters")
                    .or_else(|| s.get("chatCompletionPayload"))
                    .or_else(|| s.get("generateData"))
                    .and_then(Value::as_object)
            })
        {
            for (k, v) in root_gen {
                if !matches!(
                    k.as_str(),
                    "messages" | "prompt" | "tools" | "tool_choice" | "stream"
                ) {
                    compiled
                        .generation_parameters
                        .entry(k.clone())
                        .or_insert_with(|| v.clone());
                }
            }
        }

        // Preserve captured macro context from root frozen snapshot when present so child
        // workspace skills and shell JS render identical frozen macro values.
        if let Some(root_snap) = request.root_prompt_snapshot.as_ref()
            && let Some(macro_ctx) = root_snap.pointer("/frozenRunInputSnapshot/macroContext")
            && let Ok(captured_macros) = MacroEngine::from_context(
                macro_ctx,
                root_snap.pointer("/frozenRunInputSnapshot/promptInputs/extensionPrompts"),
            )
        {
            compiled.macro_engine = Arc::new(captured_macros);
        }

        Ok(compiled)
    }

    /// Compiles a persistent Session run (both initial start and context-compaction rebuild)
    /// 100% in-process in Rust without any frontend broker roundtrip.
    pub async fn compile_session_context(
        &self,
        request: CompileSessionContextRequest,
    ) -> Result<CompiledContext, ApplicationError> {
        ensure_profile_model_configured(&request.profile)?;
        let agent_system_prompt = materialize_agent_system_prompt(
            &request.visible_tools,
            &request.profile,
            AgentInvocationExitPolicy::ReplyAllowed,
        );

        let (preset_name, inline_preset) =
            self.resolve_profile_preset(&request.profile, None).await?;
        let (resolved_preset_name, preset_doc) = self
            .load_preset_document(preset_name.as_deref(), inline_preset.as_ref())
            .await?;

        let mut generation_parameters = preset_doc.generation_parameters_map();
        let (connection_ref, model_id, fallback_conn_params) = self
            .resolve_profile_model_params(&request.profile, None)
            .await?;
        let accepts_images = request.accepts_images;
        if let (Some(conn_ref), Some(model_id)) = (connection_ref.as_deref(), model_id.as_deref()) {
            self.llm_connection_service
                .apply_connection_to_payload(conn_ref, model_id, &mut generation_parameters)
                .await?;
        }
        for (k, v) in fallback_conn_params {
            generation_parameters.entry(k).or_insert(v);
        }
        if !generation_parameters.contains_key("chat_completion_source") {
            generation_parameters.insert(
                "chat_completion_source".to_string(),
                Value::String("openai".to_string()),
            );
        }

        let context_limits = resolve_context_limits(&preset_doc, &generation_parameters);
        let global_variables = self.chat_state_service.get_global_variables().await?;
        let preset_variables = extract_preset_tavern_variables(&preset_doc.extra);
        let macro_engine = MacroEngine::from_compile_inputs(MacroCompileInputs {
            user_name: "User".to_string(),
            char_name: request.profile.display_name.clone(),
            model: generation_parameters
                .get("model")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            global_variables: global_variables.clone(),
            preset_variables: preset_variables.clone(),
            seed: derive_seed(&request.session_id, request.session_groups.len(), "session"),
            ..Default::default()
        });
        let quick_replies_json =
            crate::services::prompt_template_service::load_quick_replies_index(
                self.settings_repository.as_ref(),
            )
            .await;
        let template_session = self
            .prompt_template_service
            .begin_session(TemplateSessionInit {
                mode: TemplateEvalMode::ReadOnlyPreview,
                character: None,
                chat_messages: Vec::new(),
                active_world_books: Vec::new(),
                global_variables,
                preset_variables,
                character_variables: Map::new(),
                local_variables: Map::new(),
                message_variables: Map::new(),
                evaluate_ejs: request.evaluate_ejs.unwrap_or(true),
                materialize_initial_into_local: false,
                macro_engine,
                preset_json: serde_json::to_value(&preset_doc).unwrap_or(Value::Null),
                quick_replies_json,
            })
            .await?;

        let (preset_static_prompts, preset_tail_prompts) = preset_doc.split_prompt_segments();
        let mut messages = Vec::<AgentModelMessage>::new();
        let mut pieces = Vec::<ProvenancePieceDto>::new();
        let mut static_prefix_tokens = 0usize;
        let mut history_tokens = 0usize;
        let mut ephemeral_tail_tokens = 0usize;

        // === Segment 1: StaticPrefix ===
        let mut static_blocks = Vec::<String>::new();
        for p in &preset_static_prompts {
            let rendered = template_session
                .evaluate_segment(&p.content, &format!("preset:{}", p.identifier), None)
                .await?;
            if !rendered.trim().is_empty() {
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                static_prefix_tokens += tok;
                pieces.push(ProvenancePieceDto {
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
                static_blocks.push(rendered);
            }
        }
        let sys_tok = self
            .count_tokens(&context_limits.tokenizer_model, &agent_system_prompt)
            .await;
        static_prefix_tokens += sys_tok;
        pieces.push(ProvenancePieceDto {
            segment: ProvenanceSegmentKind::StaticPrefix,
            source_kind: ProvenanceSourceKind::AgentSystem,
            identifier: "agentSystemPrompt".to_string(),
            label: "Agent System Prompt".to_string(),
            tokens: sys_tok,
            cache_pinned: true,
            message_index: Some(0),
        });
        static_blocks.push(agent_system_prompt);
        messages.push(AgentModelMessage {
            role: AgentModelRole::System,
            parts: vec![AgentModelContentPart::Text {
                text: static_blocks.join("\n\n"),
            }],
            provider_metadata: json!({ "promptComponent": "agentSystemPrompt" }),
        });

        let static_prefix_end_index = messages.len();

        // === Segment 2: Append-Only Session History ===
        for (group_idx, group) in request.session_groups.into_iter().enumerate() {
            for msg in group {
                let msg_idx = messages.len();
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &message_plain_text(&msg))
                    .await;
                history_tokens += tok;
                pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::History,
                    source_kind: ProvenanceSourceKind::Chat,
                    identifier: format!("session_group:{group_idx}"),
                    label: format!("Session Turn #{group_idx}"),
                    tokens: tok,
                    cache_pinned: true,
                    message_index: Some(msg_idx),
                });
                messages.push(msg);
            }
        }
        let history_end_index = messages.len();

        // === Segment 3: EphemeralTail ===
        let mut tail_blocks = Vec::<String>::new();
        for p in &preset_tail_prompts {
            let rendered = template_session
                .evaluate_segment(&p.content, &format!("preset:{}", p.identifier), None)
                .await?;
            if !rendered.trim().is_empty() {
                let tok = self
                    .count_tokens(&context_limits.tokenizer_model, &rendered)
                    .await;
                ephemeral_tail_tokens += tok;
                pieces.push(ProvenancePieceDto {
                    segment: ProvenanceSegmentKind::EphemeralTail,
                    source_kind: ProvenanceSourceKind::Preset,
                    identifier: p.identifier.clone(),
                    label: p.name.clone(),
                    tokens: tok,
                    cache_pinned: false,
                    message_index: Some(history_end_index),
                });
                tail_blocks.push(rendered);
            }
        }
        if !tail_blocks.is_empty() {
            messages.push(AgentModelMessage {
                role: AgentModelRole::System,
                parts: vec![AgentModelContentPart::Text {
                    text: tail_blocks.join("\n\n"),
                }],
                provider_metadata: Value::Null,
            });
        }

        let (finalized_tpl, template_trace) = template_session.finalize().into_trace();
        let cache_scope = format!("session:{}:{}", request.session_id, request.invocation_id);
        let total_tokens = static_prefix_tokens + history_tokens + ephemeral_tail_tokens;
        let provenance = PromptProvenanceDto {
            static_prefix_end_index,
            history_end_index,
            total_tokens,
            static_prefix_tokens,
            history_tokens,
            ephemeral_tail_tokens,
            pieces,
            world_info_trace: None,
            template_trace,
        };

        let empty_state = ChatStateVersion::empty_root(
            &request.session_id,
            chrono::Utc::now().timestamp_millis(),
        );

        Ok(CompiledContext {
            mode: CompilationMode::Agent,
            messages,
            static_prefix_end_index,
            history_end_index,
            generation_parameters,
            context_limits,
            cache_scope,
            preset_name: resolved_preset_name,
            accepts_images,
            active_world_books: Vec::new(),
            world_info: WorldInfoActivationResult::default(),
            macro_engine: Arc::new(finalized_tpl.macro_engine),
            state_binding: None,
            is_live_tail_bound: false,
            read_only_preview: true,
            effective_state: empty_state,
            next_variables: Map::new(),
            next_global_variables: None,
            next_global_variable_ops: Vec::new(),
            next_message_variables: None,
            next_character_variables: None,
            next_preset_variables: None,
            next_scene_working_set: SceneWorkingSet::default(),
            provenance,
            preset_tool_definitions: Vec::new(),
        })
    }
}
