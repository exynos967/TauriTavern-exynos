use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::dto::tokenization_dto::TextTokenCountRequestDto;
use crate::errors::ApplicationError;
use crate::services::database_service::DatabaseService;
use crate::services::embedding_service::{EmbeddingService, EmbeddingSourceContext};
use crate::services::tokenization_service::TokenizationService;
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::database::{
    DatabaseNode, DatabaseOpenOptions, DatabaseOperation, DatabaseRequest, DatabaseResponse,
    Direction, NodeId, QueryResult, QueryValue,
};
use tt_contracts::observability::{
    WorldInfoInjectedLevel, WorldInfoRecallSource, WorldInfoRetrievalEntryTraceDto,
    WorldInfoRetrievalTraceDto,
};
use tt_contracts::world_info::{
    WorldCatalogItemDto, WorldEntryReadResultDto, WorldEntrySearchHitDto, WorldInfoSearchMode,
};
use tt_domain::errors::DomainError;
use tt_domain::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroEngine};
use tt_domain::models::chat_state::TimedWorldInfoState;
use tt_domain::models::world_info::distill::{
    SHORT_ENTRY_TOKEN_THRESHOLD, estimate_tokens_fast, truncate_to_token_budget,
};
use tt_domain::models::world_info::matcher::{
    GreenLightCandidate, GreenLightConfig, GreenLightHitReason, GreenLightScanContext,
    evaluate_green_light,
};
use tt_domain::models::world_info::{WorldBookScope, WorldEntry, WorldEntryL1Source};
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingModel, VectorMetadata, VectorRecord, VectorRepository,
};
use tt_ports::repositories::world_info_repository::WorldInfoRepository;

/// System-reserved TriviumDB namespace for WorldInfo entity-relation multi-hop graph.
pub const WORLDINFO_GRAPH_NAMESPACE: &str = "tt_worldinfo_graph";

/// Hard token cap for the L0 catalog injected into the frozen `StaticPrefix`.
pub const L0_CATALOG_HARD_TOKEN_CAP: usize = 2_000;
/// Above this entry count, L0 catalog aggregates by `(book, inclusion_group)` to stay within budget.
pub const L0_DIRECT_ENTRY_LIMIT: usize = 200;

pub const MAX_WORLDINFO_ENTRIES_PER_READ: usize = 20;
pub const MAX_WORLDINFO_ENTRY_READ_LINES: usize = 1_200;
pub const MAX_WORLDINFO_ENTRY_READ_CHARS: usize = 8_000;
pub const MAX_WORLDINFO_TOTAL_READ_CHARS: usize = 20_000;
pub const MAX_CATALOG_PAGE_LIMIT: usize = 100;
pub const MAX_SEARCH_TOP_K: usize = 20;

/// Fixed small dimension for `tt_worldinfo_graph` because semantic vectors live in the
/// isolated `worldinfo-v1.redb` store (avoiding TriviumDB dimension conflicts when switching
/// embedding models).
const GRAPH_FIXED_DIM: usize = 4;
const RRF_K: f32 = 60.0;
const SAFETY_CONTEXT_CAP_RATIO: f64 = 0.50;
const AGENT_LONG_L2_MAX_ENTRIES: usize = 3;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldEntryReadSpec {
    #[serde(rename = "ref")]
    pub entry_ref: String,
    #[serde(default)]
    pub start_line: Option<usize>,
    #[serde(default)]
    pub line_count: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct WorldCatalogQuery<'a> {
    pub book: Option<&'a str>,
    pub active_books: Option<&'a [String]>,
    pub scope_all: bool,
    pub filter: &'a str,
    pub activated_refs: &'a HashSet<String>,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldCatalogPage {
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub items: Vec<WorldCatalogItemDto>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldSearchResult {
    pub query: String,
    pub hits: Vec<WorldEntrySearchHitDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct WorldInfoActivationRequest {
    pub scoped_books: Vec<(WorldBookScope, String)>,
    pub scan: GreenLightScanContext,
    pub green_light_config: GreenLightConfig,
    pub compilation_mode: CompilationMode,
    pub context_limit: usize,
    pub budget_pct: f64,
    pub hard_token_cap: usize,
    pub tokenizer_model: String,
    pub enable_fts: bool,
    pub enable_vector: bool,
    pub enable_graph: bool,
    pub vector_top_k: usize,
    pub vector_threshold: f32,
    pub graph_max_depth: usize,
    pub graph_min_edge_weight: f32,
    pub local_embedding_model: LocalEmbeddingModel,
}

impl Default for WorldInfoActivationRequest {
    fn default() -> Self {
        Self {
            scoped_books: Vec::new(),
            scan: GreenLightScanContext::default(),
            green_light_config: GreenLightConfig::default(),
            compilation_mode: CompilationMode::Standard,
            context_limit: 16_384,
            budget_pct: 0.25,
            hard_token_cap: 4_096,
            tokenizer_model: "gpt-4o".to_string(),
            enable_fts: true,
            enable_vector: true,
            enable_graph: true,
            vector_top_k: 12,
            vector_threshold: 0.35,
            graph_max_depth: 1,
            graph_min_edge_weight: 0.4,
            local_embedding_model: LocalEmbeddingModel::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct InjectedWorldEntry {
    pub entry: WorldEntry,
    pub level: WorldInfoInjectedLevel,
    pub rendered_text: String,
    pub tokens: usize,
    pub tier: &'static str,
    pub sources: Vec<WorldInfoRecallSource>,
}

#[derive(Debug, Clone, Default)]
pub struct WorldInfoActivationResult {
    /// Deterministic L0 catalog text for the frozen `StaticPrefix` (<= 2,000 tokens).
    pub l0_catalog_text: String,
    pub l0_catalog_tokens: usize,
    /// Constant (`constant = true`) entries placed in `StaticPrefix`.
    pub static_constant_entries: Vec<InjectedWorldEntry>,
    /// Dynamic recalled entries placed in `EphemeralTail` (never persisted to chat history),
    /// ordered from lower-priority earlier tail to highest-priority/atDepth closest to output.
    pub ephemeral_dynamic_entries: Vec<InjectedWorldEntry>,
    /// Named WorldInfo outlets (`position == 7`, `outlet_name` non-empty).
    pub outlets: HashMap<String, String>,
    /// Canonical `worldinfo:{book}#{uid}` refs activated in this turn.
    pub activated_refs: HashSet<String>,
    /// Updated timed WorldInfo state (`sticky`/`cooldown`) for commit to `ChatStateVersion`.
    pub next_timed_state: TimedWorldInfoState,
    /// Detailed retrieval & budget trace for RequestInspector Provenance.
    pub trace: WorldInfoRetrievalTraceDto,
}

/// Hierarchical L0/L1/L2 hybrid WorldInfo engine:
/// - Path 1: ST deterministic green-light rules
/// - Path 2: SQLite `world_entries_fts` trigram (+ short-query INSTR fallback)
/// - Path 3: Isolated `worldinfo-v1.redb` vector index via shared `EmbeddingService`
/// - Path 4: TriviumDB `tt_worldinfo_graph` multi-hop entity relation expansion
pub struct WorldInfoEngineService {
    world_info_repository: Arc<dyn WorldInfoRepository>,
    vector_repository: Arc<dyn VectorRepository>,
    embedding_service: Arc<EmbeddingService>,
    database_service: Arc<DatabaseService>,
    tokenization_service: Arc<TokenizationService>,
    /// Books whose SQLite mutations succeeded while `tt_worldinfo_graph` sync failed.
    /// Graph recall fails fast for stale books until `sync_book_graph` succeeds.
    stale_graph_books: Mutex<HashSet<String>>,
}

impl WorldInfoEngineService {
    pub fn new(
        world_info_repository: Arc<dyn WorldInfoRepository>,
        vector_repository: Arc<dyn VectorRepository>,
        embedding_service: Arc<EmbeddingService>,
        database_service: Arc<DatabaseService>,
        tokenization_service: Arc<TokenizationService>,
    ) -> Self {
        Self {
            world_info_repository,
            vector_repository,
            embedding_service,
            database_service,
            tokenization_service,
            stale_graph_books: Mutex::new(HashSet::new()),
        }
    }

    fn mark_graph_book_stale(&self, book_name: &str) {
        let mut stale = self
            .stale_graph_books
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stale.insert(book_name.to_owned());
    }

    fn clear_graph_book_stale(&self, book_name: &str) {
        let mut stale = self
            .stale_graph_books
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stale.remove(book_name);
    }

    fn stale_graph_books_in(&self, books: &[String]) -> Vec<String> {
        let stale = self
            .stale_graph_books
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut matched: Vec<String> = books
            .iter()
            .filter(|book| stale.contains(book.as_str()))
            .cloned()
            .collect();
        matched.sort();
        matched.dedup();
        matched
    }

    fn ensure_graph_books_not_stale(&self, books: &[String]) -> Result<(), ApplicationError> {
        let stale = self.stale_graph_books_in(books);
        if stale.is_empty() {
            return Ok(());
        }
        Err(ApplicationError::InternalError(format!(
            "WorldInfo graph index `{WORLDINFO_GRAPH_NAMESPACE}` is stale for book(s) [{}] after a failed sync; re-run sync_book_graph before using Graph recall",
            stale.join(", ")
        )))
    }

    async fn sync_book_graph_after_mutation(
        &self,
        book_name: &str,
        operation: &str,
    ) -> Result<(), ApplicationError> {
        self.sync_book_graph(book_name)
            .await
            .map(|_| ())
            .map_err(|err| {
                self.mark_graph_book_stale(book_name);
                ApplicationError::InternalError(format!(
                    "WorldInfo `{operation}` persisted to SQLite for book `{book_name}`, but graph index sync for `{WORLDINFO_GRAPH_NAMESPACE}` failed (book marked stale; re-run sync_book_graph): {err}"
                ))
            })
    }

    // =========================================================================
    // Single-entry CRUD & incremental index maintenance
    // =========================================================================

    pub async fn list_books(
        &self,
    ) -> Result<Vec<tt_domain::models::world_info::WorldBookMeta>, ApplicationError> {
        Ok(self.world_info_repository.list_world_books_meta().await?)
    }

    pub async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, ApplicationError> {
        Ok(self.world_info_repository.list_entries(book_name).await?)
    }

    pub async fn get_entry(
        &self,
        book_name: &str,
        uid: i64,
    ) -> Result<Option<WorldEntry>, ApplicationError> {
        Ok(self.world_info_repository.get_entry(book_name, uid).await?)
    }

    pub async fn upsert_entry(
        &self,
        book_name: &str,
        entry: WorldEntry,
    ) -> Result<WorldEntry, ApplicationError> {
        let saved = self
            .world_info_repository
            .upsert_entry(book_name, entry)
            .await?;
        self.sync_book_graph_after_mutation(book_name, "upsert_entry")
            .await?;
        Ok(saved)
    }

    pub async fn upsert_entries_batch(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
    ) -> Result<Vec<WorldEntry>, ApplicationError> {
        let saved = self
            .world_info_repository
            .upsert_entries_batch(book_name, entries)
            .await?;
        self.sync_book_graph_after_mutation(book_name, "upsert_entries_batch")
            .await?;
        Ok(saved)
    }

    pub async fn delete_entries(
        &self,
        book_name: &str,
        uids: &[i64],
    ) -> Result<usize, ApplicationError> {
        let removed = self
            .world_info_repository
            .delete_entries(book_name, uids)
            .await?;
        if removed > 0 {
            self.sync_book_graph_after_mutation(book_name, "delete_entries")
                .await?;
        }
        Ok(removed)
    }

    /// Updates an entry's L1 summary card explicitly (manual user edit or explicit LLM polish).
    pub async fn update_entry_l1(
        &self,
        book_name: &str,
        uid: i64,
        l1_card: String,
        source: WorldEntryL1Source,
    ) -> Result<WorldEntry, ApplicationError> {
        let entry = self
            .world_info_repository
            .get_entry(book_name, uid)
            .await?
            .ok_or_else(|| {
                ApplicationError::NotFound(format!("World entry {book_name}#{uid} not found"))
            })?;
        let (final_card, final_source) = if entry.is_short() {
            // Short entry invariant: <= 250 tokens always stays equal to L2 content.
            (entry.content.clone(), WorldEntryL1Source::Auto)
        } else {
            (l1_card, source)
        };
        Ok(self
            .world_info_repository
            .update_entry_l1(
                book_name,
                uid,
                final_card,
                final_source,
                entry.content_sha256,
            )
            .await?)
    }

    pub async fn export_world_info_png(
        &self,
        name: &str,
        base_png: Option<&[u8]>,
    ) -> Result<Vec<u8>, ApplicationError> {
        Ok(self
            .world_info_repository
            .export_world_info_png(name, base_png)
            .await?)
    }

    /// Incrementally synchronizes `worldinfo-v1.redb` vectors for `book_name` keyed by
    /// `(uid, content_sha256)`. Only embeds entries missing or changed since last sync.
    pub async fn sync_book_vectors(
        &self,
        book_name: &str,
        model: LocalEmbeddingModel,
    ) -> Result<usize, ApplicationError> {
        let entries = self.world_info_repository.list_entries(book_name).await?;
        let ctx = EmbeddingSourceContext::local_default(model);
        let scope = ctx.scope(&vector_collection_id(book_name));
        let existing_hashes: HashSet<i64> = self
            .vector_repository
            .list_hashes(&scope)
            .await?
            .into_iter()
            .collect();

        let mut desired_by_hash = HashMap::<i64, &WorldEntry>::new();
        for entry in &entries {
            if entry.disabled || entry.content.trim().is_empty() {
                continue;
            }
            let h = entry_vector_hash(entry.uid, &entry.content_sha256);
            desired_by_hash.insert(h, entry);
        }

        let stale: Vec<i64> = existing_hashes
            .iter()
            .copied()
            .filter(|h| !desired_by_hash.contains_key(h))
            .collect();
        if !stale.is_empty() {
            self.vector_repository.delete_hashes(&scope, &stale).await?;
        }

        let missing: Vec<(i64, &WorldEntry)> = desired_by_hash
            .into_iter()
            .filter(|(h, _)| !existing_hashes.contains(h))
            .collect();
        if missing.is_empty() {
            return Ok(0);
        }

        let texts: Vec<String> = missing
            .iter()
            .map(|(_, entry)| entry_embedding_text(entry))
            .collect();
        let vectors = self
            .embedding_service
            .embed_local(model, texts, false)
            .await?;
        let records: Vec<VectorRecord> = missing
            .into_iter()
            .zip(vectors)
            .map(|((hash, entry), embedding)| VectorRecord {
                metadata: VectorMetadata {
                    hash,
                    text: entry.entry_key.clone(),
                    index: entry.uid,
                },
                embedding,
            })
            .collect();
        let upserted = records.len();
        self.vector_repository.upsert(&scope, records).await?;
        Ok(upserted)
    }

    /// Rebuilds the deterministic entity-relation edges for `book_name` inside the reserved
    /// TriviumDB namespace `tt_worldinfo_graph`.
    pub async fn sync_book_graph(&self, book_name: &str) -> Result<usize, ApplicationError> {
        match self.sync_book_graph_inner(book_name).await {
            Ok(edge_count) => {
                self.clear_graph_book_stale(book_name);
                Ok(edge_count)
            }
            Err(err) => {
                self.mark_graph_book_stale(book_name);
                Err(err)
            }
        }
    }

    async fn read_book_graph_index(
        &self,
        book_name: &str,
    ) -> Result<(bool, Vec<NodeId>), ApplicationError> {
        let index_id = book_index_graph_node_id(book_name);
        let response = self
            .execute_graph_op(DatabaseOperation::Get { id: index_id })
            .await?;
        let DatabaseResponse::Node(node_opt) = response else {
            return Err(ApplicationError::InternalError(format!(
                "WorldInfo graph index lookup for book `{book_name}` in `{WORLDINFO_GRAPH_NAMESPACE}` returned unexpected response: {response:?}"
            )));
        };
        let Some(node) = node_opt else {
            return Ok((false, Vec::new()));
        };
        let kind = node.payload.get("kind").and_then(Value::as_str);
        if kind != Some("book_index") {
            return Err(ApplicationError::InternalError(format!(
                "WorldInfo graph index node {index_id} for book `{book_name}` has unexpected kind: {kind:?}"
            )));
        }
        let indexed_book = node.payload.get("indexBook").and_then(Value::as_str);
        if indexed_book != Some(book_name) {
            return Err(ApplicationError::InternalError(format!(
                "WorldInfo graph index node {index_id} ownership mismatch: expected book `{book_name}`, got {indexed_book:?}"
            )));
        }
        if node.payload.get("nodeIds").is_some() {
            return Err(ApplicationError::InternalError(format!(
                "WorldInfo graph index node {index_id} for book `{book_name}` contains untrusted raw `nodeIds`; expected deterministic `uids` only"
            )));
        }
        let uids = node
            .payload
            .get("uids")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ApplicationError::InternalError(format!(
                    "WorldInfo graph index node {index_id} for book `{book_name}` has corrupt `uids` payload"
                ))
            })?;
        let mut derived_ids = Vec::with_capacity(uids.len());
        for (idx, item) in uids.iter().enumerate() {
            let uid = item.as_i64().ok_or_else(|| {
                ApplicationError::InternalError(format!(
                    "WorldInfo graph index node {index_id} for book `{book_name}` has non-i64 `uids[{idx}]`: {item}"
                ))
            })?;
            derived_ids.push(entry_graph_node_id(book_name, uid));
        }
        Ok((true, derived_ids))
    }

    /// Confirms a candidate graph node exists and does not belong to another book or a book index
    /// before any unlink or delete runs. Rejects cross-book or index-node tampering fail-fast.
    async fn verify_purge_candidate_ownership(
        &self,
        book_name: &str,
        nid: NodeId,
    ) -> Result<bool, ApplicationError> {
        let response = self
            .execute_graph_op(DatabaseOperation::Get { id: nid })
            .await?;
        let DatabaseResponse::Node(node_opt) = response else {
            return Err(ApplicationError::InternalError(format!(
                "WorldInfo graph ownership lookup for node {nid} (book `{book_name}`) returned unexpected response: {response:?}"
            )));
        };
        let Some(node) = node_opt else {
            return Ok(false);
        };
        if node.payload.get("kind").and_then(Value::as_str) == Some("book_index") {
            return Err(ApplicationError::InternalError(format!(
                "WorldInfo graph purge refused to delete book_index node {nid} while syncing `{book_name}`"
            )));
        }
        if let Some(other_book) = node.payload.get("book").and_then(Value::as_str)
            && other_book != book_name
        {
            return Err(ApplicationError::InternalError(format!(
                "WorldInfo graph purge ownership mismatch for node {nid}: belongs to book `{other_book}`, refusing delete while syncing `{book_name}`"
            )));
        }
        if let Some(other_index_book) = node.payload.get("indexBook").and_then(Value::as_str)
            && other_index_book != book_name
        {
            return Err(ApplicationError::InternalError(format!(
                "WorldInfo graph purge ownership mismatch for node {nid}: belongs to indexBook `{other_index_book}`, refusing delete while syncing `{book_name}`"
            )));
        }
        Ok(true)
    }

    async fn list_book_graph_nodes(
        &self,
        book_name: &str,
    ) -> Result<Vec<DatabaseNode>, ApplicationError> {
        let mut params = BTreeMap::new();
        params.insert("book".to_string(), Value::String(book_name.to_owned()));
        let response = self
            .execute_graph_op(DatabaseOperation::Query {
                query: "MATCH (n) WHERE n.book == $book RETURN n".to_string(),
                params,
            })
            .await?;
        let DatabaseResponse::Query(QueryResult::Query { rows }) = response else {
            return Err(ApplicationError::InternalError(format!(
                "WorldInfo graph query for book `{book_name}` in `{WORLDINFO_GRAPH_NAMESPACE}` returned unexpected response: {response:?}"
            )));
        };
        let mut nodes = Vec::with_capacity(rows.len());
        for mut row in rows {
            match row.remove("n") {
                Some(QueryValue::Node(node)) => nodes.push(node),
                other => {
                    return Err(ApplicationError::InternalError(format!(
                        "WorldInfo graph query for book `{book_name}` in `{WORLDINFO_GRAPH_NAMESPACE}` returned unexpected row cell: {other:?}"
                    )));
                }
            }
        }
        Ok(nodes)
    }

    /// Reconciles and purges every existing graph node for `book_name` from three authoritative
    /// sources — deterministic book index (`uids`), SQLite entries (including disabled), and payload
    /// query — verifying book ownership of every existing node before unlinking ALL incident edges
    /// (both outgoing and cross-book incoming) and deleting each node. Returns whether a book index
    /// node currently exists.
    async fn purge_book_graph_nodes(
        &self,
        book_name: &str,
        entries: &[WorldEntry],
    ) -> Result<bool, ApplicationError> {
        let index_id = book_index_graph_node_id(book_name);
        let (has_book_index, indexed_ids) = self.read_book_graph_index(book_name).await?;
        let tql_nodes = self.list_book_graph_nodes(book_name).await?;

        let mut candidate_ids = BTreeSet::<NodeId>::new();
        for nid in indexed_ids {
            candidate_ids.insert(nid);
        }
        for entry in entries {
            candidate_ids.insert(entry_graph_node_id(&entry.book_name, entry.uid));
        }
        for node in &tql_nodes {
            candidate_ids.insert(node.id);
        }
        // Keep the deterministic book index node alive until every entry node is deleted
        // so mid-purge failures retain full uid visibility for subsequent retries.
        candidate_ids.remove(&index_id);

        if candidate_ids.is_empty() {
            return Ok(has_book_index);
        }

        // Verify ownership for ALL candidates before performing any Unlink or Delete so a
        // cross-book or tampered index fails fast without mutating any other book's nodes/edges.
        let mut verified_ids = BTreeSet::<NodeId>::new();
        for nid in candidate_ids {
            if self
                .verify_purge_candidate_ownership(book_name, nid)
                .await?
            {
                verified_ids.insert(nid);
            }
        }

        if verified_ids.is_empty() {
            return Ok(has_book_index);
        }

        let mut edges_to_unlink = BTreeSet::<(NodeId, NodeId, String)>::new();
        for node in &tql_nodes {
            if verified_ids.contains(&node.id) {
                for edge in &node.edges {
                    edges_to_unlink.insert((node.id, edge.target_id, edge.label.clone()));
                }
            }
        }

        // Explicitly inspect bidirectional 1-hop neighborhoods (all labels) for every verified
        // node so cross-book incoming edges are unlinked even on backends without cascading delete.
        for &nid in &verified_ids {
            let op = DatabaseOperation::Subgraph {
                id: nid,
                max_depth: Some(1),
                labels: None,
                direction: Some(Direction::Both),
            };
            match self.execute_graph_op(op).await {
                Ok(DatabaseResponse::Subgraph(sub)) => {
                    for edge in sub.edges {
                        if edge.source_id == nid || edge.target_id == nid {
                            edges_to_unlink.insert((edge.source_id, edge.target_id, edge.label));
                        }
                    }
                }
                Err(ApplicationError::NotFound(_)) => {}
                Ok(other) => {
                    return Err(ApplicationError::InternalError(format!(
                        "WorldInfo graph purge subgraph returned unexpected response for `{WORLDINFO_GRAPH_NAMESPACE}` node {nid} (book `{book_name}`): {other:?}"
                    )));
                }
                Err(err) => return Err(err),
            }
        }

        for (src, dst, label) in edges_to_unlink {
            match self
                .execute_graph_op(DatabaseOperation::Unlink {
                    src,
                    dst,
                    label: Some(label),
                })
                .await
            {
                Ok(_) | Err(ApplicationError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
        }

        for nid in verified_ids {
            match self
                .execute_graph_op(DatabaseOperation::Delete { id: nid })
                .await
            {
                Ok(_) | Err(ApplicationError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
        }

        Ok(has_book_index)
    }

    async fn sync_book_graph_inner(&self, book_name: &str) -> Result<usize, ApplicationError> {
        self.ensure_worldinfo_graph_open().await?;
        let entries = self.world_info_repository.list_entries(book_name).await?;
        let active: Vec<&WorldEntry> = entries.iter().filter(|e| !e.disabled).collect();
        let index_id = book_index_graph_node_id(book_name);

        // Always reconcile existing nodes and incident edges for `book_name` first so deleted,
        // disabled, empty, corrupted-payload, or edited entries never leave ghost nodes or edges.
        let has_book_index = self.purge_book_graph_nodes(book_name, &entries).await?;
        if active.is_empty() {
            if has_book_index {
                match self
                    .execute_graph_op(DatabaseOperation::Delete { id: index_id })
                    .await
                {
                    Ok(_) | Err(ApplicationError::NotFound(_)) => {}
                    Err(err) => return Err(err),
                }
            }
            return Ok(0);
        }

        // Upsert entry nodes with deterministic node IDs.
        let unit_vec = vec![1.0_f32; GRAPH_FIXED_DIM];
        let mut active_uids = Vec::with_capacity(active.len());
        for entry in &active {
            let nid = entry_graph_node_id(&entry.book_name, entry.uid);
            active_uids.push(entry.uid);
            self.execute_graph_op(DatabaseOperation::Upsert {
                id: nid,
                vector: unit_vec.clone(),
                payload: json!({
                    "kind": "entry",
                    "book": entry.book_name,
                    "uid": entry.uid,
                    "comment": entry.comment,
                }),
            })
            .await?;
        }
        // Persist deterministic book-level `uids` index immediately after node upserts; future
        // purges always re-derive NodeIds from `(book_name, uid)` and verify target ownership.
        self.execute_graph_op(DatabaseOperation::Upsert {
            id: index_id,
            vector: unit_vec,
            payload: json!({
                "kind": "book_index",
                "indexBook": book_name,
                "uids": active_uids,
            }),
        })
        .await?;

        // Index normalized primary keys & inclusion groups for O(N) deterministic linking.
        let mut by_key = HashMap::<String, Vec<usize>>::new();
        let mut by_group = HashMap::<String, Vec<usize>>::new();
        for (idx, entry) in active.iter().enumerate() {
            for key in &entry.keys {
                let norm = key.trim().to_lowercase();
                if norm.chars().count() >= 2 && !norm.starts_with('/') {
                    by_key.entry(norm).or_default().push(idx);
                }
            }
            let group = entry.inclusion_group.trim().to_lowercase();
            if !group.is_empty() {
                by_group.entry(group).or_default().push(idx);
            }
        }

        let mut edge_count = 0usize;
        // 1. `shared_key` edges between entries sharing a non-generic key (capped at 16 peers).
        for (key, indices) in &by_key {
            if indices.len() < 2 || indices.len() > 16 {
                continue;
            }
            for i in 0..indices.len() {
                for j in (i + 1)..indices.len() {
                    let src =
                        entry_graph_node_id(&active[indices[i]].book_name, active[indices[i]].uid);
                    let dst =
                        entry_graph_node_id(&active[indices[j]].book_name, active[indices[j]].uid);
                    self.execute_graph_op(DatabaseOperation::Link {
                        src,
                        dst,
                        label: "shared_key".to_string(),
                        weight: 0.7,
                        metadata: Some(json!({ "book": book_name, "key": key })),
                    })
                    .await?;
                    edge_count += 1;
                }
            }
        }

        // 2. `same_group` edges within an inclusion group (capped at 16 peers).
        for (group, indices) in &by_group {
            if indices.len() < 2 || indices.len() > 16 {
                continue;
            }
            for i in 0..indices.len() {
                for j in (i + 1)..indices.len() {
                    let src =
                        entry_graph_node_id(&active[indices[i]].book_name, active[indices[i]].uid);
                    let dst =
                        entry_graph_node_id(&active[indices[j]].book_name, active[indices[j]].uid);
                    self.execute_graph_op(DatabaseOperation::Link {
                        src,
                        dst,
                        label: "same_group".to_string(),
                        weight: 0.5,
                        metadata: Some(json!({ "book": book_name, "group": group })),
                    })
                    .await?;
                    edge_count += 1;
                }
            }
        }

        // 3. `mentions` edges: entry A's content mentions entry B's primary key.
        // Cap per-entry outgoing mention links to keep large books dense yet bounded.
        for (idx_a, entry_a) in active.iter().enumerate() {
            let content_lower = entry_a.content.to_lowercase();
            let mut linked_targets = HashSet::<usize>::new();
            for (key, target_indices) in &by_key {
                if target_indices.len() > 8 || !content_lower.contains(key.as_str()) {
                    continue;
                }
                for &idx_b in target_indices {
                    if idx_a == idx_b || !linked_targets.insert(idx_b) {
                        continue;
                    }
                    if linked_targets.len() > 12 {
                        break;
                    }
                    let src = entry_graph_node_id(&entry_a.book_name, entry_a.uid);
                    let dst = entry_graph_node_id(&active[idx_b].book_name, active[idx_b].uid);
                    self.execute_graph_op(DatabaseOperation::Link {
                        src,
                        dst,
                        label: "mentions".to_string(),
                        weight: 1.0,
                        metadata: Some(json!({ "book": book_name, "matchedKey": key })),
                    })
                    .await?;
                    edge_count += 1;
                }
            }
        }

        Ok(edge_count)
    }

    /// Ensures the reserved `tt_worldinfo_graph` TriviumDB namespace is open.
    /// Automatically reopens cleanly after Archive/Sync triggers `CloseAll`.
    pub async fn ensure_worldinfo_graph_open(&self) -> Result<(), ApplicationError> {
        let open_req = DatabaseRequest::Open {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            options: DatabaseOpenOptions {
                dim: Some(GRAPH_FIXED_DIM),
                load_text_index: Some(false),
                auto_build_quiver: Some(false),
                ..Default::default()
            },
        };
        self.database_service.execute(open_req).await?;
        Ok(())
    }

    async fn query_vector_books(
        &self,
        books: &[String],
        local_model: LocalEmbeddingModel,
        query_text: &str,
        top_k: usize,
        min_score: f32,
        diagnostics: &mut Vec<String>,
    ) -> Result<Vec<(String, i64, f32)>, ApplicationError> {
        let ctx = EmbeddingSourceContext::local_default(local_model);
        let mut indexed_books = Vec::new();
        let mut unindexed_books = Vec::new();
        for book in books {
            let collection = vector_collection_id(book);
            let scope = ctx.scope(&collection);
            match self.vector_repository.list_hashes(&scope).await {
                Ok(hashes) if !hashes.is_empty() => {
                    indexed_books.push((book.clone(), collection, scope));
                }
                Ok(_) | Err(DomainError::NotFound(_)) => {
                    unindexed_books.push(book.clone());
                }
                Err(err) => {
                    return Err(ApplicationError::InternalError(format!(
                        "WorldInfo vector index hash lookup failed for book `{book}` (collection `{collection}`): {err}"
                    )));
                }
            }
        }
        if indexed_books.is_empty() {
            diagnostics.push(format!(
                "vector: skipped (no indexed vectors in worldinfo-v1.redb for books [{}])",
                unindexed_books.join(", ")
            ));
            return Ok(Vec::new());
        }
        if !unindexed_books.is_empty() {
            diagnostics.push(format!(
                "vector: unindexed books [{}] skipped in worldinfo-v1.redb",
                unindexed_books.join(", ")
            ));
        }

        let mut vecs = self
            .embedding_service
            .embed_local(local_model, vec![query_text.to_owned()], true)
            .await
            .map_err(|err| {
                ApplicationError::InternalError(format!(
                    "WorldInfo vector embedding failed for books {:?}: {err}",
                    books
                ))
            })?;
        let Some(query_vec) = vecs.pop() else {
            return Err(ApplicationError::InternalError(format!(
                "WorldInfo vector embedding returned empty batch for books {:?}",
                books
            )));
        };

        let mut all_matches = Vec::<(String, i64, f32)>::new();
        for (book, collection, scope) in indexed_books {
            let found = match self
                .vector_repository
                .query(&scope, query_vec.clone(), top_k)
                .await
            {
                Ok(matches) => matches,
                Err(DomainError::NotFound(_)) => {
                    diagnostics.push(format!(
                        "vector: collection `{collection}` for book `{book}` not found during query"
                    ));
                    continue;
                }
                Err(err) => {
                    return Err(ApplicationError::InternalError(format!(
                        "WorldInfo vector query failed for book `{book}` (collection `{collection}`): {err}"
                    )));
                }
            };
            for m in found {
                if m.score >= min_score {
                    all_matches.push((book.clone(), m.metadata.index, m.score));
                }
            }
        }
        all_matches.sort_by(|a, b| b.2.total_cmp(&a.2));
        Ok(all_matches)
    }

    async fn expand_graph_neighbors(
        &self,
        seeds: &[(String, i64, u64)],
        target_books: &[String],
        max_depth: usize,
        min_edge_weight: f32,
        diagnostics: &mut Vec<String>,
    ) -> Result<Vec<(u64, f32)>, ApplicationError> {
        self.ensure_graph_books_not_stale(target_books)?;
        if seeds.is_empty() {
            diagnostics.push("graph: skipped (no seed hits from prior recall stages)".to_string());
            return Ok(Vec::new());
        }
        self.ensure_worldinfo_graph_open().await.map_err(|err| {
            ApplicationError::InternalError(format!(
                "WorldInfo graph open failed for namespace `{WORLDINFO_GRAPH_NAMESPACE}`: {err}"
            ))
        })?;
        let mut weights = HashMap::<u64, f32>::new();
        let mut missing_nodes = Vec::<String>::new();
        for (book, uid, seed_node) in seeds {
            let op = DatabaseOperation::Subgraph {
                id: *seed_node,
                max_depth: Some(max_depth),
                labels: Some(vec![
                    "mentions".to_string(),
                    "shared_key".to_string(),
                    "same_group".to_string(),
                ]),
                direction: Some(Direction::Both),
            };
            match self.execute_graph_op(op).await {
                Ok(DatabaseResponse::Subgraph(sub)) => {
                    for edge in sub.edges {
                        if edge.weight < min_edge_weight {
                            continue;
                        }
                        for neighbor_id in [edge.source_id, edge.target_id] {
                            if neighbor_id != *seed_node {
                                *weights.entry(neighbor_id).or_insert(0.0) += edge.weight;
                            }
                        }
                    }
                }
                Err(ApplicationError::NotFound(_)) => {
                    // Unindexed graph node for this seed is a valid empty neighborhood; record
                    // it in diagnostics so callers and RequestInspector can see why graph recall skipped it.
                    missing_nodes.push(format!("{book}#{uid}"));
                }
                Ok(other) => {
                    return Err(ApplicationError::InternalError(format!(
                        "WorldInfo graph subgraph returned unexpected response for `{WORLDINFO_GRAPH_NAMESPACE}` node {seed_node} ({book}#{uid}): {other:?}"
                    )));
                }
                Err(err) => {
                    return Err(ApplicationError::InternalError(format!(
                        "WorldInfo graph subgraph failed for `{WORLDINFO_GRAPH_NAMESPACE}` node {seed_node} ({book}#{uid}): {err}"
                    )));
                }
            }
        }
        if !missing_nodes.is_empty() {
            diagnostics.push(format!(
                "graph: {} seed node(s) not indexed in `{WORLDINFO_GRAPH_NAMESPACE}` ([{}])",
                missing_nodes.len(),
                missing_nodes.join(", ")
            ));
        }
        Ok(weights.into_iter().collect())
    }

    async fn execute_graph_op(
        &self,
        operation: DatabaseOperation,
    ) -> Result<DatabaseResponse, ApplicationError> {
        let make_req = |op: DatabaseOperation| DatabaseRequest::Execute {
            namespace: WORLDINFO_GRAPH_NAMESPACE.to_string(),
            operation: Box::new(op),
        };
        // Fast path: execute directly; if Archive/Sync closed the namespace, reopen once and retry.
        match self
            .database_service
            .execute(make_req(clone_graph_op(&operation)))
            .await
        {
            Ok(resp) => Ok(resp),
            Err(DomainError::NotFound(_) | DomainError::Conflict(_)) => {
                self.ensure_worldinfo_graph_open().await?;
                Ok(self.database_service.execute(make_req(operation)).await?)
            }
            Err(err) => Err(ApplicationError::from(err)),
        }
    }

    // =========================================================================
    // 4-Path Hybrid Recall + Hard Token Budget + Dual Anti-Laziness Insurance
    // =========================================================================

    pub async fn activate_for_context(
        &self,
        request: &WorldInfoActivationRequest,
        macros: &MacroEngine,
    ) -> Result<WorldInfoActivationResult, ApplicationError> {
        if request.scoped_books.is_empty() {
            return Ok(WorldInfoActivationResult {
                next_timed_state: request.scan.timed_state.clone(),
                ..Default::default()
            });
        }

        // Load all entries across scoped books while preserving scope and book rank.
        let mut seen_books = HashSet::<String>::new();
        let mut unique_book_names = Vec::<String>::new();
        let mut candidates = Vec::<GreenLightCandidate>::new();

        for (rank, (scope, book_name)) in request.scoped_books.iter().enumerate() {
            if book_name.trim().is_empty() || !seen_books.insert(book_name.clone()) {
                continue;
            }
            unique_book_names.push(book_name.clone());
            let entries = self.world_info_repository.list_entries(book_name).await?;
            for entry in entries {
                candidates.push(GreenLightCandidate {
                    scope: *scope,
                    book_rank: rank,
                    entry,
                });
            }
        }

        if candidates.is_empty() {
            return Ok(WorldInfoActivationResult {
                next_timed_state: request.scan.timed_state.clone(),
                ..Default::default()
            });
        }

        let enabled_entries: Vec<&WorldEntry> = candidates
            .iter()
            .map(|c| &c.entry)
            .filter(|e| !e.disabled)
            .collect();
        let (l0_catalog_text, l0_catalog_tokens) = build_l0_catalog(&enabled_entries);

        let mut diagnostics = Vec::<String>::new();
        let index_by_key: HashMap<(String, i64), usize> = candidates
            .iter()
            .enumerate()
            .map(|(idx, c)| ((c.entry.book_name.clone(), c.entry.uid), idx))
            .collect();
        let index_by_graph_id: HashMap<NodeId, usize> = candidates
            .iter()
            .enumerate()
            .map(|(idx, c)| (entry_graph_node_id(&c.entry.book_name, c.entry.uid), idx))
            .collect();

        // ---------------------------------------------------------------------
        // Path 1: ST Deterministic Green-Light
        // ---------------------------------------------------------------------
        let green_out = evaluate_green_light(
            &candidates,
            &request.scan,
            &request.green_light_config,
            macros,
        );
        diagnostics.extend(green_out.diagnostics);

        let mut constant_indices = Vec::<usize>::new();
        let mut tier_a_dynamic = Vec::<(usize, WorldInfoRecallSource, f32)>::new();
        let mut tier_b_green = Vec::<(usize, f32)>::new();
        let mut sources_by_idx = HashMap::<usize, Vec<WorldInfoRecallSource>>::new();
        let mut raw_score_by_idx = HashMap::<usize, f32>::new();
        let mut seed_indices = Vec::<usize>::new();

        for hit in &green_out.hits {
            let idx = hit.candidate_index;
            let src = match hit.reason {
                GreenLightHitReason::Constant => {
                    constant_indices.push(idx);
                    WorldInfoRecallSource::Constant
                }
                GreenLightHitReason::Sticky => {
                    tier_a_dynamic.push((idx, WorldInfoRecallSource::Sticky, 100.0));
                    seed_indices.push(idx);
                    WorldInfoRecallSource::Sticky
                }
                GreenLightHitReason::DecoratorActivate => {
                    tier_a_dynamic.push((idx, WorldInfoRecallSource::Decorator, 100.0));
                    seed_indices.push(idx);
                    WorldInfoRecallSource::Decorator
                }
                GreenLightHitReason::KeywordDirect | GreenLightHitReason::KeywordRecursive => {
                    let s = hit.match_score as f32;
                    tier_b_green.push((idx, s));
                    seed_indices.push(idx);
                    WorldInfoRecallSource::GreenLight
                }
            };
            push_unique_source(&mut sources_by_idx, idx, src);
            raw_score_by_idx
                .entry(idx)
                .or_insert(hit.match_score as f32);
        }

        let query_text = build_recent_query_text(&request.scan.messages, 2);

        // ---------------------------------------------------------------------
        // Path 2: SQLite FTS5 Trigram (+ short-query INSTR fallback)
        // ---------------------------------------------------------------------
        let mut rrf_scores = HashMap::<usize, f32>::new();
        if !request.enable_fts {
            diagnostics.push("fts: disabled".to_string());
        } else if query_text.is_empty() {
            diagnostics.push("fts: skipped (empty query text)".to_string());
        } else {
            let fts_hits = self
                .world_info_repository
                .search_entries_fts(&query_text, Some(&unique_book_names), false, 30)
                .await
                .map_err(|err| {
                    ApplicationError::InternalError(format!(
                        "WorldInfo FTS5 recall failed for books {:?}: {err}",
                        unique_book_names
                    ))
                })?;
            for (rank, hit) in fts_hits.into_iter().enumerate() {
                if let Some(&idx) = index_by_key.get(&(hit.entry.book_name.clone(), hit.entry.uid))
                {
                    *rrf_scores.entry(idx).or_insert(0.0) += 1.0 / (RRF_K + (rank + 1) as f32);
                    push_unique_source(&mut sources_by_idx, idx, WorldInfoRecallSource::Fts5);
                    raw_score_by_idx
                        .entry(idx)
                        .and_modify(|s| *s = s.max(hit.rank))
                        .or_insert(hit.rank);
                    if seed_indices.len() < 12 && !seed_indices.contains(&idx) {
                        seed_indices.push(idx);
                    }
                }
            }
        }

        // ---------------------------------------------------------------------
        // Path 3: Isolated Vector Semantic Search (`worldinfo-v1.redb`)
        // ---------------------------------------------------------------------
        if !request.enable_vector {
            diagnostics.push("vector: disabled".to_string());
        } else if query_text.is_empty() {
            diagnostics.push("vector: skipped (empty query text)".to_string());
        } else if request.vector_top_k == 0 {
            diagnostics.push("vector: skipped (vector_top_k=0)".to_string());
        } else {
            let vector_hits = self
                .query_vector_books(
                    &unique_book_names,
                    request.local_embedding_model,
                    &query_text,
                    request.vector_top_k,
                    request.vector_threshold,
                    &mut diagnostics,
                )
                .await?;
            let mut all_matches = Vec::<(usize, f32)>::new();
            for (book, uid, score) in vector_hits {
                if let Some(&idx) = index_by_key.get(&(book, uid)) {
                    all_matches.push((idx, score));
                }
            }
            for (rank, (idx, score)) in all_matches.into_iter().enumerate() {
                *rrf_scores.entry(idx).or_insert(0.0) += 1.2 / (RRF_K + (rank + 1) as f32);
                push_unique_source(&mut sources_by_idx, idx, WorldInfoRecallSource::Vector);
                raw_score_by_idx
                    .entry(idx)
                    .and_modify(|s| *s = s.max(score))
                    .or_insert(score);
                if seed_indices.len() < 12 && !seed_indices.contains(&idx) {
                    seed_indices.push(idx);
                }
            }
        }

        // ---------------------------------------------------------------------
        // Path 4: TriviumDB Entity-Relation Multi-Hop Expansion (`tt_worldinfo_graph`)
        // ---------------------------------------------------------------------
        if !request.enable_graph {
            let stale_books = self.stale_graph_books_in(&unique_book_names);
            if stale_books.is_empty() {
                diagnostics.push("graph: disabled".to_string());
            } else {
                diagnostics.push(format!(
                    "graph: disabled (stale books pending sync: [{}])",
                    stale_books.join(", ")
                ));
            }
        } else if request.graph_max_depth == 0 {
            diagnostics.push("graph: skipped (graph_max_depth=0)".to_string());
        } else {
            let graph_seeds: Vec<(String, i64, u64)> = seed_indices
                .iter()
                .take(8)
                .map(|&seed_idx| {
                    let seed_entry = &candidates[seed_idx].entry;
                    (
                        seed_entry.book_name.clone(),
                        seed_entry.uid,
                        entry_graph_node_id(&seed_entry.book_name, seed_entry.uid),
                    )
                })
                .collect();
            let neighbor_weights = self
                .expand_graph_neighbors(
                    &graph_seeds,
                    &unique_book_names,
                    request.graph_max_depth.clamp(1, 2),
                    request.graph_min_edge_weight,
                    &mut diagnostics,
                )
                .await?;
            let mut graph_scores = HashMap::<usize, f32>::new();
            for (neighbor_id, weight) in neighbor_weights {
                if let Some(&nbr_idx) = index_by_graph_id.get(&neighbor_id)
                    && !candidates[nbr_idx].entry.disabled
                {
                    *graph_scores.entry(nbr_idx).or_insert(0.0) += weight;
                }
            }
            let mut graph_ranked: Vec<(usize, f32)> = graph_scores.into_iter().collect();
            graph_ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
            for (rank, (idx, score)) in graph_ranked.into_iter().take(20).enumerate() {
                *rrf_scores.entry(idx).or_insert(0.0) += 0.9 / (RRF_K + (rank + 1) as f32);
                push_unique_source(&mut sources_by_idx, idx, WorldInfoRecallSource::Graph);
                raw_score_by_idx
                    .entry(idx)
                    .and_modify(|s| *s = s.max(score))
                    .or_insert(score);
            }
        }

        // ---------------------------------------------------------------------
        // 3-Tier Fusion + Hard Token Budget + Dual Anti-Laziness L2/L1 Assembly
        // ---------------------------------------------------------------------
        let pct_cap =
            ((request.context_limit as f64) * request.budget_pct.clamp(0.0, 1.0)).floor() as usize;
        let effective_budget = if request.hard_token_cap > 0 {
            pct_cap.min(request.hard_token_cap)
        } else {
            pct_cap
        };
        let safety_ceiling =
            ((request.context_limit as f64) * SAFETY_CONTEXT_CAP_RATIO).floor() as usize;

        let mut static_constant_entries = Vec::<InjectedWorldEntry>::new();
        let mut ephemeral_dynamic_entries = Vec::<InjectedWorldEntry>::new();
        let mut outlets = HashMap::<String, String>::new();
        let mut activated_refs = HashSet::<String>::new();
        let mut trace_entries = Vec::<WorldInfoRetrievalEntryTraceDto>::new();
        let mut consumed = HashSet::<usize>::new();
        let mut used_tokens = 0usize;

        // 1. Constant (Blue-Light) entries -> StaticPrefix (deterministic order by book, uid).
        // Ordinary constant entries share `effective_budget` with dynamic entries so static
        // prefix entries (including short ones) can never bypass `hard_token_cap`. Only entries
        // explicitly flagged `ignore_budget` may use the auditable `safety_ceiling` relaxation.
        constant_indices.sort_by(|&a, &b| {
            candidates[a]
                .entry
                .book_name
                .cmp(&candidates[b].entry.book_name)
                .then_with(|| candidates[a].entry.uid.cmp(&candidates[b].entry.uid))
        });
        for idx in constant_indices {
            if !consumed.insert(idx) {
                continue;
            }
            let entry = &candidates[idx].entry;
            let rendered = render_entry_text(&entry.content, macros);
            let tokens = self
                .count_tokens_cached(&request.tokenizer_model, &rendered, entry)
                .await;
            let (budget_cap, drop_reason) =
                entry_budget_cap(entry.ignore_budget, effective_budget, safety_ceiling);
            if used_tokens + tokens <= budget_cap {
                used_tokens += tokens;
                if entry.position == 7 && !entry.outlet_name.trim().is_empty() {
                    outlets.insert(entry.outlet_name.clone(), rendered.clone());
                }
                activated_refs.insert(entry.canonical_ref());
                static_constant_entries.push(InjectedWorldEntry {
                    entry: entry.clone(),
                    level: WorldInfoInjectedLevel::L2,
                    rendered_text: rendered,
                    tokens,
                    tier: "tier_a_constant",
                    sources: vec![WorldInfoRecallSource::Constant],
                });
                trace_entries.push(WorldInfoRetrievalEntryTraceDto {
                    book: entry.book_name.clone(),
                    uid: entry.uid,
                    comment: entry.comment.clone(),
                    tier: "tier_a_constant".to_string(),
                    sources: vec![WorldInfoRecallSource::Constant],
                    raw_score: 1.0,
                    fused_score: 100.0,
                    injected_level: WorldInfoInjectedLevel::L2,
                    tokens,
                    dropped_reason: None,
                });
            } else {
                trace_entries.push(WorldInfoRetrievalEntryTraceDto {
                    book: entry.book_name.clone(),
                    uid: entry.uid,
                    comment: entry.comment.clone(),
                    tier: "tier_a_constant".to_string(),
                    sources: vec![WorldInfoRecallSource::Constant],
                    raw_score: 1.0,
                    fused_score: 100.0,
                    injected_level: WorldInfoInjectedLevel::Dropped,
                    tokens,
                    dropped_reason: Some(drop_reason.to_string()),
                });
            }
        }

        // 2. Dynamic prioritized queue: Tier A (sticky/@@activate) > Tier B (exact green-light) > Tier C (RRF).
        struct DynamicCandidate {
            idx: usize,
            tier: &'static str,
            tier_rank: u8,
            fused_score: f32,
        }
        let mut dynamic_queue = Vec::<DynamicCandidate>::new();
        for (idx, _, score) in tier_a_dynamic {
            if consumed.insert(idx) {
                dynamic_queue.push(DynamicCandidate {
                    idx,
                    tier: "tier_a",
                    tier_rank: 0,
                    fused_score: score,
                });
            }
        }
        for (idx, score) in tier_b_green {
            if consumed.insert(idx) {
                dynamic_queue.push(DynamicCandidate {
                    idx,
                    tier: "tier_b",
                    tier_rank: 1,
                    fused_score: 50.0 + score + rrf_scores.get(&idx).copied().unwrap_or(0.0),
                });
            }
        }
        let mut tier_c_items: Vec<(usize, f32)> = rrf_scores
            .into_iter()
            .filter(|(idx, _)| !consumed.contains(idx) && !candidates[*idx].entry.disabled)
            .collect();
        tier_c_items.sort_by(|a, b| b.1.total_cmp(&a.1));
        for (idx, score) in tier_c_items {
            if consumed.insert(idx) {
                dynamic_queue.push(DynamicCandidate {
                    idx,
                    tier: "tier_c",
                    tier_rank: 2,
                    fused_score: score,
                });
            }
        }
        dynamic_queue.sort_by(|a, b| {
            a.tier_rank
                .cmp(&b.tier_rank)
                .then_with(|| b.fused_score.total_cmp(&a.fused_score))
                .then_with(|| {
                    candidates[b.idx]
                        .entry
                        .display_order
                        .cmp(&candidates[a.idx].entry.display_order)
                })
        });

        let agent_l2_quota = (effective_budget * 40) / 100;
        let mut agent_long_l2_used = 0usize;
        let mut agent_long_l2_count = 0usize;

        for item in dynamic_queue {
            let entry = &candidates[item.idx].entry;
            let sources = sources_by_idx.remove(&item.idx).unwrap_or_default();
            let raw_score = raw_score_by_idx.get(&item.idx).copied().unwrap_or(0.0);

            let l2_rendered = render_entry_text(&entry.content, macros);
            let l2_tokens = self
                .count_tokens_cached(&request.tokenizer_model, &l2_rendered, entry)
                .await;

            let (max_budget, drop_reason) =
                entry_budget_cap(entry.ignore_budget, effective_budget, safety_ceiling);

            // Dual anti-laziness policy:
            // - Short entries (<= 250 tokens) prefer L2 directly when within budget.
            // - Standard mode prefers L2, gracefully downgrading to L1 when L2 exceeds budget.
            // - Agent mode pushes top exact hits (Tier A/B) as L2 within quota, and remaining
            //   long entries as L1 cards with `[ref: worldinfo:{book}#{uid}, N lines]`.
            let prefer_l2 = if l2_tokens <= SHORT_ENTRY_TOKEN_THRESHOLD {
                true
            } else {
                match request.compilation_mode {
                    CompilationMode::Standard => true,
                    CompilationMode::Agent => {
                        item.tier_rank <= 1
                            && agent_long_l2_count < AGENT_LONG_L2_MAX_ENTRIES
                            && agent_long_l2_used + l2_tokens <= agent_l2_quota
                    }
                }
            };

            if prefer_l2 && used_tokens + l2_tokens <= max_budget {
                used_tokens += l2_tokens;
                if l2_tokens > SHORT_ENTRY_TOKEN_THRESHOLD {
                    agent_long_l2_used += l2_tokens;
                    agent_long_l2_count += 1;
                }
                if entry.position == 7 && !entry.outlet_name.trim().is_empty() {
                    outlets.insert(entry.outlet_name.clone(), l2_rendered.clone());
                }
                activated_refs.insert(entry.canonical_ref());
                ephemeral_dynamic_entries.push(InjectedWorldEntry {
                    entry: entry.clone(),
                    level: WorldInfoInjectedLevel::L2,
                    rendered_text: l2_rendered,
                    tokens: l2_tokens,
                    tier: item.tier,
                    sources: sources.clone(),
                });
                trace_entries.push(WorldInfoRetrievalEntryTraceDto {
                    book: entry.book_name.clone(),
                    uid: entry.uid,
                    comment: entry.comment.clone(),
                    tier: item.tier.to_string(),
                    sources,
                    raw_score,
                    fused_score: item.fused_score,
                    injected_level: WorldInfoInjectedLevel::L2,
                    tokens: l2_tokens,
                    dropped_reason: None,
                });
                continue;
            }

            // Try L1 summary card fallback (or primary L1 card in Agent mode).
            let l1_base = if entry.l1_card.trim().is_empty() {
                &entry.content
            } else {
                &entry.l1_card
            };
            let mut l1_rendered = render_entry_text(l1_base, macros);
            if request.compilation_mode == CompilationMode::Agent {
                l1_rendered = format!(
                    "{l1_rendered}\n[ref: {}, {} lines]",
                    entry.canonical_ref(),
                    entry.line_count()
                );
            }
            let l1_tokens = self
                .count_tokens_exact(&request.tokenizer_model, &l1_rendered)
                .await;

            if used_tokens + l1_tokens <= max_budget {
                used_tokens += l1_tokens;
                if entry.position == 7 && !entry.outlet_name.trim().is_empty() {
                    outlets.insert(entry.outlet_name.clone(), l1_rendered.clone());
                }
                activated_refs.insert(entry.canonical_ref());
                ephemeral_dynamic_entries.push(InjectedWorldEntry {
                    entry: entry.clone(),
                    level: WorldInfoInjectedLevel::L1,
                    rendered_text: l1_rendered,
                    tokens: l1_tokens,
                    tier: item.tier,
                    sources: sources.clone(),
                });
                trace_entries.push(WorldInfoRetrievalEntryTraceDto {
                    book: entry.book_name.clone(),
                    uid: entry.uid,
                    comment: entry.comment.clone(),
                    tier: item.tier.to_string(),
                    sources,
                    raw_score,
                    fused_score: item.fused_score,
                    injected_level: WorldInfoInjectedLevel::L1,
                    tokens: l1_tokens,
                    dropped_reason: None,
                });
            } else {
                trace_entries.push(WorldInfoRetrievalEntryTraceDto {
                    book: entry.book_name.clone(),
                    uid: entry.uid,
                    comment: entry.comment.clone(),
                    tier: item.tier.to_string(),
                    sources,
                    raw_score,
                    fused_score: item.fused_score,
                    injected_level: WorldInfoInjectedLevel::Dropped,
                    tokens: l1_tokens.min(l2_tokens),
                    dropped_reason: Some(drop_reason.to_string()),
                });
            }
        }

        // Order `EphemeralTail` so highest-priority / `atDepth` (position==4, shallowest depth)
        // entries sit closest to the generation boundary at the very end.
        ephemeral_dynamic_entries.sort_by(|a, b| {
            let a_at_depth = u8::from(a.entry.position == 4);
            let b_at_depth = u8::from(b.entry.position == 4);
            a_at_depth
                .cmp(&b_at_depth)
                .then_with(|| {
                    if a_at_depth == 1 {
                        // Deeper depth earlier, depth=0 closest to output end.
                        b.entry.depth.cmp(&a.entry.depth)
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| a.entry.display_order.cmp(&b.entry.display_order))
        });

        Ok(WorldInfoActivationResult {
            l0_catalog_text,
            l0_catalog_tokens,
            static_constant_entries,
            ephemeral_dynamic_entries,
            outlets,
            activated_refs,
            next_timed_state: green_out.next_timed_state,
            trace: WorldInfoRetrievalTraceDto {
                effective_token_budget: effective_budget,
                used_tokens,
                l0_tokens: l0_catalog_tokens,
                entries: trace_entries,
                diagnostics,
            },
        })
    }

    // =========================================================================
    // Full-Book Agent Tools & Studio Query APIs
    // =========================================================================

    pub async fn list_catalog(
        &self,
        query: WorldCatalogQuery<'_>,
    ) -> Result<WorldCatalogPage, ApplicationError> {
        let WorldCatalogQuery {
            book,
            active_books,
            scope_all,
            filter,
            activated_refs,
            offset,
            limit,
        } = query;
        let clamped_limit = limit.clamp(1, MAX_CATALOG_PAGE_LIMIT);
        let books_to_load: Vec<String> = if let Some(b) = book.filter(|s| !s.trim().is_empty()) {
            vec![b.to_owned()]
        } else if !scope_all
            && let Some(active) = active_books
            && !active.is_empty()
        {
            active.to_vec()
        } else {
            self.world_info_repository.list_world_names().await?
        };

        let mut entries = self
            .world_info_repository
            .list_entries_for_books(&books_to_load)
            .await?;
        entries.sort_by(|a, b| {
            a.book_name
                .cmp(&b.book_name)
                .then_with(|| b.display_order.cmp(&a.display_order))
                .then_with(|| a.uid.cmp(&b.uid))
        });

        let filtered: Vec<WorldCatalogItemDto> = entries
            .into_iter()
            .filter(|e| !e.disabled)
            .filter(|e| match filter {
                "constant" => e.constant,
                "activated" => activated_refs.contains(&e.canonical_ref()),
                _ => true,
            })
            .map(|e| {
                let entry_ref = e.canonical_ref();
                let activated = activated_refs.contains(&entry_ref);
                WorldCatalogItemDto {
                    entry_ref,
                    book: e.book_name.clone(),
                    uid: e.uid,
                    comment: e.comment.clone(),
                    keys: e.keys.clone(),
                    constant: e.constant,
                    disabled: e.disabled,
                    token_count: e.token_count,
                    line_count: e.line_count(),
                    l0_line: e.l0_line.clone(),
                    l1_source: e.l1_source.as_str().to_string(),
                    l1_stale: e.is_l1_stale(),
                    activated_in_current_turn: activated,
                }
            })
            .collect();

        let total = filtered.len();
        let items = filtered
            .into_iter()
            .skip(offset)
            .take(clamped_limit)
            .collect();

        Ok(WorldCatalogPage {
            total,
            offset,
            limit: clamped_limit,
            items,
        })
    }

    pub async fn search(
        &self,
        query: &str,
        books: Option<&[String]>,
        modes: Option<&[WorldInfoSearchMode]>,
        top_k: usize,
        local_model: LocalEmbeddingModel,
    ) -> Result<WorldSearchResult, ApplicationError> {
        let query = query.trim();
        if query.is_empty() {
            return Err(ApplicationError::ValidationError(
                "worldinfo.search requires a non-empty query".to_string(),
            ));
        }
        let top_k = top_k.clamp(1, MAX_SEARCH_TOP_K);
        let active_modes: Vec<WorldInfoSearchMode> = match modes {
            Some(m) if !m.is_empty() => m.to_vec(),
            _ => vec![
                WorldInfoSearchMode::Keyword,
                WorldInfoSearchMode::Fts,
                WorldInfoSearchMode::Vector,
                WorldInfoSearchMode::Graph,
            ],
        };

        let target_books: Vec<String> = match books {
            Some(list) if !list.is_empty() => list.to_vec(),
            _ => self.world_info_repository.list_world_names().await?,
        };
        if target_books.is_empty() {
            return Ok(WorldSearchResult {
                query: query.to_owned(),
                hits: Vec::new(),
                diagnostics: vec!["worldinfo: no target books available".to_string()],
            });
        }

        let entries = self
            .world_info_repository
            .list_entries_for_books(&target_books)
            .await?;
        if entries.is_empty() {
            return Ok(WorldSearchResult {
                query: query.to_owned(),
                hits: Vec::new(),
                diagnostics: vec![format!(
                    "worldinfo: no entries found in books [{}]",
                    target_books.join(", ")
                )],
            });
        }
        let by_key: HashMap<(String, i64), usize> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| ((e.book_name.clone(), e.uid), i))
            .collect();
        let by_graph: HashMap<NodeId, usize> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| (entry_graph_node_id(&e.book_name, e.uid), i))
            .collect();

        let mut scores = HashMap::<usize, f32>::new();
        let mut sources = HashMap::<usize, Vec<WorldInfoRecallSource>>::new();
        let mut diagnostics = Vec::<String>::new();
        let mut seeds = Vec::<usize>::new();

        // 1. Keyword mode (exact key / comment / content match).
        if active_modes.contains(&WorldInfoSearchMode::Keyword) {
            let query_lower = query.to_lowercase();
            let mut kw_hits = Vec::<(usize, f32)>::new();
            for (idx, entry) in entries.iter().enumerate() {
                if entry.disabled {
                    continue;
                }
                let mut s = 0.0_f32;
                for k in &entry.keys {
                    let kl = k.to_lowercase();
                    if !kl.is_empty() && (kl.contains(&query_lower) || query_lower.contains(&kl)) {
                        s += 2.0;
                    }
                }
                if entry.comment.to_lowercase().contains(&query_lower) {
                    s += 1.5;
                }
                if entry.content.to_lowercase().contains(&query_lower) {
                    s += 1.0;
                }
                if s > 0.0 {
                    kw_hits.push((idx, s));
                }
            }
            kw_hits.sort_by(|a, b| b.1.total_cmp(&a.1));
            for (rank, (idx, _)) in kw_hits.into_iter().take(top_k * 2).enumerate() {
                *scores.entry(idx).or_insert(0.0) += 1.5 / (RRF_K + (rank + 1) as f32);
                push_unique_source(&mut sources, idx, WorldInfoRecallSource::GreenLight);
                if seeds.len() < 8 {
                    seeds.push(idx);
                }
            }
        } else {
            diagnostics.push("keyword: disabled".to_string());
        }

        // 2. FTS5 mode.
        if active_modes.contains(&WorldInfoSearchMode::Fts) {
            let hits = self
                .world_info_repository
                .search_entries_fts(query, Some(&target_books), false, top_k * 2)
                .await
                .map_err(|err| {
                    ApplicationError::InternalError(format!(
                        "WorldInfo FTS5 search failed for books {:?}: {err}",
                        target_books
                    ))
                })?;
            for (rank, h) in hits.into_iter().enumerate() {
                if let Some(&idx) = by_key.get(&(h.entry.book_name, h.entry.uid)) {
                    *scores.entry(idx).or_insert(0.0) += 1.2 / (RRF_K + (rank + 1) as f32);
                    push_unique_source(&mut sources, idx, WorldInfoRecallSource::Fts5);
                    if seeds.len() < 8 && !seeds.contains(&idx) {
                        seeds.push(idx);
                    }
                }
            }
        } else {
            diagnostics.push("fts: disabled".to_string());
        }

        // 3. Vector mode (`worldinfo-v1.redb`).
        if active_modes.contains(&WorldInfoSearchMode::Vector) {
            let vector_hits = self
                .query_vector_books(
                    &target_books,
                    local_model,
                    query,
                    top_k,
                    f32::NEG_INFINITY,
                    &mut diagnostics,
                )
                .await?;
            let mut matches = Vec::<(usize, f32)>::new();
            for (book, uid, score) in vector_hits {
                if let Some(&idx) = by_key.get(&(book, uid)) {
                    matches.push((idx, score));
                }
            }
            for (rank, (idx, _)) in matches.into_iter().take(top_k * 2).enumerate() {
                *scores.entry(idx).or_insert(0.0) += 1.2 / (RRF_K + (rank + 1) as f32);
                push_unique_source(&mut sources, idx, WorldInfoRecallSource::Vector);
                if seeds.len() < 8 && !seeds.contains(&idx) {
                    seeds.push(idx);
                }
            }
        } else {
            diagnostics.push("vector: disabled".to_string());
        }

        // 4. Graph expansion mode (`tt_worldinfo_graph`).
        if active_modes.contains(&WorldInfoSearchMode::Graph) {
            let graph_seeds: Vec<(String, i64, u64)> = seeds
                .iter()
                .map(|&seed_idx| {
                    let seed = &entries[seed_idx];
                    (
                        seed.book_name.clone(),
                        seed.uid,
                        entry_graph_node_id(&seed.book_name, seed.uid),
                    )
                })
                .collect();
            let neighbor_weights = self
                .expand_graph_neighbors(
                    &graph_seeds,
                    &target_books,
                    1,
                    f32::NEG_INFINITY,
                    &mut diagnostics,
                )
                .await?;
            let mut graph_scores = HashMap::<usize, f32>::new();
            for (nid, weight) in neighbor_weights {
                if let Some(&nidx) = by_graph.get(&nid)
                    && !entries[nidx].disabled
                {
                    *graph_scores.entry(nidx).or_insert(0.0) += weight;
                }
            }
            let mut ranked: Vec<(usize, f32)> = graph_scores.into_iter().collect();
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
            for (rank, (idx, _)) in ranked.into_iter().take(top_k).enumerate() {
                *scores.entry(idx).or_insert(0.0) += 0.9 / (RRF_K + (rank + 1) as f32);
                push_unique_source(&mut sources, idx, WorldInfoRecallSource::Graph);
            }
        } else {
            let stale_books = self.stale_graph_books_in(&target_books);
            if stale_books.is_empty() {
                diagnostics.push("graph: disabled".to_string());
            } else {
                diagnostics.push(format!(
                    "graph: disabled (stale books pending sync: [{}])",
                    stale_books.join(", ")
                ));
            }
        }

        let mut ranked: Vec<(usize, f32)> = scores.into_iter().collect();
        ranked.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| entries[b.0].display_order.cmp(&entries[a.0].display_order))
        });

        let hits = ranked
            .into_iter()
            .take(top_k)
            .map(|(idx, score)| {
                let e = &entries[idx];
                WorldEntrySearchHitDto {
                    entry_ref: e.canonical_ref(),
                    book: e.book_name.clone(),
                    uid: e.uid,
                    comment: e.comment.clone(),
                    keys: e.keys.clone(),
                    score,
                    sources: sources.remove(&idx).unwrap_or_default(),
                    l1_card: if e.l1_card.is_empty() {
                        e.content.clone()
                    } else {
                        e.l1_card.clone()
                    },
                    token_count: e.token_count,
                    line_count: e.line_count(),
                }
            })
            .collect();

        Ok(WorldSearchResult {
            query: query.to_owned(),
            hits,
            diagnostics,
        })
    }

    /// Reads 1-based line slices of L2 content + full rule metadata for up to 20 entry refs
    /// (`worldinfo:{book}#{uid}`), enforcing strict line and character budgets.
    pub async fn read_entries(
        &self,
        specs: &[WorldEntryReadSpec],
    ) -> Result<Vec<WorldEntryReadResultDto>, ApplicationError> {
        if specs.is_empty() {
            return Err(ApplicationError::ValidationError(
                "worldinfo.read_entry requires at least one entry ref".to_string(),
            ));
        }
        if specs.len() > MAX_WORLDINFO_ENTRIES_PER_READ {
            return Err(ApplicationError::ValidationError(format!(
                "worldinfo.read_entry supports at most {MAX_WORLDINFO_ENTRIES_PER_READ} entries per call"
            )));
        }

        let mut total_chars = 0usize;
        let mut results = Vec::with_capacity(specs.len());

        for spec in specs {
            let (book, uid) = parse_worldinfo_ref(&spec.entry_ref)?;
            let entry = self
                .world_info_repository
                .get_entry(&book, uid)
                .await?
                .ok_or_else(|| {
                    ApplicationError::NotFound(format!(
                        "World entry '{}' not found",
                        spec.entry_ref
                    ))
                })?;

            let lines: Vec<&str> = if entry.content.is_empty() {
                Vec::new()
            } else {
                entry.content.lines().collect()
            };
            let total_lines = lines.len();
            let start_line = spec.start_line.unwrap_or(1).max(1);
            let requested_lines = spec
                .line_count
                .unwrap_or(MAX_WORLDINFO_ENTRY_READ_LINES)
                .clamp(1, MAX_WORLDINFO_ENTRY_READ_LINES);

            let remaining_total_chars = MAX_WORLDINFO_TOTAL_READ_CHARS.saturating_sub(total_chars);
            let entry_char_cap = MAX_WORLDINFO_ENTRY_READ_CHARS.min(remaining_total_chars);

            let mut out = String::new();
            let mut end_line = start_line.saturating_sub(1);
            let mut truncated = false;

            if start_line <= total_lines && entry_char_cap > 0 {
                let slice_end = (start_line - 1 + requested_lines).min(total_lines);
                for (offset, line) in lines[(start_line - 1)..slice_end].iter().enumerate() {
                    let line_num = start_line + offset;
                    let sep = if out.is_empty() { 0 } else { 1 };
                    let next_len = out.chars().count() + sep + line.chars().count();
                    if next_len > entry_char_cap && !out.is_empty() {
                        truncated = true;
                        break;
                    }
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    if line.chars().count() > entry_char_cap {
                        out.extend(line.chars().take(entry_char_cap));
                        end_line = line_num;
                        truncated = true;
                        break;
                    }
                    out.push_str(line);
                    end_line = line_num;
                }
                if end_line < total_lines {
                    truncated = true;
                }
            } else if start_line <= total_lines {
                truncated = true;
            }

            total_chars += out.chars().count();
            let next_start_line = if truncated && end_line < total_lines {
                Some(end_line + 1)
            } else {
                None
            };

            results.push(WorldEntryReadResultDto {
                entry_ref: entry.canonical_ref(),
                book: entry.book_name,
                uid: entry.uid,
                comment: entry.comment,
                keys: entry.keys,
                secondary_keys: entry.secondary_keys,
                constant: entry.constant,
                disabled: entry.disabled,
                display_order: entry.display_order,
                position: entry.position,
                depth: entry.depth,
                role: entry.role,
                inclusion_group: entry.inclusion_group,
                token_count: entry.token_count,
                total_lines,
                start_line,
                end_line,
                next_start_line,
                truncated,
                content: out,
            });
        }

        Ok(results)
    }

    async fn count_tokens_cached(&self, model: &str, rendered: &str, entry: &WorldEntry) -> usize {
        // Reuse precomputed baseline when macro expansion left content untouched and model is empty.
        if rendered == entry.content && entry.token_count > 0 && model.trim().is_empty() {
            return entry.token_count;
        }
        self.count_tokens_exact(model, rendered).await
    }

    async fn count_tokens_exact(&self, model: &str, text: &str) -> usize {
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

/// Parses `worldinfo:{book}#{uid}` into `(book_name, uid)`.
pub fn parse_worldinfo_ref(entry_ref: &str) -> Result<(String, i64), ApplicationError> {
    let trimmed = entry_ref.trim();
    let rest = trimmed.strip_prefix("worldinfo:").ok_or_else(|| {
        ApplicationError::ValidationError(format!(
            "Invalid worldinfo ref '{entry_ref}': expected 'worldinfo:{{book}}#{{uid}}'"
        ))
    })?;
    let (book, uid_str) = rest.rsplit_once('#').ok_or_else(|| {
        ApplicationError::ValidationError(format!(
            "Invalid worldinfo ref '{entry_ref}': missing '#{{uid}}'"
        ))
    })?;
    if book.is_empty() {
        return Err(ApplicationError::ValidationError(format!(
            "Invalid worldinfo ref '{entry_ref}': empty book name"
        )));
    }
    let uid = uid_str.parse::<i64>().map_err(|_| {
        ApplicationError::ValidationError(format!(
            "Invalid worldinfo ref '{entry_ref}': uid '{uid_str}' is not an integer"
        ))
    })?;
    Ok((book.to_owned(), uid))
}

/// Builds a deterministic L0 catalog strictly bounded by `L0_CATALOG_HARD_TOKEN_CAP` (2,000 tokens).
///
/// - When `entries.len() <= 200`: lists each entry's `l0_line` sorted by `(book_name, uid)`.
/// - When `entries.len() > 200`: aggregates by `(book_name, inclusion_group)` summaries so
///   the model retains full map awareness without blowing up prefix tokens.
pub fn build_l0_catalog(entries: &[&WorldEntry]) -> (String, usize) {
    if entries.is_empty() {
        return (String::new(), 0);
    }

    let mut sorted: Vec<&WorldEntry> = entries.to_vec();
    sorted.sort_by(|a, b| {
        a.book_name
            .cmp(&b.book_name)
            .then_with(|| a.uid.cmp(&b.uid))
    });

    let mut lines = Vec::<String>::new();
    let mut used_tokens = 0usize;

    if sorted.len() <= L0_DIRECT_ENTRY_LIMIT {
        for entry in sorted {
            let line = if entry.l0_line.is_empty() {
                format!(
                    "[{}#{}] {} | ~{} tok",
                    entry.book_name, entry.uid, entry.comment, entry.token_count
                )
            } else {
                entry.l0_line.clone()
            };
            let line_tokens = estimate_tokens_fast(&line) + 1;
            if used_tokens + line_tokens > L0_CATALOG_HARD_TOKEN_CAP {
                break;
            }
            used_tokens += line_tokens;
            lines.push(line);
        }
    } else {
        let mut grouped = BTreeMap::<(&str, &str), Vec<&WorldEntry>>::new();
        for entry in &sorted {
            let group = if entry.inclusion_group.trim().is_empty() {
                "(general)"
            } else {
                entry.inclusion_group.trim()
            };
            grouped
                .entry((entry.book_name.as_str(), group))
                .or_default()
                .push(*entry);
        }
        for ((book, group), members) in grouped {
            let sample_keys: Vec<&str> = members
                .iter()
                .flat_map(|e| e.keys.iter().take(2))
                .map(String::as_str)
                .filter(|k| !k.is_empty())
                .take(8)
                .collect();
            let summary = format!(
                "[{book} / {group}] {} entries | topics: {}",
                members.len(),
                if sample_keys.is_empty() {
                    "(various)".to_string()
                } else {
                    sample_keys.join(", ")
                }
            );
            let clipped = truncate_to_token_budget(&summary, 40);
            let tok = estimate_tokens_fast(&clipped) + 1;
            if used_tokens + tok > L0_CATALOG_HARD_TOKEN_CAP {
                break;
            }
            used_tokens += tok;
            lines.push(clipped);
        }
    }

    (lines.join("\n"), used_tokens)
}

fn render_entry_text(text: &str, macros: &MacroEngine) -> String {
    macros
        .render(text, MAX_EXPANDED_TEXT_BYTES)
        .map(|cow| cow.into_owned())
        .unwrap_or_else(|_| text.to_owned())
}

fn build_recent_query_text(messages: &[String], last_n: usize) -> String {
    if messages.is_empty() || last_n == 0 {
        return String::new();
    }
    let start = messages.len().saturating_sub(last_n);
    messages[start..]
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn vector_collection_id(book_name: &str) -> String {
    format!("wi:{book_name}")
}

fn entry_vector_hash(uid: i64, content_sha256: &str) -> i64 {
    let mut hasher = Sha256::new();
    hasher.update(uid.to_le_bytes());
    hasher.update(content_sha256.as_bytes());
    let digest = hasher.finalize();
    i64::from_le_bytes(digest[..8].try_into().expect("sha256 >= 8 bytes"))
}

fn entry_graph_node_id(book_name: &str, uid: i64) -> NodeId {
    let mut hasher = Sha256::new();
    hasher.update(b"wi-graph-v1:");
    hasher.update(book_name.as_bytes());
    hasher.update(b"#");
    hasher.update(uid.to_le_bytes());
    let digest = hasher.finalize();
    // Stay within JS safe integer range (53 bits) for TriviumDB NodeId contract compatibility.
    u64::from_le_bytes(digest[..8].try_into().expect("sha256 >= 8 bytes")) & ((1u64 << 53) - 1)
}

fn book_index_graph_node_id(book_name: &str) -> NodeId {
    let mut hasher = Sha256::new();
    hasher.update(b"wi-graph-book-index-v1:");
    hasher.update(book_name.as_bytes());
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("sha256 >= 8 bytes")) & ((1u64 << 53) - 1)
}

fn entry_embedding_text(entry: &WorldEntry) -> String {
    let mut parts = Vec::new();
    if !entry.comment.trim().is_empty() {
        parts.push(entry.comment.trim());
    }
    if !entry.keys_text.trim().is_empty() {
        parts.push(entry.keys_text.trim());
    }
    parts.push(entry.content.as_str());
    parts.join("\n")
}

/// Single source of truth for per-entry token budget ceilings and drop diagnostics.
/// Ordinary entries (including short and constant entries) are strictly bounded by
/// `effective_budget`; only entries explicitly flagged `ignore_budget` may relax up to
/// `safety_ceiling.max(effective_budget)`.
fn entry_budget_cap(
    ignore_budget: bool,
    effective_budget: usize,
    safety_ceiling: usize,
) -> (usize, &'static str) {
    if ignore_budget {
        (
            safety_ceiling.max(effective_budget),
            "safety_ceiling_exceeded",
        )
    } else {
        (effective_budget, "budget_exceeded")
    }
}

fn push_unique_source(
    map: &mut HashMap<usize, Vec<WorldInfoRecallSource>>,
    idx: usize,
    source: WorldInfoRecallSource,
) {
    let list = map.entry(idx).or_default();
    if !list.contains(&source) {
        list.push(source);
    }
}

fn clone_graph_op(op: &DatabaseOperation) -> DatabaseOperation {
    match op {
        DatabaseOperation::Upsert {
            id,
            vector,
            payload,
        } => DatabaseOperation::Upsert {
            id: *id,
            vector: vector.clone(),
            payload: payload.clone(),
        },
        DatabaseOperation::Link {
            src,
            dst,
            label,
            weight,
            metadata,
        } => DatabaseOperation::Link {
            src: *src,
            dst: *dst,
            label: label.clone(),
            weight: *weight,
            metadata: metadata.clone(),
        },
        DatabaseOperation::Unlink { src, dst, label } => DatabaseOperation::Unlink {
            src: *src,
            dst: *dst,
            label: label.clone(),
        },
        DatabaseOperation::Subgraph {
            id,
            max_depth,
            labels,
            direction,
        } => DatabaseOperation::Subgraph {
            id: *id,
            max_depth: *max_depth,
            labels: labels.clone(),
            direction: *direction,
        },
        DatabaseOperation::Get { id } => DatabaseOperation::Get { id: *id },
        DatabaseOperation::Delete { id } => DatabaseOperation::Delete { id: *id },
        DatabaseOperation::Query { query, params } => DatabaseOperation::Query {
            query: query.clone(),
            params: params.clone(),
        },
        DatabaseOperation::Flush => DatabaseOperation::Flush,
        _ => DatabaseOperation::Stats,
    }
}
