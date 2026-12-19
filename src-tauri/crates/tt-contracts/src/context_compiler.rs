use serde::{Deserialize, Serialize};

use crate::observability::PromptProvenanceDto;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompilationMode {
    #[default]
    Standard,
    Agent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledContextSummaryDto {
    pub mode: CompilationMode,
    pub static_prefix_end_index: usize,
    pub history_end_index: usize,
    pub message_count: usize,
    pub cache_scope: String,
    pub provenance: PromptProvenanceDto,
}
