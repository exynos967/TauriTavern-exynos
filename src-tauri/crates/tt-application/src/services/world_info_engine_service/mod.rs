mod crud;
mod graph;
mod helpers;
mod recall;
#[cfg(test)]
mod tests;
mod tools;
mod types;

use std::sync::Arc;

use crate::dto::tokenization_dto::TextTokenCountRequestDto;
use crate::services::embedding_service::EmbeddingService;
use crate::services::tokenization_service::TokenizationService;
use tt_domain::models::world_info::WorldEntry;
use tt_domain::models::world_info::distill::estimate_tokens_fast;
use tt_ports::repositories::vector_repository::VectorRepository;
use tt_ports::repositories::world_info_repository::WorldInfoRepository;

pub(crate) use helpers::entry_vector_hash;
pub use helpers::{build_l0_catalog, parse_worldinfo_ref};
pub(crate) use recall::WorldInfoActivationSession;
pub use tt_ports::repositories::world_info_repository::RawWorldEntryInput;
pub(crate) use types::WorldInfoRenderContext;
pub use types::{
    InjectedWorldEntry, L0_CATALOG_HARD_TOKEN_CAP, L0_DIRECT_ENTRY_LIMIT, MAX_CATALOG_PAGE_LIMIT,
    MAX_SEARCH_TOP_K, MAX_WORLDINFO_ENTRIES_PER_READ, MAX_WORLDINFO_ENTRY_READ_CHARS,
    MAX_WORLDINFO_ENTRY_READ_LINES, MAX_WORLDINFO_TOTAL_READ_CHARS, WorldCatalogPage,
    WorldCatalogQuery, WorldEntryReadSpec, WorldInfoActivationRequest, WorldInfoActivationResult,
    WorldSearchResult,
};

/// Hierarchical L0/L1/L2 hybrid WorldInfo engine:
/// - Path 1: ST deterministic green-light rules
/// - Path 2: SQLite `world_entries_fts` trigram (+ short-query INSTR fallback)
/// - Path 3: Isolated `worldinfo-v1.redb` vector index via shared `EmbeddingService`
/// - Path 4: SQLite `world_edges` multi-hop entity relation expansion
pub struct WorldInfoEngineService {
    world_info_repository: Arc<dyn WorldInfoRepository>,
    vector_repository: Arc<dyn VectorRepository>,
    embedding_service: Arc<EmbeddingService>,
    tokenization_service: Arc<TokenizationService>,
}

impl WorldInfoEngineService {
    pub fn new(
        world_info_repository: Arc<dyn WorldInfoRepository>,
        vector_repository: Arc<dyn VectorRepository>,
        embedding_service: Arc<EmbeddingService>,
        tokenization_service: Arc<TokenizationService>,
    ) -> Self {
        Self {
            world_info_repository,
            vector_repository,
            embedding_service,
            tokenization_service,
        }
    }

    pub(super) async fn count_tokens_cached(
        &self,
        model: &str,
        rendered: &str,
        entry: &WorldEntry,
    ) -> usize {
        // Reuse precomputed baseline when macro expansion left content untouched and model is empty.
        if rendered == entry.content && entry.token_count > 0 && model.trim().is_empty() {
            return entry.token_count;
        }
        self.count_tokens_exact(model, rendered).await
    }

    pub(super) async fn count_tokens_exact(&self, model: &str, text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        if model.trim().is_empty() {
            return estimate_tokens_fast(text);
        }
        self.tokenization_service
            .count_text_tokens(TextTokenCountRequestDto {
                model: model.to_owned(),
                text: text.to_owned(),
            })
            .await
            .map(|r| r.count)
            .unwrap_or_else(|_| estimate_tokens_fast(text))
    }
}
