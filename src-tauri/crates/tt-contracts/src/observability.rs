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

fn is_false(value: &bool) -> bool {
    !*value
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldInfoTraceScope {
    Chat,
    Persona,
    Character,
    Global,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldInfoTraceStrategy {
    Evenly,
    CharacterFirst,
    GlobalFirst,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldInfoPoolBudgetBreakdownDto {
    pub local_constant_tokens: usize,
    pub global_constant_tokens: usize,
    pub volatile_constant_tokens: usize,
    pub local_dynamic_tokens: usize,
    pub global_dynamic_tokens: usize,
    pub outlet_tokens: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_constant_ceiling: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_dynamic_cap: Option<usize>,
    pub admitted_count: usize,
    pub dropped_count: usize,
    pub ejs_rollback_count: usize,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<WorldInfoTraceScope>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub volatile_isolated: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub ejs_rolled_back: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldInfoRetrievalTraceDto {
    pub effective_token_budget: usize,
    pub used_tokens: usize,
    pub l0_tokens: usize,
    #[serde(default)]
    pub safety_ceiling: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<WorldInfoTraceStrategy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pools: Option<WorldInfoPoolBudgetBreakdownDto>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn world_info_retrieval_trace_preserves_legacy_json_compatibility_and_enriched_schema() {
        let legacy_json = json!({
            "effectiveTokenBudget": 4096,
            "usedTokens": 120,
            "l0Tokens": 0,
            "entries": [
                {
                    "book": "LegacyBook",
                    "uid": 7,
                    "comment": "Old Entry",
                    "tier": "tier_a_constant",
                    "sources": ["constant"],
                    "rawScore": 1.0,
                    "fusedScore": 100.0,
                    "injectedLevel": "l2",
                    "tokens": 120
                }
            ]
        });

        let parsed: WorldInfoRetrievalTraceDto =
            serde_json::from_value(legacy_json).expect("legacy trace json must deserialize");
        assert_eq!(parsed.effective_token_budget, 4096);
        assert_eq!(parsed.used_tokens, 120);
        assert_eq!(parsed.safety_ceiling, 0);
        assert_eq!(parsed.strategy, None);
        assert_eq!(parsed.pools, None);
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].scope, None);
        assert!(!parsed.entries[0].volatile_isolated);
        assert!(!parsed.entries[0].ejs_rolled_back);

        let enriched = WorldInfoRetrievalTraceDto {
            effective_token_budget: 2048,
            used_tokens: 150,
            l0_tokens: 40,
            safety_ceiling: 8192,
            strategy: Some(WorldInfoTraceStrategy::CharacterFirst),
            pools: Some(WorldInfoPoolBudgetBreakdownDto {
                local_constant_tokens: 20,
                global_constant_tokens: 15,
                volatile_constant_tokens: 25,
                local_dynamic_tokens: 30,
                global_dynamic_tokens: 40,
                outlet_tokens: 20,
                global_constant_ceiling: Some(1200),
                global_dynamic_cap: Some(819),
                admitted_count: 6,
                dropped_count: 1,
                ejs_rollback_count: 1,
            }),
            entries: vec![
                WorldInfoRetrievalEntryTraceDto {
                    book: "CharBook".to_string(),
                    uid: 1,
                    comment: "Volatile Const".to_string(),
                    tier: "tier_a_constant_dynamic".to_string(),
                    sources: vec![WorldInfoRecallSource::Constant],
                    raw_score: 1.0,
                    fused_score: 100.0,
                    injected_level: WorldInfoInjectedLevel::L2,
                    tokens: 25,
                    dropped_reason: None,
                    scope: Some(WorldInfoTraceScope::Character),
                    volatile_isolated: true,
                    ejs_rolled_back: false,
                },
                WorldInfoRetrievalEntryTraceDto {
                    book: "GlobalBook".to_string(),
                    uid: 2,
                    comment: "Dropped EJS".to_string(),
                    tier: "tier_b".to_string(),
                    sources: vec![WorldInfoRecallSource::GreenLight],
                    raw_score: 1.0,
                    fused_score: 51.0,
                    injected_level: WorldInfoInjectedLevel::Dropped,
                    tokens: 300,
                    dropped_reason: Some("budget_exceeded".to_string()),
                    scope: Some(WorldInfoTraceScope::Global),
                    volatile_isolated: false,
                    ejs_rolled_back: true,
                },
            ],
            diagnostics: Vec::new(),
        };

        let serialized = serde_json::to_value(&enriched).expect("serialize enriched trace");
        assert_eq!(serialized["safetyCeiling"], 8192);
        assert_eq!(serialized["strategy"], "character_first");
        assert_eq!(serialized["pools"]["localConstantTokens"], 20);
        assert_eq!(serialized["pools"]["globalConstantTokens"], 15);
        assert_eq!(serialized["pools"]["volatileConstantTokens"], 25);
        assert_eq!(serialized["pools"]["localDynamicTokens"], 30);
        assert_eq!(serialized["pools"]["globalDynamicTokens"], 40);
        assert_eq!(serialized["pools"]["outletTokens"], 20);
        assert_eq!(serialized["pools"]["globalConstantCeiling"], 1200);
        assert_eq!(serialized["pools"]["globalDynamicCap"], 819);
        assert_eq!(serialized["pools"]["admittedCount"], 6);
        assert_eq!(serialized["pools"]["droppedCount"], 1);
        assert_eq!(serialized["pools"]["ejsRollbackCount"], 1);
        assert_eq!(serialized["entries"][0]["scope"], "character");
        assert_eq!(serialized["entries"][0]["volatileIsolated"], true);
        assert!(serialized["entries"][0].get("ejsRolledBack").is_none());
        assert_eq!(serialized["entries"][1]["scope"], "global");
        assert!(serialized["entries"][1].get("volatileIsolated").is_none());
        assert_eq!(serialized["entries"][1]["ejsRolledBack"], true);

        let roundtripped: WorldInfoRetrievalTraceDto =
            serde_json::from_value(serialized).expect("roundtrip enriched trace");
        assert_eq!(roundtripped, enriched);
    }
}
