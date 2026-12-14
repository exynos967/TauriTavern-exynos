use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{AgentRunPresentation, ArtifactSpec};
use crate::models::tool::{ToolDescriptionOverride, ToolId};

pub const AGENT_PROFILE_SCHEMA_VERSION: u32 = 5;
pub const AGENT_PROFILE_KIND: &str = "tauritavern.agentProfile";
pub const DEFAULT_AGENT_PROFILE_ID: &str = "default-writer";
pub const DEFAULT_AGENT_EXTERNAL_RESULT_INLINE_CHAR_LIMIT: usize = 50_000;
pub const DEFAULT_AGENT_MODEL_MAX_RETRIES: usize = 3;
pub const DEFAULT_AGENT_MODEL_RETRY_INTERVAL_MS: u64 = 3_000;
pub const DEFAULT_AGENT_INITIAL_CHAT_HISTORY_MESSAGES: i64 = -1;
pub const DEFAULT_AGENT_DELEGATION_MAX_CONCURRENT_INVOCATIONS: usize = 3;
pub const DEFAULT_AGENT_DELEGATION_MAX_INVOCATIONS_PER_RUN: usize = 8;
pub const DEFAULT_AGENT_DELEGATION_RESULT_BUDGET_TOKENS: usize = 8_000;
pub const DEFAULT_AGENT_HANDOFF_MAX_DEPTH: usize = 8;

fn default_agent_run_direct_runnable() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AgentProfileId(String);

impl AgentProfileId {
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, String> {
        let raw = raw.as_ref().trim();
        if raw.is_empty() {
            return Err("agent.profile_id_empty: profile id cannot be empty".to_string());
        }
        if raw.len() > 128 {
            return Err("agent.profile_id_too_long: profile id must be <= 128 chars".to_string());
        }
        if !raw.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        }) {
            return Err(
                "agent.profile_id_invalid: profile id must use lowercase ASCII, digits, '-' or '_'"
                    .to_string(),
            );
        }
        Ok(Self(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Serialize for AgentProfileId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AgentProfileId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(value).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentProfileSummary {
    pub id: AgentProfileId,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default = "default_agent_run_direct_runnable")]
    pub direct_runnable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentProfileDefinition {
    pub schema_version: u32,
    pub kind: String,
    pub id: AgentProfileId,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub preset: AgentPresetBinding,
    pub model: AgentModelBinding,
    pub run: AgentRunPolicy,
    #[serde(default)]
    pub context: AgentContextPolicy,
    #[serde(default)]
    pub delegation: AgentDelegationPolicy,
    #[serde(default)]
    pub instructions: AgentProfileInstructions,
    pub tools: AgentToolPolicy,
    pub skills: AgentSkillPolicy,
    pub workspace: AgentWorkspacePolicy,
    pub plan: super::plan::AgentPlanPolicy,
    pub output: AgentOutputPolicy,
}

/// Parse editable profiles before application-level schema migration. Resolved
/// profiles in Run snapshots deliberately keep their strict deserialization.
pub fn deserialize_profile_definition<'de, D>(
    deserializer: D,
) -> Result<AgentProfileDefinition, D::Error>
where
    D: Deserializer<'de>,
{
    let mut value = serde_json::Value::deserialize(deserializer)?;
    if matches!(value["schemaVersion"].as_u64(), Some(1..=3))
        && let Some(skills) = value
            .get_mut("skills")
            .and_then(serde_json::Value::as_object_mut)
    {
        skills.remove("maxReadCharsPerCall");
        skills.remove("maxReadCharsPerRun");
    }
    if matches!(value["schemaVersion"].as_u64(), Some(1..=4))
        && let Some(tools) = value
            .get_mut("tools")
            .and_then(serde_json::Value::as_object_mut)
    {
        tools.remove("maxRounds");
        tools.remove("maxCallsPerRun");
        tools.remove("maxCallsPerTool");
    }
    serde_json::from_value(value).map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResolvedAgentProfile {
    pub schema_version: u32,
    pub kind: String,
    pub id: AgentProfileId,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub preset: AgentPresetBinding,
    pub model: AgentModelBinding,
    pub run: AgentRunPolicy,
    #[serde(default)]
    pub context: AgentContextPolicy,
    #[serde(default)]
    pub delegation: AgentDelegationPolicy,
    pub instructions: AgentProfileInstructions,
    pub tools: ResolvedAgentToolPolicy,
    pub skills: AgentSkillPolicy,
    pub workspace: AgentWorkspacePolicy,
    pub plan: super::plan::AgentPlanPolicy,
    pub output: Option<ResolvedAgentOutputPolicy>,
    pub source_trace: AgentProfileSourceTrace,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentProfileSourceTrace {
    pub profile_source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentPresetBinding {
    pub mode: AgentPresetBindingMode,
    #[serde(rename = "ref")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_: Option<AgentPresetRef>,
    #[serde(default)]
    pub required: bool,
    /// Replaces the preset's own `reasoning_effort` when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<AgentReasoningEffort>,
}

/// SillyTavern's chat-completion vocabulary; prompt assembly maps it per source and model.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AgentReasoningEffort {
    Auto,
    Min,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AgentPresetBindingMode {
    #[serde(alias = "none")]
    CurrentPromptSnapshot,
    Ref,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentPresetRef {
    pub api_id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentModelBinding {
    pub mode: AgentModelBindingMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AgentModelBindingMode {
    CurrentPromptSnapshot,
    ConnectionRef,
    RequiresConfiguration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentRunPolicy {
    pub presentation: AgentRunPresentation,
    #[serde(default)]
    pub stream: bool,
    #[serde(default = "default_agent_run_direct_runnable")]
    pub direct_runnable: bool,
    #[serde(default)]
    pub model_retry: AgentModelRetryPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentContextPolicy {
    #[serde(default = "default_agent_initial_chat_history_messages")]
    pub initial_chat_history_messages: i64,
    #[serde(default = "default_agent_include_activated_world_info")]
    pub include_activated_world_info: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentDelegationPolicy {
    #[serde(default)]
    pub can_delegate: bool,
    #[serde(default)]
    pub can_handoff: bool,
    #[serde(default)]
    pub callable: bool,
    #[serde(default)]
    pub allow_as_subagent: bool,
    #[serde(default)]
    pub allow_as_handoff_target: bool,
    #[serde(default)]
    pub allow_nested_delegation: bool,
    #[serde(default = "default_agent_delegation_allowed_callers")]
    pub allowed_callers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_for_agents: Option<String>,
    #[serde(default = "default_agent_delegation_max_concurrent_invocations")]
    pub max_concurrent_invocations: usize,
    #[serde(default = "default_agent_delegation_max_invocations_per_run")]
    pub max_invocations_per_run: usize,
    #[serde(default = "default_agent_delegation_result_budget_tokens")]
    pub result_budget_tokens: usize,
    #[serde(default = "default_agent_handoff_max_depth")]
    pub max_handoff_depth: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentModelRetryPolicy {
    #[serde(default = "default_agent_model_max_retries")]
    pub max_retries: usize,
    #[serde(default = "default_agent_model_retry_interval_ms")]
    pub interval_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentProfileInstructions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_system_prompt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    rename_all = "camelCase",
    deny_unknown_fields,
    bound(
        serialize = "T: Serialize + Ord",
        deserialize = "T: Deserialize<'de> + Ord"
    )
)]
pub struct AgentToolPolicy<T = String> {
    pub allow: Vec<T>,
    #[serde(default)]
    pub deny: Vec<T>,
    #[serde(default)]
    pub tool_descriptions: BTreeMap<T, ToolDescriptionOverride>,
    #[serde(
        default = "default_agent_external_result_inline_char_limit",
        alias = "mcpResultInlineCharLimit"
    )]
    pub external_result_inline_char_limit: usize,
}

pub type ResolvedAgentToolPolicy = AgentToolPolicy<ToolId>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentSkillPolicy {
    pub visible: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentWorkspacePolicy {
    pub visible_roots: Vec<String>,
    pub writable_roots: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentOutputPolicy {
    pub artifacts: Vec<AgentOutputArtifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResolvedAgentOutputPolicy {
    pub artifacts: Vec<ArtifactSpec>,
    pub message_body_artifact_id: String,
    pub message_body_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentOutputArtifact {
    pub id: String,
    pub path: String,
    pub kind: String,
    pub target: AgentOutputArtifactTarget,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub assembly_order: i32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AgentOutputArtifactTarget {
    MessageBody,
}

impl AgentProfileDefinition {
    pub fn summary(&self) -> AgentProfileSummary {
        AgentProfileSummary {
            id: self.id.clone(),
            display_name: self.display_name.clone(),
            description: self.description.clone(),
            direct_runnable: self.run.direct_runnable,
        }
    }
}

fn default_agent_external_result_inline_char_limit() -> usize {
    DEFAULT_AGENT_EXTERNAL_RESULT_INLINE_CHAR_LIMIT
}

fn default_agent_model_max_retries() -> usize {
    DEFAULT_AGENT_MODEL_MAX_RETRIES
}

fn default_agent_model_retry_interval_ms() -> u64 {
    DEFAULT_AGENT_MODEL_RETRY_INTERVAL_MS
}

fn default_agent_initial_chat_history_messages() -> i64 {
    DEFAULT_AGENT_INITIAL_CHAT_HISTORY_MESSAGES
}

fn default_agent_include_activated_world_info() -> bool {
    true
}

fn default_agent_delegation_allowed_callers() -> Vec<String> {
    vec!["*".to_string()]
}

fn default_agent_delegation_max_concurrent_invocations() -> usize {
    DEFAULT_AGENT_DELEGATION_MAX_CONCURRENT_INVOCATIONS
}

fn default_agent_delegation_max_invocations_per_run() -> usize {
    DEFAULT_AGENT_DELEGATION_MAX_INVOCATIONS_PER_RUN
}

fn default_agent_delegation_result_budget_tokens() -> usize {
    DEFAULT_AGENT_DELEGATION_RESULT_BUDGET_TOKENS
}

fn default_agent_handoff_max_depth() -> usize {
    DEFAULT_AGENT_HANDOFF_MAX_DEPTH
}

impl Default for AgentModelRetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: DEFAULT_AGENT_MODEL_MAX_RETRIES,
            interval_ms: DEFAULT_AGENT_MODEL_RETRY_INTERVAL_MS,
        }
    }
}

impl Default for AgentContextPolicy {
    fn default() -> Self {
        Self {
            initial_chat_history_messages: DEFAULT_AGENT_INITIAL_CHAT_HISTORY_MESSAGES,
            include_activated_world_info: true,
        }
    }
}

impl Default for AgentDelegationPolicy {
    fn default() -> Self {
        Self {
            can_delegate: false,
            can_handoff: false,
            callable: false,
            allow_as_subagent: false,
            allow_as_handoff_target: false,
            allow_nested_delegation: false,
            allowed_callers: default_agent_delegation_allowed_callers(),
            description_for_agents: None,
            max_concurrent_invocations: DEFAULT_AGENT_DELEGATION_MAX_CONCURRENT_INVOCATIONS,
            max_invocations_per_run: DEFAULT_AGENT_DELEGATION_MAX_INVOCATIONS_PER_RUN,
            result_budget_tokens: DEFAULT_AGENT_DELEGATION_RESULT_BUDGET_TOKENS,
            max_handoff_depth: DEFAULT_AGENT_HANDOFF_MAX_DEPTH,
        }
    }
}
