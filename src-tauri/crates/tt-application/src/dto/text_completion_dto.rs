use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tt_contracts::context_compiler::{ExtensionPromptDto, ForcedWorldInfoEntryDto};
use tt_contracts::observability::PromptProvenanceDto;
use tt_contracts::prompt_template::CommittedScopeUpdateDto;
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::settings::revision::SettingsRevisionTransition;
use tt_domain::models::text_completion_prompt::{
    CfgPromptConfig, InstructModeConfig, StoryStringConfig, SysPromptConfig,
};

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TextCompletionStatusRequestDto {
    #[serde(default)]
    pub api_server: String,
    #[serde(default)]
    pub api_type: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TextCompletionStatusDto {
    /// The loaded or first listed model: `Valid` when the server lists none, `None` when
    /// TabbyAPI has none loaded.
    pub result: String,
    pub data: Vec<Value>,
    pub supports_tokenization: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TextCompletionPropsRequestDto {
    #[serde(default)]
    pub api_server: String,
    #[serde(default)]
    pub api_type: String,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TextCompletionGenerateRequestDto {
    #[serde(flatten)]
    pub payload: Map<String, Value>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TextCompletionEncodeRequestDto {
    #[serde(default, rename = "url")]
    pub api_server: String,
    #[serde(default)]
    pub api_type: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TextCompletionTokensDto {
    pub count: usize,
    pub ids: Vec<u32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TextCompletionOllamaDownloadRequestDto {
    #[serde(default)]
    pub api_server: String,
    #[serde(default)]
    pub name: String,
}

fn default_tc_generation_type() -> String {
    "normal".to_string()
}

fn default_tc_true() -> bool {
    true
}

/// Request DTO for native Tier 2 TextCompletion context compilation (`compile_text_completion_context`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileTextCompletionContextDto {
    #[serde(default)]
    pub chat_ref: Option<AgentChatRef>,
    #[serde(default)]
    pub stable_chat_id: Option<String>,
    #[serde(default = "default_tc_generation_type")]
    pub generation_type: String,
    #[serde(default)]
    pub inline_messages: Option<Vec<Value>>,
    #[serde(default)]
    pub inline_header_meta: Option<Value>,
    #[serde(default)]
    pub character_id: Option<String>,
    #[serde(default)]
    pub active_character_name: Option<String>,
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    pub group_member_names: Vec<String>,
    #[serde(default)]
    pub user_name: Option<String>,
    #[serde(default)]
    pub persona_description: Option<String>,
    #[serde(default)]
    pub persona_description_position: Option<i32>,
    #[serde(default)]
    pub persona_description_depth: Option<usize>,
    #[serde(default)]
    pub persona_description_role: Option<u8>,
    #[serde(default)]
    pub max_context: Option<usize>,
    #[serde(default)]
    pub max_response: Option<usize>,
    #[serde(default)]
    pub token_padding: Option<usize>,
    #[serde(default)]
    pub tokenizer_model: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub story_string_config: Option<StoryStringConfig>,
    #[serde(default)]
    pub instruct_config: Option<InstructModeConfig>,
    #[serde(default)]
    pub sysprompt_config: Option<SysPromptConfig>,
    #[serde(default)]
    pub cfg_config: Option<CfgPromptConfig>,
    #[serde(default)]
    pub always_force_name2: Option<bool>,
    #[serde(default)]
    pub custom_stopping_strings: Option<Vec<String>>,
    #[serde(default)]
    pub custom_stopping_strings_macro: Option<bool>,
    #[serde(default)]
    pub extra_world_books: Vec<String>,
    #[serde(default)]
    pub forced_world_info_refs: Vec<ForcedWorldInfoEntryDto>,
    #[serde(default = "default_tc_true")]
    pub include_world_info: bool,
    #[serde(default)]
    pub world_info_budget_pct: Option<f64>,
    #[serde(default)]
    pub world_info_hard_token_cap: Option<usize>,
    #[serde(default)]
    pub skip_wian: bool,
    #[serde(default)]
    pub up_to_message_count: Option<usize>,
    #[serde(default = "default_tc_true")]
    pub evaluate_ejs: bool,
    #[serde(default)]
    pub read_only_preview: bool,
    #[serde(default)]
    pub extension_prompts: Vec<ExtensionPromptDto>,
    #[serde(default)]
    pub quiet_prompt: Option<String>,
    #[serde(default)]
    pub quiet_to_loud: bool,
    #[serde(default)]
    pub quiet_name: Option<String>,
    #[serde(default)]
    pub prompt_bias: Option<String>,
    #[serde(default)]
    pub is_user_prompt_bias: bool,
    #[serde(default)]
    pub force_name2: bool,
}

impl Default for CompileTextCompletionContextDto {
    fn default() -> Self {
        Self {
            chat_ref: None,
            stable_chat_id: None,
            generation_type: default_tc_generation_type(),
            inline_messages: None,
            inline_header_meta: None,
            character_id: None,
            active_character_name: None,
            group_id: None,
            group_member_names: Vec::new(),
            user_name: None,
            persona_description: None,
            persona_description_position: None,
            persona_description_depth: None,
            persona_description_role: None,
            max_context: None,
            max_response: None,
            token_padding: None,
            tokenizer_model: None,
            model_id: None,
            story_string_config: None,
            instruct_config: None,
            sysprompt_config: None,
            cfg_config: None,
            always_force_name2: None,
            custom_stopping_strings: None,
            custom_stopping_strings_macro: None,
            extra_world_books: Vec::new(),
            forced_world_info_refs: Vec::new(),
            include_world_info: true,
            world_info_budget_pct: None,
            world_info_hard_token_cap: None,
            skip_wian: false,
            up_to_message_count: None,
            evaluate_ejs: true,
            read_only_preview: false,
            extension_prompts: Vec::new(),
            quiet_prompt: None,
            quiet_to_loud: false,
            quiet_name: None,
            prompt_bias: None,
            is_user_prompt_bias: false,
            force_name2: false,
        }
    }
}

/// Compiled native Tier 2 TextCompletion result DTO.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileTextCompletionResultDto {
    pub prompt: String,
    pub stop_strings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negative_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub positive_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cfg_guidance_scale: Option<f64>,
    pub prompt_tokens: usize,
    pub history_message_count: usize,
    pub provenance: PromptProvenanceDto,
    pub world_info_activation: Vec<Value>,
    pub effective_state_id: Option<String>,
    pub state_changed: bool,
    pub next_variables: Map<String, Value>,
    pub next_global_variables: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_revision_transition: Option<SettingsRevisionTransition>,
    pub next_scene_working_set: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committed_scopes: Vec<CommittedScopeUpdateDto>,
}
