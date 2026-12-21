use super::*;
use crate::presentation::commands::world_info_commands::{
    WorldInfoEngineRequest, execute_world_info_engine_request,
};
use crate::presentation::errors::CommandError;
use tt_application::services::world_info_service::WorldInfoService;
use tt_domain::models::world_info::{WorldEntry, WorldEntryL1Source};

#[tokio::test]
async fn world_info_document_replacement_preserves_text_and_rejects_invalid_updates() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let root = temp.path();
    let library = SqliteLibrary::open(root).expect("open sqlite library");
    let service = WorldInfoService::new(Arc::new(SqliteWorldInfoRepository::new(
        library,
        Arc::default(),
        4 * 1024 * 1024,
    )));
    let json = r#"{ "z":9007199254740993,"entries":{},"originalData":{"b":"你好 👋","a":1,"opaque":"\ud800"} }"#;
    let request = format!(
        r#"{{"name":false,"data":null,"extra":{{"data":"unrelated }}"}},"data": {json}, "name":" 世界 "}}"#
    );
    let session = service.begin_commit().await.unwrap();
    let mut offset = 0;
    for bytes in request.as_bytes().chunks(7) {
        offset = service
            .append_commit(&session.session_id, offset, bytes)
            .await
            .unwrap();
    }
    service
        .finish_commit(&session.session_id, offset)
        .await
        .unwrap();
    assert_eq!(
        service.get_world_info(" 世界 ").await.unwrap().bytes,
        json.as_bytes()
    );

    // A complete body must not be published if the enclosing request is malformed.
    let invalid = r#"{"name":" 世界 ","data":{"entries":{}},}"#.as_bytes();
    let session = service.begin_commit().await.unwrap();
    let size = service
        .append_commit(&session.session_id, 0, invalid)
        .await
        .unwrap();
    assert!(
        service
            .finish_commit(&session.session_id, size)
            .await
            .is_err()
    );
    assert_eq!(
        service.get_world_info(" 世界 ").await.unwrap().bytes,
        json.as_bytes()
    );
    let staging = root.join("_tauritavern/.staging/world-info");
    if staging.exists() {
        assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn world_info_service_open_json_streams_atomic_snapshot_and_guards_delete() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let library = SqliteLibrary::open(temp.path()).expect("open sqlite library");
    let service = WorldInfoService::new(Arc::new(SqliteWorldInfoRepository::new(
        library,
        Arc::default(),
        4 * 1024 * 1024,
    )));

    // Missing book opens as None (caller maps to revision 0).
    assert!(
        service
            .open_world_info_json("Missing")
            .await
            .unwrap()
            .is_none()
    );

    // Create book at revision 0 -> lands at revision 1.
    let v1 =
        r#"{"name":"AtomicLore","data":{"entries":{"0":{"uid":0,"key":["a"],"content":"v1"}}}}"#;
    let session = service
        .begin_commit_with_expected_revision(Some(0))
        .await
        .unwrap();
    let size = service
        .append_commit(&session.session_id, 0, v1.as_bytes())
        .await
        .unwrap();
    let commit1 = service
        .finish_commit_with_revision(&session.session_id, size)
        .await
        .unwrap();
    assert_eq!(commit1.revision, 1);

    // Open byte stream + revision atomically and drain in small chunks.
    let (mut reader, rev) = service
        .open_world_info_json("AtomicLore")
        .await
        .unwrap()
        .expect("book should exist");
    assert_eq!(rev, 1);
    let mut streamed = Vec::new();
    loop {
        let chunk = reader.read_chunk(13).await.unwrap();
        if chunk.is_empty() {
            break;
        }
        streamed.extend_from_slice(&chunk);
    }
    assert!(
        String::from_utf8(streamed)
            .unwrap()
            .contains("\"content\":\"v1\"")
    );

    // Update revision 1 -> 2, then stale delete at revision 1 must return Conflict.
    let v2 =
        r#"{"name":"AtomicLore","data":{"entries":{"0":{"uid":0,"key":["a"],"content":"v2"}}}}"#;
    let session2 = service
        .begin_commit_with_expected_revision(Some(1))
        .await
        .unwrap();
    let size2 = service
        .append_commit(&session2.session_id, 0, v2.as_bytes())
        .await
        .unwrap();
    let commit2 = service
        .finish_commit_with_revision(&session2.session_id, size2)
        .await
        .unwrap();
    assert_eq!(commit2.revision, 2);

    let err = service
        .delete_world_info_with_revision("AtomicLore", Some(1))
        .await
        .expect_err("stale delete must fail with Conflict");
    assert!(matches!(
        err,
        tt_application::errors::ApplicationError::Conflict(_)
    ));

    // Delete with matching revision 2 succeeds and subsequent open returns None.
    service
        .delete_world_info_with_revision("AtomicLore", Some(2))
        .await
        .expect("matching revision delete succeeds");
    assert!(
        service
            .open_world_info_json("AtomicLore")
            .await
            .unwrap()
            .is_none()
    );
}

fn long_lore_text(marker: &str) -> String {
    (0..75)
        .map(|i| {
            format!(
                "- Record {i} ({marker}): The northern spire citadel holds ancient astronomical instruments."
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn invoke_engine_json(
    engine: &WorldInfoEngineService,
    payload: Value,
) -> Result<Value, CommandError> {
    let req: WorldInfoEngineRequest =
        serde_json::from_value(payload).expect("valid WorldInfoEngineRequest JSON");
    execute_world_info_engine_request(req, engine).await
}

#[tokio::test]
async fn c2_upsert_raw_entries_consecutive_revisions_and_conflict_guard() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let engine = &fixture.world_info_engine;
    let repo = &fixture.world_info_repository;

    // Seed empty book at revision 1.
    let rev1 = repo
        .write_world_info_json_with_revision(
            "IncrementalLore",
            br#"{"entries":{}}"#.to_vec(),
            Some(0),
        )
        .await
        .expect("seed book");
    assert_eq!(rev1, 1);

    // 1. Create raw ST entry 0 with custom ST fields via UpsertRawEntries.
    let res2 = invoke_engine_json(
        engine,
        json!({
            "action": "upsert_raw_entries",
            "bookName": "IncrementalLore",
            "expectedRevision": 1,
            "entries": [{
                "entryKey": "0",
                "rawEntry": {
                    "uid": 0,
                    "key": ["Solaris"],
                    "keysecondary": [],
                    "comment": "Sun Capital",
                    "content": "Solaris shines above the sea.",
                    "order": 100,
                    "displayIndex": 7,
                    "addMemo": true,
                    "automationId": "auto-solaris",
                    "customPluginFlag": { "tier": "gold" }
                }
            }]
        }),
    )
    .await
    .expect("create entry 0");
    let rev2 = res2["revision"].as_i64().expect("revision returned");
    assert_eq!(rev2, 2);
    assert_eq!(res2["entries"].as_array().unwrap().len(), 1);
    assert_eq!(res2["entries"][0]["uid"].as_i64(), Some(0));

    // 2. Consecutive raw upsert using returned revision=2 adds entry 1 mentioning Solaris (builds edge).
    let res3 = invoke_engine_json(
        engine,
        json!({
            "action": "upsert_raw_entries",
            "bookName": "IncrementalLore",
            "expectedRevision": rev2,
            "entries": [{
                "entryKey": "1",
                "rawEntry": {
                    "uid": 1,
                    "key": ["Moonspire"],
                    "comment": "Observatory",
                    "content": "Moonspire watches over Solaris from afar.",
                    "order": 90,
                    "displayIndex": 8
                }
            }]
        }),
    )
    .await
    .expect("consecutive upsert using returned revision");
    let rev3 = res3["revision"].as_i64().expect("revision returned");
    assert_eq!(rev3, 3);
    let edges = repo.list_book_edges("IncrementalLore").await.unwrap();
    assert!(
        edges
            .iter()
            .any(|e| e.source_uid == 1 && e.target_uid == 0 && e.edge_kind == "mentions"),
        "UpsertRawEntries must rebuild derived world_edges"
    );

    // 3. Stale expectedRevision=2 MUST fail with Conflict and mutate NOTHING.
    let err = invoke_engine_json(
        engine,
        json!({
            "action": "upsert_raw_entries",
            "bookName": "IncrementalLore",
            "expectedRevision": rev2,
            "entries": [{
                "entryKey": "0",
                "rawEntry": {
                    "uid": 0,
                    "key": ["CLOBBER"],
                    "comment": "Stale",
                    "content": "STALE OVERWRITE"
                }
            }]
        }),
    )
    .await
    .expect_err("stale revision must return Conflict");
    assert!(matches!(err, CommandError::Conflict(_)));

    let (raw_doc, current_rev) = repo
        .read_world_info_json_with_revision("IncrementalLore")
        .await
        .unwrap()
        .expect("book exists");
    assert_eq!(current_rev, rev3);
    let parsed_doc: Value = serde_json::from_slice(&raw_doc).unwrap();
    assert_eq!(
        parsed_doc["entries"]["0"]["content"],
        "Solaris shines above the sea."
    );
    assert_eq!(parsed_doc["entries"]["0"]["displayIndex"], 7);
    assert_eq!(parsed_doc["entries"]["0"]["automationId"], "auto-solaris");
    assert_eq!(
        parsed_doc["entries"]["0"]["customPluginFlag"]["tier"],
        "gold"
    );

    // 4. Typed UpsertEntry, UpsertEntriesBatch, and DeleteEntries also return monotonic revision.
    let mut typed_entry = WorldEntry::new_default("IncrementalLore", 2, 0);
    typed_entry.comment = "Typed Entry".to_string();
    typed_entry.content = "Typed content".to_string();
    let upsert_one = invoke_engine_json(
        engine,
        json!({
            "action": "upsert_entry",
            "bookName": "IncrementalLore",
            "expectedRevision": rev3,
            "entry": typed_entry,
        }),
    )
    .await
    .expect("upsert_entry");
    let rev4 = upsert_one["revision"].as_i64().expect("upsert_entry rev");
    assert_eq!(rev4, 4);
    assert_eq!(upsert_one["uid"].as_i64(), Some(2));
    assert_eq!(upsert_one["comment"].as_str(), Some("Typed Entry"));

    let mut batch_entry = WorldEntry::new_default("IncrementalLore", 3, 0);
    batch_entry.comment = "Batch Entry".to_string();
    batch_entry.content = "Batch content".to_string();
    let upsert_batch = invoke_engine_json(
        engine,
        json!({
            "action": "upsert_entries_batch",
            "bookName": "IncrementalLore",
            "expectedRevision": rev4,
            "entries": [batch_entry],
        }),
    )
    .await
    .expect("upsert_entries_batch");
    let rev5 = upsert_batch["revision"]
        .as_i64()
        .expect("upsert_entries_batch rev");
    assert_eq!(rev5, 5);
    assert_eq!(upsert_batch["entries"].as_array().unwrap().len(), 1);

    // Stale DeleteEntries must fail with Conflict and keep entries intact.
    let stale_del = invoke_engine_json(
        engine,
        json!({
            "action": "delete_entries",
            "bookName": "IncrementalLore",
            "uids": [2, 3],
            "expectedRevision": rev4,
        }),
    )
    .await
    .expect_err("stale delete must fail");
    assert!(matches!(stale_del, CommandError::Conflict(_)));
    assert_eq!(repo.list_entries("IncrementalLore").await.unwrap().len(), 4);

    // Matching DeleteEntries deletes only target UIDs and returns { deleted, revision }.
    let del_ok = invoke_engine_json(
        engine,
        json!({
            "action": "delete_entries",
            "bookName": "IncrementalLore",
            "uids": [2, 3],
            "expectedRevision": rev5,
        }),
    )
    .await
    .expect("matching delete succeeds");
    assert_eq!(del_ok["deleted"].as_u64(), Some(2));
    assert_eq!(del_ok["revision"].as_i64(), Some(6));
    assert_eq!(repo.list_entries("IncrementalLore").await.unwrap().len(), 2);
}

#[tokio::test]
async fn c2_l1_authored_cards_preserved_when_content_unchanged_and_invalidated_on_content_change() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let engine = &fixture.world_info_engine;
    let repo = &fixture.world_info_repository;

    let long_v1 = long_lore_text("v1");
    let long_v2 = long_lore_text("v2");

    // Seed two long entries (>250 tokens): uid 0 (manual L1), uid 1 (llm L1).
    let res1 = invoke_engine_json(
        engine,
        json!({
            "action": "upsert_raw_entries",
            "bookName": "L1Lore",
            "expectedRevision": 0,
            "entries": [
                { "entryKey": "0", "rawEntry": { "uid": 0, "key": ["spire"], "comment": "Spire", "content": long_v1, "disable": false } },
                { "entryKey": "1", "rawEntry": { "uid": 1, "key": ["vault"], "comment": "Vault", "content": long_v1, "disable": false } }
            ]
        }),
    )
    .await
    .expect("seed long entries");
    let rev1 = res1["revision"].as_i64().unwrap();

    let manual_updated = engine
        .update_entry_l1(
            "L1Lore",
            0,
            "Hand-crafted manual summary".to_string(),
            WorldEntryL1Source::Manual,
        )
        .await
        .expect("set manual L1");
    assert_eq!(manual_updated.l1_source, WorldEntryL1Source::Manual);
    let llm_updated = engine
        .update_entry_l1(
            "L1Lore",
            1,
            "LLM distilled summary".to_string(),
            WorldEntryL1Source::Llm,
        )
        .await
        .expect("set llm L1");
    assert_eq!(llm_updated.l1_source, WorldEntryL1Source::Llm);

    // 1. UpsertRawEntries toggling `disable` / `comment` with UNCHANGED content preserves BOTH manual & LLM L1.
    let res2 = invoke_engine_json(
        engine,
        json!({
            "action": "upsert_raw_entries",
            "bookName": "L1Lore",
            "expectedRevision": rev1,
            "entries": [
                { "entryKey": "0", "rawEntry": { "uid": 0, "key": ["spire"], "comment": "Spire Renamed", "content": long_v1, "disable": true } },
                { "entryKey": "1", "rawEntry": { "uid": 1, "key": ["vault"], "comment": "Vault Renamed", "content": long_v1, "disable": false } }
            ]
        }),
    )
    .await
    .expect("raw upsert metadata only");
    let rev2 = res2["revision"].as_i64().unwrap();
    let e0 = repo.get_entry("L1Lore", 0).await.unwrap().unwrap();
    let e1 = repo.get_entry("L1Lore", 1).await.unwrap().unwrap();
    assert_eq!(e0.l1_card, "Hand-crafted manual summary");
    assert_eq!(e0.l1_source, WorldEntryL1Source::Manual);
    assert_eq!(e0.l1_content_sha256, e0.content_sha256);
    assert_eq!(e1.l1_card, "LLM distilled summary");
    assert_eq!(e1.l1_source, WorldEntryL1Source::Llm);
    assert_eq!(e1.l1_content_sha256, e1.content_sha256);

    // 2. Typed upsert_entry_with_revision with default Auto L1 and UNCHANGED content ALSO preserves Manual L1 (no L1 clobber bug).
    let mut typed_no_l1 = WorldEntry::new_default("L1Lore", 0, 0);
    typed_no_l1.comment = "Typed Metadata Edit".to_string();
    typed_no_l1.keys = vec!["spire".to_string()];
    typed_no_l1.content = long_v1.clone();
    let (saved_typed, rev3) = engine
        .upsert_entry_with_revision("L1Lore", typed_no_l1, Some(rev2))
        .await
        .expect("typed upsert preserves manual L1");
    assert_eq!(saved_typed.l1_card, "Hand-crafted manual summary");
    assert_eq!(saved_typed.l1_source, WorldEntryL1Source::Manual);
    assert_eq!(saved_typed.l1_content_sha256, saved_typed.content_sha256);

    // 3. UpsertRawEntries changing `content` invalidates BOTH manual & LLM L1 back to freshly auto-distilled cards.
    let res4 = invoke_engine_json(
        engine,
        json!({
            "action": "upsert_raw_entries",
            "bookName": "L1Lore",
            "expectedRevision": rev3,
            "entries": [
                { "entryKey": "0", "rawEntry": { "uid": 0, "key": ["spire"], "comment": "Spire", "content": long_v2, "disable": false } },
                { "entryKey": "1", "rawEntry": { "uid": 1, "key": ["vault"], "comment": "Vault", "content": long_v2, "disable": false } }
            ]
        }),
    )
    .await
    .expect("raw upsert changed content");
    assert!(res4["revision"].as_i64().unwrap() > rev3);

    let e0_after = repo.get_entry("L1Lore", 0).await.unwrap().unwrap();
    let e1_after = repo.get_entry("L1Lore", 1).await.unwrap().unwrap();
    assert_eq!(e0_after.l1_source, WorldEntryL1Source::Auto);
    assert_ne!(e0_after.l1_card, "Hand-crafted manual summary");
    assert_eq!(e0_after.l1_content_sha256, e0_after.content_sha256);
    assert_eq!(e1_after.l1_source, WorldEntryL1Source::Auto);
    assert_ne!(e1_after.l1_card, "LLM distilled summary");
    assert_eq!(e1_after.l1_content_sha256, e1_after.content_sha256);
}

#[tokio::test]
async fn c2_original_data_entries_and_delete_sync_losslessly_for_object_and_array_formats() {
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = agent_runtime_fixture(temp.path());
    let engine = &fixture.world_info_engine;
    let repo = &fixture.world_info_repository;

    // --- Format A: Object-keyed `originalData.entries` with large integer & lone surrogate preserved ---
    let obj_doc = r#"{"z":9007199254740993,"entries":{"0":{"uid":0,"key":["a"],"content":"v1"},"1":{"uid":1,"key":["b"],"content":"keep"}},"originalData":{"opaque":"\ud800","entries":{"0":{"uid":0,"content":"v1"},"1":{"uid":1,"content":"keep"}}}}"#;
    let rev1 = repo
        .write_world_info_json_with_revision("OrigObjBook", obj_doc.as_bytes().to_vec(), Some(0))
        .await
        .expect("seed object originalData book");

    let res2 = invoke_engine_json(
        engine,
        json!({
            "action": "upsert_raw_entries",
            "bookName": "OrigObjBook",
            "expectedRevision": rev1,
            "entries": [{
                "entryKey": "0",
                "rawEntry": { "uid": 0, "key": ["a"], "content": "v2" }
            }],
            "originalDataEntries": {
                "0": { "uid": 0, "content": "v2", "extensions": { "depth": 2 } }
            }
        }),
    )
    .await
    .expect("patch object originalData.entries");
    let rev2 = res2["revision"].as_i64().unwrap();
    let bytes2 = repo
        .read_world_info_json("OrigObjBook")
        .await
        .unwrap()
        .unwrap();
    let text2 = String::from_utf8(bytes2).unwrap();
    assert!(text2.contains("9007199254740993"), "large int preserved");
    assert!(
        text2.contains(r#""opaque":"\ud800""#),
        "lone surrogate preserved"
    );
    let doc2 = JsonDocument::parse(text2.as_bytes()).unwrap();
    assert_eq!(
        doc2.get::<String>(&["originalData", "entries", "0", "content"])
            .unwrap()
            .as_deref(),
        Some("v2")
    );
    assert_eq!(
        doc2.get::<String>(&["originalData", "entries", "1", "content"])
            .unwrap()
            .as_deref(),
        Some("keep")
    );

    let del_obj = invoke_engine_json(
        engine,
        json!({
            "action": "delete_entries",
            "bookName": "OrigObjBook",
            "uids": [0],
            "expectedRevision": rev2,
            "syncOriginalData": true
        }),
    )
    .await
    .expect("delete with syncOriginalData");
    assert_eq!(del_obj["deleted"].as_u64(), Some(1));
    assert!(del_obj["revision"].as_i64().unwrap() > rev2);
    let bytes3 = repo
        .read_world_info_json("OrigObjBook")
        .await
        .unwrap()
        .unwrap();
    let text3 = String::from_utf8(bytes3).unwrap();
    assert!(text3.contains("9007199254740993"));
    assert!(text3.contains(r#""opaque":"\ud800""#));
    let doc3 = JsonDocument::parse(text3.as_bytes()).unwrap();
    assert!(
        doc3.get::<Value>(&["originalData", "entries", "0"])
            .unwrap()
            .is_none(),
        "entry 0 removed from originalData.entries"
    );
    assert_eq!(
        doc3.get::<String>(&["originalData", "entries", "1", "content"])
            .unwrap()
            .as_deref(),
        Some("keep")
    );

    // --- Format B: Array-based `originalData.entries` (Character Card v2/v3 character_book) ---
    let arr_doc = json!({
        "entries": {
            "0": { "uid": 0, "key": ["hero"], "content": "arr-v1" },
            "1": { "uid": 1, "key": ["rival"], "content": "arr-keep" }
        },
        "originalData": {
            "name": "CharCardBook",
            "entries": [
                { "uid": 0, "keys": ["hero"], "content": "arr-v1", "enabled": true },
                { "uid": 1, "keys": ["rival"], "content": "arr-keep", "enabled": true }
            ]
        }
    });
    let arr_rev1 = repo
        .write_world_info_json_with_revision(
            "OrigArrBook",
            serde_json::to_vec(&arr_doc).unwrap(),
            Some(0),
        )
        .await
        .expect("seed array originalData book");

    let arr_res2 = invoke_engine_json(
        engine,
        json!({
            "action": "upsert_raw_entries",
            "bookName": "OrigArrBook",
            "expectedRevision": arr_rev1,
            "entries": [{
                "entryKey": "0",
                "rawEntry": { "uid": 0, "key": ["hero"], "content": "arr-v2" }
            }],
            "originalDataEntries": {
                "0": { "uid": 0, "keys": ["hero"], "content": "arr-v2", "enabled": false }
            }
        }),
    )
    .await
    .expect("patch array originalData.entries");
    let arr_rev2 = arr_res2["revision"].as_i64().unwrap();
    let arr_after_patch: Value = serde_json::from_slice(
        &repo
            .read_world_info_json("OrigArrBook")
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(arr_after_patch["originalData"]["name"], "CharCardBook");
    let orig_arr = arr_after_patch["originalData"]["entries"]
        .as_array()
        .unwrap();
    assert_eq!(orig_arr.len(), 2);
    assert_eq!(orig_arr[0]["content"], "arr-v2");
    assert_eq!(orig_arr[0]["enabled"], false);
    assert_eq!(orig_arr[1]["content"], "arr-keep");

    let del_arr = invoke_engine_json(
        engine,
        json!({
            "action": "delete_entries",
            "bookName": "OrigArrBook",
            "uids": [0],
            "expectedRevision": arr_rev2,
            "syncOriginalData": true
        }),
    )
    .await
    .expect("delete array originalData entry");
    assert_eq!(del_arr["deleted"].as_u64(), Some(1));
    let arr_after_del: Value = serde_json::from_slice(
        &repo
            .read_world_info_json("OrigArrBook")
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let remaining_arr = arr_after_del["originalData"]["entries"].as_array().unwrap();
    assert_eq!(remaining_arr.len(), 1);
    assert_eq!(remaining_arr[0]["uid"], 1);
    assert_eq!(remaining_arr[0]["content"], "arr-keep");
}
