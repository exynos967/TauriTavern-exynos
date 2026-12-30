//! Application service layer for the World Compiler (Plan A) architecture.
//!
//! Coordinates compile-on-write incremental IR construction (`offline_compiler`),
//! provider-agnostic LLM calls via Tavern's `ChatCompletionService` (`llm_client`),
//! and per-turn External World Environment retrieval, Planned Reconstruction,
//! and 1-hop RLM atomic verbatim closure (`planner`).

pub mod llm_client;
pub mod offline_compiler;
pub mod planner;

#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tt_ports::repositories::world_compiler_repository::WorldCompilerRepository;
use tt_ports::repositories::world_info_repository::WorldInfoRepository;

pub use llm_client::{
    ChatCompletionCompilerLlmClient, CompilerLlmRequest, CompilerLlmResponse,
    WorldCompilerLlmClient, sanitize_error_for_log, sanitize_text_for_log,
};
pub use offline_compiler::{CompileBooksOptions, CompileBooksReport};
pub use planner::{
    PlannedWorldContextRequest, PlannedWorldContextResult, WorldCompilerTurnTrace,
};

/// Application service orchestrating offline WorldInfo IR compilation and
/// online planned `<scene_brief>` reconstruction.
pub struct WorldCompilerService {
    world_info_repository: Arc<dyn WorldInfoRepository>,
    world_compiler_repository: Arc<dyn WorldCompilerRepository>,
}

impl WorldCompilerService {
    pub fn new(
        world_info_repository: Arc<dyn WorldInfoRepository>,
        world_compiler_repository: Arc<dyn WorldCompilerRepository>,
    ) -> Self {
        Self {
            world_info_repository,
            world_compiler_repository,
        }
    }

    pub fn world_info_repository(&self) -> &Arc<dyn WorldInfoRepository> {
        &self.world_info_repository
    }

    pub fn world_compiler_repository(&self) -> &Arc<dyn WorldCompilerRepository> {
        &self.world_compiler_repository
    }
}

pub(super) fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Extracts the outermost balanced JSON object slice `{ ... }` from raw LLM text,
/// tolerating markdown code fences (` ```json ... ``` `) and surrounding prose.
pub(super) fn extract_json_object_str(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Prefer stripping an outer fenced code block if present.
    let candidate = strip_markdown_json_fence(trimmed);
    find_balanced_json_object(candidate).or_else(|| find_balanced_json_object(trimmed))
}

fn strip_markdown_json_fence(input: &str) -> &str {
    let Some(after_open) = input.strip_prefix("```") else {
        return input;
    };
    let after_lang = match after_open.find('\n') {
        Some(nl) => &after_open[nl + 1..],
        None => after_open,
    };
    match after_lang.rfind("```") {
        Some(close) => after_lang[..close].trim(),
        None => after_lang.trim(),
    }
}

fn find_balanced_json_object(input: &str) -> Option<&str> {
    let start = input.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (rel_idx, ch) in input[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }

        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let end = start + rel_idx + ch.len_utf8();
                    return input.get(start..end);
                }
            }
            _ => {}
        }
    }

    None
}
