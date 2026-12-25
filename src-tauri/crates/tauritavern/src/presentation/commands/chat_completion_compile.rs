use serde::Deserialize;
use serde_json::Value;

use crate::app::AppState;
use crate::presentation::commands::helpers::map_command_error;
use crate::presentation::errors::CommandError;
use tt_application::services::compiled_turn_coordinator::ResolvedCompileScopes;
use tt_application::services::context_compiler_service::{
    CompileChatContextInput, CompiledContext,
};
use tt_contracts::context_compiler::{
    ChatMetadataOverridesDto, CompilationMode, ExtensionPromptDto, ForcedWorldInfoEntryDto,
};
use tt_contracts::prompt_template::CommittedScopeUpdateDto;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::world_info::WorldBookScope;
use tt_ports::repositories::chat_state_repository::ChatStateCommitOutcome;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileChatContextDto {
    #[serde(default)]
    pub chat_ref: Option<AgentChatRef>,
    #[serde(default)]
    pub stable_chat_id: String,
    #[serde(default = "default_generation_type")]
    pub generation_type: String,
    #[serde(default)]
    pub preset_name: Option<String>,
    #[serde(default)]
    pub inline_preset: Option<Value>,
    #[serde(default)]
    pub connection_ref: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub user_name: Option<String>,
    #[serde(default)]
    pub persona_description: Option<String>,
    #[serde(default)]
    pub extra_world_books: Vec<String>,
    #[serde(default)]
    pub compilation_mode: CompilationMode,
    #[serde(default)]
    pub up_to_message_count: Option<usize>,
    #[serde(default)]
    pub world_info_budget_pct: Option<f64>,
    #[serde(default)]
    pub world_info_hard_token_cap: Option<usize>,
    #[serde(default = "default_true")]
    pub include_world_info: bool,
    #[serde(default = "default_true")]
    pub evaluate_ejs: bool,
    #[serde(default)]
    pub read_only_preview: bool,
    #[serde(default)]
    pub extension_prompts: Vec<ExtensionPromptDto>,
    #[serde(default)]
    pub active_character_name: Option<String>,
    #[serde(default)]
    pub group_member_names: Vec<String>,
    #[serde(default)]
    pub quiet_prompt: Option<String>,
    #[serde(default)]
    pub quiet_image: Option<String>,
    #[serde(default)]
    pub impersonate_prompt: Option<String>,
    #[serde(default)]
    pub continue_mode: bool,
    #[serde(default)]
    pub character_id: Option<String>,
    #[serde(default)]
    pub inline_messages: Option<Vec<Value>>,
    #[serde(default)]
    pub inline_header_meta: Option<Value>,
    #[serde(default)]
    pub group_generation_mode: Option<u8>,
    #[serde(default)]
    pub group_join_prefix: Option<String>,
    #[serde(default)]
    pub group_join_suffix: Option<String>,
    #[serde(default)]
    pub group_member_character_ids: Vec<String>,
    #[serde(default)]
    pub group_nudge_prompt: Option<String>,
    #[serde(default)]
    pub tool_token_overhead: usize,
    #[serde(default)]
    pub strip_old_tool_calls: bool,
    #[serde(default)]
    pub literal_tail_prompt: Option<String>,
    #[serde(default)]
    pub prompt_bias: Option<String>,
    #[serde(default)]
    pub prompt_bias_is_user: bool,
    #[serde(default)]
    pub continue_prefill: bool,
    #[serde(default)]
    pub forced_world_info_refs: Vec<ForcedWorldInfoEntryDto>,
    #[serde(default)]
    pub chat_metadata_overrides: Option<ChatMetadataOverridesDto>,
    #[serde(default)]
    pub names_behavior: Option<i32>,
    #[serde(default)]
    pub accepts_images: Option<bool>,
    #[serde(default)]
    pub reasoning_prefix: Option<String>,
    #[serde(default)]
    pub reasoning_suffix: Option<String>,
    #[serde(default)]
    pub reasoning_separator: Option<String>,
    #[serde(default)]
    pub reasoning_add_to_prompts: Option<bool>,
    #[serde(default)]
    pub reasoning_max_additions: Option<usize>,
    #[serde(default)]
    pub max_context: Option<usize>,
    #[serde(default)]
    pub max_response_tokens: Option<usize>,
}

fn default_generation_type() -> String {
    "normal".to_string()
}

fn default_true() -> bool {
    true
}

pub(crate) fn into_compile_request(
    dto: CompileChatContextDto,
    read_only_preview: bool,
) -> CompileChatContextInput {
    let effective_preview =
        read_only_preview || dto.inline_messages.is_some() || dto.chat_ref.is_none();
    CompileChatContextInput {
        chat_ref: dto.chat_ref,
        stable_chat_id: dto.stable_chat_id,
        generation_type: dto.generation_type,
        preset_name: dto.preset_name,
        inline_preset: dto.inline_preset,
        connection_ref: dto.connection_ref,
        model_id: dto.model_id,
        user_name: dto.user_name,
        persona_description: dto.persona_description,
        extra_world_books: dto
            .extra_world_books
            .into_iter()
            .map(|name| (WorldBookScope::Global, name))
            .collect(),
        compilation_mode: dto.compilation_mode,
        read_only_preview: effective_preview,
        agent_system_prompt: None,
        agent_task_prompt: None,
        cache_scope_suffix: None,
        up_to_message_count: dto.up_to_message_count,
        world_info_budget_pct: dto.world_info_budget_pct,
        world_info_hard_token_cap: dto.world_info_hard_token_cap,
        include_world_info: dto.include_world_info,
        extension_prompts: dto.extension_prompts,
        evaluate_ejs: dto.evaluate_ejs,
        active_character_name: dto.active_character_name,
        group_member_names: dto.group_member_names,
        quiet_prompt: dto.quiet_prompt,
        quiet_image: dto.quiet_image,
        impersonate_prompt: dto.impersonate_prompt,
        continue_mode: dto.continue_mode,
        character_id: dto.character_id,
        inline_messages: dto.inline_messages,
        inline_header_meta: dto.inline_header_meta,
        group_generation_mode: dto.group_generation_mode,
        group_join_prefix: dto.group_join_prefix,
        group_join_suffix: dto.group_join_suffix,
        group_member_character_ids: dto.group_member_character_ids,
        group_nudge_prompt: dto.group_nudge_prompt,
        tool_token_overhead: dto.tool_token_overhead,
        strip_old_tool_calls: dto.strip_old_tool_calls,
        literal_tail_prompt: dto.literal_tail_prompt,
        prompt_bias: dto.prompt_bias,
        prompt_bias_is_user: dto.prompt_bias_is_user,
        continue_prefill: dto.continue_prefill,
        forced_world_info_refs: dto.forced_world_info_refs,
        chat_metadata_overrides: dto.chat_metadata_overrides,
        names_behavior: dto.names_behavior,
        accepts_images: dto.accepts_images,
        reasoning_prefix: dto.reasoning_prefix,
        reasoning_suffix: dto.reasoning_suffix,
        reasoning_separator: dto.reasoning_separator,
        reasoning_add_to_prompts: dto.reasoning_add_to_prompts,
        reasoning_max_additions: dto.reasoning_max_additions,
        max_context: dto.max_context,
        max_response_tokens: dto.max_response_tokens,
    }
}

pub(crate) async fn resolve_compile_identities_and_locks(
    dto: &mut CompileChatContextDto,
    preview: bool,
    app_state: &AppState,
) -> Result<ResolvedCompileScopes, CommandError> {
    let effective_chat_ref = if dto.inline_messages.is_some() {
        None
    } else {
        dto.chat_ref.as_ref()
    };
    let error_context = if effective_chat_ref.is_none() {
        "Failed to resolve inline compile scope identities"
    } else {
        "Failed to resolve compile scope identities"
    };
    let resolved = app_state
        .services
        .runtime
        .compiled_turn_coordinator
        .resolve_and_lock_compile_scopes(
            effective_chat_ref,
            Some(&dto.stable_chat_id),
            dto.character_id.as_deref(),
            dto.active_character_name.as_deref(),
            dto.preset_name.as_deref(),
            dto.inline_preset.as_ref(),
            preview,
        )
        .await
        .map_err(map_command_error(error_context))?;

    dto.stable_chat_id = resolved.stable_chat_id.clone();
    dto.character_id = resolved.character_id.clone();
    dto.preset_name = resolved.preset_name.clone();
    Ok(resolved)
}

pub(crate) async fn commit_compiled_context_state_and_scopes(
    app_state: &AppState,
    stable_chat_id: &str,
    preview: bool,
    compiled: &CompiledContext,
) -> Result<(ChatStateCommitOutcome, Vec<CommittedScopeUpdateDto>), CommandError> {
    let outcome = app_state
        .services
        .runtime
        .compiled_turn_coordinator
        .commit_compiled_context_state_and_scopes(stable_chat_id, preview, compiled)
        .await
        .map_err(map_command_error("Failed to commit compiled chat context"))?;
    Ok((outcome.state_commit, outcome.committed_scopes))
}
