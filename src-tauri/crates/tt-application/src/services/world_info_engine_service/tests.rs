use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;

use crate::services::embedding_service::EmbeddingService;
use crate::services::tokenization_service::TokenizationService;
use tt_contracts::byte_commit::CommitBegin;
use tt_contracts::observability::WorldInfoRecallSource;
use tt_contracts::world_info::{WorldInfoListItem, WorldInfoSearchMode};
use tt_domain::errors::DomainError;
use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
use tt_domain::macro_engine::MacroEngine;
use tt_domain::models::secret::Secrets;
use tt_domain::models::world_info::matcher::GreenLightScanContext;
use tt_domain::models::world_info::{
    WorldBookMeta, WorldBookScope, WorldEntry, WorldEntryL1Source, build_book_graph_edges,
};
use tt_ports::repositories::secret_repository::SecretRepository;
use tt_ports::repositories::tokenizer_repository::{Estimated, TokenizerRepository};
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch,
    RemoteEmbeddingCatalog, RemoteEmbeddingRepository, RemoteEmbeddingRequest, VectorMatch,
    VectorRecord, VectorRepository, VectorScope,
};
use tt_ports::repositories::world_info_repository::{
    WorldBookReplaceMode, WorldEdge, WorldEntryFtsHit, WorldInfoRepository,
};

use super::{WORLDINFO_GRAPH_NAMESPACE, WorldInfoActivationRequest, WorldInfoEngineService};

#[derive(Default)]
struct MockWorldInfoState {
    entries: HashMap<String, Vec<WorldEntry>>,
    edges: Vec<WorldEdge>,
    replace_calls: Vec<(String, usize)>,
    fail_replace_edges: bool,
}

impl MockWorldInfoState {
    fn rebuild_book_edges_atomic(&mut self, book_name: &str) {
        let entries = self.entries.get(book_name).cloned().unwrap_or_default();
        let edges = build_book_graph_edges(&entries);
        self.replace_calls
            .push((book_name.to_string(), edges.len()));
        self.edges.retain(|e| e.source_book != book_name);
        let active_uids: HashSet<i64> = entries
            .iter()
            .filter(|e| !e.disabled)
            .map(|e| e.uid)
            .collect();
        self.edges
            .retain(|e| e.target_book != book_name || active_uids.contains(&e.target_uid));
        self.edges.extend(edges);
    }
}

#[derive(Default)]
struct InMemoryWorldInfoRepo {
    state: Mutex<MockWorldInfoState>,
}

impl InMemoryWorldInfoRepo {
    fn seed_entries(&self, book: &str, entries: Vec<WorldEntry>) {
        self.state
            .lock()
            .unwrap()
            .entries
            .insert(book.to_string(), entries);
    }

    fn seed_edges(&self, edges: Vec<WorldEdge>) {
        self.state.lock().unwrap().edges = edges;
    }

    fn stored_edges(&self) -> Vec<WorldEdge> {
        self.state.lock().unwrap().edges.clone()
    }

    fn replace_calls(&self) -> Vec<(String, usize)> {
        self.state.lock().unwrap().replace_calls.clone()
    }

    fn set_fail_replace_edges(&self, fail: bool) {
        self.state.lock().unwrap().fail_replace_edges = fail;
    }
}

#[async_trait]
impl WorldInfoRepository for InMemoryWorldInfoRepo {
    async fn read_world_info_json(&self, _: &str) -> Result<Option<Vec<u8>>, DomainError> {
        Ok(None)
    }
    async fn write_world_info_json(&self, _: &str, _: Vec<u8>) -> Result<(), DomainError> {
        Ok(())
    }
    async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
        unimplemented!()
    }
    async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
        unimplemented!()
    }
    async fn finish_commit(&self, _: &str, _: u64) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
        unimplemented!()
    }
    async fn import_world_info(
        &self,
        _: &Path,
        _: &str,
        _: Option<&str>,
    ) -> Result<String, DomainError> {
        unimplemented!()
    }
    async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
        Ok(Vec::new())
    }
    async fn get_world_book_meta(&self, _: &str) -> Result<Option<WorldBookMeta>, DomainError> {
        Ok(None)
    }
    async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
        Ok(Vec::new())
    }
    async fn search_entries_fts(
        &self,
        _: &str,
        _: Option<&[String]>,
        _: bool,
        _: usize,
    ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
        Ok(Vec::new())
    }
    async fn export_world_info_png(
        &self,
        _: &str,
        _: Option<&[u8]>,
    ) -> Result<Vec<u8>, DomainError> {
        Ok(Vec::new())
    }

    async fn delete_world_info(&self, name: &str) -> Result<(), DomainError> {
        let mut s = self.state.lock().unwrap();
        s.entries.remove(name);
        s.edges
            .retain(|e| e.source_book != name && e.target_book != name);
        Ok(())
    }

    async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
        let mut names: Vec<String> = self.state.lock().unwrap().entries.keys().cloned().collect();
        names.sort();
        Ok(names)
    }

    async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .entries
            .get(book_name)
            .cloned()
            .unwrap_or_default())
    }

    async fn list_entries_for_books(
        &self,
        book_names: &[String],
    ) -> Result<Vec<WorldEntry>, DomainError> {
        let s = self.state.lock().unwrap();
        Ok(book_names
            .iter()
            .filter_map(|n| s.entries.get(n))
            .flatten()
            .cloned()
            .collect())
    }

    async fn get_entry(
        &self,
        book_name: &str,
        uid: i64,
    ) -> Result<Option<WorldEntry>, DomainError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .entries
            .get(book_name)
            .and_then(|list| list.iter().find(|e| e.uid == uid).cloned()))
    }

    async fn upsert_entry(
        &self,
        book_name: &str,
        entry: WorldEntry,
    ) -> Result<WorldEntry, DomainError> {
        let mut s = self.state.lock().unwrap();
        if s.fail_replace_edges {
            return Err(DomainError::InternalError(
                "simulated sqlite world_edges failure".to_string(),
            ));
        }
        let list = s.entries.entry(book_name.to_string()).or_default();
        list.retain(|e| e.uid != entry.uid);
        list.push(entry.clone());
        s.rebuild_book_edges_atomic(book_name);
        Ok(entry)
    }

    async fn upsert_entries_batch(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        let mut s = self.state.lock().unwrap();
        if s.fail_replace_edges {
            return Err(DomainError::InternalError(
                "simulated sqlite world_edges failure".to_string(),
            ));
        }
        let list = s.entries.entry(book_name.to_string()).or_default();
        for entry in &entries {
            list.retain(|e| e.uid != entry.uid);
            list.push(entry.clone());
        }
        s.rebuild_book_edges_atomic(book_name);
        Ok(entries)
    }

    async fn replace_book_entries(
        &self,
        book_name: &str,
        entries: Vec<WorldEntry>,
        _: WorldBookReplaceMode,
    ) -> Result<Vec<WorldEntry>, DomainError> {
        let mut s = self.state.lock().unwrap();
        if s.fail_replace_edges {
            return Err(DomainError::InternalError(
                "simulated sqlite world_edges failure".to_string(),
            ));
        }
        s.entries.insert(book_name.to_string(), entries.clone());
        s.rebuild_book_edges_atomic(book_name);
        Ok(entries)
    }

    async fn delete_entries(&self, book_name: &str, uids: &[i64]) -> Result<usize, DomainError> {
        let mut s = self.state.lock().unwrap();
        if s.fail_replace_edges {
            return Err(DomainError::InternalError(
                "simulated sqlite world_edges failure".to_string(),
            ));
        }
        let uid_set: HashSet<i64> = uids.iter().copied().collect();
        let Some(list) = s.entries.get_mut(book_name) else {
            return Ok(0);
        };
        let before = list.len();
        list.retain(|e| !uid_set.contains(&e.uid));
        let removed = before - list.len();
        if removed > 0 {
            s.rebuild_book_edges_atomic(book_name);
        }
        Ok(removed)
    }

    async fn update_entry_l1(
        &self,
        book_name: &str,
        uid: i64,
        l1_card: String,
        l1_source: WorldEntryL1Source,
        sha: String,
    ) -> Result<WorldEntry, DomainError> {
        let mut s = self.state.lock().unwrap();
        let entry = s
            .entries
            .get_mut(book_name)
            .and_then(|l| l.iter_mut().find(|e| e.uid == uid))
            .ok_or_else(|| DomainError::NotFound(format!("{book_name}#{uid}")))?;
        entry.l1_card = l1_card;
        entry.l1_source = l1_source;
        entry.l1_content_sha256 = sha;
        Ok(entry.clone())
    }

    async fn replace_book_edges(
        &self,
        book_name: &str,
        edges: Vec<WorldEdge>,
    ) -> Result<usize, DomainError> {
        let mut s = self.state.lock().unwrap();
        if s.fail_replace_edges {
            return Err(DomainError::InternalError(
                "simulated sqlite failure".to_string(),
            ));
        }
        s.replace_calls.push((book_name.to_string(), edges.len()));
        s.edges.retain(|e| e.source_book != book_name);
        let active_uids: HashSet<i64> = s
            .entries
            .get(book_name)
            .into_iter()
            .flatten()
            .filter(|e| !e.disabled)
            .map(|e| e.uid)
            .collect();
        s.edges
            .retain(|e| e.target_book != book_name || active_uids.contains(&e.target_uid));
        let stored = edges.len();
        s.edges.extend(edges);
        Ok(stored)
    }

    async fn list_book_edges(&self, book_name: &str) -> Result<Vec<WorldEdge>, DomainError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .edges
            .iter()
            .filter(|e| e.source_book == book_name)
            .cloned()
            .collect())
    }

    async fn list_edges_for_entries(
        &self,
        anchors: &[(String, i64)],
        allowed_books: &[String],
        max_hops: usize,
    ) -> Result<Vec<WorldEdge>, DomainError> {
        if anchors.is_empty() || allowed_books.is_empty() || max_hops == 0 {
            return Ok(Vec::new());
        }
        let s = self.state.lock().unwrap();
        let allowed: HashSet<&str> = allowed_books.iter().map(String::as_str).collect();
        let mut visited: HashSet<(String, i64)> = anchors
            .iter()
            .filter(|(book, _)| allowed.contains(book.as_str()))
            .cloned()
            .collect();
        let mut frontier: Vec<(String, i64)> = visited.iter().cloned().collect();
        let mut seen = HashSet::<(String, i64, String, i64, String)>::new();
        let mut collected = Vec::new();

        for _ in 0..max_hops {
            if frontier.is_empty() {
                break;
            }
            let mut next_frontier = Vec::new();
            for (nb, nu) in frontier {
                for e in &s.edges {
                    if !allowed.contains(e.source_book.as_str())
                        || !allowed.contains(e.target_book.as_str())
                    {
                        continue;
                    }
                    let out_hit = e.source_book == nb && e.source_uid == nu;
                    let in_hit = e.target_book == nb && e.target_uid == nu;
                    if !out_hit && !in_hit {
                        continue;
                    }
                    let nbr = if out_hit {
                        (e.target_book.clone(), e.target_uid)
                    } else {
                        (e.source_book.clone(), e.source_uid)
                    };
                    if seen.insert((
                        e.source_book.clone(),
                        e.source_uid,
                        e.target_book.clone(),
                        e.target_uid,
                        e.edge_kind.clone(),
                    )) {
                        collected.push(e.clone());
                    }
                    if visited.insert(nbr.clone()) {
                        next_frontier.push(nbr);
                    }
                }
            }
            frontier = next_frontier;
        }
        Ok(collected)
    }
}

struct NoopRepos;

#[async_trait]
impl VectorRepository for NoopRepos {
    async fn list_hashes(&self, _: &VectorScope) -> Result<Vec<i64>, DomainError> {
        Ok(Vec::new())
    }
    async fn upsert(&self, _: &VectorScope, _: Vec<VectorRecord>) -> Result<(), DomainError> {
        Ok(())
    }
    async fn delete_hashes(&self, _: &VectorScope, _: &[i64]) -> Result<(), DomainError> {
        Ok(())
    }
    async fn query(
        &self,
        _: &VectorScope,
        _: Vec<f32>,
        _: usize,
    ) -> Result<Vec<VectorMatch>, DomainError> {
        Ok(Vec::new())
    }
    async fn purge_collection(&self, _: &str) -> Result<(), DomainError> {
        Ok(())
    }
    async fn purge_all(&self) -> Result<(), DomainError> {
        Ok(())
    }
}

#[async_trait]
impl RemoteEmbeddingRepository for NoopRepos {
    async fn embed(&self, _: RemoteEmbeddingRequest) -> Result<RemoteEmbeddingBatch, DomainError> {
        Ok(RemoteEmbeddingBatch {
            embeddings: Vec::new(),
            reported_model: None,
        })
    }
    async fn list_models(&self, _: RemoteEmbeddingCatalog) -> Result<Vec<Value>, DomainError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl LocalEmbeddingRepository for NoopRepos {
    async fn embed(&self, req: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
        Ok(vec![vec![1.0, 0.0]; req.texts.len()])
    }
}

#[async_trait]
impl SecretRepository for NoopRepos {
    async fn save(&self, _: &Secrets) -> Result<(), DomainError> {
        Ok(())
    }
    async fn load(&self) -> Result<Secrets, DomainError> {
        Ok(Secrets::default())
    }
    async fn write_secret(&self, _: &str, _: &str, _: &str) -> Result<String, DomainError> {
        Ok(String::new())
    }
    async fn read_secret(&self, _: &str, _: Option<&str>) -> Result<Option<String>, DomainError> {
        Ok(None)
    }
    async fn delete_secret(&self, _: &str, _: Option<&str>) -> Result<(), DomainError> {
        Ok(())
    }
    async fn rotate_secret(&self, _: &str, _: &str) -> Result<(), DomainError> {
        Ok(())
    }
    async fn rename_secret(&self, _: &str, _: &str, _: &str) -> Result<(), DomainError> {
        Ok(())
    }
}

#[async_trait]
impl TokenizerRepository for NoopRepos {
    async fn ensure_model_ready(&self, _: &str) -> Result<(), DomainError> {
        Ok(())
    }
    fn encode(&self, _: &str, _: &str) -> Result<Vec<u32>, DomainError> {
        Ok(Vec::new())
    }
    fn decode(&self, _: &str, _: &[u32]) -> Result<String, DomainError> {
        Ok(String::new())
    }
    fn estimate_messages(
        &self,
        _: &str,
        reqs: &[&[Value]],
    ) -> Result<Estimated<Vec<usize>>, DomainError> {
        Ok(Estimated {
            value: vec![1; reqs.len()],
            fallback: true,
        })
    }
    fn estimate_text(&self, _: &str, text: &str) -> Result<Estimated<usize>, DomainError> {
        Ok(Estimated {
            value: text.split_whitespace().count().max(1),
            fallback: true,
        })
    }
    fn estimate_text_prefixes(
        &self,
        _: &str,
        _: &str,
        suffixes: &[String],
        _: Option<usize>,
    ) -> Result<Estimated<Vec<usize>>, DomainError> {
        Ok(Estimated {
            value: vec![1; suffixes.len()],
            fallback: true,
        })
    }
}

fn build_service(repo: Arc<InMemoryWorldInfoRepo>) -> WorldInfoEngineService {
    let ios_policy = resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
        .expect("ignored ios policy");
    let noop = Arc::new(NoopRepos);
    let embedding = Arc::new(EmbeddingService::new(
        noop.clone(),
        noop.clone(),
        noop.clone(),
        ios_policy,
    ));
    let tokenization = Arc::new(TokenizationService::new(noop.clone()));
    WorldInfoEngineService::new(repo, noop, embedding, tokenization)
}

fn make_entry(
    book: &str,
    uid: i64,
    keys: &[&str],
    group: &str,
    content: &str,
    disabled: bool,
) -> WorldEntry {
    let mut entry = WorldEntry::new_default(book, uid, 100);
    entry.comment = format!("Entry {uid}");
    entry.keys = keys.iter().map(|k| (*k).to_string()).collect();
    entry.keys_text = entry.keys.join(", ");
    entry.inclusion_group = group.to_string();
    entry.content = content.to_string();
    entry.disabled = disabled;
    entry
}

fn make_edge(
    src_book: &str,
    src_uid: i64,
    dst_book: &str,
    dst_uid: i64,
    kind: &str,
    weight: f32,
) -> WorldEdge {
    WorldEdge {
        source_book: src_book.to_string(),
        source_uid: src_uid,
        target_book: dst_book.to_string(),
        target_uid: dst_uid,
        edge_kind: kind.to_string(),
        weight,
    }
}

#[tokio::test]
async fn sync_book_graph_builds_deterministic_edges_excludes_disabled_and_purges_empty() {
    assert_eq!(WORLDINFO_GRAPH_NAMESPACE, "tt_worldinfo_graph");

    let repo = Arc::new(InMemoryWorldInfoRepo::default());
    repo.seed_entries(
        "Lore",
        vec![
            make_entry(
                "Lore",
                1,
                &["  Citadel  ", "x", "/regex/"],
                "Factions",
                "The Citadel guards the Astral Vault.",
                false,
            ),
            make_entry(
                "Lore",
                2,
                &["citadel", "Astral Vault"],
                "factions",
                "Ancient archive inside the stone keep.",
                false,
            ),
            make_entry(
                "Lore",
                3,
                &["Shadow Guild"],
                "Other",
                "Agents infiltrate the Astral Vault.",
                true,
            ),
        ],
    );
    let service = build_service(Arc::clone(&repo));

    assert_eq!(service.sync_book_graph("Lore").await.expect("sync"), 3);
    assert_eq!(
        repo.stored_edges(),
        vec![
            make_edge("Lore", 1, "Lore", 2, "mentions", 1.0),
            make_edge("Lore", 1, "Lore", 2, "same_group", 0.5),
            make_edge("Lore", 1, "Lore", 2, "shared_key", 0.7),
        ]
    );

    // Book with no active entries still calls replace_book_edges("Lore", []) to purge stale outgoing/incoming edges.
    repo.seed_entries(
        "Lore",
        vec![make_entry(
            "Lore",
            1,
            &["Citadel"],
            "Factions",
            "Disabled",
            true,
        )],
    );
    repo.seed_edges(vec![
        make_edge("Lore", 1, "Lore", 2, "mentions", 1.0),
        make_edge("OtherBook", 9, "Lore", 1, "mentions", 0.8),
    ]);
    assert_eq!(
        service.sync_book_graph("Lore").await.expect("empty purge"),
        0
    );
    assert!(repo.stored_edges().is_empty());
    assert_eq!(repo.replace_calls().last(), Some(&("Lore".to_string(), 0)));
}

#[tokio::test]
async fn expand_graph_neighbors_accumulates_multihop_bidirectional_weights_and_excludes_seeds() {
    let repo = Arc::new(InMemoryWorldInfoRepo::default());
    repo.seed_edges(vec![
        make_edge("BookA", 1, "BookA", 2, "mentions", 1.0), // 1-hop outgoing from seed 1
        make_edge("BookA", 4, "BookA", 1, "shared_key", 0.7), // 1-hop incoming into seed 1
        make_edge("BookA", 1, "BookA", 5, "mentions", 1.0), // seed-to-seed (excluded)
        make_edge("BookA", 5, "BookA", 2, "same_group", 0.5), // second seed -> 2 (accumulates 1.5)
        make_edge("BookA", 2, "BookA", 3, "mentions", 0.8), // 2-hop outgoing
        make_edge("BookA", 6, "BookA", 4, "shared_key", 0.6), // 2-hop incoming
        make_edge("BookA", 1, "BookA", 7, "same_group", 0.2), // sub-threshold bridge
        make_edge("BookA", 7, "BookA", 8, "mentions", 0.9), // blocked behind sub-threshold bridge
        make_edge("BookA", 2, "BookB", 10, "mentions", 0.9), // cross-book (excluded when BookB disallowed)
    ]);
    let service = build_service(Arc::clone(&repo));

    let mut empty_diag = Vec::new();
    assert!(
        service
            .expand_graph_neighbors(&[], &["BookA".into()], 2, 0.4, &mut empty_diag)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(empty_diag.iter().any(|d| d.contains("no seed hits")));

    // Single-seed expansion strictly excludes the seed itself, blocks sub-threshold bridges,
    // and enforces `allowed_books`.
    let mut single_diag = Vec::new();
    let single_map: HashMap<(String, i64), f32> = service
        .expand_graph_neighbors(
            &[("BookA".into(), 1)],
            &["BookA".into()],
            2,
            0.4,
            &mut single_diag,
        )
        .await
        .expect("single-seed 2-hop expansion")
        .into_iter()
        .collect();
    for excluded in [("BookA", 1), ("BookA", 7), ("BookA", 8), ("BookB", 10)] {
        assert!(
            !single_map.contains_key(&(excluded.0.into(), excluded.1)),
            "expected {excluded:?} excluded from single-seed expansion"
        );
    }
    assert!((single_map[&("BookA".into(), 2)] - 1.5).abs() < 1e-5);
    assert!((single_map[&("BookA".into(), 3)] - 0.8).abs() < 1e-5);
    assert!((single_map[&("BookA".into(), 4)] - 0.7).abs() < 1e-5);
    assert!((single_map[&("BookA".into(), 6)] - 0.6).abs() < 1e-5);

    // Multi-seed expansion preserves cross-seed graph reinforcement while still blocking
    // sub-threshold bridges and disallowed books.
    let mut diag = Vec::new();
    let map: HashMap<(String, i64), f32> = service
        .expand_graph_neighbors(
            &[("BookA".into(), 1), ("BookA".into(), 5)],
            &["BookA".into()],
            2,
            0.4,
            &mut diag,
        )
        .await
        .expect("2-hop expansion")
        .into_iter()
        .collect();

    for excluded in [("BookA", 7), ("BookA", 8), ("BookB", 10)] {
        assert!(
            !map.contains_key(&(excluded.0.into(), excluded.1)),
            "expected {excluded:?} excluded"
        );
    }
    assert!(map[&("BookA".into(), 1)] >= 1.0);
    assert!(map[&("BookA".into(), 5)] >= 1.0);
    assert!(map[&("BookA".into(), 2)] >= 1.5);
    assert!(map[&("BookA".into(), 3)] >= 0.8);
    assert!(map[&("BookA".into(), 4)] >= 0.7);
    assert!(map[&("BookA".into(), 6)] >= 0.6);

    let mut zero_diag = Vec::new();
    assert!(
        service
            .expand_graph_neighbors(
                &[("BookC".into(), 1)],
                &["BookC".into()],
                1,
                0.4,
                &mut zero_diag
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert!(zero_diag.iter().any(|d| d.contains("no world_edges found")));
}

#[tokio::test]
async fn crud_mutations_sync_graph_and_recall_uses_sqlite_edges() {
    let repo = Arc::new(InMemoryWorldInfoRepo::default());
    let service = build_service(Arc::clone(&repo));

    // Entry 2 mentions Entry 1 ("Solaris") -> incoming edge 2 -> 1 (weight 1.0).
    // Entry 3 shares group "Celestial" with Entry 1 -> same_group edge 1 -> 3 (weight 0.5)
    // and never mentions "Solaris" anywhere, so neither Keyword nor recursive scan matches it.
    service
        .upsert_entries_batch(
            "Realm",
            vec![
                make_entry(
                    "Realm",
                    1,
                    &["Solaris"],
                    "Celestial",
                    "Solaris is the sun-forged capital.",
                    false,
                ),
                make_entry(
                    "Realm",
                    2,
                    &["Moonspire"],
                    "",
                    "The Moonspire supplies Solaris with starlight.",
                    false,
                ),
                make_entry(
                    "Realm",
                    3,
                    &["Eclipse"],
                    "Celestial",
                    "Silent shadow ritual beneath the crescent.",
                    false,
                ),
            ],
        )
        .await
        .expect("upsert batch syncs graph");
    assert_eq!(
        repo.stored_edges(),
        vec![
            make_edge("Realm", 1, "Realm", 3, "same_group", 0.5),
            make_edge("Realm", 2, "Realm", 1, "mentions", 1.0),
        ]
    );

    let req = WorldInfoActivationRequest {
        scoped_books: vec![(WorldBookScope::Global, "Realm".to_string())],
        scan: GreenLightScanContext {
            messages: vec!["Tell me about Solaris.".to_string()],
            ..Default::default()
        },
        tokenizer_model: String::new(),
        enable_fts: false,
        enable_vector: false,
        enable_graph: true,
        graph_max_depth: 1,
        graph_min_edge_weight: 0.4,
        ..Default::default()
    };
    let res = service
        .activate_for_context(&req, &MacroEngine::default())
        .await
        .expect("activate");
    for expected_uid in [2, 3] {
        let entry = res
            .ephemeral_dynamic_entries
            .iter()
            .find(|e| e.entry.uid == expected_uid)
            .expect("graph neighbor recalled");
        assert!(entry.sources.contains(&WorldInfoRecallSource::Graph));
    }

    let search_res = service
        .search(
            "Solaris",
            Some(&["Realm".to_string()]),
            Some(&[WorldInfoSearchMode::Keyword, WorldInfoSearchMode::Graph]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("search");
    assert!(
        search_res
            .hits
            .iter()
            .any(|h| h.uid == 3 && h.sources.contains(&WorldInfoRecallSource::Graph))
    );

    // Delete Entry 3 -> delete_entries triggers sync_book_graph and removes the same_group edge.
    let removed = service
        .delete_entries("Realm", &[3])
        .await
        .expect("delete_entries");
    assert_eq!(removed, 1);
    assert_eq!(
        repo.stored_edges(),
        vec![make_edge("Realm", 2, "Realm", 1, "mentions", 1.0)]
    );

    // Failure in graph sync rolls back atomically and surfaces cleanly as an error on mutation.
    repo.set_fail_replace_edges(true);
    let err = service
        .upsert_entry(
            "Realm",
            make_entry("Realm", 4, &["Echo"], "", "Echo", false),
        )
        .await
        .expect_err("graph sync failure surfaces");
    assert!(err.to_string().contains("world_edges"));
    assert!(
        service.get_entry("Realm", 4).await.unwrap().is_none(),
        "failed atomic mutation must not leave entry persisted without edges"
    );
}
