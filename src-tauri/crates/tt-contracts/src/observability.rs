use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const COMMAND: &str = "tauritavern::command";
pub const USER_VISIBLE_ERROR: &str = "tauritavern::user_error";

pub const REDACTED: &str = "[redacted]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LlmApiRawKindDto {
    Json,
    Sse,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmApiLogIndexEntryDto {
    pub id: u64,
    pub timestamp_ms: i64,
    pub level: String,
    pub ok: bool,
    pub source: String,
    pub model: Option<String>,
    pub endpoint: String,
    pub duration_ms: u32,
    pub stream: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmApiLogPreviewDto {
    pub id: u64,
    pub timestamp_ms: i64,
    pub level: String,
    pub ok: bool,
    pub source: String,
    pub model: Option<String>,
    pub endpoint: String,
    pub duration_ms: u32,
    pub stream: bool,
    pub error_message: Option<String>,
    pub request_readable: String,
    pub response_readable: String,
    pub response_raw_kind: Option<LlmApiRawKindDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmApiLogRawDto {
    pub id: u64,
    pub request_raw: String,
    pub response_raw: String,
    pub response_raw_kind: Option<LlmApiRawKindDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FetchRewriteTraceDto {
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub before_message_count: u32,
    pub after_message_count: u32,
    pub messages_added: u32,
    pub messages_removed: u32,
    pub messages_modified: u32,
    pub changed_fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmApiLogViewDto {
    pub id: u64,
    pub timestamp_ms: i64,
    pub level: String,
    pub ok: bool,
    pub source: String,
    pub model: Option<String>,
    pub endpoint: String,
    pub duration_ms: u32,
    pub stream: bool,
    pub response_raw_kind: Option<LlmApiRawKindDto>,
    pub view: ExchangeViewDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<PromptProvenanceDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_rewrite: Option<FetchRewriteTraceDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatCompletionRequestPreviewDto {
    pub source: String,
    pub model: Option<String>,
    pub endpoint: String,
    pub request_raw: String,
    pub request_readable: String,
    pub view: ExchangeViewDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<PromptProvenanceDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKindDto {
    Chat,
    Text,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExchangeViewDto {
    pub request: RequestViewDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<ResponseViewDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestViewDto {
    pub kind: RequestKindDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<RequestDescriptionDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_path: Option<String>,
    pub system: Vec<PartViewDto>,
    pub messages: Vec<MessageViewDto>,
    pub tools: Vec<ToolViewDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    pub parameters: Vec<ParameterViewDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

/// Credentials in the URL and headers are already replaced with [`REDACTED`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestDescriptionDto {
    pub transport: RequestTransportDto,
    pub method: String,
    pub url: String,
    pub headers: Vec<RequestHeaderDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestTransportDto {
    Http,
    Websocket,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestHeaderDto {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponseViewDto {
    pub candidates: Vec<MessageViewDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageViewDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageViewDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
}

impl UsageViewDto {
    pub fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.cache_read.is_none()
            && self.output.is_none()
            && self.reasoning.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageViewDto {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub parts: Vec<PartViewDto>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolViewDto {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParameterViewDto {
    pub key: String,
    pub path: String,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PartViewDto {
    #[serde(rename_all = "camelCase")]
    Text {
        text: String,
        cache_breakpoint: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Reasoning {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    NativeState {
        kind: String,
        length: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Media {
        mime: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encoded_length: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments_text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ToolResult {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        parts: Vec<PartViewDto>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Other {
        label: String,
        value: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceSegmentKind {
    StaticPrefix,
    History,
    EphemeralTail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceSourceKind {
    Preset,
    Character,
    Persona,
    WorldinfoL0,
    WorldinfoL1,
    WorldinfoL2,
    TemplateInject,
    SceneState,
    Chat,
    ToolCatalog,
    SkillCatalog,
    AgentSystem,
    AgentTask,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvenancePieceDto {
    pub segment: ProvenanceSegmentKind,
    pub source_kind: ProvenanceSourceKind,
    pub identifier: String,
    pub label: String,
    pub tokens: usize,
    pub cache_pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_index: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldInfoRecallSource {
    Constant,
    Sticky,
    Decorator,
    GreenLight,
    Fts5,
    Vector,
    Graph,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldInfoInjectedLevel {
    L0,
    L1,
    L2,
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldInfoRetrievalEntryTraceDto {
    pub book: String,
    pub uid: i64,
    pub comment: String,
    pub tier: String,
    pub sources: Vec<WorldInfoRecallSource>,
    pub raw_score: f32,
    pub fused_score: f32,
    pub injected_level: WorldInfoInjectedLevel,
    pub tokens: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldInfoRetrievalTraceDto {
    pub effective_token_budget: usize,
    pub used_tokens: usize,
    pub l0_tokens: usize,
    pub entries: Vec<WorldInfoRetrievalEntryTraceDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VariableMutationPreviewDto {
    pub scope: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateExecutionTraceDto {
    pub duration_ms: u64,
    #[serde(default)]
    pub mutations: Vec<VariableMutationPreviewDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptProvenanceDto {
    pub static_prefix_end_index: usize,
    pub history_end_index: usize,
    pub total_tokens: usize,
    pub static_prefix_tokens: usize,
    pub history_tokens: usize,
    pub ephemeral_tail_tokens: usize,
    pub pieces: Vec<ProvenancePieceDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_info_trace: Option<WorldInfoRetrievalTraceDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_trace: Option<TemplateExecutionTraceDto>,
}
