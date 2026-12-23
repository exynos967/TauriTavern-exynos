use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;

use super::super::*;
use super::support::*;
use tt_application::services::world_info_engine_service::WorldInfoActivationRequest;
use tt_contracts::observability::WorldInfoRecallSource;
use tt_contracts::tavern_helper::{
    TavernChatContextDto, TavernLorebookEntryInputDto, TavernVariableOptionDto,
    TavernVariableScopeDto,
};
use tt_contracts::world_info::WorldInfoSearchMode;
use tt_domain::macro_engine::MacroEngine;
use tt_domain::models::world_info::matcher::GreenLightScanContext;
use tt_domain::models::world_info::{WorldBookScope, WorldEntry};
use tt_ports::repositories::settings_repository::SettingsRepository as _;
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;
use tt_ports::repositories::world_info_repository::{WorldEdge, WorldInfoRepository};

#[tokio::test]
async fn worldinfo_recall_fails_fast_on_vector_and_graph_errors_with_clean_empty_diagnostics() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let book = "RecallFaultBook";
    let mut entry = WorldEntry::new_default(book, 1, 0);
    entry.keys = vec!["crystal".to_string()];
    entry.comment = "Crystal Vault".to_string();
    entry.content = "Ancient crystal lore.".to_string();
    fixture
        .world_info_repository
        .upsert_entry(book, entry)
        .await
        .expect("seed world info entry");

    let make_engine = |vec_mode: VectorFaultMode, fail_graph: bool| {
        let wi_repo = Arc::new(
            FaultInjectingWorldInfoRepo::new(fixture.world_info_repository.clone())
                .with_fail_list_edges(Arc::new(AtomicBool::new(fail_graph))),
        );
        build_test_worldinfo_engine(&fixture, &temp.path().join("tokenizers"), wi_repo, vec_mode)
    };

    let make_wi_req = |enable_vec: bool, enable_graph: bool| WorldInfoActivationRequest {
        scoped_books: vec![(WorldBookScope::Global, book.to_string())],
        scan: GreenLightScanContext {
            messages: vec!["Tell me about the crystal".to_string()],
            total_chat_messages: 1,
            ..Default::default()
        },
        enable_fts: true,
        enable_vector: enable_vec,
        enable_graph,
        ..Default::default()
    };

    let macros = MacroEngine::default();

    // 1. Vector list_hashes storage failure fails fast in both activate_for_context and search.
    let list_fail_engine = make_engine(VectorFaultMode::FailListHashes, false);
    let err = list_fail_engine
        .activate_for_context(&make_wi_req(true, false), &macros)
        .await
        .expect_err("vector list_hashes error must fail fast in activate_for_context");
    assert!(
        err.to_string().contains(book) && err.to_string().contains("redb table corrupt"),
        "expected book locator + vector error, got: {err}"
    );
    let err = list_fail_engine
        .search(
            "crystal",
            Some(&[book.to_string()]),
            Some(&[WorldInfoSearchMode::Vector]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect_err("vector list_hashes error must fail fast in search");
    assert!(err.to_string().contains(book) && err.to_string().contains("redb table corrupt"));

    // 2. Vector query failure fails fast in both activate_for_context and search.
    let query_fail_engine = make_engine(VectorFaultMode::FailQuery, false);
    let err = query_fail_engine
        .activate_for_context(&make_wi_req(true, false), &macros)
        .await
        .expect_err("vector query error must fail fast in activate_for_context");
    assert!(
        err.to_string().contains(book) && err.to_string().contains("vector dim mismatch"),
        "expected book locator + query error, got: {err}"
    );
    let err = query_fail_engine
        .search(
            "crystal",
            Some(&[book.to_string()]),
            Some(&[WorldInfoSearchMode::Vector]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect_err("vector query error must fail fast in search");
    assert!(err.to_string().contains(book) && err.to_string().contains("vector dim mismatch"));

    // 3. SQLite world_edges traversal failure fails fast; absent edges succeed cleanly with diagnostics.
    let graph_fail_engine = make_engine(VectorFaultMode::OkEmpty, true);
    let err = graph_fail_engine
        .activate_for_context(&make_wi_req(false, true), &macros)
        .await
        .expect_err("graph traversal error must fail fast in activate_for_context");
    assert!(
        err.to_string().contains(book) && err.to_string().contains("sqlite world_edges io fault"),
        "expected book locator + graph io error, got: {err}"
    );
    let err = graph_fail_engine
        .search(
            "crystal",
            Some(&[book.to_string()]),
            Some(&[WorldInfoSearchMode::Keyword, WorldInfoSearchMode::Graph]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect_err("graph traversal error must fail fast in search");
    assert!(
        err.to_string().contains(book) && err.to_string().contains("sqlite world_edges io fault")
    );

    let graph_empty_engine = make_engine(VectorFaultMode::OkEmpty, false);
    let act_diag = graph_empty_engine
        .activate_for_context(&make_wi_req(true, true), &macros)
        .await
        .expect("empty vector index and empty world_edges succeed cleanly");
    assert!(
        act_diag
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("vector: skipped") && d.contains(book)),
        "expected vector skip diagnostic in activate_for_context: {:?}",
        act_diag.trace.diagnostics
    );
    assert!(
        act_diag
            .trace
            .diagnostics
            .iter()
            .any(|d| d.contains("no world_edges found") && d.contains(book)),
        "expected empty world_edges diagnostic in activate_for_context: {:?}",
        act_diag.trace.diagnostics
    );
}

#[tokio::test]
async fn worldinfo_graph_sync_fails_fast_and_reports_unified_search_diagnostics() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());

    let fail_writes = Arc::new(AtomicBool::new(true));
    let wi_repo = Arc::new(
        FaultInjectingWorldInfoRepo::new(fixture.world_info_repository.clone())
            .with_fail_replace_edges(Arc::clone(&fail_writes)),
    );
    let engine = build_test_worldinfo_engine(
        &fixture,
        &temp.path().join("tokenizers_graph_sync"),
        wi_repo,
        VectorFaultMode::OkEmpty,
    );

    let graph_book = "GraphSyncBook";
    let mut e1 = WorldEntry::new_default(graph_book, 10, 0);
    e1.keys = vec!["citadel".to_string()];
    e1.comment = "Citadel Gates".to_string();
    e1.content = "The obsidian citadel gates.".to_string();

    // 1. CRUD upsert commits entries + world_edges atomically in a single SQLite transaction,
    // while explicit `sync_book_graph` surfaces `rebuild_book_edges` failures visibly.
    engine
        .upsert_entry(graph_book, e1.clone())
        .await
        .expect("single-transaction SQLite upsert succeeds");
    assert!(
        fixture
            .world_info_repository
            .get_entry(graph_book, 10)
            .await
            .expect("read persisted entry")
            .is_some()
    );
    let sync_err = engine
        .sync_book_graph(graph_book)
        .await
        .expect_err("sync_book_graph must surface rebuild_book_edges failure");
    assert!(
        sync_err
            .to_string()
            .contains("sqlite world_edges write unavailable"),
        "expected visible SQLite world_edges sync failure, got: {sync_err}"
    );

    // 2. With Graph disabled, search reports disabled modes cleanly.
    let disabled_search = engine
        .search(
            "citadel",
            Some(&[graph_book.to_string()]),
            Some(&[WorldInfoSearchMode::Keyword]),
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("keyword-only search succeeds");
    assert_eq!(disabled_search.hits.len(), 1);
    assert!(
        disabled_search
            .diagnostics
            .iter()
            .any(|d| d == "fts: disabled"),
        "expected fts: disabled in diagnostics: {:?}",
        disabled_search.diagnostics
    );
    assert!(
        disabled_search
            .diagnostics
            .iter()
            .any(|d| d == "vector: disabled"),
        "expected vector: disabled in diagnostics: {:?}",
        disabled_search.diagnostics
    );
    assert!(
        disabled_search
            .diagnostics
            .iter()
            .any(|d| d == "graph: disabled"),
        "expected graph: disabled in diagnostics: {:?}",
        disabled_search.diagnostics
    );

    // 3. Batch upsert and delete also maintain SQLite entries + world_edges in the same tx.
    let mut e2 = WorldEntry::new_default(graph_book, 11, 0);
    e2.keys = vec!["spire".to_string()];
    e2.content = "The tall spire overlooks the citadel.".to_string();
    engine
        .upsert_entries_batch(graph_book, vec![e2])
        .await
        .expect("single-tx batch upsert succeeds");
    assert!(
        !fixture
            .world_info_repository
            .list_book_edges(graph_book)
            .await
            .unwrap()
            .is_empty(),
        "batch upsert must atomically populate world_edges in the same SQLite transaction"
    );
    assert_eq!(
        engine
            .delete_entries(graph_book, &[11])
            .await
            .expect("single-tx delete_entries succeeds"),
        1
    );
    assert!(
        fixture
            .world_info_repository
            .list_book_edges(graph_book)
            .await
            .unwrap()
            .is_empty(),
        "delete_entries must atomically prune world_edges in the same SQLite transaction"
    );

    // 4. Recover writes -> sync_book_graph succeeds and search() emits unified diagnostics.
    fail_writes.store(false, Ordering::SeqCst);
    engine
        .sync_book_graph(graph_book)
        .await
        .expect("sync_book_graph succeeds once writes recover");

    let full_search = engine
        .search(
            "citadel",
            Some(&[graph_book.to_string()]),
            None,
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("full search succeeds");
    assert_eq!(full_search.hits.len(), 1);
    assert!(
        full_search
            .diagnostics
            .iter()
            .any(|d| d.contains("vector: skipped") && d.contains(graph_book)),
        "expected unindexed vector diagnostic in search(): {:?}",
        full_search.diagnostics
    );
    assert!(
        full_search
            .diagnostics
            .iter()
            .any(|d| d.contains("no world_edges found") && d.contains(graph_book)),
        "expected empty world_edges diagnostic in search(): {:?}",
        full_search.diagnostics
    );

    let no_seed_search = engine
        .search(
            "nonexistent_token_xyz",
            Some(&[graph_book.to_string()]),
            None,
            5,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("zero-hit search succeeds with diagnostics");
    assert!(no_seed_search.hits.is_empty());
    assert!(
        no_seed_search
            .diagnostics
            .iter()
            .any(|d| d.contains("graph: skipped (no seed hits")),
        "expected graph no-seed skip diagnostic in search(): {:?}",
        no_seed_search.diagnostics
    );

    // 5. Disabling sole entry and failing replace_book_edges surfaces error cleanly, then succeeds.
    let mut disabled_e1 = e1.clone();
    disabled_e1.disabled = true;
    fixture
        .world_info_repository
        .upsert_entry(graph_book, disabled_e1)
        .await
        .expect("disable sole entry directly in SQLite");
    fail_writes.store(true, Ordering::SeqCst);
    let empty_purge_err = engine
        .sync_book_graph(graph_book)
        .await
        .expect_err("all-disabled book sync must fail when replace_book_edges fails");
    assert!(
        empty_purge_err
            .to_string()
            .contains("sqlite world_edges write unavailable"),
        "expected graph delete failure, got: {empty_purge_err}"
    );
    fail_writes.store(false, Ordering::SeqCst);
    assert_eq!(
        engine
            .sync_book_graph(graph_book)
            .await
            .expect("empty/disabled purge succeeds once writes recover"),
        0
    );
}

#[tokio::test]
async fn worldinfo_sync_book_graph_purges_disabled_and_emptied_book_nodes_and_edges() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let purge_book = "Purge'Book 中文";
    let survivor_book = "SurvivorBook";

    // Seed an independent control book with two linked entries that must never be affected.
    let mut s1 = WorldEntry::new_default(survivor_book, 1, 0);
    s1.keys = vec!["harbor".to_string()];
    s1.comment = "Harbor Keep".to_string();
    s1.content = "Safe harbor tower guiding ships to the lighthouse.".to_string();
    let mut s2 = WorldEntry::new_default(survivor_book, 2, 0);
    s2.keys = vec!["lighthouse".to_string()];
    s2.comment = "Lighthouse".to_string();
    s2.content = "Ancient beacon overlooking the harbor.".to_string();
    fixture
        .world_info_engine
        .upsert_entries_batch(survivor_book, vec![s1, s2])
        .await
        .expect("upsert survivor book");

    let initial_survivor_edges = fixture
        .world_info_repository
        .list_book_edges(survivor_book)
        .await
        .expect("list survivor edges");
    assert!(
        !initial_survivor_edges.is_empty(),
        "expected survivor book internal mention edges"
    );

    // Seed 3 linked entries in `purge_book`: 1 mentions 2 ("moonwell"), 2 mentions 3 ("starforge").
    let mut e1 = WorldEntry::new_default(purge_book, 1, 0);
    e1.keys = vec!["astral".to_string()];
    e1.comment = "Astral Gate".to_string();
    e1.content = "The astral gate leads straight to the moonwell.".to_string();

    let mut e2 = WorldEntry::new_default(purge_book, 2, 0);
    e2.keys = vec!["moonwell".to_string()];
    e2.comment = "Moonwell".to_string();
    e2.content = "Waters of the moonwell cool the starforge.".to_string();

    let mut e3 = WorldEntry::new_default(purge_book, 3, 0);
    e3.keys = vec!["starforge".to_string()];
    e3.comment = "Starforge".to_string();
    e3.content = "Ancient forge of fallen stars.".to_string();

    fixture
        .world_info_engine
        .upsert_entries_batch(purge_book, vec![e1.clone(), e2.clone(), e3.clone()])
        .await
        .expect("seed 3 linked entries");

    let initial_purge_edges = fixture
        .world_info_repository
        .list_book_edges(purge_book)
        .await
        .expect("list purge book edges");
    assert!(
        initial_purge_edges.len() >= 2,
        "expected deterministic SQLite world_edges, got: {initial_purge_edges:?}"
    );

    // Confirm Graph recall traverses 1 -> 2 ("moonwell") via SQLite `world_edges`.
    let linked_hits = fixture
        .world_info_engine
        .search(
            "astral",
            Some(&[purge_book.to_string()]),
            Some(&[WorldInfoSearchMode::Keyword, WorldInfoSearchMode::Graph]),
            10,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("graph search finds linked moonwell");
    assert!(
        linked_hits
            .hits
            .iter()
            .any(|h| h.uid == 2 && h.sources.contains(&WorldInfoRecallSource::Graph)),
        "expected uid=2 via Graph recall, got: {:?}",
        linked_hits.hits
    );

    // 1. Disabling 1 of 3 entries purges only edges involving entry 3.
    let mut e3_disabled = e3.clone();
    e3_disabled.disabled = true;
    fixture
        .world_info_engine
        .upsert_entry(purge_book, e3_disabled)
        .await
        .expect("disable entry 3 and reconcile SQLite world_edges");
    let edges_after_disable_e3 = fixture
        .world_info_repository
        .list_book_edges(purge_book)
        .await
        .expect("list purge edges after disabling e3");
    assert!(
        edges_after_disable_e3
            .iter()
            .all(|edge| edge.source_uid != 3 && edge.target_uid != 3),
        "disabled entry 3 must have zero remaining edges: {edges_after_disable_e3:?}"
    );
    assert!(
        edges_after_disable_e3
            .iter()
            .any(|edge| edge.source_uid == 1 && edge.target_uid == 2),
        "active edge 1 -> 2 must remain intact: {edges_after_disable_e3:?}"
    );

    // 2. Disabling ALL remaining entries and syncing purges every edge of `purge_book`.
    let mut e1_disabled = e1.clone();
    e1_disabled.disabled = true;
    let mut e2_disabled = e2.clone();
    e2_disabled.disabled = true;
    fixture
        .world_info_repository
        .upsert_entries_batch(purge_book, vec![e1_disabled, e2_disabled])
        .await
        .expect("disable remaining entries directly in SQLite");
    assert_eq!(
        fixture
            .world_info_engine
            .sync_book_graph(purge_book)
            .await
            .expect("sync all-disabled book purges SQLite edges"),
        0
    );
    assert!(
        fixture
            .world_info_repository
            .list_book_edges(purge_book)
            .await
            .unwrap()
            .is_empty(),
        "all-disabled book must leave zero edges in SQLite world_edges"
    );
    let post_disable_act = fixture
        .world_info_engine
        .activate_for_context(
            &WorldInfoActivationRequest {
                scoped_books: vec![(WorldBookScope::Global, purge_book.to_string())],
                scan: GreenLightScanContext {
                    messages: vec!["Enter the astral gate".to_string()],
                    total_chat_messages: 1,
                    ..Default::default()
                },
                enable_graph: true,
                enable_vector: false,
                ..Default::default()
            },
            &MacroEngine::default(),
        )
        .await
        .expect("activation on all-disabled book succeeds cleanly");
    assert!(post_disable_act.ephemeral_dynamic_entries.is_empty());

    // 3. Cross-book incoming edges are atomically pruned when target entries are deleted,
    // while `SurvivorBook`'s internal edges and Graph recall stay 100% intact.
    fixture
        .world_info_engine
        .upsert_entries_batch(purge_book, vec![e1, e2, e3])
        .await
        .expect("re-enable entries 1, 2, 3");

    let mut survivor_with_cross = fixture
        .world_info_repository
        .list_book_edges(survivor_book)
        .await
        .unwrap();
    survivor_with_cross.push(WorldEdge {
        source_book: survivor_book.to_string(),
        source_uid: 1,
        target_book: purge_book.to_string(),
        target_uid: 2,
        edge_kind: "cross_book_ref".to_string(),
        weight: 1.0,
    });
    fixture
        .world_info_repository
        .replace_book_edges(survivor_book, survivor_with_cross)
        .await
        .expect("seed cross-book edge survivor#1 -> purge#2");

    fixture
        .world_info_repository
        .delete_entries(purge_book, &[1, 2, 3])
        .await
        .expect("empty purge_book in SQLite");
    assert_eq!(
        fixture
            .world_info_engine
            .sync_book_graph(purge_book)
            .await
            .expect("sync emptied book"),
        0
    );
    assert!(
        fixture
            .world_info_repository
            .list_book_edges(purge_book)
            .await
            .unwrap()
            .is_empty()
    );
    let surviving_edges = fixture
        .world_info_repository
        .list_book_edges(survivor_book)
        .await
        .unwrap();
    assert!(
        surviving_edges
            .iter()
            .all(|edge| edge.target_book != purge_book),
        "cross-book incoming edges targeting deleted entries must be pruned: {surviving_edges:?}"
    );
    assert!(
        surviving_edges
            .iter()
            .any(|edge| edge.source_book == survivor_book && edge.target_book == survivor_book),
        "survivor book internal edges must remain intact: {surviving_edges:?}"
    );

    let survivor_search = fixture
        .world_info_engine
        .search(
            "harbor",
            Some(&[survivor_book.to_string(), purge_book.to_string()]),
            Some(&[WorldInfoSearchMode::Keyword, WorldInfoSearchMode::Graph]),
            10,
            LocalEmbeddingModel::default(),
        )
        .await
        .expect("survivor graph recall succeeds cleanly after purge");
    assert!(
        survivor_search.hits.iter().all(|h| h.book == survivor_book),
        "no purged book hits may appear: {:?}",
        survivor_search.hits
    );
    assert!(
        survivor_search.hits.iter().any(|h| h.book == survivor_book
            && h.uid == 2
            && h.sources.contains(&WorldInfoRecallSource::Graph)),
        "survivor internal Graph edge (harbor -> lighthouse) must remain intact: {:?}",
        survivor_search.hits
    );
}

#[tokio::test]
async fn worldbook_replace_rolls_back_atomically_on_validation_error() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // P0-04: Atomic worldbook replacement rolls back cleanly when batch validation fails.
    th.create_worldbook(
        "AtomicLore",
        vec![TavernLorebookEntryInputDto {
            uid: Some(1),
            comment: Some("Original".into()),
            content: Some("Keep me safe".into()),
            ..Default::default()
        }],
    )
    .await
    .expect("create AtomicLore");
    let bad_replace = th
        .replace_worldbook(
            "AtomicLore",
            vec![
                TavernLorebookEntryInputDto {
                    uid: Some(10),
                    comment: Some("Good".into()),
                    content: Some("A".into()),
                    ..Default::default()
                },
                TavernLorebookEntryInputDto {
                    uid: Some(-5),
                    comment: Some("Bad".into()),
                    content: Some("B".into()),
                    ..Default::default()
                },
            ],
        )
        .await;
    assert!(bad_replace.is_err());
    let intact = th.get_lorebook_entries("AtomicLore", None).await.unwrap();
    assert_eq!(intact.len(), 1);
    assert_eq!(intact[0].content, "Keep me safe");
}

#[tokio::test]
async fn worldbook_create_rejects_duplicate_and_concurrent_get_or_create_preserves_entries() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // P1-R2-04: create_worldbook rejects existing book with Conflict without clobbering entries.
    th.create_worldbook(
        "ConflictLore",
        vec![TavernLorebookEntryInputDto {
            uid: Some(1),
            comment: Some("Original".into()),
            content: Some("SafeLore".into()),
            keys: Some(vec!["dragon".into()]),
            constant: Some(true),
            ..Default::default()
        }],
    )
    .await
    .expect("create ConflictLore");
    let dup_err = th
        .create_worldbook(
            "ConflictLore",
            vec![TavernLorebookEntryInputDto {
                uid: Some(2),
                comment: Some("Overwrite".into()),
                content: Some("BAD".into()),
                ..Default::default()
            }],
        )
        .await
        .expect_err("duplicate create_worldbook must fail with Conflict");
    assert!(matches!(dup_err, ApplicationError::Conflict(_)));
    let intact = th.get_lorebook_entries("ConflictLore", None).await.unwrap();
    assert_eq!(intact.len(), 1);
    assert_eq!(intact[0].content, "SafeLore");

    // P1-R3-12: get_or_create_chat_worldbook uses CreateOnly and preserves existing entries under concurrency.
    let char_name = "ConcurrentChatLoreHero";
    let chat_file = "concurrent_chat_lore.jsonl";
    save_test_character(&fixture.character_repository, char_name, "", json!({})).await;
    save_test_chat_with_integrity(
        &fixture.chat_repository,
        char_name,
        chat_file,
        "stable-concurrent-lore",
        vec![tt_domain::models::chat::ChatMessage::user("User", "Hi")],
    )
    .await;
    let ctx = TavernChatContextDto {
        chat_ref: Some(AgentChatRef::Character {
            character_id: char_name.to_string(),
            file_name: chat_file.to_string(),
        }),
        stable_chat_id: Some("stable-concurrent-lore".to_string()),
        character_id: Some(char_name.to_string()),
        character_name: Some(char_name.to_string()),
        ..Default::default()
    };

    th.create_worldbook(
        "ExistingChatLore",
        vec![TavernLorebookEntryInputDto {
            uid: Some(1),
            comment: Some("Keep".into()),
            content: Some("Precious".into()),
            ..Default::default()
        }],
    )
    .await
    .unwrap();
    let (wb_a, wb_b) = tokio::join!(
        th.get_or_create_chat_worldbook(&ctx, Some("ExistingChatLore".to_string())),
        th.get_or_create_chat_worldbook(&ctx, Some("ExistingChatLore".to_string())),
    );
    assert_eq!(wb_a.unwrap().name, "ExistingChatLore");
    assert_eq!(wb_b.unwrap().name, "ExistingChatLore");
    let preserved = th
        .get_lorebook_entries("ExistingChatLore", None)
        .await
        .unwrap();
    assert_eq!(preserved.len(), 1);
    assert_eq!(preserved[0].content, "Precious");
}

#[tokio::test]
async fn rebind_global_worldbooks_preserves_unrelated_settings_and_emits_revision_transition() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let th = build_test_tavern_helper(&fixture, Arc::new(RecordingChatCompletionRepo::new()));

    // P1-R2-02 & P1-R2-03: rebind_global_worldbooks writes nested world_info_settings.world_info.globalSelect
    // without clobbering unrelated settings.
    let initial_settings = JsonDocument::parse(
        br#"{"theme":"Cobalt","world_info_settings":{"world_info":{"depth":7}}}"#,
    )
    .unwrap();
    fixture
        .settings_repository
        .save_user_settings(initial_settings)
        .await
        .unwrap();

    let rebind_res = th
        .rebind_global_worldbooks(vec!["GlobalLoreBook".to_string()])
        .await
        .expect("rebind global worldbooks");
    assert_eq!(rebind_res.names, vec!["GlobalLoreBook".to_string()]);
    let tr1 = rebind_res
        .settings_revision_transition
        .expect("rebind must return SettingsRevisionTransition");
    assert_ne!(tr1.previous, tr1.current);

    let stored_after_rebind = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap();
    let after_rebind = stored_after_rebind.settings;
    let core_hash_after_rebind = stored_after_rebind.section_hashes.get("core").cloned();
    assert_eq!(
        after_rebind
            .get::<Vec<String>>(&["world_info_settings", "world_info", "globalSelect"])
            .unwrap(),
        Some(vec!["GlobalLoreBook".to_string()])
    );
    assert_eq!(
        after_rebind.get::<String>(&["theme"]).unwrap(),
        Some("Cobalt".to_string())
    );
    assert_eq!(
        after_rebind
            .get::<i64>(&["world_info_settings", "world_info", "depth"])
            .unwrap(),
        Some(7)
    );
    assert_eq!(
        th.get_global_worldbook_names().await.unwrap(),
        vec!["GlobalLoreBook".to_string()]
    );

    // P1-R3-08 + Phase C2 decoupling: Subsequent global variable write persists into decoupled
    // `native_settings['global_variables_v1']` while keeping `settings_sections.core` hash invariant.
    let global_write = th
        .replace_variables(
            &TavernChatContextDto::default(),
            serde_json::from_value(json!({ "day": 42 })).unwrap(),
            &TavernVariableOptionDto {
                scope: TavernVariableScopeDto::Global,
                ..Default::default()
            },
        )
        .await
        .expect("write global variables");
    let tr2 = global_write
        .settings_revision_transition
        .expect("global variable write must return SettingsRevisionTransition");
    assert_eq!(tr2.previous, tr1.current);
    assert_eq!(
        tr2.current, tr1.current,
        "decoupled global variable write must keep settings_sections revision invariant"
    );
    let stored_after_global = fixture
        .settings_repository
        .load_user_settings()
        .await
        .unwrap();
    assert_eq!(stored_after_global.revision, tr1.current);
    assert_eq!(
        stored_after_global.section_hashes.get("core").cloned(),
        core_hash_after_rebind
    );
    assert_eq!(
        stored_after_global
            .settings
            .get::<i64>(&["extension_settings", "variables", "global", "day"])
            .unwrap(),
        Some(42)
    );
    assert_eq!(
        read_decoupled_global_variables(&fixture.sqlite_library)
            .await
            .get("day"),
        Some(&json!(42))
    );
    assert_core_section_excludes_global_variables(&fixture.sqlite_library).await;
}
