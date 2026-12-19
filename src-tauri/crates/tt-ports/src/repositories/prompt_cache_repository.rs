use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use tt_domain::errors::DomainError;

/// Session/endpoint-isolated prompt cache key so concurrent chats and SubAgents
/// never overwrite each other's longest-common-prefix digest snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PromptCacheKey {
    Claude { scope: String },
    OpenRouterClaude { scope: String },
    ElectronHubClaude { scope: String },
    VertexAiClaude { scope: String },
    CustomClaudeMessages { scope: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptDigestSnapshot {
    pub version: u32,
    pub digests: Vec<String>,
}

#[async_trait]
pub trait PromptCacheRepository: Send + Sync {
    async fn load_prompt_digests(
        &self,
        key: PromptCacheKey,
    ) -> Result<Option<PromptDigestSnapshot>, DomainError>;

    async fn save_prompt_digests(
        &self,
        key: PromptCacheKey,
        snapshot: PromptDigestSnapshot,
    ) -> Result<(), DomainError>;
}
